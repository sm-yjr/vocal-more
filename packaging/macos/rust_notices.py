#!/usr/bin/env python3
"""Collect notices from the locked Rust dependency graph for the macOS product."""
from __future__ import annotations

import argparse
import hashlib
import json
import subprocess
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
CACHE_DIR = ROOT / ".build/release-cache"


def _cache_key(toolchain: str) -> str:
    hasher = hashlib.sha256()
    hasher.update(toolchain.encode("utf-8"))
    for path in (
        Path(__file__).resolve(),
        ROOT / "rust/Cargo.lock",
        ROOT / "rust/crates/desktop/assets/fonts/OFL.txt",
    ):
        hasher.update(b"\0")
        hasher.update(path.read_bytes())
    return hasher.hexdigest()[:16]


def notices(toolchain: str) -> str:
    cache_path = CACHE_DIR / f"Rust-Third-Party-Notices-{_cache_key(toolchain)}.txt"
    if cache_path.is_file():
        return cache_path.read_text(encoding="utf-8")
    command = ["cargo", f"+{toolchain}", "metadata", "--locked", "--format-version=1", "--filter-platform", "aarch64-apple-darwin", "--manifest-path", str(ROOT / "rust/Cargo.toml")]
    metadata = json.loads(subprocess.check_output(command, text=True))
    packages = {package["id"]: package for package in metadata["packages"]}
    nodes = {node["id"]: node for node in metadata["resolve"]["nodes"]}
    todo = [package["id"] for package in packages.values() if package["name"] == "vocal-more-desktop"]
    reachable = set()
    while todo:
        identity = todo.pop()
        if identity in reachable:
            continue
        reachable.add(identity)
        todo.extend(dependency["pkg"] for dependency in nodes[identity]["deps"])
    sections = ["Vocal More Rust distribution - third-party notices\n\nThe project license is provided separately in LICENSE.txt.\n"]
    for package in sorted((packages[p] for p in reachable if packages[p]["source"]), key=lambda p: (p["name"], p["version"])):
        root = Path(package["manifest_path"]).parent
        files = sorted(path for path in root.iterdir() if path.is_file() and path.name.lower().startswith(("license", "licence", "copying", "notice")))
        if package.get("license_file"):
            files = sorted(set(files) | {root / package["license_file"]})
        sections.append(f"\n{'=' * 72}\n{package['name']} {package['version']}\nLicense: {package.get('license') or 'see license file'}\nRepository: {package.get('repository') or ''}\n")
        for path in files:
            sections.append(f"\n--- {path.name} ---\n{path.read_text(errors='replace')}\n")
    # Fonts embedded in the desktop binary (not Cargo packages).
    fonts = ROOT / "rust/crates/desktop/assets/fonts"
    sections.append(f"\n{'=' * 72}\nGeist and Geist Mono fonts 1.7.2\nLicense: OFL-1.1\nRepository: https://github.com/vercel/geist-font\n")
    sections.append(f"\n--- OFL.txt ---\n{(fonts / 'OFL.txt').read_text()}\n")
    content = "".join(sections)
    try:
        CACHE_DIR.mkdir(parents=True, exist_ok=True)
        tmp = cache_path.with_suffix(".tmp")
        tmp.write_text(content, encoding="utf-8")
        tmp.replace(cache_path)
    except OSError:
        pass
    return content


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--toolchain", default="1.98.1")
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args()
    args.output.write_text(notices(args.toolchain), encoding="utf-8")
