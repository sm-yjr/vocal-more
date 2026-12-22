#!/usr/bin/env python3
"""Evaluate Vocal More Rust backend context-accuracy profiles via JSON-RPC."""

from __future__ import annotations

import argparse
import base64
from collections import deque
from dataclasses import dataclass
from datetime import datetime, timezone
import json
import math
import os
from pathlib import Path
import queue
import subprocess
import sys
import tempfile
import threading
import time
from typing import Any, Callable, Mapping, Sequence
import unicodedata
import wave

import yaml


ROOT = Path(__file__).resolve().parents[1]
DEFAULT_MANIFEST = ROOT / "eval" / "context-accuracy-manifest.yaml"
PCM_CHUNK_BYTES = 1280  # 40ms @ 16kHz mono 16-bit PCM
SAMPLE_RATE_HZ = 16000
BYTES_PER_SECOND = SAMPLE_RATE_HZ * 2

CURSOR_CONTEXT_FIELDS = (
    "app_name",
    "app_bundle_id",
    "window_title",
    "before_cursor",
    "after_cursor",
    "selected_text",
)
OPTIONAL_CURSOR_CONTEXT_FIELDS = ("visible_text",)


class ManifestError(ValueError):
    """Raised when the context accuracy manifest is malformed."""


class BackendRpcError(RuntimeError):
    """Raised when the Rust backend returns an RPC error, times out, or exits."""


@dataclass(frozen=True)
class CursorContextSnapshot:
    app_name: str
    app_bundle_id: str
    window_title: str
    before_cursor: str
    after_cursor: str
    selected_text: str
    visible_text: str = ""

    def to_dict(self) -> dict[str, str]:
        payload = {
            "app_name": self.app_name,
            "app_bundle_id": self.app_bundle_id,
            "window_title": self.window_title,
            "before_cursor": self.before_cursor,
            "after_cursor": self.after_cursor,
            "selected_text": self.selected_text,
        }
        if self.visible_text:
            payload["visible_text"] = self.visible_text
        return payload

    def has_content(self) -> bool:
        return any(
            (
                self.window_title,
                self.before_cursor,
                self.after_cursor,
                self.selected_text,
                self.visible_text,
            )
        )


@dataclass(frozen=True)
class EvalSample:
    id: str
    audio: str
    tts_voice: str
    tts_text: str
    reference_text: str
    expected_terms: tuple[str, ...]
    tags: tuple[str, ...]
    cursor_context: CursorContextSnapshot
    forbidden_terms: tuple[str, ...] = ()
    screen_image: str | None = None
    turn_group: str | None = None
    turn_index: int | None = None


@dataclass(frozen=True)
class EvalManifest:
    path: Path
    schema_version: int
    suite_id: str
    truth_version: str
    description: str
    samples: tuple[EvalSample, ...]


@dataclass(frozen=True)
class ProfileSpec:
    name: str
    cursor_context_enabled: bool
    screen_context_enabled: bool
    llm_level: str
    context_delivery: str  # "none" | "sync" | "async"
    send_screen_frame: bool = False


PROFILES: dict[str, ProfileSpec] = {
    "off": ProfileSpec(
        name="off",
        cursor_context_enabled=False,
        screen_context_enabled=False,
        llm_level="minimal",
        context_delivery="none",
    ),
    "cursor_sync": ProfileSpec(
        name="cursor_sync",
        cursor_context_enabled=True,
        screen_context_enabled=False,
        llm_level="minimal",
        context_delivery="sync",
    ),
    "cursor_async": ProfileSpec(
        name="cursor_async",
        cursor_context_enabled=True,
        screen_context_enabled=False,
        llm_level="minimal",
        context_delivery="async",
    ),
    "cursor_polish": ProfileSpec(
        name="cursor_polish",
        cursor_context_enabled=True,
        screen_context_enabled=False,
        llm_level="balanced",
        context_delivery="async",
    ),
    "screen": ProfileSpec(
        name="screen",
        cursor_context_enabled=True,
        screen_context_enabled=True,
        llm_level="minimal",
        context_delivery="async",
        send_screen_frame=True,
    ),
}

DEFAULT_PROFILES = ("off", "cursor_async", "cursor_polish")


def load_context_manifest(path: str | Path) -> EvalManifest:
    manifest_path = Path(path).resolve()
    raw = yaml.safe_load(manifest_path.read_text(encoding="utf-8"))
    if not isinstance(raw, dict):
        raise ManifestError("Manifest root must be a YAML mapping")

    schema_version = raw.get("schema_version")
    if schema_version != 1:
        raise ManifestError(f"Unsupported schema_version: {schema_version!r} (expected 1)")

    suite_id = str(raw.get("suite_id") or "").strip()
    if not suite_id:
        raise ManifestError("Manifest requires a non-empty suite_id")

    raw_samples = raw.get("samples")
    if not isinstance(raw_samples, list) or not raw_samples:
        raise ManifestError("Manifest requires a non-empty samples list")

    samples: list[EvalSample] = []
    seen_ids: set[str] = set()
    for index, entry in enumerate(raw_samples):
        if not isinstance(entry, dict):
            raise ManifestError(f"Sample at index {index} must be a mapping")
        sample_id = str(entry.get("id") or "").strip()
        if not sample_id:
            raise ManifestError(f"Sample at index {index} is missing 'id'")
        if sample_id in seen_ids:
            raise ManifestError(f"Duplicate sample id: {sample_id}")
        seen_ids.add(sample_id)

        audio = str(entry.get("audio") or "").strip()
        if not audio:
            raise ManifestError(f"Sample {sample_id} is missing 'audio'")

        reference_text = str(entry.get("reference_text") or "").strip()
        if not reference_text:
            raise ManifestError(f"Sample {sample_id} is missing 'reference_text'")

        tts_voice = str(entry.get("tts_voice") or "Tingting").strip()
        tts_text = str(entry.get("tts_text") or reference_text).strip()

        raw_terms = entry.get("expected_terms")
        if raw_terms is None:
            expected_terms: tuple[str, ...] = ()
        elif isinstance(raw_terms, list):
            expected_terms = tuple(str(term).strip() for term in raw_terms if str(term).strip())
            if len(expected_terms) != len(raw_terms):
                raise ManifestError(
                    f"Sample {sample_id} contains an empty term in 'expected_terms'"
                )
        else:
            raise ManifestError(f"Sample {sample_id} 'expected_terms' must be a list")

        raw_forbidden = entry.get("forbidden_terms")
        if raw_forbidden is None:
            forbidden_terms: tuple[str, ...] = ()
        elif isinstance(raw_forbidden, list):
            forbidden_terms = tuple(
                str(term).strip() for term in raw_forbidden if str(term).strip()
            )
            if len(forbidden_terms) != len(raw_forbidden):
                raise ManifestError(
                    f"Sample {sample_id} contains an empty term in 'forbidden_terms'"
                )
            ref_folded = reference_text.casefold()
            for term in forbidden_terms:
                if term.casefold() in ref_folded:
                    raise ManifestError(
                        f"Sample {sample_id} forbidden_term {term!r} appears in reference_text"
                    )
        else:
            raise ManifestError(f"Sample {sample_id} 'forbidden_terms' must be a list")

        if not expected_terms and not forbidden_terms:
            raise ManifestError(
                f"Sample {sample_id} must define non-empty 'expected_terms' or 'forbidden_terms'"
            )

        raw_tags = entry.get("tags")
        if not isinstance(raw_tags, list) or not raw_tags:
            raise ManifestError(f"Sample {sample_id} must define non-empty 'tags'")
        tags = tuple(str(tag).strip() for tag in raw_tags if str(tag).strip())

        raw_ctx = entry.get("cursor_context")
        if not isinstance(raw_ctx, dict):
            raise ManifestError(f"Sample {sample_id} must define a 'cursor_context' mapping")
        missing_ctx = [field for field in CURSOR_CONTEXT_FIELDS if field not in raw_ctx]
        if missing_ctx:
            raise ManifestError(
                f"Sample {sample_id} cursor_context missing fields: {', '.join(missing_ctx)}"
            )
        ctx_values: dict[str, str] = {}
        for field in CURSOR_CONTEXT_FIELDS:
            val = raw_ctx[field]
            if val is None:
                ctx_values[field] = ""
            elif isinstance(val, str):
                ctx_values[field] = val
            else:
                raise ManifestError(
                    f"Sample {sample_id} cursor_context.{field} must be a string"
                )
        for field in OPTIONAL_CURSOR_CONTEXT_FIELDS:
            if field not in raw_ctx or raw_ctx[field] is None:
                ctx_values[field] = ""
            elif isinstance(raw_ctx[field], str):
                ctx_values[field] = raw_ctx[field]
            else:
                raise ManifestError(
                    f"Sample {sample_id} cursor_context.{field} must be a string"
                )

        raw_screen = entry.get("screen_image")
        screen_image: str | None
        if raw_screen is None or raw_screen == "":
            screen_image = None
        elif isinstance(raw_screen, str):
            screen_image = raw_screen.strip() or None
        else:
            raise ManifestError(f"Sample {sample_id} screen_image must be null or string")

        raw_group = entry.get("turn_group")
        turn_group = str(raw_group).strip() if raw_group else None
        raw_turn_index = entry.get("turn_index")
        turn_index = int(raw_turn_index) if raw_turn_index is not None else None

        samples.append(
            EvalSample(
                id=sample_id,
                audio=audio,
                tts_voice=tts_voice,
                tts_text=tts_text,
                reference_text=reference_text,
                expected_terms=expected_terms,
                forbidden_terms=forbidden_terms,
                tags=tags,
                cursor_context=CursorContextSnapshot(**ctx_values),
                screen_image=screen_image,
                turn_group=turn_group,
                turn_index=turn_index,
            )
        )

    return EvalManifest(
        path=manifest_path,
        schema_version=schema_version,
        suite_id=suite_id,
        truth_version=str(raw.get("truth_version") or ""),
        description=str(raw.get("description") or "").strip(),
        samples=tuple(samples),
    )


def normalize_for_cer(text: str) -> str:
    """Normalize width, case, whitespace, and punctuation for fair ASR CER."""
    normalized = unicodedata.normalize("NFKC", str(text)).casefold()
    return "".join(
        ch
        for ch in normalized
        if not ch.isspace() and not unicodedata.category(ch).startswith(("P", "S"))
    )


def edit_distance(left: str, right: str) -> int:
    """Levenshtein character edit distance."""
    if left == right:
        return 0
    if not left:
        return len(right)
    if not right:
        return len(left)
    if len(left) < len(right):
        left, right = right, left
    previous = list(range(len(right) + 1))
    for left_index, left_char in enumerate(left, start=1):
        current = [left_index]
        for right_index, right_char in enumerate(right, start=1):
            cost = 0 if left_char == right_char else 1
            current.append(
                min(
                    previous[right_index] + 1,
                    current[right_index - 1] + 1,
                    previous[right_index - 1] + cost,
                )
            )
        previous = current
    return previous[-1]


def safe_ratio(numerator: float, denominator: float) -> float:
    if denominator == 0:
        return 0.0 if numerator == 0 else 1.0
    return numerator / denominator


def compute_cer(reference: str, hypothesis: str, *, normalized: bool = True) -> float:
    if normalized:
        ref = normalize_for_cer(reference)
        hyp = normalize_for_cer(hypothesis)
    else:
        ref = reference.strip()
        hyp = hypothesis.strip()
    return safe_ratio(edit_distance(ref, hyp), len(ref))


def _unbiased_edit_stats(
    norm_ref: str,
    norm_hyp: str,
    expected_terms: Sequence[str],
    forbidden_terms: Sequence[str],
) -> tuple[int, int]:
    """Compute (unbiased_edits, unbiased_ref_chars) via minimum-edit alignment.

    On anti-context samples (non-empty forbidden_terms), no spoken word comes from
    context biasing, so the entire utterance is scored as unbiased background.
    On biased samples, character spans matching expected_terms are masked out so
    errors inside a biased term do not leak into unbiased background CER.
    """
    n = len(norm_ref)
    m = len(norm_hyp)
    biased_mask = [False] * n
    if not forbidden_terms:
        for term in sorted((normalize_for_cer(t) for t in expected_terms if t), key=len, reverse=True):
            if not term:
                continue
            start = 0
            while True:
                idx = norm_ref.find(term, start)
                if idx == -1:
                    break
                for pos in range(idx, idx + len(term)):
                    biased_mask[pos] = True
                start = idx + len(term)

    unbiased_ref_chars = sum(1 for flag in biased_mask if not flag)
    if n == 0:
        return m, 0
    if m == 0:
        return unbiased_ref_chars, unbiased_ref_chars

    dp = [[0] * (m + 1) for _ in range(n + 1)]
    for i in range(1, n + 1):
        dp[i][0] = i
    for j in range(1, m + 1):
        dp[0][j] = j
    for i in range(1, n + 1):
        rc = norm_ref[i - 1]
        row = dp[i]
        prev = dp[i - 1]
        for j in range(1, m + 1):
            sub_cost = prev[j - 1] + (0 if rc == norm_hyp[j - 1] else 1)
            del_cost = prev[j] + 1
            ins_cost = row[j - 1] + 1
            row[j] = min(sub_cost, del_cost, ins_cost)

    unbiased_edits = 0
    i, j = n, m
    while i > 0 or j > 0:
        if i > 0 and j > 0:
            cost = 0 if norm_ref[i - 1] == norm_hyp[j - 1] else 1
            if dp[i][j] == dp[i - 1][j - 1] + cost:
                if cost == 1 and not biased_mask[i - 1]:
                    unbiased_edits += 1
                i -= 1
                j -= 1
                continue
        if i > 0 and dp[i][j] == dp[i - 1][j] + 1:
            if not biased_mask[i - 1]:
                unbiased_edits += 1
            i -= 1
            continue
        # Insertion before norm_ref[i]
        inside_biased = 0 < i < n and biased_mask[i - 1] and biased_mask[i]
        if not inside_biased:
            unbiased_edits += 1
        j -= 1

    return unbiased_edits, unbiased_ref_chars


def score_sample(
    reference: str,
    hypothesis: str,
    expected_terms: Sequence[str],
    forbidden_terms: Sequence[str] = (),
) -> dict[str, Any]:
    raw_ref = reference.strip()
    raw_hyp = hypothesis.strip()
    raw_edits = edit_distance(raw_ref, raw_hyp)

    norm_ref = normalize_for_cer(reference)
    norm_hyp = normalize_for_cer(hypothesis)
    norm_edits = edit_distance(norm_ref, norm_hyp)

    unbiased_edits, unbiased_ref_chars = _unbiased_edit_stats(
        norm_ref,
        norm_hyp,
        expected_terms,
        forbidden_terms,
    )

    hyp_folded = hypothesis.casefold()
    matched_exact: list[str] = []
    missed_exact: list[str] = []
    matched_ci: list[str] = []
    missed_ci: list[str] = []

    for term in expected_terms:
        if term in hypothesis:
            matched_exact.append(term)
        else:
            missed_exact.append(term)
        if term.casefold() in hyp_folded:
            matched_ci.append(term)
        else:
            missed_ci.append(term)

    triggered_forbidden: list[str] = [
        term for term in forbidden_terms if term.casefold() in hyp_folded
    ]

    term_total = len(expected_terms)
    false_alarm_total = len(forbidden_terms)
    return {
        "raw_edits": raw_edits,
        "raw_ref_chars": len(raw_ref),
        "raw_cer": safe_ratio(raw_edits, len(raw_ref)),
        "norm_edits": norm_edits,
        "norm_ref_chars": len(norm_ref),
        "normalized_cer": safe_ratio(norm_edits, len(norm_ref)),
        "unbiased_edits": unbiased_edits,
        "unbiased_ref_chars": unbiased_ref_chars,
        "unbiased_cer": safe_ratio(unbiased_edits, unbiased_ref_chars),
        "term_hit_exact_hits": len(matched_exact),
        "term_hit_ci_hits": len(matched_ci),
        "term_total": term_total,
        "term_hit_exact_rate": safe_ratio(len(matched_exact), term_total) if term_total else None,
        "term_hit_ci_rate": safe_ratio(len(matched_ci), term_total) if term_total else None,
        "matched_terms_exact": matched_exact,
        "missed_terms_exact": missed_exact,
        "matched_terms_ci": matched_ci,
        "missed_terms_ci": missed_ci,
        "false_alarm_hits": len(triggered_forbidden),
        "false_alarm_total": false_alarm_total,
        "false_alarm_rate": (
            safe_ratio(len(triggered_forbidden), false_alarm_total)
            if false_alarm_total
            else None
        ),
        "triggered_forbidden_terms": triggered_forbidden,
    }


def percentile(values: Sequence[float], pct: float) -> float | None:
    if not values:
        return None
    ordered = sorted(values)
    if len(ordered) == 1:
        return ordered[0]
    rank = (pct / 100.0) * (len(ordered) - 1)
    lower = math.floor(rank)
    upper = math.ceil(rank)
    if lower == upper:
        return ordered[lower]
    fraction = rank - lower
    return ordered[lower] + (ordered[upper] - ordered[lower]) * fraction


def load_wav_pcm16(path: Path) -> bytes:
    if not path.is_file():
        raise FileNotFoundError(f"Audio WAV file not found: {path}")
    with wave.open(str(path), "rb") as audio:
        channels = audio.getnchannels()
        sampwidth = audio.getsampwidth()
        framerate = audio.getframerate()
        if channels != 1 or sampwidth != 2 or framerate != SAMPLE_RATE_HZ:
            raise ValueError(
                f"{path} must be 16kHz mono 16-bit PCM WAV "
                f"(got {framerate}Hz, {channels}ch, {sampwidth * 8}-bit)"
            )
        return audio.readframes(audio.getnframes())


def load_api_key(config_file: Path | None) -> str | None:
    env_key = os.environ.get("DASHSCOPE_API_KEY", "").strip()
    if env_key:
        return env_key
    if config_file is None:
        return None
    resolved = config_file.expanduser().resolve()
    if not resolved.is_file():
        raise FileNotFoundError(f"Config file not found: {resolved}")
    content = resolved.read_text(encoding="utf-8")
    parsed = yaml.safe_load(content)
    if not isinstance(parsed, dict):
        return None
    key = parsed.get("api_key")
    if isinstance(key, str) and key.strip():
        return key.strip()
    return None


def resolve_backend_bin(
    explicit: Path | None,
    *,
    build: bool,
    repo_root: Path = ROOT,
) -> Path:
    if explicit is not None:
        candidate = explicit.expanduser().resolve()
        if not candidate.is_file():
            raise FileNotFoundError(f"Backend binary not found: {candidate}")
        return candidate

    release_bin = repo_root / "rust" / "target" / "release" / "vocal-more-backend"
    debug_bin = repo_root / "rust" / "target" / "debug" / "vocal-more-backend"

    if build:
        subprocess.run(
            [
                "cargo",
                "build",
                "--manifest-path",
                str(repo_root / "rust" / "Cargo.toml"),
                "--bin",
                "vocal-more-backend",
            ],
            check=True,
        )
        if debug_bin.is_file():
            return debug_bin

    for candidate in (release_bin, debug_bin):
        if candidate.is_file():
            return candidate

    raise FileNotFoundError(
        "Could not locate vocal-more-backend in rust/target/{release,debug}/. "
        "Pass --backend-bin <path> or --build."
    )


class JsonRpcBackendClient:
    """Line-delimited JSON-RPC 2.0 client over stdin/stdout for vocal-more-backend."""

    def __init__(
        self,
        command: Sequence[str],
        *,
        env: Mapping[str, str] | None = None,
        cwd: Path | None = None,
    ) -> None:
        self._command = list(command)
        self._proc = subprocess.Popen(
            self._command,
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            encoding="utf-8",
            bufsize=1,
            env=dict(env) if env is not None else None,
            cwd=str(cwd) if cwd is not None else None,
        )
        assert self._proc.stdin is not None
        assert self._proc.stdout is not None
        assert self._proc.stderr is not None

        self._write_lock = threading.Lock()
        self._next_id = 1
        self._pending: dict[int, queue.Queue[dict[str, Any] | None]] = {}
        self._pending_lock = threading.Lock()
        self._events: queue.Queue[tuple[dict[str, Any], float] | None] = queue.Queue()
        self._stderr_tail: deque[str] = deque(maxlen=100)
        self._eof = threading.Event()

        self._stdout_thread = threading.Thread(
            target=self._read_stdout,
            name="vocal-more-eval-stdout",
            daemon=True,
        )
        self._stderr_thread = threading.Thread(
            target=self._read_stderr,
            name="vocal-more-eval-stderr",
            daemon=True,
        )
        self._stdout_thread.start()
        self._stderr_thread.start()

    def _read_stdout(self) -> None:
        assert self._proc.stdout is not None
        try:
            for raw_line in self._proc.stdout:
                received_at = time.perf_counter()
                line = raw_line.strip()
                if not line:
                    continue
                try:
                    frame = json.loads(line)
                except json.JSONDecodeError:
                    continue
                if not isinstance(frame, dict):
                    continue
                frame_id = frame.get("id")
                if frame_id is not None and "method" not in frame:
                    with self._pending_lock:
                        waiter = self._pending.pop(int(frame_id), None)
                    if waiter is not None:
                        waiter.put(frame)
                else:
                    self._events.put((frame, received_at))
        finally:
            self._eof.set()
            with self._pending_lock:
                for waiter in self._pending.values():
                    waiter.put(None)
                self._pending.clear()
            self._events.put(None)

    def _read_stderr(self) -> None:
        assert self._proc.stderr is not None
        for raw_line in self._proc.stderr:
            self._stderr_tail.append(raw_line.rstrip())

    def stderr_summary(self) -> str:
        if not self._stderr_tail:
            return ""
        return "\n".join(list(self._stderr_tail)[-15:])

    def call(
        self,
        method: str,
        params: dict[str, Any] | None = None,
        *,
        timeout: float = 30.0,
    ) -> Any:
        if self._eof.is_set():
            raise BackendRpcError(
                f"Backend already exited before calling {method!r}. {self.stderr_summary()}"
            )
        waiter: queue.Queue[dict[str, Any] | None] = queue.Queue(maxsize=1)
        with self._write_lock:
            request_id = self._next_id
            self._next_id += 1
            with self._pending_lock:
                self._pending[request_id] = waiter
            payload = {
                "jsonrpc": "2.0",
                "id": request_id,
                "method": method,
                "params": params if params is not None else {},
            }
            encoded = json.dumps(payload, ensure_ascii=False) + "\n"
            assert self._proc.stdin is not None
            try:
                self._proc.stdin.write(encoded)
                self._proc.stdin.flush()
            except OSError as exc:
                with self._pending_lock:
                    self._pending.pop(request_id, None)
                raise BackendRpcError(
                    f"Failed writing RPC {method!r}: {exc}. {self.stderr_summary()}"
                ) from exc

        try:
            reply = waiter.get(timeout=timeout)
        except queue.Empty as exc:
            with self._pending_lock:
                self._pending.pop(request_id, None)
            raise BackendRpcError(
                f"RPC {method!r} timed out after {timeout:.1f}s. {self.stderr_summary()}"
            ) from exc

        if reply is None:
            raise BackendRpcError(
                f"Backend closed stdout while waiting for {method!r}. {self.stderr_summary()}"
            )
        if "error" in reply and reply["error"] is not None:
            err = reply["error"]
            msg = err.get("message") if isinstance(err, dict) else str(err)
            raise BackendRpcError(f"RPC {method!r} failed: {msg}")
        return reply.get("result")

    def drain_events(self) -> list[dict[str, Any]]:
        drained: list[dict[str, Any]] = []
        while True:
            try:
                item = self._events.get_nowait()
            except queue.Empty:
                break
            if item is None:
                self._events.put(None)
                break
            drained.append(item[0])
        return drained

    def wait_for_final_result(
        self,
        generation: int,
        *,
        timeout: float = 60.0,
    ) -> tuple[dict[str, Any], float]:
        deadline = time.monotonic() + timeout
        while True:
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                raise BackendRpcError(
                    f"Timed out after {timeout:.1f}s waiting for final_result "
                    f"(generation={generation}). {self.stderr_summary()}"
                )
            try:
                item = self._events.get(timeout=remaining)
            except queue.Empty as exc:
                raise BackendRpcError(
                    f"Timed out after {timeout:.1f}s waiting for final_result "
                    f"(generation={generation}). {self.stderr_summary()}"
                ) from exc

            if item is None:
                raise BackendRpcError(
                    f"Backend exited while waiting for final_result "
                    f"(generation={generation}). {self.stderr_summary()}"
                )
            frame, received_at = item
            method = frame.get("method")
            params = frame.get("params") if isinstance(frame.get("params"), dict) else {}
            event_gen = params.get("generation")

            if method == "final_result":
                if event_gen is None or int(event_gen) == generation:
                    return params, received_at
            elif method == "error":
                if event_gen is None or int(event_gen) == generation:
                    message = str(params.get("message") or "unknown backend error")
                    raise BackendRpcError(
                        f"Backend emitted error for generation={generation}: {message}"
                    )

    def close(self) -> None:
        try:
            if self._proc.poll() is None and not self._eof.is_set():
                try:
                    self.call("shutdown", {}, timeout=5.0)
                except Exception:
                    pass
        finally:
            if self._proc.stdin is not None:
                try:
                    self._proc.stdin.close()
                except OSError:
                    pass
            try:
                self._proc.wait(timeout=5.0)
            except subprocess.TimeoutExpired:
                self._proc.terminate()
                try:
                    self._proc.wait(timeout=3.0)
                except subprocess.TimeoutExpired:
                    self._proc.kill()
                    self._proc.wait(timeout=3.0)
            self._stdout_thread.join(timeout=2.0)
            self._stderr_thread.join(timeout=2.0)

    def __enter__(self) -> "JsonRpcBackendClient":
        return self

    def __exit__(self, *_exc: object) -> None:
        self.close()


def build_backend_command(
    *,
    backend_bin: Path,
    data_dir: Path,
    fixture_http: str | None = None,
    fixture_websocket: str | None = None,
) -> list[str]:
    cmd = [
        str(backend_bin),
        "--data-dir",
        str(data_dir),
        "--allow-test-sources",
    ]
    if fixture_http or fixture_websocket:
        if not (fixture_http and fixture_websocket):
            raise ValueError("--fixture-http and --fixture-websocket must be provided together")
        cmd.extend(["--fixture-http", fixture_http, "--fixture-websocket", fixture_websocket])
    return cmd


def apply_profile_config(
    client: JsonRpcBackendClient,
    profile: ProfileSpec,
    *,
    asr_model: str | None = None,
    llm_model: str | None = None,
) -> None:
    updates: dict[str, Any] = {
        "cursor_context_enabled": profile.cursor_context_enabled,
        "screen_context_enabled": profile.screen_context_enabled,
        "enable_polish": True,
        "llm.level": profile.llm_level,
    }
    if asr_model:
        updates["asr.model"] = asr_model
    if llm_model:
        updates["llm.model"] = llm_model
    client.call("set_config_batch", {"updates": updates})


def evaluate_sample(
    client: JsonRpcBackendClient,
    sample: EvalSample,
    profile: ProfileSpec,
    *,
    manifest_dir: Path,
    context_delay_ms: float,
    chunk_interval_ms: float,
    pace_realtime: bool,
    sample_timeout_s: float,
    sleep: Callable[[float], None] = time.sleep,
) -> dict[str, Any]:
    if profile.send_screen_frame and not sample.screen_image:
        return {
            "sample_id": sample.id,
            "profile": profile.name,
            "status": "skipped",
            "skip_reason": "no screen_image configured for sample",
            "reference_text": sample.reference_text,
            "hypothesis": "",
            "raw_text": "",
            "expected_terms": list(sample.expected_terms),
            "tags": list(sample.tags),
            "has_visible_text": bool(sample.cursor_context.visible_text),
            "stop_to_final_ms": None,
            "context_accepted": None,
            "error": "",
        }

    audio_path = (manifest_dir / sample.audio).resolve()
    try:
        pcm = load_wav_pcm16(audio_path)
    except Exception as exc:
        return {
            "sample_id": sample.id,
            "profile": profile.name,
            "status": "failed",
            "skip_reason": "",
            "reference_text": sample.reference_text,
            "hypothesis": "",
            "raw_text": "",
            "expected_terms": list(sample.expected_terms),
            "tags": list(sample.tags),
            "has_visible_text": bool(sample.cursor_context.visible_text),
            "stop_to_final_ms": None,
            "context_accepted": None,
            "error": f"{type(exc).__name__}: {exc}",
        }

    screen_b64: str | None = None
    if profile.send_screen_frame and sample.screen_image:
        screen_path = (manifest_dir / sample.screen_image).resolve()
        try:
            screen_b64 = base64.b64encode(screen_path.read_bytes()).decode("ascii")
        except Exception as exc:
            return {
                "sample_id": sample.id,
                "profile": profile.name,
                "status": "failed",
                "skip_reason": "",
                "reference_text": sample.reference_text,
                "hypothesis": "",
                "raw_text": "",
                "expected_terms": list(sample.expected_terms),
                "tags": list(sample.tags),
                "has_visible_text": bool(sample.cursor_context.visible_text),
                "stop_to_final_ms": None,
                "context_accepted": None,
                "error": f"Failed reading screen_image {screen_path}: {exc}",
            }

    client.drain_events()
    start_params: dict[str, Any] = {"source": {"kind": "stream"}}
    if profile.context_delivery == "sync":
        start_params["cursor_context"] = sample.cursor_context.to_dict()
    elif profile.context_delivery == "async":
        start_params["await_cursor_context"] = True
    if profile.send_screen_frame:
        start_params["screen_context"] = True

    context_accepted: bool | None = None
    try:
        start_reply = client.call("start", start_params, timeout=sample_timeout_s)
        if not isinstance(start_reply, dict) or "generation" not in start_reply:
            raise BackendRpcError(f"Unexpected start reply: {start_reply!r}")
        generation = int(start_reply["generation"])

        if screen_b64 is not None:
            client.call(
                "append_screen_frame",
                {"generation": generation, "jpeg_base64": screen_b64},
                timeout=sample_timeout_s,
            )

        need_async_ctx = profile.context_delivery == "async"
        context_sent = not need_async_ctx
        context_due = time.monotonic() + max(0.0, context_delay_ms) / 1000.0

        def send_async_context() -> None:
            nonlocal context_sent, context_accepted
            if context_sent:
                return
            reply = client.call(
                "update_session_context",
                {
                    "generation": generation,
                    "snapshot": sample.cursor_context.to_dict(),
                },
                timeout=sample_timeout_s,
            )
            context_accepted = bool(reply.get("accepted")) if isinstance(reply, dict) else None
            context_sent = True

        if need_async_ctx and context_delay_ms <= 0:
            send_async_context()

        for offset in range(0, len(pcm), PCM_CHUNK_BYTES):
            chunk = pcm[offset : offset + PCM_CHUNK_BYTES]
            client.call(
                "append",
                {
                    "generation": generation,
                    "pcm_base64": base64.b64encode(chunk).decode("ascii"),
                },
                timeout=sample_timeout_s,
            )
            if pace_realtime:
                sleep(len(chunk) / BYTES_PER_SECOND)
            elif chunk_interval_ms > 0:
                sleep(chunk_interval_ms / 1000.0)

            if not context_sent and time.monotonic() >= context_due:
                send_async_context()

        if not context_sent:
            remaining = context_due - time.monotonic()
            if remaining > 0:
                sleep(remaining)
            send_async_context()

        finish_sent_at = time.perf_counter()
        client.call("finish", {}, timeout=sample_timeout_s)
        final_payload, final_received_at = client.wait_for_final_result(
            generation,
            timeout=sample_timeout_s,
        )
        stop_to_final_ms = max(0.0, (final_received_at - finish_sent_at) * 1000.0)
        hypothesis = str(final_payload.get("text") or "")
        raw_text = str(final_payload.get("raw_text") or "")
        metrics = score_sample(
            sample.reference_text,
            hypothesis,
            sample.expected_terms,
            sample.forbidden_terms,
        )
        return {
            "sample_id": sample.id,
            "profile": profile.name,
            "status": "success",
            "skip_reason": "",
            "reference_text": sample.reference_text,
            "hypothesis": hypothesis,
            "raw_text": raw_text,
            "expected_terms": list(sample.expected_terms),
            "forbidden_terms": list(sample.forbidden_terms),
            "tags": list(sample.tags),
            "has_visible_text": bool(sample.cursor_context.visible_text),
            "stop_to_final_ms": round(stop_to_final_ms, 2),
            "context_accepted": context_accepted,
            "metrics": metrics,
            "error": "",
        }
    except Exception as exc:
        try:
            client.call("cancel", {}, timeout=5.0)
        except Exception:
            pass
        return {
            "sample_id": sample.id,
            "profile": profile.name,
            "status": "failed",
            "skip_reason": "",
            "reference_text": sample.reference_text,
            "hypothesis": "",
            "raw_text": "",
            "expected_terms": list(sample.expected_terms),
            "tags": list(sample.tags),
            "has_visible_text": bool(sample.cursor_context.visible_text),
            "stop_to_final_ms": None,
            "context_accepted": context_accepted,
            "error": f"{type(exc).__name__}: {exc}",
        }


def aggregate_profile(
    profile_name: str,
    results: Sequence[dict[str, Any]],
) -> dict[str, Any]:
    success = [row for row in results if row["status"] == "success"]
    failed = [row for row in results if row["status"] == "failed"]
    skipped = [row for row in results if row["status"] == "skipped"]

    raw_edits = sum(int(row["metrics"]["raw_edits"]) for row in success)
    raw_ref_chars = sum(int(row["metrics"]["raw_ref_chars"]) for row in success)
    norm_edits = sum(int(row["metrics"]["norm_edits"]) for row in success)
    norm_ref_chars = sum(int(row["metrics"]["norm_ref_chars"]) for row in success)
    unbiased_edits = sum(
        int(row["metrics"].get("unbiased_edits", row["metrics"]["norm_edits"]))
        for row in success
    )
    unbiased_ref_chars = sum(
        int(row["metrics"].get("unbiased_ref_chars", row["metrics"]["norm_ref_chars"]))
        for row in success
    )

    exact_hits = sum(int(row["metrics"]["term_hit_exact_hits"]) for row in success)
    ci_hits = sum(int(row["metrics"]["term_hit_ci_hits"]) for row in success)
    term_total = sum(int(row["metrics"]["term_total"]) for row in success)
    false_alarm_hits = sum(int(row["metrics"].get("false_alarm_hits", 0)) for row in success)
    false_alarm_total = sum(int(row["metrics"].get("false_alarm_total", 0)) for row in success)

    latencies = [
        float(row["stop_to_final_ms"])
        for row in success
        if row.get("stop_to_final_ms") is not None
    ]

    return {
        "profile": profile_name,
        "sample_count": len(results),
        "success_count": len(success),
        "failed_count": len(failed),
        "skipped_count": len(skipped),
        "normalized_cer": safe_ratio(norm_edits, norm_ref_chars) if success else None,
        "raw_cer": safe_ratio(raw_edits, raw_ref_chars) if success else None,
        "unbiased_cer": safe_ratio(unbiased_edits, unbiased_ref_chars) if success else None,
        "term_hit_exact_hits": exact_hits,
        "term_hit_ci_hits": ci_hits,
        "term_total": term_total,
        "term_hit_exact_rate": safe_ratio(exact_hits, term_total) if term_total else None,
        "term_hit_ci_rate": safe_ratio(ci_hits, term_total) if term_total else None,
        "false_alarm_hits": false_alarm_hits,
        "false_alarm_total": false_alarm_total,
        "false_alarm_rate": (
            safe_ratio(false_alarm_hits, false_alarm_total) if false_alarm_total else None
        ),
        "stop_to_final_ms_p50": percentile(latencies, 50.0),
        "stop_to_final_ms_p95": percentile(latencies, 95.0),
        "stop_to_final_ms_mean": (sum(latencies) / len(latencies)) if latencies else None,
    }


def compute_deltas(
    profile_results: Mapping[str, Sequence[dict[str, Any]]],
    *,
    baseline: str = "off",
) -> dict[str, dict[str, Any]]:
    if baseline not in profile_results:
        return {}
    base_by_id = {
        row["sample_id"]: row
        for row in profile_results[baseline]
        if row["status"] == "success"
    }
    deltas: dict[str, dict[str, Any]] = {}
    for profile_name, rows in profile_results.items():
        if profile_name == baseline:
            continue
        prof_by_id = {
            row["sample_id"]: row for row in rows if row["status"] == "success"
        }
        matched_ids = [sid for sid in base_by_id if sid in prof_by_id]
        if not matched_ids:
            deltas[profile_name] = {
                "baseline": baseline,
                "matched_samples": 0,
                "normalized_cer_delta": None,
                "raw_cer_delta": None,
                "unbiased_cer_delta": None,
                "term_hit_exact_rate_delta": None,
                "term_hit_ci_rate_delta": None,
                "false_alarm_rate_delta": None,
                "stop_to_final_ms_p50_delta": None,
                "stop_to_final_ms_p95_delta": None,
            }
            continue
        base_agg = aggregate_profile(baseline, [base_by_id[sid] for sid in matched_ids])
        prof_agg = aggregate_profile(profile_name, [prof_by_id[sid] for sid in matched_ids])

        def diff(key: str) -> float | None:
            left = prof_agg.get(key)
            right = base_agg.get(key)
            if left is None or right is None:
                return None
            return left - right

        deltas[profile_name] = {
            "baseline": baseline,
            "matched_samples": len(matched_ids),
            "normalized_cer_delta": diff("normalized_cer"),
            "raw_cer_delta": diff("raw_cer"),
            "unbiased_cer_delta": diff("unbiased_cer"),
            "term_hit_exact_rate_delta": diff("term_hit_exact_rate"),
            "term_hit_ci_rate_delta": diff("term_hit_ci_rate"),
            "false_alarm_rate_delta": diff("false_alarm_rate"),
            "stop_to_final_ms_p50_delta": diff("stop_to_final_ms_p50"),
            "stop_to_final_ms_p95_delta": diff("stop_to_final_ms_p95"),
        }
    return deltas


def _is_visible_ui_row(row: Mapping[str, Any]) -> bool:
    return bool(row.get("has_visible_text")) or "visible_ui" in (row.get("tags") or ())


def compute_slice_summaries(
    profile_results: Mapping[str, Sequence[dict[str, Any]]],
    *,
    baseline: str = "off",
) -> dict[str, dict[str, Any]]:
    slices: dict[str, dict[str, Any]] = {}
    visible_results = {
        name: [row for row in rows if _is_visible_ui_row(row)]
        for name, rows in profile_results.items()
    }
    if any(visible_results.values()):
        slices["visible_ui"] = {
            "summaries": {
                name: aggregate_profile(name, rows)
                for name, rows in visible_results.items()
            },
            "deltas_vs_off": compute_deltas(visible_results, baseline=baseline),
        }
    return slices


def evaluate_profiles(
    manifest: EvalManifest,
    profiles: Sequence[ProfileSpec],
    *,
    client_factory: Callable[[ProfileSpec, Path], JsonRpcBackendClient],
    context_delay_ms: float = 15.0,
    chunk_interval_ms: float = 20.0,
    pace_realtime: bool = False,
    sample_timeout_s: float = 60.0,
    asr_model: str | None = None,
    llm_model: str | None = None,
    mode: str = "live",
    sleep: Callable[[float], None] = time.sleep,
) -> dict[str, Any]:
    profile_results: dict[str, list[dict[str, Any]]] = {}
    profile_summaries: dict[str, dict[str, Any]] = {}

    for profile in profiles:
        with tempfile.TemporaryDirectory(
            prefix=f"vocal-more-ctx-eval-{profile.name}-"
        ) as temp_dir:
            data_dir = Path(temp_dir)
            with client_factory(profile, data_dir) as client:
                apply_profile_config(
                    client,
                    profile,
                    asr_model=asr_model,
                    llm_model=llm_model,
                )
                rows: list[dict[str, Any]] = []
                for sample in manifest.samples:
                    rows.append(
                        evaluate_sample(
                            client,
                            sample,
                            profile,
                            manifest_dir=manifest.path.parent,
                            context_delay_ms=context_delay_ms,
                            chunk_interval_ms=chunk_interval_ms,
                            pace_realtime=pace_realtime,
                            sample_timeout_s=sample_timeout_s,
                            sleep=sleep,
                        )
                    )
            profile_results[profile.name] = rows
            profile_summaries[profile.name] = aggregate_profile(profile.name, rows)

    deltas = compute_deltas(profile_results, baseline="off")
    slices = compute_slice_summaries(profile_results, baseline="off")
    return {
        "schema_version": 1,
        "suite_id": manifest.suite_id,
        "truth_version": manifest.truth_version,
        "manifest_path": str(manifest.path),
        "timestamp_utc": datetime.now(timezone.utc).isoformat(),
        "mode": mode,
        "config": {
            "profiles": [p.name for p in profiles],
            "context_delay_ms": context_delay_ms,
            "chunk_interval_ms": chunk_interval_ms,
            "pace_realtime": pace_realtime,
            "pcm_chunk_bytes": PCM_CHUNK_BYTES,
            "asr_model": asr_model,
            "llm_model": llm_model,
        },
        "summaries": profile_summaries,
        "deltas_vs_off": deltas,
        "slices": slices,
        "results": profile_results,
    }


def _fmt_pct(value: float | None, *, signed: bool = False) -> str:
    if value is None:
        return "n/a"
    if signed:
        return f"{value * 100:+.2f}%"
    return f"{value * 100:.2f}%"


def _fmt_ms(value: float | None, *, signed: bool = False) -> str:
    if value is None:
        return "n/a"
    if signed:
        return f"{value:+.1f} ms"
    return f"{value:.1f} ms"


def render_markdown_report(report: Mapping[str, Any]) -> str:
    lines: list[str] = []
    cfg = report.get("config", {})
    profiles = list(cfg.get("profiles") or report.get("summaries", {}).keys())
    lines.append(f"# Context Accuracy Evaluation — {report.get('suite_id', '')}")
    lines.append("")
    lines.append(
        f"- **Timestamp (UTC)**: `{report.get('timestamp_utc', '')}`"
    )
    lines.append(
        f"- **Mode**: `{report.get('mode', 'unknown')}` | "
        f"**Context Delay**: `{cfg.get('context_delay_ms', 0)} ms` | "
        f"**Chunk Interval**: `{'realtime (40 ms)' if cfg.get('pace_realtime') else str(cfg.get('chunk_interval_ms', 0)) + ' ms'}`"
    )
    lines.append("")
    lines.append("## Profile Summary")
    lines.append("")
    lines.append(
        "| Profile | Ok / Fail / Skip | Norm CER | U-CER | Raw CER | Term Hit (Exact) | Term Hit (CI) | Over-Bias FA | Stop→Final p50 | Stop→Final p95 |"
    )
    lines.append(
        "| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |"
    )

    summaries = report.get("summaries", {})
    skipped_notes: list[str] = []
    for name in profiles:
        summary = summaries[name]
        counts = f"{summary['success_count']} / {summary['failed_count']} / {summary['skipped_count']}"
        exact_str = (
            f"{summary['term_hit_exact_hits']}/{summary['term_total']} "
            f"({_fmt_pct(summary['term_hit_exact_rate'])})"
            if summary["term_total"]
            else "n/a"
        )
        ci_str = (
            f"{summary['term_hit_ci_hits']}/{summary['term_total']} "
            f"({_fmt_pct(summary['term_hit_ci_rate'])})"
            if summary["term_total"]
            else "n/a"
        )
        fa_total = summary.get("false_alarm_total", 0)
        fa_str = (
            f"{summary.get('false_alarm_hits', 0)}/{fa_total} "
            f"({_fmt_pct(summary.get('false_alarm_rate'))})"
            if fa_total
            else "n/a"
        )
        lines.append(
            f"| `{name}` | {counts} | {_fmt_pct(summary['normalized_cer'])} | "
            f"{_fmt_pct(summary.get('unbiased_cer'))} | "
            f"{_fmt_pct(summary['raw_cer'])} | {exact_str} | {ci_str} | {fa_str} | "
            f"{_fmt_ms(summary['stop_to_final_ms_p50'])} | {_fmt_ms(summary['stop_to_final_ms_p95'])} |"
        )
        if summary["skipped_count"] > 0:
            skipped_notes.append(
                f"`{name}` skipped {summary['skipped_count']} sample(s) without `screen_image`."
            )

    if skipped_notes:
        lines.append("")
        for note in skipped_notes:
            lines.append(f"> Note: {note}")

    deltas = report.get("deltas_vs_off") or {}
    if deltas:
        lines.append("")
        lines.append("## Delta vs `off` (matched successful samples)")
        lines.append("")
        lines.append(
            "| Profile | Matched | Δ Norm CER | Δ U-CER | Δ Raw CER | Δ Term Exact | Δ Term CI | Δ Over-Bias FA | Δ p50 | Δ p95 |"
        )
        lines.append(
            "| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |"
        )
        for name, delta in deltas.items():
            lines.append(
                f"| `{name}` | {delta['matched_samples']} | "
                f"{_fmt_pct(delta['normalized_cer_delta'], signed=True)} | "
                f"{_fmt_pct(delta.get('unbiased_cer_delta'), signed=True)} | "
                f"{_fmt_pct(delta['raw_cer_delta'], signed=True)} | "
                f"{_fmt_pct(delta['term_hit_exact_rate_delta'], signed=True)} | "
                f"{_fmt_pct(delta['term_hit_ci_rate_delta'], signed=True)} | "
                f"{_fmt_pct(delta.get('false_alarm_rate_delta'), signed=True)} | "
                f"{_fmt_ms(delta['stop_to_final_ms_p50_delta'], signed=True)} | "
                f"{_fmt_ms(delta['stop_to_final_ms_p95_delta'], signed=True)} |"
            )

    results = report.get("results") or {}
    slices = report.get("slices")
    if slices is None and results:
        slices = compute_slice_summaries(results, baseline="off")
    visible_slice = (slices or {}).get("visible_ui")
    if visible_slice and visible_slice.get("summaries"):
        lines.append("")
        lines.append("## Visible UI Slice (`visible_text`)")
        lines.append("")
        lines.append(
            "| Profile | Ok / Fail / Skip | Norm CER | U-CER | Raw CER | Term Hit (Exact) | Term Hit (CI) | Over-Bias FA | Stop→Final p50 | Stop→Final p95 |"
        )
        lines.append(
            "| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |"
        )
        slice_summaries = visible_slice["summaries"]
        for name in profiles:
            if name not in slice_summaries:
                continue
            summary = slice_summaries[name]
            counts = f"{summary['success_count']} / {summary['failed_count']} / {summary['skipped_count']}"
            exact_str = (
                f"{summary['term_hit_exact_hits']}/{summary['term_total']} "
                f"({_fmt_pct(summary['term_hit_exact_rate'])})"
                if summary["term_total"]
                else "n/a"
            )
            ci_str = (
                f"{summary['term_hit_ci_hits']}/{summary['term_total']} "
                f"({_fmt_pct(summary['term_hit_ci_rate'])})"
                if summary["term_total"]
                else "n/a"
            )
            fa_total = summary.get("false_alarm_total", 0)
            fa_str = (
                f"{summary.get('false_alarm_hits', 0)}/{fa_total} "
                f"({_fmt_pct(summary.get('false_alarm_rate'))})"
                if fa_total
                else "n/a"
            )
            lines.append(
                f"| `{name}` | {counts} | {_fmt_pct(summary['normalized_cer'])} | "
                f"{_fmt_pct(summary.get('unbiased_cer'))} | "
                f"{_fmt_pct(summary['raw_cer'])} | {exact_str} | {ci_str} | {fa_str} | "
                f"{_fmt_ms(summary['stop_to_final_ms_p50'])} | {_fmt_ms(summary['stop_to_final_ms_p95'])} |"
            )

    if profiles and results:
        lines.append("")
        lines.append("## Per-Sample Breakdown")
        lines.append("")
        header_cols = ["Sample", "Expected Terms"] + [f"`{p}`" for p in profiles]
        lines.append("| " + " | ".join(header_cols) + " |")
        lines.append("| " + " | ".join(["---"] * len(header_cols)) + " |")

        sample_rows_by_profile: dict[str, dict[str, dict[str, Any]]] = {
            p: {row["sample_id"]: row for row in results.get(p, [])}
            for p in profiles
        }
        ordered_ids = [row["sample_id"] for row in results.get(profiles[0], [])]
        for sample_id in ordered_ids:
            first_row = sample_rows_by_profile[profiles[0]][sample_id]
            terms_text = ", ".join(f"`{t}`" for t in first_row.get("expected_terms", []))
            cells = [f"`{sample_id}`", terms_text]
            for profile_name in profiles:
                row = sample_rows_by_profile[profile_name].get(sample_id)
                if row is None:
                    cells.append("n/a")
                elif row["status"] == "skipped":
                    cells.append("skipped")
                elif row["status"] == "failed":
                    cells.append(f"FAILED ({row.get('error', '')[:40]})")
                else:
                    m = row["metrics"]
                    cell = (
                        f"CER {_fmt_pct(m['normalized_cer'])}, "
                        f"exact {m['term_hit_exact_hits']}/{m['term_total']}, "
                        f"ci {m['term_hit_ci_hits']}/{m['term_total']}, "
                        f"{_fmt_ms(row.get('stop_to_final_ms'))}"
                    )
                    if m["missed_terms_exact"]:
                        missed = ", ".join(m["missed_terms_exact"])
                        cell += f" (miss: {missed})"
                    if m.get("triggered_forbidden_terms"):
                        fa = ", ".join(m["triggered_forbidden_terms"])
                        cell += f" (FA: {fa})"
                    cells.append(cell)
            lines.append("| " + " | ".join(cells) + " |")

    lines.append("")
    return "\n".join(lines)


def write_report_files(report: Mapping[str, Any], output_dir: Path) -> tuple[Path, Path]:
    output_dir.mkdir(parents=True, exist_ok=True)
    json_path = output_dir / "report.json"
    md_path = output_dir / "report.md"

    json_tmp = json_path.with_suffix(".json.tmp")
    json_tmp.write_text(
        json.dumps(report, ensure_ascii=False, indent=2) + "\n",
        encoding="utf-8",
    )
    json_tmp.replace(json_path)

    md_tmp = md_path.with_suffix(".md.tmp")
    md_tmp.write_text(render_markdown_report(report), encoding="utf-8")
    md_tmp.replace(md_path)
    return json_path, md_path


def parse_profiles(raw: str) -> list[ProfileSpec]:
    names = [item.strip() for item in raw.split(",") if item.strip()]
    if not names:
        raise ValueError("--profiles must include at least one profile")
    specs: list[ProfileSpec] = []
    seen: set[str] = set()
    for name in names:
        if name not in PROFILES:
            valid = ", ".join(sorted(PROFILES))
            raise ValueError(f"Unknown profile {name!r}; valid profiles: {valid}")
        if name not in seen:
            specs.append(PROFILES[name])
            seen.add(name)
    return specs


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--manifest",
        type=Path,
        default=DEFAULT_MANIFEST,
        help="Path to context accuracy manifest YAML",
    )
    parser.add_argument(
        "--profiles",
        default=",".join(DEFAULT_PROFILES),
        help=(
            "Comma-separated profiles to evaluate "
            f"(default: {','.join(DEFAULT_PROFILES)}; available: {','.join(PROFILES)})"
        ),
    )
    parser.add_argument(
        "--backend-bin",
        type=Path,
        default=None,
        help="Path to vocal-more-backend binary (auto-detected if omitted)",
    )
    parser.add_argument(
        "--build",
        action="store_true",
        help="Build vocal-more-backend with cargo before running",
    )
    parser.add_argument(
        "--fixture-http",
        default=None,
        help="Loopback fixture HTTP endpoint (requires --fixture-websocket)",
    )
    parser.add_argument(
        "--fixture-websocket",
        default=None,
        help="Loopback fixture WebSocket endpoint (requires --fixture-http)",
    )
    parser.add_argument(
        "--config-file",
        type=Path,
        default=None,
        help="Optional YAML/JSON config file to read DashScope api_key from when DASHSCOPE_API_KEY is unset",
    )
    parser.add_argument(
        "--asr-model",
        default=None,
        help="Optional ASR model ID override applied via set_config_batch",
    )
    parser.add_argument(
        "--llm-model",
        default=None,
        help="Optional LLM polish model ID override applied via set_config_batch",
    )
    parser.add_argument(
        "--context-delay-ms",
        type=float,
        default=15.0,
        help="Delay in ms before sending update_session_context in async profiles (default: 15)",
    )
    parser.add_argument(
        "--chunk-interval-ms",
        type=float,
        default=None,
        help="Delay in ms between 1280-byte PCM chunks (default: 0 for fixture, 20 for live)",
    )
    parser.add_argument(
        "--pace-realtime",
        action="store_true",
        help="Pace PCM chunks at real-time audio speed (40ms per 1280-byte chunk)",
    )
    parser.add_argument(
        "--sample-timeout-s",
        type=float,
        default=60.0,
        help="Per-sample RPC and final_result timeout in seconds (default: 60)",
    )
    parser.add_argument(
        "--only",
        default="",
        help="Optional comma-separated subset of sample IDs to run",
    )
    parser.add_argument(
        "--output-dir",
        type=Path,
        default=None,
        help="Output directory for report.json and report.md (default: eval/runs/context-accuracy-<timestamp>/)",
    )
    return parser


def main(argv: Sequence[str] | None = None) -> int:
    args = build_parser().parse_args(argv)
    manifest = load_context_manifest(args.manifest)

    if args.only.strip():
        wanted = {item.strip() for item in args.only.split(",") if item.strip()}
        filtered = tuple(s for s in manifest.samples if s.id in wanted)
        if not filtered:
            raise SystemExit(f"No manifest samples matched --only={args.only!r}")
        manifest = EvalManifest(
            path=manifest.path,
            schema_version=manifest.schema_version,
            suite_id=manifest.suite_id,
            truth_version=manifest.truth_version,
            description=manifest.description,
            samples=filtered,
        )

    profiles = parse_profiles(args.profiles)
    is_fixture = bool(args.fixture_http or args.fixture_websocket)
    if is_fixture and not (args.fixture_http and args.fixture_websocket):
        raise SystemExit("--fixture-http and --fixture-websocket must be provided together")

    chunk_interval_ms = (
        float(args.chunk_interval_ms)
        if args.chunk_interval_ms is not None
        else (0.0 if is_fixture else 20.0)
    )

    api_key: str | None = None
    if not is_fixture:
        api_key = load_api_key(args.config_file)
        if not api_key:
            raise SystemExit(
                "DashScope API key is required for live runs. "
                "Set DASHSCOPE_API_KEY or pass --config-file <path>, "
                "or pass --fixture-http and --fixture-websocket for offline fixture runs."
            )

    backend_bin = resolve_backend_bin(args.backend_bin, build=args.build)

    def client_factory(_profile: ProfileSpec, data_dir: Path) -> JsonRpcBackendClient:
        cmd = build_backend_command(
            backend_bin=backend_bin,
            data_dir=data_dir,
            fixture_http=args.fixture_http,
            fixture_websocket=args.fixture_websocket,
        )
        env = dict(os.environ)
        if api_key is not None:
            env["DASHSCOPE_API_KEY"] = api_key
        return JsonRpcBackendClient(cmd, env=env)

    report = evaluate_profiles(
        manifest,
        profiles,
        client_factory=client_factory,
        context_delay_ms=args.context_delay_ms,
        chunk_interval_ms=chunk_interval_ms,
        pace_realtime=args.pace_realtime,
        sample_timeout_s=args.sample_timeout_s,
        asr_model=args.asr_model,
        llm_model=args.llm_model,
        mode="fixture" if is_fixture else "live",
    )

    output_dir = args.output_dir
    if output_dir is None:
        stamp = datetime.now(timezone.utc).strftime("%Y%m%d-%H%M%S")
        output_dir = ROOT / "eval" / "runs" / f"context-accuracy-{stamp}"

    json_path, md_path = write_report_files(report, output_dir)
    sys.stdout.write(render_markdown_report(report))
    sys.stdout.write(f"\nReports written to:\n- {json_path}\n- {md_path}\n")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
