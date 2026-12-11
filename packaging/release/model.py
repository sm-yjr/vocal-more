"""Strict version/channel and candidate identity contracts (stdlib only)."""

from __future__ import annotations

import hashlib
import json
import re
from dataclasses import dataclass
from datetime import date, datetime, timezone
from pathlib import Path

import tomllib

REPOSITORY = "sm-yjr/vocal-more"
EMPTY_BASELINE = b"<!-- No previous Vocal More channel feed. -->\n"
POLICY = 1
SCHEMA = 1
SPARKLE_NS = "http://www.andymatuschak.org/xml-namespaces/sparkle"
SPARKLE_PUBLIC_ED_KEY = "rX4Sp1huP0v763afpuPlVkpDuXYoMj/+2fNqnFFMHsk="
# pyproject.toml [project].version: PEP 440 stable or beta. Alpha is retired.
PROJECT = re.compile(r"(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)(?:b([1-9]\d*))?")
# Product version shown to users and stored in VocalMoreVersion:
# X.Y.Z Build yy.mmdd.buildno or X.Y.Z-beta.N Build yy.mmdd.buildno
# (legacy 0.6–0.9.6 builds used X.Y.Z+B or X.Y.Z-beta.N+B).
DATE_BUILD = re.compile(r"(\d{2})\.(\d{4})\.([1-9]\d*)")
DISPLAY_BUILD = re.compile(
    r"(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)(?:-beta\.([1-9]\d*))? Build (\d{2}\.\d{4}\.[1-9]\d*)"
)
DISPLAY = re.compile(r"(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)(?:-beta\.([1-9]\d*))?\+([1-9]\d*)")
# Releases before 0.6.0 carried no build number: X.Y.Z, X.Y.ZaN or X.Y.ZbN.
LEGACY = re.compile(r"(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)(?:([ab])([1-9]\d*))?")
SHA = re.compile(r"[0-9a-f]{40}")
# One signed feed serves every build; beta items carry <sparkle:channel>beta</sparkle:channel>.
FEED_TAG = "sparkle-feed"
# Feeds that pre-0.6 alpha/beta builds still poll. They mirror the main feed,
# whose beta items those builds ignore, so they upgrade straight to stable.
LEGACY_FEED_TAGS = ("sparkle-feed-alpha", "sparkle-feed-beta")
BETA = "beta"


class ReleaseError(RuntimeError):
    """A release must stop, rather than silently select another artifact."""


def parse_date_build(value: str) -> tuple[str, int]:
    """Parse yy.mmdd.buildno into ('yy.mmdd', buildno), verifying a real calendar date."""
    match = DATE_BUILD.fullmatch(value)
    if not match:
        raise ReleaseError(f"Unsupported build identifier: {value!r}; use yy.mmdd.buildno")
    yy, mmdd, buildno = match.groups()
    try:
        date(2000 + int(yy), int(mmdd[:2]), int(mmdd[2:]))
    except ValueError as exc:
        raise ReleaseError(f"Invalid calendar date in build identifier: {value!r}") from exc
    return f"{yy}.{mmdd}", int(buildno)


def is_date_build(value: str) -> bool:
    try:
        parse_date_build(value)
    except ReleaseError:
        return False
    return True


@dataclass(frozen=True)
class Version:
    major: int
    minor: int
    patch: int
    stage: str = ""  # "" stable, "b" beta; "a" only for retired pre-0.6 alphas
    number: int = 0
    build: int = 0  # global monotonic build number; 0 only for pre-0.6 releases and tag identities
    build_date: str = ""  # "yy.mmdd" for date-stamped builds; "" for legacy builds

    @classmethod
    def project(cls, value: str, build: object) -> Version:
        """The version pyproject.toml declares, with its build identifier."""
        match = PROJECT.fullmatch(value)
        if not match:
            raise ReleaseError(f"Unsupported project version: {value!r}; use X.Y.Z or X.Y.ZbN (alpha is retired)")
        if isinstance(build, str):
            build_date, buildno = parse_date_build(build)
        elif type(build) is int and build >= 1:
            build_date, buildno = "", build
        else:
            raise ReleaseError('[tool.vocal-more].build must be "yy.mmdd.buildno" or a legacy positive integer')
        major, minor, patch, number = match.groups()
        return cls._checked(int(major), int(minor), int(patch), "b" if number else "", int(number or 0), buildno, build_date)

    @classmethod
    def parse(cls, value: str) -> Version:
        """A product version: X.Y.Z Build yy.mmdd.buildno (or legacy X.Y.Z+B)."""
        match = DISPLAY_BUILD.fullmatch(value)
        if match:
            major, minor, patch, number, raw_build = match.groups()
            build_date, buildno = parse_date_build(raw_build)
            return cls._checked(int(major), int(minor), int(patch), "b" if number else "", int(number or 0), buildno, build_date)
        match = DISPLAY.fullmatch(value)
        if match:
            major, minor, patch, number, build = match.groups()
            return cls._checked(int(major), int(minor), int(patch), "b" if number else "", int(number or 0), int(build), "")
        raise ReleaseError(
            f"Unsupported product version: {value!r}; use X.Y.Z Build yy.mmdd.buildno or X.Y.Z-beta.N Build yy.mmdd.buildno"
        )

    @classmethod
    def legacy(cls, value: str) -> Version:
        """A pre-0.6 version, which had no build number."""
        match = LEGACY.fullmatch(value)
        if not match:
            raise ReleaseError(f"Unsupported legacy version: {value!r}")
        major, minor, patch, stage, number = match.groups()
        return cls._checked(int(major), int(minor), int(patch), stage or "", int(number or 0), 0, "")

    @classmethod
    def any(cls, value: str) -> Version:
        return cls.parse(value) if (" Build " in value or "+" in value) else cls.legacy(value)

    @classmethod
    def from_tag(cls, tag: str) -> Version:
        """Release identity from a tag; tags carry no build number."""
        value = tag.removeprefix("v")
        value = re.sub(r"-alpha\.([1-9]\d*)$", r"a\1", value)
        value = re.sub(r"-beta\.([1-9]\d*)$", r"b\1", value)
        return cls.legacy(value)

    @classmethod
    def _checked(cls, major, minor, patch, stage, number, build, build_date="") -> Version:
        if number > 255:
            raise ReleaseError("Beta sequence must be in 1..255")
        return cls(major, minor, patch, stage, number, build, build_date)

    @property
    def base(self) -> str:
        return f"{self.major}.{self.minor}.{self.patch}"

    @property
    def pep440(self) -> str:
        return self.base + (f"{self.stage}{self.number}" if self.stage else "")

    @property
    def semver(self) -> str:
        return self.base + (f"-{self.channel}.{self.number}" if self.stage else "")

    @property
    def text(self) -> str:
        if self.build_date:
            return f"{self.semver} Build {self.bundle_version}"
        return f"{self.semver}+{self.build}" if self.build else self.pep440

    @property
    def artifact_slug(self) -> str:
        """Filesystem- and GitHub-artifact-safe identifier without spaces."""
        if self.build_date:
            return f"{self.semver}-build-{self.bundle_version}"
        return self.text

    @property
    def release(self) -> tuple:
        """Identity without the build number, for comparing with tags."""
        return self.major, self.minor, self.patch, self.stage, self.number

    @property
    def channel(self) -> str:
        return {"": "stable", "a": "alpha", "b": BETA}[self.stage]

    @property
    def tag(self) -> str:
        return f"v{self.semver}"

    @property
    def key(self) -> tuple[int, ...]:
        return self.major, self.minor, self.patch, {"a": 0, "b": 1, "": 2}[self.stage], self.number

    @property
    def sparkle_key(self) -> tuple[int, ...]:
        """Numeric component tuple matching Sparkle's SUStandardVersionComparator."""
        if self.build_date:
            yy, mmdd = self.build_date.split(".")
            return int(yy), int(mmdd), self.build
        return (self.build,) if self.build else ()

    @property
    def order(self) -> tuple:
        """Feed order: Sparkle compares CFBundleVersion; pre-0.6 releases sort first."""
        return (1 if self.build else 0), self.sparkle_key, self.key

    def is_newer_build_than(self, other: Version) -> bool:
        """Both Sparkle's numeric comparison and the global buildno counter must strictly advance."""
        return self.sparkle_key > other.sparkle_key and self.build > other.build

    @property
    def bundle_version(self) -> str:
        """CFBundleVersion and sparkle:version."""
        if self.build_date:
            return f"{self.build_date}.{self.build}"
        return str(self.build) if self.build else self.pep440

    @property
    def dmg_name(self) -> str:
        return f"Vocal-More-{self.semver if self.build else self.pep440}.dmg"

    @property
    def notes_name(self) -> str:
        return f"{self.semver}.md"

    @property
    def feed_tag(self) -> str:
        return FEED_TAG

    @property
    def feed_url(self) -> str:
        return feed_url(FEED_TAG)


def feed_url(tag: str) -> str:
    return f"https://github.com/{REPOSITORY}/releases/download/{tag}/appcast.xml"


def sha256(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def file_hash(path: Path) -> str:
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def write_json(path: Path, value: object) -> None:
    path.write_text(json.dumps(value, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")


def timestamp() -> str:
    return datetime.now(timezone.utc).isoformat()


def read_context(root: Path, source_sha: str, tag: str = "") -> dict:
    if not SHA.fullmatch(source_sha):
        raise ReleaseError("source_sha must be a full commit SHA")
    project = tomllib.loads((root / "pyproject.toml").read_text())
    version = Version.project(project["project"]["version"], project.get("tool", {}).get("vocal-more", {}).get("build"))
    if project["project"].get("license") != "GPL-3.0-only":
        raise ReleaseError("Release license must remain GPL-3.0-only")
    tag = tag or version.tag
    if Version.from_tag(tag).release != version.release:
        raise ReleaseError(f"Tag {tag} does not match project {version.text}")
    lock = tomllib.loads((root / "uv.lock").read_text())
    packages = [p for p in lock["package"] if p["name"] == "vocal-more"]
    if len(packages) != 1 or packages[0]["version"] != version.pep440:
        raise ReleaseError("uv.lock project version does not match pyproject.toml")
    notes = root / "docs" / "releases" / version.notes_name
    if not notes.is_file() or not notes.read_text().strip():
        raise ReleaseError(f"Missing or empty release notes: {notes}")
    return {
        "repository": REPOSITORY, "source_sha": source_sha,
        "version": version.text, "release_tag": tag, "channel": version.channel,
        "feed_tag": version.feed_tag, "notes_sha256": file_hash(notes),
        "dmg_name": version.dmg_name,
    }


def read_baseline(path: Path) -> bytes:
    data = path.read_bytes()
    return b"" if data == EMPTY_BASELINE else data
