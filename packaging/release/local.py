"""Single-command local macOS release driver (Plan A: local build, notarization, Sparkle signing, and direct publication)."""

from __future__ import annotations

import json
import os
import platform
import shutil
import subprocess
import sys
import tempfile
import time
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

from . import candidate, feed, publish
from .github import named_asset
from .model import (
    LEGACY_FEED_TAGS,
    ReleaseError,
    Version,
    file_hash,
    sha256,
    timestamp,
    write_json,
)
from .state import baseline, baseline_key, channel_feed

DEFAULT_NOTARY_PROFILE = "vocal-more-notary"
PASSING_CHECK_CONCLUSIONS = {"success", "neutral", "skipped"}
FAILING_CHECK_CONCLUSIONS = {"failure", "cancelled", "timed_out", "action_required", "stale"}


def assert_clean_worktree(root: Path) -> None:
    output = subprocess.check_output(
        ["git", "status", "--porcelain", "--untracked-files=normal"],
        cwd=root,
        text=True,
    )
    if output.strip():
        raise ReleaseError(
            "Working tree has uncommitted changes; commit and push before releasing (or pass --dry-run to inspect)."
        )


def detect_signing_identity() -> str:
    configured = os.environ.get("VOCAL_MORE_SIGN_IDENTITY", "").strip()
    if configured:
        return configured
    output = subprocess.check_output(
        ["security", "find-identity", "-p", "codesigning", "-v"],
        text=True,
    )
    for line in output.splitlines():
        if "Developer ID Application" in line and '"' in line:
            parts = line.split('"')
            if len(parts) >= 2 and parts[1]:
                return parts[1]
    raise ReleaseError(
        "Developer ID Application signing identity was not found in macOS Keychain."
    )


def check_commit_checks(api, source_sha: str) -> dict:
    """Verify CI check runs on the release commit without re-running tests on the release critical path."""
    response = api.api(f"commits/{source_sha}/check-runs")
    runs = (response or {}).get("check_runs", [])
    relevant = [
        run for run in runs
        if run.get("name") not in {"resolve", "prepare", "publish", "inspect", "prebuilt"}
    ]
    if not relevant:
        raise ReleaseError(
            f"No CI check runs found for {source_sha[:12]} yet. Wait for CI to finish or pass --skip-checks if local tests already passed."
        )
    failed = [
        f"{run['name']} ({run.get('conclusion')})"
        for run in relevant
        if run.get("status") == "completed" and run.get("conclusion") in FAILING_CHECK_CONCLUSIONS
    ]
    if failed:
        raise ReleaseError("CI check runs failed for release commit: " + ", ".join(failed))
    pending = [
        f"{run['name']} ({run.get('status')})"
        for run in relevant
        if run.get("status") != "completed"
    ]
    if pending:
        raise ReleaseError(
            "CI check runs are still in progress: "
            + ", ".join(pending)
            + ". Wait for them to finish or pass --skip-checks if local tests already passed."
        )
    unexpected = [
        f"{run['name']} ({run.get('conclusion')})"
        for run in relevant
        if run.get("conclusion") not in PASSING_CHECK_CONCLUSIONS
    ]
    if unexpected:
        raise ReleaseError("CI check runs did not pass: " + ", ".join(unexpected))
    return {"checked": len(relevant), "names": sorted({run["name"] for run in relevant})}


def is_already_published(api, context: dict) -> bool:
    """Return True only when the public release, snapshot assets, and all live feeds already match this version."""
    existing = api.release(context["release_tag"])
    if not existing or existing.get("draft"):
        return False
    manifest_asset = named_asset(existing, "manifest.json")
    if manifest_asset is None:
        return False
    manifest = json.loads(api.asset_bytes(manifest_asset))
    if (
        manifest.get("source_sha") != context["source_sha"]
        or manifest.get("version") != context["version"]
        or manifest.get("release_tag") != context["release_tag"]
    ):
        return False
    files = manifest.get("files") or {}
    if "appcast.xml" not in files or context["dmg_name"] not in files:
        return False
    for name, entry in files.items():
        asset = named_asset(existing, name)
        if not asset or asset.get("state") != "uploaded" or asset.get("size") != entry.get("size"):
            return False
        digest = asset.get("digest")
        if digest and digest != "sha256:" + entry["sha256"]:
            return False
    expected_feed_hash = files["appcast.xml"]["sha256"]
    _, _, live_feed = channel_feed(api, context)
    if not live_feed or sha256(live_feed) != expected_feed_hash:
        return False
    for legacy_tag in LEGACY_FEED_TAGS:
        legacy_release = api.release(legacy_tag)
        if legacy_release is None:
            continue
        legacy_asset = named_asset(legacy_release, "appcast.xml")
        if legacy_asset is None or sha256(api.asset_bytes(legacy_asset)) != expected_feed_hash:
            return False
    return True


def verification_report_path(root: Path, context: dict) -> Path:
    slug = Version.parse(context["version"]).artifact_slug
    return root / "dist" / f"verification-{slug}-{context['source_sha'][:12]}.json"


def load_reusable_verification(dmg: Path, report_path: Path, context: dict) -> dict | None:
    if not dmg.is_file() or not report_path.is_file():
        return None
    try:
        report = json.loads(report_path.read_text(encoding="utf-8"))
    except (OSError, ValueError):
        return None
    notary = report.get("notarization") or {}
    if (
        report.get("status") != "passed"
        or report.get("version") != context["version"]
        or report.get("channel") != context["channel"]
        or report.get("source_sha") != context["source_sha"]
        or notary.get("status") != "Accepted"
        or not notary.get("id")
    ):
        return None
    if report.get("dmg_sha256") != file_hash(dmg):
        return None
    return report


def local_build_metadata(root: Path, started_at: str) -> dict:
    tools = {}
    for name, command in {
        "python": [sys.executable, "--version"],
        "rust": ["rustc", "--version"],
    }.items():
        try:
            tools[name] = subprocess.check_output(command, text=True).strip()
        except OSError:
            pass
    return {
        "origin": "local-direct",
        "runner_os": "macOS",
        "architecture": platform.machine(),
        "minimum_macos": "14.0",
        "sparkle": "2.9.4",
        "tools": tools,
        "started_at": started_at,
    }


def _reusable_local_candidate(candidate_dir: Path, context: dict, state: dict, dmg: Path) -> bool:
    manifest_path = candidate_dir / "manifest.json"
    if not manifest_path.is_file():
        return False
    try:
        manifest = candidate.validate(candidate_dir, context)
    except ReleaseError:
        return False
    if (manifest.get("producer") or {}).get("workflow_path") != "local":
        return False
    if baseline_key(manifest["baseline"]) != baseline_key(state):
        return False
    dmg_entry = manifest["files"].get(context["dmg_name"])
    return bool(dmg_entry and dmg_entry.get("sha256") == file_hash(dmg))


def _cache_current_dmg(dmg: Path, cache_dir: Path) -> None:
    cache_dir.mkdir(parents=True, exist_ok=True)
    target = cache_dir / dmg.name
    tmp = cache_dir / f".{dmg.name}.tmp.{os.getpid()}"
    shutil.copy2(dmg, tmp)
    tmp.replace(target)


def run_local_release(
    api,
    root: Path,
    context: dict,
    *,
    notary_profile: str = "",
    sparkle_account: str = "",
    skip_build: bool = False,
    skip_checks: bool = False,
    dry_run: bool = False,
    read_public=publish.public_read,
) -> dict:
    """Build, sign, notarize, generate Sparkle delta/feed, and publish directly from the local Mac."""
    total_started = time.monotonic()
    started_at = timestamp()
    timings: dict[str, float] = {}

    def step(label: str) -> float:
        print(f"==> {label}", flush=True)
        return time.monotonic()

    def done(key: str, t0: float, detail: str = "") -> None:
        elapsed = round(time.monotonic() - t0, 2)
        timings[key] = elapsed
        suffix = f" ({detail})" if detail else ""
        print(f"    done in {elapsed:.2f}s{suffix}", flush=True)

    t0 = step("Preflight: worktree, credentials, baseline and remote state")
    if not dry_run:
        assert_clean_worktree(root)
    identity = detect_signing_identity()
    resolved_notary = notary_profile or os.environ.get("VOCAL_MORE_NOTARY_PROFILE") or DEFAULT_NOTARY_PROFILE
    sparkle_root = Path(
        subprocess.check_output([str(root / "packaging/macos/install_sparkle.sh")], text=True).strip()
    )
    resolved_sparkle_account = sparkle_account
    if os.environ.get("SPARKLE_PRIVATE_KEY"):
        sparkle_key_source = "env:SPARKLE_PRIVATE_KEY"
    else:
        resolved_sparkle_account = feed.resolve_keychain_sparkle_account(sparkle_root, account=sparkle_account)
        sparkle_key_source = f"keychain:{resolved_sparkle_account or 'default'}"

    ci_info = None
    if not skip_checks:
        ci_info = check_commit_checks(api, context["source_sha"])

    if is_already_published(api, context):
        done("preflight", t0, "already published")
        return {
            **context,
            "status": "ALREADY_PUBLISHED",
            "timings": timings,
            "total_seconds": round(time.monotonic() - total_started, 2),
        }

    baseline_result = baseline(api, context)
    state, _, _ = baseline_result
    dmg = root / "dist" / context["dmg_name"]
    report_path = verification_report_path(root, context)
    reusable_report = load_reusable_verification(dmg, report_path, context)
    if skip_build and reusable_report is None:
        raise ReleaseError(
            f"--skip-build requested, but no verified notarized DMG matches {context['version']} @ {context['source_sha'][:12]} "
            f"(expected {dmg.name} and {report_path.name})."
        )
    done(
        "preflight",
        t0,
        f"previous={state['previous']['version'] if state['previous'] else 'none'}, reuse_dmg={reusable_report is not None}",
    )

    if dry_run:
        return {
            **context,
            "status": "DRY_RUN",
            "signing_identity": identity,
            "notary_profile": resolved_notary,
            "sparkle_key_source": sparkle_key_source,
            "checks": ci_info or {"skipped": True},
            "previous": state["previous"]["version"] if state["previous"] else None,
            "reusable_dmg": reusable_report is not None,
            "timings": timings,
            "total_seconds": round(time.monotonic() - total_started, 2),
        }

    cache_dir = root / ".build/release-cache/previous-dmgs"
    prefetched_previous: Path | None = None

    if reusable_report is None:
        t0 = step("Build and sign DMG locally (Rust release + native audio + Developer ID)")
        build_env = {
            **os.environ,
            "VOCAL_MORE_SKIP_ADHOC_SIGN": "1",
            "VOCAL_MORE_TARGET_ARCH": "arm64",
            "VOCAL_MORE_SIGN_IDENTITY": identity,
        }
        subprocess.run([str(root / "packaging/macos/build_dmg.sh")], cwd=root, env=build_env, check=True)
        done("build_and_sign", t0, dmg.name)

        t0 = step("Notarize & staple DMG (overlapping previous DMG cache fetch)")
        with tempfile.TemporaryDirectory(prefix="vocal-local-notary-") as temp_dir:
            notary_result_path = Path(temp_dir) / "notary-result.json"
            notary_env = {
                **os.environ,
                "VOCAL_MORE_NOTARY_PROFILE": resolved_notary,
                "VOCAL_MORE_NOTARY_RESULT_PATH": str(notary_result_path),
            }
            if state["previous"]:
                with ThreadPoolExecutor(max_workers=1) as executor:
                    prefetch_future = executor.submit(
                        feed.ensure_cached_previous_dmg, api, state["previous"], cache_dir
                    )
                    subprocess.run(
                        [str(root / "packaging/macos/notarize_dmg.sh"), str(dmg)],
                        cwd=root,
                        env=notary_env,
                        check=True,
                    )
                    prefetched_previous = prefetch_future.result()
            else:
                subprocess.run(
                    [str(root / "packaging/macos/notarize_dmg.sh"), str(dmg)],
                    cwd=root,
                    env=notary_env,
                    check=True,
                )
            done("notarize", t0)

            t0 = step("Verify final notarized DMG artifact")
            subprocess.run(
                [
                    sys.executable,
                    str(root / "packaging/macos/verify_release_artifact.py"),
                    str(dmg),
                    "--report",
                    str(report_path),
                    "--notary-result",
                    str(notary_result_path),
                ],
                cwd=root,
                check=True,
            )
            verified = json.loads(report_path.read_text(encoding="utf-8"))
            verified["source_sha"] = context["source_sha"]
            write_json(report_path, verified)
            shutil.copy2(report_path, root / "dist/verification.json")
            done("verify_dmg", t0)
    else:
        print(f"    Reusing verified notarized DMG: {dmg.name}", flush=True)

    t0 = step("Generate Sparkle delta, sign appcast, and seal local candidate")
    slug = Version.parse(context["version"]).artifact_slug
    candidate_root = root / ".build/local-candidates" / f"{slug}-{context['source_sha'][:12]}"
    candidate_dir = candidate_root / "candidate"
    backup_dir = candidate_root / "backup"
    if _reusable_local_candidate(candidate_dir, context, state, dmg):
        done("sparkle_feed", t0, "reused sealed local candidate")
    else:
        if candidate_root.exists():
            shutil.rmtree(candidate_root)
        candidate_dir.mkdir(parents=True)
        shutil.copy2(dmg, candidate_dir / context["dmg_name"])
        shutil.copy2(report_path, candidate_dir / "verification.json")
        notes_name = Version.parse(context["version"]).notes_name
        shutil.copy2(root / "docs/releases" / notes_name, candidate_dir / "release-notes.md")

        feed_state = feed.prepare(
            api,
            context,
            candidate_dir,
            root,
            allow_keychain=True,
            sparkle_account=resolved_sparkle_account,
            previous_cache_dir=cache_dir,
            prefetched_previous=prefetched_previous,
            baseline_result=baseline_result,
        )
        candidate.seal(
            candidate_dir,
            context,
            feed_state,
            build=local_build_metadata(root, started_at),
            local=True,
        )
        done("sparkle_feed", t0)

    t0 = step("Stage and verify GitHub Release assets")
    publish.stage(api, candidate_dir, context, backup_dir, require_tag=False)
    done("stage", t0)

    t0 = step("Publish GitHub Release, switch signed feed, and verify public URLs")
    receipt = publish.commit(api, candidate_dir, context, read_public=read_public, require_tag=False)
    done("commit", t0)

    _cache_current_dmg(dmg, cache_dir)
    # Sync the remote tag created by publishing the Release into the local repo.
    subprocess.run(
        ["git", "fetch", "origin", "tag", context["release_tag"]],
        cwd=root,
        check=False,
        capture_output=True,
        text=True,
    )

    receipt["route"] = "local-direct"
    receipt["sparkle_key_source"] = sparkle_key_source
    receipt["timings"] = timings
    receipt["total_seconds"] = round(time.monotonic() - total_started, 2)
    receipt_path = root / "dist" / f"release-receipt-{context['release_tag']}.json"
    write_json(receipt_path, receipt)
    print(
        f"Published {context['release_tag']} ({context['version']}) in {receipt['total_seconds']:.2f}s. "
        f"Receipt: {receipt_path}",
        flush=True,
    )
    return receipt
