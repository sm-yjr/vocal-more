"""Sparkle preparation on macOS; structural validation on either platform."""

from __future__ import annotations

import base64
import importlib.util
import os
import re
import shutil
import subprocess
import tempfile
import xml.etree.ElementTree as ET
from contextlib import contextmanager
from pathlib import Path
from urllib.parse import unquote, urlsplit

from .model import (
    BETA,
    EMPTY_BASELINE,
    REPOSITORY,
    SPARKLE_NS,
    SPARKLE_PUBLIC_ED_KEY,
    ReleaseError,
    Version,
    file_hash,
    sha256,
)
from .state import baseline, feed_versions, newest

DEFAULT_SPARKLE_ACCOUNT = "com.sm-yjr.vocal-more"


def verify_keychain_sparkle_key(sparkle: Path, *, account: str = "") -> str:
    """Confirm the macOS Keychain holds the exact Ed25519 key embedded in Info.plist."""
    command = [str(sparkle / "bin/generate_keys"), "-p"]
    if account:
        command += ["--account", account]
    result = subprocess.run(command, capture_output=True, text=True, check=False)
    if result.returncode != 0:
        details = (result.stderr or result.stdout or "").strip()
        target_account = account or DEFAULT_SPARKLE_ACCOUNT
        hint = f"{sparkle / 'bin/generate_keys'} --account {target_account} -f <private-key-file>"
        raise ReleaseError(
            "Missing Sparkle Ed25519 private key in macOS Keychain"
            + (f" ({details})" if details else "")
            + f". Import it once with `{hint}` or set SPARKLE_PRIVATE_KEY."
        )
    public_key = result.stdout.strip().splitlines()[-1].strip() if result.stdout.strip() else ""
    if public_key != SPARKLE_PUBLIC_ED_KEY:
        raise ReleaseError(
            f"Keychain Sparkle public key mismatch: expected {SPARKLE_PUBLIC_ED_KEY}, got {public_key or 'empty'}"
        )
    return public_key


def resolve_keychain_sparkle_account(sparkle: Path, *, account: str = "") -> str:
    """Locate the Keychain account holding the matching Sparkle Ed25519 key."""
    explicit = account or os.environ.get("VOCAL_MORE_SPARKLE_ACCOUNT", "").strip()
    if explicit:
        verify_keychain_sparkle_key(sparkle, account=explicit)
        return explicit
    try:
        verify_keychain_sparkle_key(sparkle, account=DEFAULT_SPARKLE_ACCOUNT)
        return DEFAULT_SPARKLE_ACCOUNT
    except ReleaseError as primary_error:
        try:
            verify_keychain_sparkle_key(sparkle, account="")
            return ""
        except ReleaseError:
            raise primary_error from None


def ensure_cached_previous_dmg(api, previous: dict, cache_dir: Path) -> Path:
    """Return a verified local copy of the previous-channel DMG, caching it across releases."""
    name = previous["asset"]["name"]
    expected = previous["digest"]
    cache_dir.mkdir(parents=True, exist_ok=True)
    cached = cache_dir / name
    if cached.is_file() and "sha256:" + file_hash(cached) == expected:
        return cached
    data = api.asset_bytes(previous["asset"])
    if "sha256:" + sha256(data) != expected:
        raise ReleaseError("Previous DMG changed during candidate preparation")
    tmp = cache_dir / f".{name}.tmp.{os.getpid()}"
    tmp.write_bytes(data)
    tmp.replace(cached)
    return cached


def validate_appcast(directory: Path, manifest: dict) -> None:
    data = (directory / "appcast.xml").read_bytes()
    version = Version.parse(manifest["version"])
    versions = feed_versions(data)
    if versions.count(version) != 1 or newest(versions) != version:
        raise ReleaseError("Candidate appcast does not advertise the expected newest version")
    root = ET.fromstring(data)
    item = next(i for i in root.findall("./channel/item") if i.findtext(f"{{{SPARKLE_NS}}}version") == version.bundle_version)
    enclosure = item.find("enclosure")
    if enclosure is None:
        raise ReleaseError("Missing full update enclosure")
    enclosures = [enclosure, *item.findall(f"{{{SPARKLE_NS}}}deltas/enclosure")]
    names = set()
    for entry in enclosures:
        prefix = f"https://github.com/{REPOSITORY}/releases/download/{manifest['release_tag']}/"
        url = entry.get("url", "")
        name = unquote(urlsplit(url).path.rsplit("/", 1)[-1])
        if not url.startswith(prefix) or url != prefix + name or name not in manifest["files"]:
            raise ReleaseError("Update URL is not an exact candidate asset URL")
        if name in names or int(entry.get("length", "-1")) != manifest["files"][name]["size"]:
            raise ReleaseError("Update enclosure length/name mismatch")
        names.add(name)
        signature = entry.get(f"{{{SPARKLE_NS}}}edSignature", "")
        try:
            if len(base64.b64decode(signature, validate=True)) != 64:
                raise ValueError("wrong signature length")
        except ValueError as exc:
            raise ReleaseError("Missing or malformed Sparkle archive signature") from exc
    if enclosure.get("url", "").rsplit("/", 1)[-1] != manifest["dmg_name"]:
        raise ReleaseError("Full update URL does not name the DMG")
    deltas = item.findall(f"{{{SPARKLE_NS}}}deltas/enclosure")
    previous = manifest["baseline"].get("previous")
    if len(deltas) != (1 if previous else 0):
        raise ReleaseError("Expected exactly one previous-version delta, or none for a new channel")
    if deltas and deltas[0].get(f"{{{SPARKLE_NS}}}deltaFrom") != Version.any(previous["version"]).bundle_version:
        raise ReleaseError("Delta is based on the wrong channel version")
    expected_names = {manifest["dmg_name"]} | {n for n in manifest["files"] if n.endswith(".delta")}
    if names != expected_names:
        raise ReleaseError("Candidate delta files and appcast do not agree")


@contextmanager
def mounted_app(dmg: Path):
    with tempfile.TemporaryDirectory(prefix="vocal-release-mount-") as temp:
        mount = Path(temp) / "volume"
        mount.mkdir()
        subprocess.run(["hdiutil", "attach", "-readonly", "-nobrowse", "-mountpoint", str(mount), str(dmg)], check=True, capture_output=True)
        try:
            yield mount / "Vocal More.app"
        finally:
            subprocess.run(["hdiutil", "detach", str(mount)], check=True, capture_output=True)


def tree_contents(root: Path) -> dict:
    result = {}
    for path in sorted(root.rglob("*")):
        name = path.relative_to(root).as_posix()
        if path.is_symlink():
            result[name] = ("link", os.readlink(path))
        elif path.is_file():
            result[name] = ("file", path.stat().st_mode & 0o777, file_hash(path))
        elif path.is_dir():
            result[name] = ("dir", path.stat().st_mode & 0o777)
    return result


def verify_delta(sparkle: Path, previous: Path, current: Path, delta: Path) -> None:
    def _verify(old_app: Path, new_app: Path) -> None:
        with tempfile.TemporaryDirectory(prefix="vocal-release-delta-") as temp:
            patched = Path(temp) / "Vocal More.app"
            subprocess.run([str(sparkle / "bin/BinaryDelta"), "apply", str(old_app), str(patched), str(delta)], check=True)
            subprocess.run(["codesign", "--verify", "--deep", "--strict", str(patched)], check=True)
            if tree_contents(patched) != tree_contents(new_app):
                raise ReleaseError("Applied delta differs from final signed application")

    with mounted_app(previous) as old:
        if current.is_dir():
            _verify(old, current)
        else:
            with mounted_app(current) as new:
                _verify(old, new)


def finish_appcast(xml: str, version: Version, old_feed: bytes) -> str:
    """Restore product metadata that generate_appcast rewrites from bundles.

    Sparkle updates existing archive items' shortVersionString from the numeric
    CFBundleShortVersionString too. Keep the signed baseline's display version
    and channel for those builds, while preserving CDATA and archive metadata.
    """
    known = {v.bundle_version: v for v in feed_versions(old_feed) if v.build}
    known[version.bundle_version] = version

    def finish_item(match):
        item = match.group(0)
        build = re.search(r"<sparkle:version>([^<]+)</sparkle:version>", item)
        value = known.get(build[1]) if build else None
        if value is None:
            return item
        display = f"<sparkle:shortVersionString>{value.text}</sparkle:shortVersionString>"
        if "<sparkle:shortVersionString>" in item:
            item = re.sub(r"<sparkle:shortVersionString>.*?</sparkle:shortVersionString>",
                          lambda _: display, item, flags=re.DOTALL)
        else:
            item = item.replace("</sparkle:version>", "</sparkle:version>" + display, 1)
        item = re.sub(r"\s*<sparkle:channel>.*?</sparkle:channel>", "", item, flags=re.DOTALL)
        if value.channel == BETA:
            item = item.replace("</sparkle:version>", f"</sparkle:version><sparkle:channel>{BETA}</sparkle:channel>", 1)
        return item

    return re.sub(r"<item>.*?</item>", finish_item, xml, flags=re.DOTALL)


def prepare(
    api,
    context: dict,
    candidate_dir: Path,
    root: Path,
    *,
    allow_keychain: bool = False,
    sparkle_account: str = "",
    previous_cache_dir: Path | None = None,
    prefetched_previous: Path | None = None,
    baseline_result: tuple[dict, bytes, dict[str, str]] | None = None,
) -> dict:
    version = Version.parse(context["version"])
    state, old_feed, tag_map = baseline_result if baseline_result is not None else baseline(api, context)
    (candidate_dir / "baseline-appcast.xml").write_bytes(old_feed or EMPTY_BASELINE)
    sparkle = Path(subprocess.check_output([str(root / "packaging/macos/install_sparkle.sh")], text=True).strip())
    secret = os.environ.get("SPARKLE_PRIVATE_KEY")
    use_keychain = False
    resolved_account = sparkle_account
    if not secret:
        if not allow_keychain:
            raise ReleaseError("Missing SPARKLE_PRIVATE_KEY")
        resolved_account = resolve_keychain_sparkle_account(sparkle, account=sparkle_account)
        use_keychain = True

    def signed_tool(tool: str, args: list[str]) -> None:
        if use_keychain:
            command = [str(sparkle / "bin" / tool)]
            if resolved_account:
                command += ["--account", resolved_account]
            command += args
            subprocess.run(command, text=True, check=True)
            return
        # The private key is never a command-line argument or logged payload.
        subprocess.run([str(sparkle / "bin" / tool), "--ed-key-file", "-", *args], input=secret + "\n", text=True, check=True)

    with tempfile.TemporaryDirectory(prefix="vocal-release-feed-") as temp:
        updates = Path(temp)
        current = updates / context["dmg_name"]
        shutil.copy2(candidate_dir / current.name, current)
        shutil.copy2(candidate_dir / "release-notes.md", current.with_suffix(".md"))
        if old_feed:
            (updates / "appcast.xml").write_bytes(old_feed or EMPTY_BASELINE)
            signed_tool("sign_update", ["--verify", str(updates / "appcast.xml")])
        previous_path = None
        if state["previous"]:
            previous = state["previous"]
            previous_path = updates / previous["asset"]["name"]
            if (
                prefetched_previous is not None
                and prefetched_previous.is_file()
                and "sha256:" + file_hash(prefetched_previous) == previous["digest"]
            ):
                shutil.copy2(prefetched_previous, previous_path)
            elif previous_cache_dir is not None:
                cached = ensure_cached_previous_dmg(api, previous, previous_cache_dir)
                shutil.copy2(cached, previous_path)
            else:
                previous_data = api.asset_bytes(previous["asset"])
                if "sha256:" + sha256(previous_data) != previous["digest"]:
                    raise ReleaseError("Previous DMG changed during candidate preparation")
                previous_path.write_bytes(previous_data)
        signed_tool("generate_appcast", [
            "--download-url-prefix", f"https://github.com/{REPOSITORY}/releases/download/{context['release_tag']}/",
            "--embed-release-notes", "--versions", version.bundle_version, "--maximum-versions", "10",
            "--maximum-deltas", "1", "--delta-compression", "lzfse", "--link", f"https://github.com/{REPOSITORY}",
            "-o", str(updates / "appcast.xml"), str(updates),
        ])
        for delta in updates.glob("*.delta"):
            normalized = delta.name.replace(" ", ".")
            if normalized != delta.name:
                delta.rename(updates / normalized)
        spec = importlib.util.spec_from_file_location("release_url_normalizer", root / "packaging/macos/normalize_appcast_urls.py")
        module = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(module)
        appcast = updates / "appcast.xml"
        xml = module.normalize_appcast_urls(appcast.read_text(), tag_map=tag_map)
        # sparkle:version is the build number Sparkle compares; show the full
        # product version, and mark betas so only beta installs are offered
        # them. Preserve CDATA and sign only after this final edit.
        xml = finish_appcast(xml, version, old_feed)
        appcast.write_text(xml)
        # Every other item must keep its channel; a lost beta marker would push
        # a beta to stable installs.
        feed_versions(appcast.read_bytes())
        signed_tool("sign_update", [str(appcast)])
        signed_tool("sign_update", ["--verify", str(appcast)])
        tree = ET.fromstring(appcast.read_bytes())
        item = next((i for i in tree.findall("./channel/item") if i.findtext(f"{{{SPARKLE_NS}}}version") == version.bundle_version), None)
        if item is None:
            raise ReleaseError("Sparkle did not generate the requested version")
        for entry in [item.find("enclosure"), *item.findall(f"{{{SPARKLE_NS}}}deltas/enclosure")]:
            if entry is None:
                raise ReleaseError("Sparkle omitted full update")
            name = unquote(urlsplit(entry.attrib["url"]).path.rsplit("/", 1)[-1])
            path = updates / name
            if path.parent != updates or not path.is_file():
                raise ReleaseError("Sparkle generated an invalid archive reference")
            signed_tool("sign_update", ["--verify", str(path), entry.attrib[f"{{{SPARKLE_NS}}}edSignature"]])
            if path.suffix == ".delta":
                if previous_path is None:
                    raise ReleaseError("Unexpected delta without a baseline")
                verify_delta(sparkle, previous_path, current, path)
                shutil.copy2(path, candidate_dir / name)
        shutil.copy2(appcast, candidate_dir / "appcast.xml")
    return state


def _patch_dmg_enclosure(xml: str, version: Version, dmg_name: str, length: int, signature: str) -> str:
    """Update only the target version's full-DMG enclosure length and Ed25519 signature."""
    updated = False

    def patch_item(match):
        nonlocal updated
        item = match.group(0)
        build = re.search(r"<sparkle:version>([^<]+)</sparkle:version>", item)
        if not build or build[1] != version.bundle_version:
            return item

        def patch_enclosure(enc_match):
            nonlocal updated
            tag = enc_match.group(0)
            url_m = re.search(r'\burl="([^"]+)"', tag)
            if not url_m or unquote(urlsplit(url_m[1]).path.rsplit("/", 1)[-1]) != dmg_name:
                return tag
            tag = re.sub(r'\blength="[^"]*"', f'length="{length}"', tag, count=1)
            tag = re.sub(r'\bsparkle:edSignature="[^"]*"', f'sparkle:edSignature="{signature}"', tag, count=1)
            updated = True
            return tag

        return re.sub(r"<enclosure\b[^>]*>", patch_enclosure, item)

    patched = re.sub(r"<item>.*?</item>", patch_item, xml, flags=re.DOTALL)
    if not updated:
        raise ReleaseError(f"Failed to locate full DMG enclosure for {version.text} in appcast")
    return patched


def _make_signed_runner(sparkle: Path, *, allow_keychain: bool, sparkle_account: str):
    secret = os.environ.get("SPARKLE_PRIVATE_KEY")
    use_keychain = False
    resolved_account = sparkle_account
    if not secret:
        if not allow_keychain:
            raise ReleaseError("Missing SPARKLE_PRIVATE_KEY")
        resolved_account = resolve_keychain_sparkle_account(sparkle, account=sparkle_account)
        use_keychain = True

    def signed_tool(tool: str, args: list[str], *, capture_output: bool = False) -> str:
        if use_keychain:
            command = [str(sparkle / "bin" / tool)]
            if resolved_account:
                command += ["--account", resolved_account]
            command += args
            res = subprocess.run(command, text=True, capture_output=capture_output, check=True)
            return res.stdout if capture_output else ""
        # The private key is never a command-line argument or logged payload.
        res = subprocess.run(
            [str(sparkle / "bin" / tool), "--ed-key-file", "-", *args],
            input=secret + "\n",
            text=True,
            capture_output=capture_output,
            check=True,
        )
        return res.stdout if capture_output else ""

    return signed_tool


def prepare_pre_notarize(
    api,
    context: dict,
    pre_notarized_dmg: Path,
    notes_path: Path,
    staging_dir: Path,
    root: Path,
    *,
    app_bundle: Path | None = None,
    allow_keychain: bool = False,
    sparkle_account: str = "",
    previous_cache_dir: Path | None = None,
    prefetched_previous: Path | None = None,
    baseline_result: tuple[dict, bytes, dict[str, str]] | None = None,
) -> dict:
    """Build & verify Sparkle delta + appcast template while Apple notarizes the DMG.

    Stapling a DMG only attaches the ticket to the outer DMG container without
    altering the signed ``Vocal More.app`` inside, so delta bytes and signature
    are final prior to notarization. Only the outer DMG's length and signature
    are refreshed in ``finalize_stapled_feed`` after stapling completes.
    """
    version = Version.parse(context["version"])
    state, old_feed, tag_map = baseline_result if baseline_result is not None else baseline(api, context)
    staging_dir.mkdir(parents=True, exist_ok=True)
    baseline_path = staging_dir / "baseline-appcast.xml"
    baseline_path.write_bytes(old_feed or EMPTY_BASELINE)
    sparkle = Path(subprocess.check_output([str(root / "packaging/macos/install_sparkle.sh")], text=True).strip())
    signed_tool = _make_signed_runner(sparkle, allow_keychain=allow_keychain, sparkle_account=sparkle_account)

    with tempfile.TemporaryDirectory(prefix="vocal-release-prefeed-") as temp:
        updates = Path(temp)
        current = updates / context["dmg_name"]
        shutil.copy2(pre_notarized_dmg, current)
        shutil.copy2(notes_path, current.with_suffix(".md"))
        if old_feed:
            (updates / "appcast.xml").write_bytes(old_feed)
            signed_tool("sign_update", ["--verify", str(updates / "appcast.xml")])
        previous_path = None
        if state["previous"]:
            previous = state["previous"]
            previous_path = updates / previous["asset"]["name"]
            if (
                prefetched_previous is not None
                and prefetched_previous.is_file()
                and "sha256:" + file_hash(prefetched_previous) == previous["digest"]
            ):
                shutil.copy2(prefetched_previous, previous_path)
            elif previous_cache_dir is not None:
                cached = ensure_cached_previous_dmg(api, previous, previous_cache_dir)
                shutil.copy2(cached, previous_path)
            else:
                previous_data = api.asset_bytes(previous["asset"])
                if "sha256:" + sha256(previous_data) != previous["digest"]:
                    raise ReleaseError("Previous DMG changed during candidate preparation")
                previous_path.write_bytes(previous_data)

        signed_tool("generate_appcast", [
            "--download-url-prefix", f"https://github.com/{REPOSITORY}/releases/download/{context['release_tag']}/",
            "--embed-release-notes", "--versions", version.bundle_version, "--maximum-versions", "10",
            "--maximum-deltas", "1", "--delta-compression", "lzfse", "--link", f"https://github.com/{REPOSITORY}",
            "-o", str(updates / "appcast.xml"), str(updates),
        ])
        for delta in updates.glob("*.delta"):
            normalized = delta.name.replace(" ", ".")
            if normalized != delta.name:
                delta.rename(updates / normalized)

        spec = importlib.util.spec_from_file_location("release_url_normalizer", root / "packaging/macos/normalize_appcast_urls.py")
        module = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(module)
        appcast = updates / "appcast.xml"
        xml = module.normalize_appcast_urls(appcast.read_text(), tag_map=tag_map)
        xml = finish_appcast(xml, version, old_feed)
        appcast.write_text(xml)
        feed_versions(appcast.read_bytes())

        tree = ET.fromstring(appcast.read_bytes())
        item = next((i for i in tree.findall("./channel/item") if i.findtext(f"{{{SPARKLE_NS}}}version") == version.bundle_version), None)
        if item is None:
            raise ReleaseError("Sparkle did not generate the requested version")

        delta_path: Path | None = None
        delta_sig = ""
        for entry in item.findall(f"{{{SPARKLE_NS}}}deltas/enclosure"):
            name = unquote(urlsplit(entry.attrib["url"]).path.rsplit("/", 1)[-1])
            path = updates / name
            if path.parent != updates or not path.is_file():
                raise ReleaseError("Sparkle generated an invalid delta reference")
            delta_sig = entry.attrib[f"{{{SPARKLE_NS}}}edSignature"]
            signed_tool("sign_update", ["--verify", str(path), delta_sig])
            if previous_path is None:
                raise ReleaseError("Unexpected delta without a baseline")
            verify_target = app_bundle if (app_bundle is not None and app_bundle.is_dir()) else current
            verify_delta(sparkle, previous_path, verify_target, path)
            delta_path = staging_dir / name
            shutil.copy2(path, delta_path)

        template_path = staging_dir / "appcast.template.xml"
        shutil.copy2(appcast, template_path)
    return {
        "state": state,
        "sparkle": sparkle,
        "baseline_path": baseline_path,
        "template_path": template_path,
        "delta_path": delta_path,
        "delta_signature": delta_sig,
    }


def finalize_stapled_feed(
    pre_notarized: dict,
    context: dict,
    stapled_dmg: Path,
    candidate_dir: Path,
    *,
    allow_keychain: bool = False,
    sparkle_account: str = "",
) -> dict:
    """Re-sign the stapled DMG enclosure and appcast.xml in <1s using pre-built delta."""
    version = Version.parse(context["version"])
    sparkle = Path(pre_notarized["sparkle"])
    signed_tool = _make_signed_runner(sparkle, allow_keychain=allow_keychain, sparkle_account=sparkle_account)

    dmg_sig = signed_tool("sign_update", ["-p", str(stapled_dmg)], capture_output=True).strip().splitlines()[-1].strip()
    if not dmg_sig:
        raise ReleaseError("Sparkle sign_update returned empty signature for stapled DMG")
    signed_tool("sign_update", ["--verify", str(stapled_dmg), dmg_sig])

    shutil.copy2(pre_notarized["baseline_path"], candidate_dir / "baseline-appcast.xml")
    delta_path: Path | None = pre_notarized.get("delta_path")
    if delta_path is not None and delta_path.is_file():
        target_delta = candidate_dir / delta_path.name
        shutil.copy2(delta_path, target_delta)
        signed_tool("sign_update", ["--verify", str(target_delta), pre_notarized["delta_signature"]])

    xml = Path(pre_notarized["template_path"]).read_text(encoding="utf-8")
    patched = _patch_dmg_enclosure(xml, version, context["dmg_name"], stapled_dmg.stat().st_size, dmg_sig)
    appcast = candidate_dir / "appcast.xml"
    appcast.write_text(patched, encoding="utf-8")
    feed_versions(appcast.read_bytes())
    signed_tool("sign_update", [str(appcast)])
    signed_tool("sign_update", ["--verify", str(appcast)])
    return pre_notarized["state"]
