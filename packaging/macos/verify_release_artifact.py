#!/usr/bin/env python3
"""Verify the signed desktop and native audio inside a release DMG."""

from __future__ import annotations

import argparse
import hashlib
import json
import plistlib
import re
import subprocess
import sys
import tempfile
import tomllib
from collections.abc import Callable, Sequence
from datetime import datetime, timezone
from pathlib import Path
from xml.parsers.expat import ExpatError

RUST_LOCKFILE = Path(__file__).resolve().parents[2] / "rust/Cargo.lock"
NATIVE_LIBRARY_NAME = "libvocal_more_audio.dylib"
AUDIO_HELPER_NAME = "vocal-more-audio-helper"
EXPECTED_ARCHITECTURE = "arm64"
EXPECTED_MIN_MACOS = "14.0"
EXPECTED_INSTALL_NAME = f"@rpath/{NATIVE_LIBRARY_NAME}"
REQUIRED_C_ABI_EXPORTS = (
    "vm_audio_abi_version",
    "vm_audio_create",
    "vm_audio_start",
    "vm_audio_read",
    "vm_audio_stop",
    "vm_audio_destroy",
    "vm_audio_set_dsp",
    "vm_audio_source_sample_rate",
    "vm_audio_agc_enabled",
    "vm_audio_dropped_blocks",
    "vm_audio_runtime_fault_count",
    "vm_audio_runtime_fault_code",
)

CommandRunner = Callable[..., subprocess.CompletedProcess[str]]


def _run(
    command: Sequence[str | Path],
    *,
    command_runner: CommandRunner,
    include_stderr: bool = False,
) -> str:
    normalized = [str(value) for value in command]
    result = command_runner(
        normalized,
        check=False,
        capture_output=True,
        text=True,
    )
    if result.returncode != 0:
        details = (result.stderr or result.stdout or "command failed").strip()
        raise RuntimeError(f"{' '.join(normalized)}: {details}")
    if include_stderr:
        return f"{result.stdout}\n{result.stderr}"
    return result.stdout


def _otool_values(output: str) -> list[str]:
    lines = [line.strip() for line in output.splitlines() if line.strip()]
    if lines and lines[0].endswith(":"):
        lines = lines[1:]
    return [line.split(" (", 1)[0].strip() for line in lines]


def verify_rust_frontend(app: Path, *, command_runner: CommandRunner = subprocess.run) -> None:
    """Read back the product entry point and reject legacy runtime payloads."""
    info = plistlib.loads((app / "Contents/Info.plist").read_bytes())
    if info.get("VocalMoreUIRuntime") != "rust-gpui-kit" or info.get("CFBundleExecutable") != "Vocal More":
        raise RuntimeError("App entry point is not the Rust desktop")
    backend = app / "Contents/Resources/rust-backend/vocal-more-backend"
    if backend.exists() or backend.is_symlink():
        raise RuntimeError("Standalone Rust backend must not be bundled")
    binary = app / "Contents/MacOS/Vocal More"
    if not binary.is_file():
        raise RuntimeError("Rust desktop executable is missing")
    if _run([binary, "--version"], command_runner=command_runner).strip() != f"Vocal More {info['VocalMoreVersion']}":
        raise RuntimeError("Rust desktop version does not match the app")
    if _run(["lipo", "-archs", binary], command_runner=command_runner).split() != [EXPECTED_ARCHITECTURE]:
        raise RuntimeError("Rust desktop must be arm64-only")
    dependencies = _otool_values(_run(["otool", "-L", binary], command_runner=command_runner))
    if any(not item.startswith(("/System/Library/", "/usr/lib/")) or "WebKit" in item for item in dependencies):
        raise RuntimeError("Rust desktop has an unexpected runtime dependency")
    for path in (app / "Contents").rglob("*"):
        name = path.name.lower()
        if name.startswith("python") or name in {"lib-dynload", "site-packages", "webkit.framework"} or path.suffix in {".py", ".pyc", ".html", ".js"}:
            raise RuntimeError(f"Legacy UI runtime payload remains: {path.relative_to(app)}")
    verify_rust_dependency_notices(app / "Contents/Resources/Rust-Third-Party-Notices.txt")


def verify_rust_dependency_notices(notices: Path) -> None:
    with RUST_LOCKFILE.open("rb") as source:
        packages = tomllib.load(source)["package"]
    versions = [package["version"] for package in packages if package["name"] == "gpui-kit"]
    if len(versions) != 1:
        raise RuntimeError("Cargo.lock must identify exactly one gpui-kit version")
    heading = f"gpui-kit {versions[0]}"
    if not notices.is_file() or heading not in notices.read_text(encoding="utf-8").splitlines():
        raise RuntimeError(f"Locked Rust dependency notices are missing: expected {heading}")


def verify_native_audio_library(
    app: Path,
    *,
    command_runner: CommandRunner = subprocess.run,
) -> None:
    """Validate the embedded dylib without trusting the build workspace."""
    app = Path(app)
    if not app.is_dir():
        raise RuntimeError(f"App bundle is missing: {app}")
    library = app / "Contents" / "Frameworks" / NATIVE_LIBRARY_NAME
    if not library.is_file():
        raise RuntimeError(f"Native audio library is missing: {library}")

    architectures = _run(
        ["lipo", "-archs", library],
        command_runner=command_runner,
    ).split()
    if architectures != [EXPECTED_ARCHITECTURE]:
        raise RuntimeError(
            "Native audio library must be arm64-only; observed: "
            f"{' '.join(architectures) or 'none'}"
        )

    build_version = _run(
        ["xcrun", "vtool", "-show-build", library],
        command_runner=command_runner,
    )
    if not re.search(r"^\s*platform\s+MACOS\s*$", build_version, re.MULTILINE):
        raise RuntimeError("Native audio library does not declare the macOS platform")
    if not re.search(
        rf"^\s*minos\s+{re.escape(EXPECTED_MIN_MACOS)}\s*$",
        build_version,
        re.MULTILINE,
    ):
        raise RuntimeError(
            f"Native audio library must declare macOS {EXPECTED_MIN_MACOS}"
        )

    install_names = _otool_values(
        _run(["otool", "-D", library], command_runner=command_runner)
    )
    if install_names != [EXPECTED_INSTALL_NAME]:
        raise RuntimeError(
            "Unexpected native audio install name: "
            f"{', '.join(install_names) or 'none'}"
        )

    dependencies = _otool_values(
        _run(["otool", "-L", library], command_runner=command_runner)
    )
    unexpected_dependencies = [
        dependency
        for dependency in dependencies
        if dependency != EXPECTED_INSTALL_NAME
        and not dependency.startswith("/System/Library/")
        and not dependency.startswith("/usr/lib/")
    ]
    if unexpected_dependencies:
        raise RuntimeError(
            "Native audio library has a non-Apple dependency: "
            + ", ".join(unexpected_dependencies)
        )

    symbols = _run(
        ["nm", "-gU", library],
        command_runner=command_runner,
    )
    exported_names = {
        line.rsplit(maxsplit=1)[-1].removeprefix("_")
        for line in symbols.splitlines()
        if line.split()
    }
    missing_exports = sorted(set(REQUIRED_C_ABI_EXPORTS) - exported_names)
    if missing_exports:
        raise RuntimeError(
            "Native audio library is missing C ABI exports: "
            + ", ".join(missing_exports)
        )

    _run(
        ["codesign", "--verify", "--strict", "--verbose=2", library],
        command_runner=command_runner,
    )


def verify_audio_helper(app: Path, *, command_runner: CommandRunner = subprocess.run) -> None:
    helper = app / "Contents/MacOS" / AUDIO_HELPER_NAME
    if helper.is_symlink() or not helper.is_file():
        raise RuntimeError(f"Audio helper is missing or is not a regular file: {helper}")

    if _run(["lipo", "-archs", helper], command_runner=command_runner).split() != [EXPECTED_ARCHITECTURE]:
        raise RuntimeError("Audio helper must be arm64-only")
    build_version = _run(["xcrun", "vtool", "-show-build", helper], command_runner=command_runner)
    if not re.search(r"^\s*platform\s+MACOS\s*$", build_version, re.MULTILINE):
        raise RuntimeError("Audio helper does not declare the macOS platform")
    if not re.search(rf"^\s*minos\s+{re.escape(EXPECTED_MIN_MACOS)}\s*$", build_version, re.MULTILINE):
        raise RuntimeError(f"Audio helper must declare macOS {EXPECTED_MIN_MACOS}")

    dependencies = _otool_values(_run(["otool", "-L", helper], command_runner=command_runner))
    for dependency in dependencies:
        if (not dependency.startswith(("/System/Library/", "/usr/lib/"))
                or ".." in Path(dependency).parts
                or re.search(r"webkit|python", dependency, re.IGNORECASE)):
            raise RuntimeError(f"Audio helper has an unexpected runtime dependency: {dependency}")

    _run(["codesign", "--verify", "--strict", "--verbose=2", helper], command_runner=command_runner)
    # codesign displays signature metadata on stderr.
    app_signature = _run(["codesign", "-dvv", app], command_runner=command_runner, include_stderr=True)
    helper_signature = _run(["codesign", "-dvv", helper], command_runner=command_runner, include_stderr=True)
    team_pattern = re.compile(r"^TeamIdentifier=(\S+)[ \t]*$", re.MULTILINE)
    app_team = team_pattern.search(app_signature)
    helper_team = team_pattern.search(helper_signature)
    if app_team is None or helper_team is None or app_team[1] != helper_team[1]:
        raise RuntimeError("Audio helper TeamIdentifier must match the app's non-empty TeamIdentifier")
    flags = re.search(r"^CodeDirectory[^\n]*\bflags=0x[0-9a-f]+\(([^)\n]*)\)", helper_signature, re.MULTILINE)
    if flags is None or "runtime" not in flags[1].split(","):
        raise RuntimeError("Audio helper must enable Hardened Runtime")

    output = _run(
        ["codesign", "-d", "--entitlements", "-", "--xml", helper],
        command_runner=command_runner,
        include_stderr=True,
    )
    # Extract the plist even if codesign emits diagnostics along with it.
    xml = re.search(r"<plist\b.*?</plist>", output, re.DOTALL)
    if xml is None:
        raise RuntimeError("Audio helper has no entitlements plist")
    try:
        entitlements = plistlib.loads(xml[0].encode())
    except (ExpatError, ValueError) as exc:
        raise RuntimeError("Audio helper has an invalid entitlements plist") from exc
    if not isinstance(entitlements, dict) or entitlements.get("com.apple.security.device.audio-input") is not True:
        raise RuntimeError("Audio helper must have com.apple.security.device.audio-input set to true")


def verify_release_artifact(
    dmg: Path,
    *,
    command_runner: CommandRunner = subprocess.run,
) -> dict:
    """Mount the final DMG and verify the exact app that will be uploaded."""
    dmg = Path(dmg).resolve()
    if not dmg.is_file():
        raise RuntimeError(f"Release DMG is missing: {dmg}")

    _run(
        ["xcrun", "stapler", "validate", dmg],
        command_runner=command_runner,
    )
    _run(
        ["codesign", "--verify", "--verbose=2", dmg],
        command_runner=command_runner,
    )

    verification_root = Path(
        tempfile.mkdtemp(prefix="vocal-more-release-verification-")
    )
    mount_point = verification_root / "volume"
    mount_point.mkdir()
    attached = False
    try:
        _run(
            [
                "hdiutil",
                "attach",
                "-readonly",
                "-nobrowse",
                "-mountpoint",
                mount_point,
                dmg,
            ],
            command_runner=command_runner,
        )
        attached = True
        app = mount_point / "Vocal More.app"
        with (app / "Contents/Info.plist").open("rb") as stream:
            info = plistlib.load(stream)
        sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
        from release.model import Version
        version = Version.parse(info.get("VocalMoreVersion", info["CFBundleShortVersionString"]))
        if (info["CFBundleShortVersionString"] != version.base
                or info["CFBundleVersion"] != version.bundle_version
                or info.get("SUFeedURL") != version.feed_url
                or info.get("VocalMoreReleaseChannel", "stable") != version.channel):
            raise RuntimeError("App version or release channel metadata mismatch")
        license_bytes = (Path(__file__).resolve().parents[2] / "LICENSE").read_bytes()
        for license_path in (mount_point / "LICENSE.txt", app / "Contents/Resources/LICENSE.txt"):
            if license_path.read_bytes() != license_bytes:
                raise RuntimeError(f"Missing or incorrect project license: {license_path}")
        sparkle_notice = app / "Contents/Resources/Sparkle-LICENSE.txt"
        if not sparkle_notice.is_file() or not sparkle_notice.read_text(encoding="utf-8").strip():
            raise RuntimeError(f"Missing Sparkle license notice: {sparkle_notice}")
        verify_native_audio_library(app, command_runner=command_runner)
        verify_rust_frontend(app, command_runner=command_runner)
        verify_audio_helper(app, command_runner=command_runner)
        _run(
            ["codesign", "--verify", "--deep", "--strict", "--verbose=2", app],
            command_runner=command_runner,
        )
    finally:
        active_error = sys.exc_info()[0] is not None
        detach_error: RuntimeError | None = None
        if attached:
            try:
                _run(
                    ["hdiutil", "detach", mount_point],
                    command_runner=command_runner,
                )
            except RuntimeError as exc:
                detach_error = exc
        if detach_error is None:
            if mount_point.exists():
                mount_point.rmdir()
            if verification_root.exists():
                verification_root.rmdir()
        elif not active_error:
            raise detach_error
        else:
            print(f"Warning: {detach_error}", file=sys.stderr)

    return {
        "status": "passed", "version": version.text, "channel": version.channel,
        "verified_at": datetime.now(timezone.utc).isoformat(),
        "dmg_sha256": hashlib.sha256(dmg.read_bytes()).hexdigest(),
    }


def main(argv: Sequence[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        description="Verify the notarized Vocal More DMG, desktop, and embedded native audio."
    )
    parser.add_argument("dmg", type=Path)
    parser.add_argument("--report", type=Path)
    parser.add_argument("--notary-result", type=Path)
    args = parser.parse_args(argv)
    try:
        report = verify_release_artifact(args.dmg)
        if args.notary_result:
            notary = json.loads(args.notary_result.read_text())
            if not notary.get("id") or notary.get("status") != "Accepted":
                raise RuntimeError("Missing accepted notarization result")
            report["notarization"] = {"id": notary["id"], "status": notary["status"]}
        if args.report:
            args.report.write_text(json.dumps(report, indent=2) + "\n")
    except RuntimeError as exc:
        parser.exit(1, f"Release artifact verification failed: {exc}\n")
    print(f"Verified release artifact: {args.dmg}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
