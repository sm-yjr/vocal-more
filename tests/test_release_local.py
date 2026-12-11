"""Contract tests for single-command local release (Plan A), Keychain Sparkle signing, and cache reuse."""

from __future__ import annotations

import subprocess
from pathlib import Path
from types import SimpleNamespace

import pytest
import yaml
from release import candidate, cli, feed, local
from release.github import APIError, named_asset
from release.model import (
    SPARKLE_PUBLIC_ED_KEY,
    ReleaseError,
    Version,
    sha256,
    write_json,
)

from tests.release_helpers import (
    SOURCE,
    FakeGitHub,
    make_candidate,
    previous_release,
    xml_for,
)


class LocalFakeGitHub(FakeGitHub):
    """Extend FakeGitHub with tag creation upon Release publish and check-runs support."""

    def __init__(self, *, check_runs=None, tag_exists=False):
        super().__init__()
        self.check_runs = list(check_runs) if check_runs is not None else [
            {"name": "test", "status": "completed", "conclusion": "success"},
            {"name": "desktop", "status": "completed", "conclusion": "success"},
        ]
        self.tags = {}
        if tag_exists:
            self.tags["v0.6.1-beta.2"] = SOURCE

    def tag_sha(self, tag):
        if tag not in self.tags:
            raise APIError(f"GitHub GET git/ref/tags/{tag}: HTTP 404", 404)
        return self.tags[tag]

    def api(self, path, *, method="GET", data=None, binary=False):
        if path.startswith("commits/") and path.endswith("/check-runs"):
            return {"total_count": len(self.check_runs), "check_runs": self.check_runs}
        result = super().api(path, method=method, data=data, binary=binary)
        if path.startswith("releases/") and method == "PATCH" and data and data.get("draft") is False:
            self.tags[result["tag_name"]] = result.get("target_commitish") or self.source_sha
        if path == "releases" and method == "POST" and data and not data.get("draft"):
            self.tags[data["tag_name"]] = data.get("target_commitish") or self.source_sha
        return result


def test_sparkle_public_key_matches_app_stager():
    root = Path(__file__).resolve().parents[1]
    stage_text = (root / "packaging/macos/stage_rust_app.py").read_text(encoding="utf-8")
    assert f'"SUPublicEDKey": "{SPARKLE_PUBLIC_ED_KEY}"' in stage_text


def test_verify_keychain_sparkle_key_enforces_exact_public_key(tmp_path, monkeypatch):
    sparkle = tmp_path / "Sparkle"
    calls = []

    def fake_run(command, **kwargs):
        calls.append(command)
        return SimpleNamespace(returncode=0, stdout=f"{SPARKLE_PUBLIC_ED_KEY}\n", stderr="")

    monkeypatch.setattr(feed.subprocess, "run", fake_run)
    assert feed.verify_keychain_sparkle_key(sparkle, account="vocal-more") == SPARKLE_PUBLIC_ED_KEY
    assert calls[0] == [str(sparkle / "bin/generate_keys"), "-p", "--account", "vocal-more"]

    monkeypatch.setattr(
        feed.subprocess,
        "run",
        lambda *a, **kw: SimpleNamespace(returncode=0, stdout="WRONG_KEY\n", stderr=""),
    )
    with pytest.raises(ReleaseError, match="mismatch"):
        feed.verify_keychain_sparkle_key(sparkle)

    monkeypatch.setattr(
        feed.subprocess,
        "run",
        lambda *a, **kw: SimpleNamespace(returncode=1, stdout="", stderr="No existing signing key found!"),
    )
    with pytest.raises(ReleaseError, match="Import it once"):
        feed.verify_keychain_sparkle_key(sparkle)


def test_resolve_keychain_sparkle_account_prefers_bundle_id_then_default(tmp_path, monkeypatch):
    sparkle = tmp_path / "Sparkle"
    monkeypatch.delenv("VOCAL_MORE_SPARKLE_ACCOUNT", raising=False)

    # Prefers com.sm-yjr.vocal-more when present.
    def has_bundle_account(command, **kwargs):
        if "--account" in command and "com.sm-yjr.vocal-more" in command:
            return SimpleNamespace(returncode=0, stdout=f"{SPARKLE_PUBLIC_ED_KEY}\n", stderr="")
        return SimpleNamespace(returncode=1, stdout="", stderr="not found")

    monkeypatch.setattr(feed.subprocess, "run", has_bundle_account)
    assert feed.resolve_keychain_sparkle_account(sparkle) == "com.sm-yjr.vocal-more"

    # Falls back to default ed25519 account if bundle-id account is absent.
    def has_default_only(command, **kwargs):
        if "--account" not in command:
            return SimpleNamespace(returncode=0, stdout=f"{SPARKLE_PUBLIC_ED_KEY}\n", stderr="")
        return SimpleNamespace(returncode=1, stdout="", stderr="not found")

    monkeypatch.setattr(feed.subprocess, "run", has_default_only)
    assert feed.resolve_keychain_sparkle_account(sparkle) == ""


def test_previous_dmg_cache_reuses_verified_copy_and_refreshes_on_mismatch(tmp_path):
    api = LocalFakeGitHub()
    previous, _ = previous_release(api, "0.6.1-beta.1+2")
    downloads = []
    original_asset_bytes = api.asset_bytes

    def counting_asset_bytes(asset):
        downloads.append(asset["name"])
        return original_asset_bytes(asset)

    api.asset_bytes = counting_asset_bytes
    cache_dir = tmp_path / "cache"

    first = feed.ensure_cached_previous_dmg(api, previous, cache_dir)
    second = feed.ensure_cached_previous_dmg(api, previous, cache_dir)
    assert first == second
    assert len(downloads) == 1

    # Corrupt local cache and verify it refreshes cleanly.
    first.write_bytes(b"corrupted")
    third = feed.ensure_cached_previous_dmg(api, previous, cache_dir)
    assert third.read_bytes() == b"old"
    assert len(downloads) == 2


def test_feed_prepare_uses_keychain_and_prefetched_previous_without_env_secret(tmp_path, monkeypatch):
    api = LocalFakeGitHub()
    previous, old_feed = previous_release(api, "0.6.1-beta.1+2")
    context, directory, _ = make_candidate(tmp_path, monkeypatch, "0.6.1-beta.2+3", previous=previous, old_feed=old_feed)
    (directory / "update.delta").unlink()
    root = Path(__file__).resolve().parents[1]

    monkeypatch.delenv("SPARKLE_PRIVATE_KEY", raising=False)
    monkeypatch.setattr(feed.subprocess, "check_output", lambda *a, **kw: "/mock/sparkle\n")
    monkeypatch.setattr(feed, "verify_keychain_sparkle_key", lambda *a, **kw: SPARKLE_PUBLIC_ED_KEY)

    prefetched = tmp_path / previous["asset"]["name"]
    prefetched.write_bytes(b"old")
    monkeypatch.setattr(api, "asset_bytes", lambda asset: old_feed if asset["name"] == "appcast.xml" else pytest.fail("Should not redownload previous DMG"))

    calls = []

    def fake_run(command, **kwargs):
        calls.append(command)
        assert "--ed-key-file" not in command
        assert "input" not in kwargs
        if Path(command[0]).name == "generate_appcast":
            updates = Path(command[-1])
            xml = xml_for(context["version"], previous=previous["version"], keep=old_feed).decode()
            (updates / "update.delta").write_bytes(b"delta")
            (updates / "appcast.xml").write_text(xml)

    monkeypatch.setattr(feed.subprocess, "run", fake_run)
    monkeypatch.setattr(feed, "verify_delta", lambda *a: None)

    state = feed.prepare(
        api,
        context,
        directory,
        root,
        allow_keychain=True,
        sparkle_account="release-key",
        prefetched_previous=prefetched,
    )
    assert state["previous"]["version"] == previous["version"]
    assert any("--account" in call and "release-key" in call for call in calls)


def test_check_commit_checks_enforces_ci_gate():
    ok_api = LocalFakeGitHub()
    assert local.check_commit_checks(ok_api, SOURCE)["checked"] == 2

    empty_api = LocalFakeGitHub(check_runs=[])
    with pytest.raises(ReleaseError, match="No CI check runs"):
        local.check_commit_checks(empty_api, SOURCE)

    pending_api = LocalFakeGitHub(check_runs=[{"name": "test", "status": "in_progress", "conclusion": None}])
    with pytest.raises(ReleaseError, match="still in progress"):
        local.check_commit_checks(pending_api, SOURCE)

    failed_api = LocalFakeGitHub(check_runs=[{"name": "desktop", "status": "completed", "conclusion": "failure"}])
    with pytest.raises(ReleaseError, match="failed"):
        local.check_commit_checks(failed_api, SOURCE)


def test_local_release_end_to_end_resume_and_noop_workflow_compat(tmp_path, monkeypatch):
    api = LocalFakeGitHub()
    previous, old_feed = previous_release(api, "0.6.1-beta.1+2")
    api.add_release("sparkle-feed-alpha", prerelease=True)
    api.add_asset("sparkle-feed-alpha", "appcast.xml", b"<rss/>")

    version = "0.6.1-beta.2+3"
    val = Version.parse(version)
    repo_root = Path(__file__).resolve().parents[1]
    notes_dir = tmp_path / "docs/releases"
    notes_dir.mkdir(parents=True)
    notes_bytes = b"## 0.6.1-beta.2\n- Faster local release\n"
    (notes_dir / val.notes_name).write_bytes(notes_bytes)
    (tmp_path / "dist").mkdir()
    (tmp_path / "packaging/macos").mkdir(parents=True)
    (tmp_path / "packaging/macos/normalize_appcast_urls.py").write_bytes(
        (repo_root / "packaging/macos/normalize_appcast_urls.py").read_bytes()
    )

    context = {
        "repository": "sm-yjr/vocal-more",
        "source_sha": SOURCE,
        "version": version,
        "release_tag": val.tag,
        "channel": val.channel,
        "feed_tag": val.feed_tag,
        "dmg_name": val.dmg_name,
        "notes_sha256": sha256(notes_bytes),
    }

    monkeypatch.delenv("SPARKLE_PRIVATE_KEY", raising=False)
    monkeypatch.setattr(local, "assert_clean_worktree", lambda _: None)
    monkeypatch.setattr(local, "detect_signing_identity", lambda: "Developer ID Application: Test (TEAM)")
    monkeypatch.setattr(feed, "verify_keychain_sparkle_key", lambda *a, **kw: SPARKLE_PUBLIC_ED_KEY)

    def fake_check_output(command, **kwargs):
        if str(command[0]).endswith("install_sparkle.sh"):
            return "/mock/sparkle\n"
        return "mock 1.0\n"

    monkeypatch.setattr(local.subprocess, "check_output", fake_check_output)
    monkeypatch.setattr(feed.subprocess, "check_output", fake_check_output)

    build_calls = []
    feed_calls = []

    def fake_subprocess_run(command, **kwargs):
        cmd0 = str(command[0])
        if cmd0.endswith("build_dmg.sh"):
            build_calls.append("build")
            (tmp_path / "dist" / val.dmg_name).write_bytes(b"dmg-bytes")
        elif cmd0.endswith("notarize_dmg.sh"):
            build_calls.append("notarize")
            write_json(Path(kwargs["env"]["VOCAL_MORE_NOTARY_RESULT_PATH"]), {"id": "sub-1", "status": "Accepted"})
        elif len(command) > 1 and str(command[1]).endswith("verify_release_artifact.py"):
            build_calls.append("verify")
            report_path = Path(command[command.index("--report") + 1])
            write_json(
                report_path,
                {
                    "status": "passed",
                    "version": version,
                    "channel": val.channel,
                    "dmg_sha256": sha256(b"dmg-bytes"),
                    "notarization": {"id": "sub-1", "status": "Accepted"},
                },
            )
        elif Path(cmd0).name == "generate_appcast":
            feed_calls.append("generate_appcast")
            updates = Path(command[-1])
            xml = xml_for(version, size=len(b"dmg-bytes"), previous=previous["version"], keep=old_feed).decode()
            (updates / "update.delta").write_bytes(b"delta")
            (updates / "appcast.xml").write_text(xml)
        return SimpleNamespace(returncode=0, stdout="", stderr="")

    monkeypatch.setattr(subprocess, "run", fake_subprocess_run)
    monkeypatch.setattr(feed, "verify_delta", lambda *a: None)

    # 1. Dry-run makes zero writes and builds nothing.
    dry = local.run_local_release(api, tmp_path, context, dry_run=True, read_public=lambda *a: None)
    assert dry["status"] == "DRY_RUN"
    assert not build_calls
    assert not api.writes

    # 2. Interrupt during upload after DMG/appcast are staged, then verify resume reuses build & candidate.
    orig_upload = api.upload
    fail_once = {"flag": True}

    def flaky_upload(tag, path):
        if path.name == "manifest.json" and fail_once["flag"]:
            fail_once["flag"] = False
            raise ReleaseError("Simulated network drop before manifest")
        return orig_upload(tag, path)

    monkeypatch.setattr(api, "upload", flaky_upload)
    with pytest.raises(ReleaseError, match="Simulated network drop"):
        local.run_local_release(api, tmp_path, context, read_public=lambda *a: None)

    assert build_calls == ["build", "notarize", "verify"]
    assert feed_calls == ["generate_appcast"]

    # Resume must reuse the verified DMG and sealed local candidate (no rebuild, no second generate_appcast).
    monkeypatch.setattr(api, "upload", orig_upload)
    receipt = local.run_local_release(api, tmp_path, context, read_public=lambda *a: None)
    assert receipt["status"] == "PUBLISHED"
    assert receipt["route"] == "local-direct"
    assert build_calls == ["build", "notarize", "verify"]
    assert feed_calls == ["generate_appcast"]
    assert api.tag_sha(val.tag) == SOURCE
    assert not api.release(val.tag)["draft"]
    assert (tmp_path / ".build/release-cache/previous-dmgs" / val.dmg_name).read_bytes() == b"dmg-bytes"
    assert (tmp_path / "dist" / f"release-receipt-{val.tag}.json").is_file()

    # Legacy feed was mirrored too.
    main_feed = api.asset_bytes(named_asset(api.release("sparkle-feed"), "appcast.xml"))
    alpha_feed = api.asset_bytes(named_asset(api.release("sparkle-feed-alpha"), "appcast.xml"))
    assert alpha_feed == main_feed

    # 3. GitHub Actions release.yml resolve() sees it is already published and exits with noop.
    assert cli.resolve(api, context, "auto") == ("noop", 0, "ALREADY_PUBLISHED")

    # 4. Re-running local-release is also an immediate no-op.
    writes_before = len(api.writes)
    again = local.run_local_release(api, tmp_path, context, read_public=lambda *a: None)
    assert again["status"] == "ALREADY_PUBLISHED"
    assert len(api.writes) == writes_before


def test_resolve_blocks_github_actions_from_taking_over_incomplete_local_draft(tmp_path, monkeypatch):
    api = LocalFakeGitHub(tag_exists=True)
    context, directory, _ = make_candidate(tmp_path, monkeypatch, "0.6.1-beta.2+3")
    # Re-seal as a local producer.
    candidate.seal(directory, context, {"feed_sha256": sha256(b""), "previous": None}, local=True)
    api.add_release(context["release_tag"], draft=True, prerelease=True)
    api.add_asset(context["release_tag"], "manifest.json", (directory / "manifest.json").read_bytes())
    with pytest.raises(ReleaseError, match="local-release"):
        cli.resolve(api, context, "auto")


def test_release_workflow_skips_publish_when_resolve_returns_noop():
    root = Path(__file__).resolve().parents[1]
    workflow = yaml.safe_load((root / ".github/workflows/release.yml").read_text(encoding="utf-8"))
    publisher_if = workflow["jobs"]["publish"]["if"]
    assert "needs.resolve.outputs.route != 'noop'" in publisher_if


def test_verification_report_path_avoids_spaces_for_date_builds(tmp_path):
    path = local.verification_report_path(
        tmp_path,
        {"version": "0.9.7 Build 26.1211.21", "source_sha": SOURCE},
    )
    assert " " not in path.name
    assert path.name == f"verification-0.9.7-build-26.1211.21-{SOURCE[:12]}.json"
