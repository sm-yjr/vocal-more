"""Idempotent, channel-scoped publication with recoverable feed replacement."""

from __future__ import annotations

import json
import shutil
import subprocess
import time
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
from urllib.request import Request, urlopen

from .candidate import validate
from .github import APIError, named_asset, pooled_get
from .model import (
    LEGACY_FEED_TAGS,
    ReleaseError,
    Version,
    feed_url,
    read_baseline,
    sha256,
    timestamp,
    write_json,
)
from .state import baseline, baseline_key, channel_feed, feed_versions


def assert_tag(api, context: dict, *, allow_missing: bool = False, retry_missing: bool = False) -> bool:
    delays = (0, 1, 2) if retry_missing else (0,)
    for index, delay in enumerate(delays):
        if delay:
            time.sleep(delay)
        try:
            sha = api.tag_sha(context["release_tag"])
            break
        except APIError as exc:
            if exc.status == 404:
                if retry_missing and index < len(delays) - 1:
                    continue
                if allow_missing:
                    return False
            raise
    if sha != context["source_sha"]:
        raise ReleaseError("Release tag moved or points to another source SHA")
    return True


def _fetch_release(api, tag: str, release_id: int | None = None) -> dict | None:
    if release_id is not None and hasattr(api, "release_by_id"):
        return api.release_by_id(release_id, tag=tag)
    return api.release(tag)


def _upload_asset(api, release_id: int | None, tag: str, path: Path) -> dict | None:
    if hasattr(api, "upload_to_release"):
        return api.upload_to_release(release_id, tag, path)
    api.upload(tag, path)
    return None


def ensure_asset(api, tag: str, path: Path, *, release: dict | None = None) -> dict:
    current = release if release is not None else api.release(tag)
    release_id = current["id"] if current else None
    asset = named_asset(current, path.name)
    if asset is None:
        try:
            uploaded = _upload_asset(api, release_id, tag, path)
            if uploaded is not None:
                asset = uploaded
        except Exception:
            # A timed-out upload may have succeeded. Never blindly repeat or clobber it.
            refreshed = _fetch_release(api, tag, release_id)
            asset = named_asset(refreshed, path.name)
            if asset is None:
                raise
    if asset is None:
        refreshed = _fetch_release(api, tag, release_id)
        asset = named_asset(refreshed, path.name)
    if asset is None:
        raise ReleaseError(f"Upload not visible: {path.name}")
    api.verify_asset(asset, path)
    return asset


def public_read(url: str, expected_hash: str | None = None) -> None:
    error = None
    for delay in (0, 1, 2, 4):
        if delay:
            time.sleep(delay)
        try:
            headers = {"Cache-Control": "no-cache"}
            if expected_hash is None:
                headers["Range"] = "bytes=0-0"
            pooled = pooled_get(url, headers=headers, timeout=10.0)
            if pooled is not None:
                status, data = pooled
                if status >= 400:
                    raise ReleaseError(f"HTTP {status}")
            else:
                with urlopen(Request(url, headers=headers), timeout=10) as response:
                    data = response.read() if expected_hash else response.read(1)
            if not data or (expected_hash and sha256(data) != expected_hash):
                raise ReleaseError("Public URL content has not converged")
            return
        except (OSError, ReleaseError) as exc:
            error = exc
    raise ReleaseError(f"Public asset not ready: {url}: {error}")


def verify_remote_payload(
    api,
    directory: Path,
    context: dict,
    manifest: dict,
    *,
    release: dict | None = None,
) -> dict:
    remote = release if release is not None else api.release(context["release_tag"])
    if remote is None:
        raise ReleaseError("Target release is missing")
    for name in ["manifest.json", *manifest["files"]]:
        asset = named_asset(remote, name)
        if asset is None:
            raise ReleaseError(f"Published candidate snapshot is incomplete: {name}")
        api.verify_asset(asset, directory / name)
    if bool(remote["prerelease"]) != (context["channel"] != "stable"):
        raise ReleaseError("Release channel flag mismatch")
    return remote


def check_baseline(
    api,
    directory: Path,
    context: dict,
    manifest: dict,
    *,
    prechecked_baseline: tuple[dict, bytes, dict[str, str]] | None = None,
) -> bool:
    if prechecked_baseline is not None:
        current, data, _ = prechecked_baseline
        expected = manifest["files"]["appcast.xml"]["sha256"]
        if data and sha256(data) == expected:
            return True
        versions = feed_versions(data)
        target = Version.parse(context["version"])
        if any(not target.is_newer_build_than(v) for v in versions):
            raise ReleaseError("SUPERSEDED_OR_CONFLICTING_FEED")
        if baseline_key(current) != baseline_key(manifest["baseline"]):
            raise ReleaseError("STALE_BASELINE")
        return False

    _, _, data = channel_feed(api, context)
    expected = manifest["files"]["appcast.xml"]["sha256"]
    if data and sha256(data) == expected:
        return True
    versions = feed_versions(data)
    target = Version.parse(context["version"])
    if any(not target.is_newer_build_than(v) for v in versions):
        raise ReleaseError("SUPERSEDED_OR_CONFLICTING_FEED")
    release = api.release(context["release_tag"])
    recovery = None
    if not data and release and not release["draft"]:
        # A killed publisher may have deleted the old feed. Prove ownership from
        # the complete immutable snapshot before using its backup to recover.
        verify_remote_payload(api, directory, context, manifest, release=release)
        recovery = read_baseline(directory / "baseline-appcast.xml")
    current, _, _ = baseline(api, context, recovery_feed=recovery)
    if baseline_key(current) != baseline_key(manifest["baseline"]):
        raise ReleaseError("STALE_BASELINE")
    return False


def ensure_draft_release(api, context: dict, notes_text: str) -> dict:
    """Create or reuse the target draft release without sealing or publishing it."""
    existing = api.release(context["release_tag"])
    if existing is not None:
        if existing.get("draft"):
            target = existing.get("target_commitish")
            if target and target != context["source_sha"]:
                raise ReleaseError("Existing draft release targets a different source SHA")
        return existing
    return api.api("releases", method="POST", data={
        "tag_name": context["release_tag"], "target_commitish": context["source_sha"],
        "name": f"Vocal More {context['version']}", "body": notes_text,
        "draft": True, "prerelease": context["channel"] != "stable", "make_latest": "false",
    })


def prestage_draft_assets(api, context: dict, notes_path: Path, asset_paths: list[Path]) -> dict:
    """Upload finalized non-DMG assets (e.g. notes, baseline, verified delta) into the draft
    release while Apple notarizes the DMG. Never uploads manifest.json or publishes.
    """
    draft = ensure_draft_release(api, context, notes_path.read_text(encoding="utf-8"))
    if not draft.get("draft"):
        return draft
    release_id = draft["id"]
    missing = []
    for path in asset_paths:
        if not path.is_file():
            continue
        asset = named_asset(draft, path.name)
        if asset:
            api.verify_asset(asset, path)
        else:
            missing.append(path)
    if missing:
        with ThreadPoolExecutor(max_workers=min(4, len(missing))) as executor:
            futures = [executor.submit(_upload_asset, api, release_id, context["release_tag"], path) for path in missing]
            for future in futures:
                try:
                    future.result()
                except (ReleaseError, subprocess.CalledProcessError):
                    pass  # Final stage() verifies every asset from remote state.
    return _fetch_release(api, context["release_tag"], release_id) or draft


def _asset_matches_hash(api, asset: dict | None, expected_hash: str) -> bool:
    if not asset:
        return False
    digest = asset.get("digest") or ""
    if digest.startswith("sha256:"):
        return digest == f"sha256:{expected_hash}"
    return sha256(api.asset_bytes(asset)) == expected_hash


def stage(
    api,
    directory: Path,
    context: dict,
    backup: Path,
    *,
    require_tag: bool = True,
    prechecked_baseline: tuple[dict, bytes, dict[str, str]] | None = None,
    existing_release: dict | None = None,
    return_release: bool = False,
) -> dict | tuple[dict, dict]:
    existing = existing_release if existing_release is not None else api.release(context["release_tag"])
    manifest = validate(directory, context, allow_expired=bool(existing and not existing["draft"]))
    if manifest["release_tag"] != context["release_tag"]:
        raise ReleaseError("Candidate was signed for a different tag URL")
    assert_tag(api, context, allow_missing=not require_tag)
    if existing and existing.get("draft"):
        target = existing.get("target_commitish")
        if target and target != context["source_sha"]:
            raise ReleaseError("Existing draft release targets a different source SHA")
    check_baseline(api, directory, context, manifest, prechecked_baseline=prechecked_baseline)
    if existing is None:
        remote = api.api("releases", method="POST", data={
            "tag_name": context["release_tag"], "target_commitish": context["source_sha"],
            "name": f"Vocal More {context['version']}", "body": (directory / "release-notes.md").read_text(),
            "draft": True, "prerelease": context["channel"] != "stable", "make_latest": "false",
        })
    elif not existing["draft"]:
        remote = verify_remote_payload(api, directory, context, manifest, release=existing)
    else:
        remote = existing

    release_id = remote["id"] if remote else None
    # Read once, verify existing bytes, then upload independent missing assets.
    # Seal with manifest last so a partial draft cannot masquerade as a snapshot.
    missing = []
    for name in manifest["files"]:
        path = directory / name
        asset = named_asset(remote, name)
        if asset:
            api.verify_asset(asset, path)
        else:
            missing.append(path)
    if missing:
        with ThreadPoolExecutor(max_workers=min(6, len(missing))) as executor:
            futures = [executor.submit(_upload_asset, api, release_id, context["release_tag"], path) for path in missing]
            for future in futures:
                try:
                    future.result()
                except (ReleaseError, subprocess.CalledProcessError):
                    pass  # Resolve uncertain uploads from the refreshed remote hashes below.
        remote = _fetch_release(api, context["release_tag"], release_id)
        for name in manifest["files"]:
            asset = named_asset(remote, name)
            if asset is None:
                raise ReleaseError(f"Upload not visible: {name}")
            api.verify_asset(asset, directory / name)
    manifest_asset = ensure_asset(api, context["release_tag"], directory / "manifest.json", release=remote)
    if remote is not None and named_asset(remote, "manifest.json") is None:
        remote = {**remote, "assets": [*remote.get("assets", []), manifest_asset]}
    remote = verify_remote_payload(api, directory, context, manifest, release=remote)
    backup.mkdir(parents=True, exist_ok=True)
    shutil.copy2(directory / "baseline-appcast.xml", backup / "appcast.xml")
    write_json(backup / "recovery.json", {**context, "baseline": manifest["baseline"], "prepared_at": timestamp()})
    return (manifest, remote) if return_release else manifest


def mirror_legacy_feed(api, directory: Path, context: dict, tag: str, expected_hash: str, *, read_public=public_read) -> None:
    """Copy the signed main feed to a feed that pre-0.6 builds still poll.

    Those builds ignore <sparkle:channel> items, so alpha and old beta installs
    see only stable releases and upgrade straight to the newest one.
    """
    release = api.release(tag, include_drafts=False)
    if release is None:
        return  # No installed build ever polled this feed.
    if release["draft"] or not release["prerelease"]:
        raise ReleaseError("Feed container must be a published prerelease")
    live = named_asset(release, "appcast.xml")
    if _asset_matches_hash(api, live, expected_hash):
        return
    staged_path = directory.parent / f"appcast-{tag}-{expected_hash}.xml"
    shutil.copy2(directory / "appcast.xml", staged_path)
    staged = ensure_asset(api, tag, staged_path, release=release)
    if live:
        api.api(f"releases/assets/{live['id']}", method="DELETE")
    renamed = api.api(f"releases/assets/{staged['id']}", method="PATCH", data={"name": "appcast.xml"})
    if not renamed or renamed.get("name") != "appcast.xml":
        final = named_asset(_fetch_release(api, tag, release["id"]), "appcast.xml")
        if final is None or sha256(api.asset_bytes(final)) != expected_hash:
            raise ReleaseError(f"LEGACY_FEED_PENDING: {tag}")
    read_public(feed_url(tag), expected_hash)


def commit(
    api,
    directory: Path,
    context: dict,
    *,
    read_public=public_read,
    require_tag: bool = True,
    staged_release: dict | None = None,
    prechecked_baseline: tuple[dict, bytes, dict[str, str]] | None = None,
) -> dict:
    release = staged_release if staged_release is not None else api.release(context["release_tag"])
    manifest = validate(directory, context, allow_expired=bool(release and not release["draft"]))
    if manifest["release_tag"] != context["release_tag"]:
        raise ReleaseError("Candidate was signed for a different tag URL")
    tag_verified = False
    if require_tag or staged_release is None or not (release and release["draft"]):
        tag_verified = assert_tag(api, context, allow_missing=not require_tag)
    release = verify_remote_payload(api, directory, context, manifest, release=release)
    already_current = check_baseline(api, directory, context, manifest, prechecked_baseline=prechecked_baseline)
    just_published_draft = bool(release["draft"])
    if just_published_draft:
        release = api.api(f"releases/{release['id']}", method="PATCH", data={
            "draft": False, "prerelease": context["channel"] != "stable",
            "make_latest": "true" if context["channel"] == "stable" else "false",
        })
    public_urls = [
        f"https://github.com/{api.repository}/releases/download/{context['release_tag']}/{name}"
        for name in manifest["files"]
        if name.endswith((".dmg", ".delta"))
    ]
    expected_hash = manifest["files"]["appcast.xml"]["sha256"]

    def _verify_public_downloads() -> None:
        if len(public_urls) > 1:
            with ThreadPoolExecutor(max_workers=min(4, len(public_urls))) as executor:
                for future in [executor.submit(read_public, url) for url in public_urls]:
                    future.result()
        else:
            for url in public_urls:
                read_public(url)

    renamed_verified = False
    if not already_current:
        feed_release = api.release(context["feed_tag"])
        if feed_release and (feed_release["draft"] or not feed_release["prerelease"]):
            raise ReleaseError("Feed container must be a published prerelease")
        old_asset_pre = named_asset(feed_release, "appcast.xml")
        prechecked_data = prechecked_baseline[1] if prechecked_baseline is not None else None
        if prechecked_data is not None and (
            (old_asset_pre is None and prechecked_data == b"")
            or (
                old_asset_pre is not None
                and (old_asset_pre.get("digest") or "") == f"sha256:{sha256(prechecked_data)}"
            )
        ):
            old_data_pre = prechecked_data
            baseline_unchanged = True
        else:
            old_data_pre = api.asset_bytes(old_asset_pre) if old_asset_pre else b""
            baseline_unchanged = (
                prechecked_data is not None
                and sha256(old_data_pre) == sha256(prechecked_data)
            )
        if feed_release is None:
            feed_release = api.api("releases", method="POST", data={
                "tag_name": context["feed_tag"], "target_commitish": context["source_sha"],
                "name": f"Sparkle {context['channel']} update feed", "draft": False,
                "prerelease": True, "make_latest": "false", "body": "Signed Vocal More update metadata.",
            })
        staged_path = directory.parent / f"appcast-{expected_hash}.xml"
        shutil.copy2(directory / "appcast.xml", staged_path)
        # Overlap public download readiness checks, tag verification (when newly
        # published), and staging the uniquely named appcast XML!
        with ThreadPoolExecutor(max_workers=3) as executor:
            pub_future = executor.submit(_verify_public_downloads)
            staged_future = executor.submit(ensure_asset, api, context["feed_tag"], staged_path, release=feed_release)
            tag_future = (
                executor.submit(assert_tag, api, context, retry_missing=just_published_draft and not require_tag)
                if not tag_verified
                else None
            )
            pub_future.result()
            staged = staged_future.result()
            if tag_future is not None:
                tag_verified = tag_future.result()

        if not tag_verified:
            tag_verified = assert_tag(api, context)
        # Live TOCTOU guard: if the live feed digest/bytes changed since baseline,
        # re-run full baseline validation before touching the live feed asset.
        if not baseline_unchanged:
            check_baseline(api, directory, context, manifest)
            feed_release, old_asset, old_data = channel_feed(api, context)
            staged = named_asset(feed_release, staged_path.name) or staged
        else:
            old_asset = old_asset_pre
            old_data = old_data_pre

        if staged is None:
            raise ReleaseError("Staged feed is missing")
        try:
            if old_asset:
                api.api(f"releases/assets/{old_asset['id']}", method="DELETE")
            renamed = api.api(f"releases/assets/{staged['id']}", method="PATCH", data={"name": "appcast.xml"})
            renamed_verified = (
                isinstance(renamed, dict)
                and renamed.get("name") == "appcast.xml"
                and renamed.get("state", "uploaded") == "uploaded"
                and renamed.get("digest") == f"sha256:{expected_hash}"
            )
        except Exception:
            _, live, live_data = channel_feed(api, context)
            if live_data and sha256(live_data) == expected_hash:
                pass  # An uncertain rename succeeded; finish by reading it back.
            elif live is None:
                restore = directory.parent / "feed-restore"
                restore.mkdir(exist_ok=True)
                payload = old_data or read_baseline(directory / "baseline-appcast.xml")
                if payload:
                    (restore / "appcast.xml").write_bytes(payload)
                    ensure_asset(api, context["feed_tag"], restore / "appcast.xml")
                raise
            else:
                raise ReleaseError("Feed changed externally; refused to overwrite it")
    else:
        if just_published_draft and not require_tag and not tag_verified:
            tag_verified = assert_tag(api, context, retry_missing=True)
        _verify_public_downloads()

    if not renamed_verified:
        _, _, final = channel_feed(api, context)
        if sha256(final) != expected_hash:
            raise ReleaseError("RELEASE_PUBLISHED_FEED_PENDING")

    # Verify public main feed URL concurrently with mirroring legacy feeds.
    tasks = [lambda: read_public(Version.parse(context["version"]).feed_url, expected_hash)]
    for tag in LEGACY_FEED_TAGS:
        tasks.append(lambda t=tag: mirror_legacy_feed(api, directory, context, t, expected_hash, read_public=read_public))
    with ThreadPoolExecutor(max_workers=len(tasks)) as executor:
        for future in [executor.submit(task) for task in tasks]:
            future.result()

    return {**context, "status": "PUBLISHED", "published_at": timestamp(),
            "producer": manifest["producer"], "files": manifest["files"],
            "notarization": json.loads((directory / "verification.json").read_text()).get("notarization")}
