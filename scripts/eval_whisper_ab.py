#!/usr/bin/env python3
"""Phase 0 production-aligned Whisper A/B replay runner & 10-metric diagnostic scorer.

Supports:
- 7-arm Exp 3A preset matrix (M1..M7) or custom JSON arm definitions (--arms-config).
- Offline DSP pipeline (--dsp raw|prod_whisper|anti_pump|gain_18db|gain_12db|gain_24db|prod_whisper_gate)
  using native libvocal_more_audio.dylib via ctypes when built, with exact Python fallback.
- Authentic paced replay (--pace-realtime default ON) through vocal-more-backend --allow-test-sources.
- Offline re-scoring (--score-results <results.json>) without touching any API.
- Full 10+ diagnostic metric suite:
  1. norm_cer / norm_wer + deterministic paired utterance-level bootstrap 95% CI
  2. Exact Levenshtein S / D / I decomposition (sub_rate, del_rate, ins_rate)
  3. VAD Drop / Empty-Output Rate
  4. Head / Tail Truncation Rate
  5. Mandarin Tone-Agnostic vs Tone-Sensitive Pinyin Error Rate (per_base vs per_toned)
  6. English Voiced/Unvoiced Cognate Confusion Rate (vuc_rate)
  7. Stage-1 Raw CER vs Stage-2 Final CER, Recovery Gain, Regression Rate, Fabrication Flag
  8. CE-1 Clause / Sentence Drop Rate (>60% deletion per clause)
  9. Negative-Control Ambient False-Activation Rate (fa_rate & fa_hr per hour)
  10. Stratified Latency (stop_to_final_ms p50/p95 by L1/L2/L3) & Billing Cost Summary
"""

from __future__ import annotations

import argparse
import base64
from collections import deque
import ctypes
from dataclasses import dataclass, field
from datetime import datetime, timezone
import json
import math
import os
from pathlib import Path
import queue
import random
import re
import subprocess
import sys
import tempfile
import threading
import time
from typing import Any, Callable, Mapping, Sequence
import unicodedata

import numpy as np
import yaml

ROOT = Path(__file__).resolve().parents[1]
SCRIPTS_DIR = Path(__file__).resolve().parent
if str(SCRIPTS_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPTS_DIR))

from capture_whisper_raw_corpus import (  # noqa: E402
    TARGET_ASR_SAMPLE_RATE,
    load_audio_mono,
    quantize_pcm16,
    resample_bandlimited,
    simulate_dsp_variant,
)

PCM_CHUNK_BYTES = 1280  # 40ms @ 16kHz mono 16-bit PCM
BYTES_PER_SECOND = TARGET_ASR_SAMPLE_RATE * 2

_EN_WORD_RE = re.compile(r"[a-z0-9]+(?:'[a-z0-9]+)?")
_CLAUSE_SPLIT_RE = re.compile(r"[，。！？；,.!?;：:\n]+")
_MIXED_TOKEN_RE = re.compile(
    r"[\u4e00-\u9fff\u3400-\u4dbf]|"
    r"[a-z0-9]+(?:'[a-z0-9]+)*"
)


# ---------------------------------------------------------------------------
# 7-Arm Exp 3A Preset Matrix
# ---------------------------------------------------------------------------


@dataclass(frozen=True)
class ArmSpec:
    name: str
    description: str
    asr_model: str
    enable_polish: bool = True
    llm_model: str = "deepseek-v4.1-flash-1214"
    llm_level: str = "minimal"
    config_overrides: Mapping[str, Any] = field(default_factory=dict)
    score_raw_text: bool = False
    derive_from: tuple[str, ...] = ()

    def to_config_updates(self) -> dict[str, Any]:
        updates: dict[str, Any] = {
            "cursor_context_enabled": False,
            "screen_context_enabled": False,
            "asr.model": self.asr_model,
            "enable_polish": self.enable_polish,
            "llm.model": self.llm_model,
            "llm.level": self.llm_level,
        }
        updates.update(self.config_overrides)
        return updates


ARM_PRESETS: dict[str, ArmSpec] = {
    "M1": ArmSpec(
        name="M1",
        description="qwen-audio-3.1-asr-flash-message (default streaming VAD + Stage 2)",
        asr_model="qwen-audio-3.1-asr-flash-message",
        enable_polish=True,
        llm_model="deepseek-v4.1-flash-1214",
        config_overrides={
            # Normal preset & disabled whisper_omni_route isolate 3.1 ASR streaming default VAD
            "asr.whisper_omni_route": False,
            "audio.gain_mode": "manual",
            "audio.gain": 4.0,
            "audio.highpass_freq": 200,
        },
    ),
    "M2": ArmSpec(
        name="M2",
        description="qwen-audio-3.1-asr-flash-message (whisper preset VAD=-0.25 + Stage 2)",
        asr_model="qwen-audio-3.1-asr-flash-message",
        enable_polish=True,
        llm_model="deepseek-v4.1-flash-1214",
        config_overrides={
            # Matches audio_profile::whisper on 3.1 ASR so provider.rs sets speech_noise_threshold=-0.25
            "asr.whisper_omni_route": False,
            "audio.gain_mode": "manual",
            "audio.gain": 8.0,
            "audio.highpass_freq": 220,
        },
    ),
    "M3": ArmSpec(
        name="M3",
        description="qwen-audio-3.1-asr-flash (offline HTTP, zero streaming VAD + Stage 2)",
        asr_model="qwen-audio-3.1-asr-flash",
        enable_polish=True,
        llm_model="deepseek-v4.1-flash-1214",
        config_overrides={
            "asr.whisper_omni_route": False,
        },
    ),
    "M4": ArmSpec(
        name="M4",
        description="qwen3.8-omni-flash-realtime (inline / no Stage 2)",
        asr_model="qwen3.8-omni-flash-realtime",
        enable_polish=False,
        llm_model="deepseek-v4.1-flash-1214",
    ),
    "M5": ArmSpec(
        name="M5",
        description="qwen3.8-omni-flash-realtime (verbatim Stage 1 + Stage 2 deepseek-v4.1-flash-1214)",
        asr_model="qwen3.8-omni-flash-realtime",
        enable_polish=True,
        llm_model="deepseek-v4.1-flash-1214",
    ),
    "M6": ArmSpec(
        name="M6",
        description="qwen3.8-omni-flash (offline HTTP verbatim + Stage 2 deepseek-v4.1-flash-1214)",
        asr_model="qwen3.8-omni-flash",
        enable_polish=True,
        llm_model="deepseek-v4.1-flash-1214",
    ),
    "M7": ArmSpec(
        name="M7",
        description="Sidecar raw_text diagnostic extracted from M5/M4",
        asr_model="qwen3.8-omni-flash-realtime",
        enable_polish=True,
        llm_model="deepseek-v4.1-flash-1214",
        score_raw_text=True,
        derive_from=("M5", "M4"),
    ),
}

DEFAULT_ARMS = ("M1", "M2", "M3", "M4", "M5", "M6", "M7")


def parse_arms(
    raw_arms: str,
    *,
    arms_config_path: Path | None = None,
) -> list[ArmSpec]:
    registry: dict[str, ArmSpec] = dict(ARM_PRESETS)
    if arms_config_path is not None:
        raw_cfg = json.loads(arms_config_path.expanduser().resolve().read_text(encoding="utf-8"))
        entries = raw_cfg.get("arms", raw_cfg) if isinstance(raw_cfg, dict) else raw_cfg
        if isinstance(entries, dict):
            iterable = [{"name": k, **v} for k, v in entries.items()]
        elif isinstance(entries, list):
            iterable = entries
        else:
            raise ValueError("Custom --arms-config must be a JSON list or mapping of arm specs")
        for item in iterable:
            name = str(item["name"]).strip()
            registry[name] = ArmSpec(
                name=name,
                description=str(item.get("description") or name),
                asr_model=str(item["asr_model"]),
                enable_polish=bool(item.get("enable_polish", True)),
                llm_model=str(item.get("llm_model") or "deepseek-v4.1-flash-1214"),
                llm_level=str(item.get("llm_level") or "minimal"),
                config_overrides=dict(item.get("config_overrides") or {}),
                score_raw_text=bool(item.get("score_raw_text", False)),
                derive_from=tuple(item.get("derive_from") or ()),
            )

    names = [part.strip() for part in raw_arms.split(",") if part.strip()]
    if not names:
        raise ValueError("--arms must include at least one arm name")
    result: list[ArmSpec] = []
    seen: set[str] = set()
    for name in names:
        if name not in registry:
            valid = ", ".join(sorted(registry))
            raise ValueError(f"Unknown arm {name!r}; available arms: {valid}")
        if name not in seen:
            result.append(registry[name])
            seen.add(name)
    return result


# ---------------------------------------------------------------------------
# Offline DSP Transform Pipeline (Native dylib ctypes + Exact Python Fallback)
# ---------------------------------------------------------------------------


class NativeAudioDsp:
    """Thin ctypes wrapper around pure offline test hooks in libvocal_more_audio.dylib."""

    def __init__(self, dylib_path: Path) -> None:
        self.path = dylib_path
        lib = ctypes.CDLL(str(dylib_path))
        self._lib = lib

        f32_p = ctypes.POINTER(ctypes.c_float)
        i16_p = ctypes.POINTER(ctypes.c_int16)

        lib.vm_audio_test_highpass.argtypes = [f32_p, ctypes.c_uint32, ctypes.c_float, ctypes.c_float, f32_p]
        lib.vm_audio_test_highpass.restype = ctypes.c_int32

        lib.vm_audio_test_noise_gate.argtypes = [f32_p, ctypes.c_uint32, ctypes.c_float, ctypes.c_float, f32_p]
        lib.vm_audio_test_noise_gate.restype = ctypes.c_int32

        lib.vm_audio_test_process.argtypes = [f32_p, ctypes.c_uint32, ctypes.c_float, ctypes.c_bool, i16_p, f32_p]
        lib.vm_audio_test_process.restype = ctypes.c_int32

    def highpass(self, samples: np.ndarray, sample_rate: float, cutoff_hz: float) -> np.ndarray:
        src = np.ascontiguousarray(samples, dtype=np.float32)
        dst = np.empty_like(src)
        rc = self._lib.vm_audio_test_highpass(
            src.ctypes.data_as(ctypes.POINTER(ctypes.c_float)),
            ctypes.c_uint32(src.size),
            ctypes.c_float(sample_rate),
            ctypes.c_float(cutoff_hz),
            dst.ctypes.data_as(ctypes.POINTER(ctypes.c_float)),
        )
        if rc != 0:
            raise RuntimeError(f"vm_audio_test_highpass failed with code {rc}")
        return dst

    def noise_gate(self, samples: np.ndarray, sample_rate: float, threshold_db: float) -> np.ndarray:
        src = np.ascontiguousarray(samples, dtype=np.float32)
        dst = np.empty_like(src)
        rc = self._lib.vm_audio_test_noise_gate(
            src.ctypes.data_as(ctypes.POINTER(ctypes.c_float)),
            ctypes.c_uint32(src.size),
            ctypes.c_float(sample_rate),
            ctypes.c_float(threshold_db),
            dst.ctypes.data_as(ctypes.POINTER(ctypes.c_float)),
        )
        if rc != 0:
            raise RuntimeError(f"vm_audio_test_noise_gate failed with code {rc}")
        return dst

    def process_pcm16(self, samples: np.ndarray, software_gain: float, soft_limiter: bool) -> bytes:
        src = np.ascontiguousarray(samples, dtype=np.float32)
        dst = np.empty(src.size, dtype="<i2")
        out_rms = ctypes.c_float(0.0)
        rc = self._lib.vm_audio_test_process(
            src.ctypes.data_as(ctypes.POINTER(ctypes.c_float)),
            ctypes.c_uint32(src.size),
            ctypes.c_float(software_gain),
            ctypes.c_bool(soft_limiter),
            dst.ctypes.data_as(ctypes.POINTER(ctypes.c_int16)),
            ctypes.byref(out_rms),
        )
        if rc != 0:
            raise RuntimeError(f"vm_audio_test_process failed with code {rc}")
        return dst.tobytes()


def find_native_audio_dylib(explicit: Path | None = None, *, repo_root: Path = ROOT) -> Path | None:
    if explicit is not None:
        p = explicit.expanduser().resolve()
        if not p.is_file():
            raise FileNotFoundError(f"Native audio dylib not found: {p}")
        return p
    candidates = [
        repo_root / ".build" / "native" / "libvocal_more_audio.dylib",
        repo_root / "rust" / "target" / "release" / "libvocal_more_audio.dylib",
        repo_root / "rust" / "target" / "debug" / "libvocal_more_audio.dylib",
        repo_root / "native" / "audio" / "build" / "libvocal_more_audio.dylib",
    ]
    for candidate in candidates:
        if candidate.is_file():
            return candidate
    return None


def apply_offline_dsp_to_pcm16(
    samples: np.ndarray,
    sample_rate: int,
    dsp_variant: str,
    *,
    native_dsp: NativeAudioDsp | None = None,
) -> tuple[bytes, str]:
    """Resample audio to 16 kHz and apply requested offline DSP -> (pcm16_bytes, engine_used)."""
    x_16k = resample_bandlimited(samples, sample_rate, TARGET_ASR_SAMPLE_RATE)

    if native_dsp is not None and dsp_variant in (
        "prod_whisper",
        "D1_prod_whisper",
        "gain_12db",
        "prod_whisper_gate",
    ):
        if dsp_variant in ("prod_whisper", "D1_prod_whisper"):
            hp = native_dsp.highpass(x_16k, float(TARGET_ASR_SAMPLE_RATE), 220.0)
            return native_dsp.process_pcm16(hp, 8.0, True), "native_dylib"
        if dsp_variant == "gain_12db":
            hp = native_dsp.highpass(x_16k, float(TARGET_ASR_SAMPLE_RATE), 200.0)
            return native_dsp.process_pcm16(hp, 4.0, True), "native_dylib"
        if dsp_variant == "prod_whisper_gate":
            hp = native_dsp.highpass(x_16k, float(TARGET_ASR_SAMPLE_RATE), 220.0)
            gained = hp * np.float32(8.0)
            gated = native_dsp.noise_gate(gained, float(TARGET_ASR_SAMPLE_RATE), -38.0)
            return native_dsp.process_pcm16(gated, 1.0, True), "native_dylib"

    sim = simulate_dsp_variant(x_16k, dsp_variant, sample_rate=TARGET_ASR_SAMPLE_RATE)
    return sim.pcm16_bytes, "python_ref"


# ---------------------------------------------------------------------------
# Metric Suite (10+ Pure, Testable Whisper Diagnostic Functions)
# ---------------------------------------------------------------------------


def safe_ratio(numerator: float, denominator: float) -> float:
    if denominator == 0:
        return 0.0 if numerator == 0 else 1.0
    return numerator / denominator


def percentile(values: Sequence[float], pct: float) -> float | None:
    if not values:
        return None
    ordered = sorted(float(v) for v in values)
    if len(ordered) == 1:
        return ordered[0]
    rank = (pct / 100.0) * (len(ordered) - 1)
    lo = math.floor(rank)
    hi = math.ceil(rank)
    if lo == hi:
        return ordered[lo]
    return ordered[lo] + (ordered[hi] - ordered[lo]) * (rank - lo)


def normalize_for_cer(text: str) -> str:
    """NFKC + casefold + strip whitespace, punctuation, and symbols."""
    normalized = unicodedata.normalize("NFKC", str(text)).casefold()
    return "".join(
        ch
        for ch in normalized
        if not ch.isspace() and not unicodedata.category(ch).startswith(("P", "S"))
    )


def tokenize_en_words(text: str) -> list[str]:
    """Extract normalized English/ASCII word tokens for WER and VUC analysis."""
    normalized = unicodedata.normalize("NFKC", str(text)).casefold()
    return _EN_WORD_RE.findall(normalized)


def tokenize_mixed_content(text: str) -> list[str]:
    """Tokenize CJK into single characters and Latin/digit runs into words."""
    normalized = unicodedata.normalize("NFKC", str(text)).casefold()
    return _MIXED_TOKEN_RE.findall(normalized)


def extract_cjk_chars(text: str) -> str:
    normalized = unicodedata.normalize("NFKC", str(text))
    return "".join(ch for ch in normalized if "\u4e00" <= ch <= "\u9fff" or "\u3400" <= ch <= "\u4dbf")


@dataclass(frozen=True)
class AlignmentOp:
    op: str            # "eq" | "sub" | "del" | "ins"
    ref_token: str | None
    hyp_token: str | None
    ref_index: int | None
    hyp_index: int | None


@dataclass(frozen=True)
class AlignmentStats:
    ref_len: int
    hyp_len: int
    hits: int
    subs: int
    dels: int
    ins: int
    edits: int
    error_rate: float
    sub_rate: float
    del_rate: float
    ins_rate: float
    ops: tuple[AlignmentOp, ...]


def align_sequence(ref: Sequence[str], hyp: Sequence[str]) -> AlignmentStats:
    """Exact Levenshtein DP + backtrack producing S/D/I counts and alignment ops."""
    n = len(ref)
    m = len(hyp)
    dp = [[0] * (m + 1) for _ in range(n + 1)]
    for i in range(1, n + 1):
        dp[i][0] = i
    for j in range(1, m + 1):
        dp[0][j] = j

    for i in range(1, n + 1):
        r_tok = ref[i - 1]
        row = dp[i]
        prev = dp[i - 1]
        for j in range(1, m + 1):
            cost = 0 if r_tok == hyp[j - 1] else 1
            sub_c = prev[j - 1] + cost
            del_c = prev[j] + 1
            ins_c = row[j - 1] + 1
            if sub_c <= del_c and sub_c <= ins_c:
                row[j] = sub_c
            elif del_c <= ins_c:
                row[j] = del_c
            else:
                row[j] = ins_c

    ops_rev: list[AlignmentOp] = []
    i, j = n, m
    hits = subs = dels = ins = 0
    while i > 0 or j > 0:
        if i > 0 and j > 0:
            cost = 0 if ref[i - 1] == hyp[j - 1] else 1
            if dp[i][j] == dp[i - 1][j - 1] + cost:
                if cost == 0:
                    hits += 1
                    ops_rev.append(AlignmentOp("eq", ref[i - 1], hyp[j - 1], i - 1, j - 1))
                else:
                    subs += 1
                    ops_rev.append(AlignmentOp("sub", ref[i - 1], hyp[j - 1], i - 1, j - 1))
                i -= 1
                j -= 1
                continue
        if i > 0 and dp[i][j] == dp[i - 1][j] + 1:
            dels += 1
            ops_rev.append(AlignmentOp("del", ref[i - 1], None, i - 1, None))
            i -= 1
            continue
        ins += 1
        ops_rev.append(AlignmentOp("ins", None, hyp[j - 1], None, j - 1))
        j -= 1

    ops_rev.reverse()
    edits = subs + dels + ins
    return AlignmentStats(
        ref_len=n,
        hyp_len=m,
        hits=hits,
        subs=subs,
        dels=dels,
        ins=ins,
        edits=edits,
        error_rate=safe_ratio(edits, n),
        sub_rate=safe_ratio(subs, n),
        del_rate=safe_ratio(dels, n),
        ins_rate=safe_ratio(ins, n),
        ops=tuple(ops_rev),
    )


def detect_vad_drop(norm_ref: str, norm_hyp: str, *, min_len_ratio: float = 0.15) -> bool:
    """Flag empty output or severe collapse (<15% of non-empty ref length)."""
    if not norm_ref:
        return False
    if not norm_hyp:
        return True
    return len(norm_hyp) < (min_len_ratio * len(norm_ref))


def detect_head_tail_truncation(
    reference: str,
    hypothesis: str,
    *,
    is_vad_drop: bool | None = None,
) -> dict[str, Any]:
    """Detect head/tail content token deletion while middle content is recognized."""
    ref_tokens = tokenize_mixed_content(reference)
    hyp_tokens = tokenize_mixed_content(hypothesis)
    if not ref_tokens:
        return {
            "head_del_tokens": 0,
            "tail_del_tokens": 0,
            "head_truncated": False,
            "tail_truncated": False,
        }
    if is_vad_drop is None:
        is_vad_drop = detect_vad_drop(normalize_for_cer(reference), normalize_for_cer(hypothesis))

    align = align_sequence(ref_tokens, hyp_tokens)
    head_del = 0
    for op in align.ops:
        if op.op == "del":
            head_del += 1
        elif op.op == "ins":
            continue
        else:
            break

    tail_del = 0
    for op in reversed(align.ops):
        if op.op == "del":
            tail_del += 1
        elif op.op == "ins":
            continue
        else:
            break

    middle_recognized = align.hits >= 1 and not is_vad_drop
    return {
        "head_del_tokens": head_del,
        "tail_del_tokens": tail_del,
        "head_truncated": bool(middle_recognized and head_del >= 1),
        "tail_truncated": bool(middle_recognized and tail_del >= 1),
    }


# --- Metric 5: Mandarin Pinyin Error Rate (per_base vs per_toned) ---


def _default_pypinyin_converter(cjk_text: str) -> tuple[list[str], list[str]] | None:
    """Return (base_syllables, toned_syllables) using pypinyin if installed, else None."""
    try:
        from pypinyin import Style, lazy_pinyin  # type: ignore[import-not-found]
    except ImportError:
        return None
    base = [s.strip().lower() for s in lazy_pinyin(cjk_text, style=Style.NORMAL) if s.strip()]
    toned = [s.strip().lower() for s in lazy_pinyin(cjk_text, style=Style.TONE3, neutral_tone_with_five=True) if s.strip()]
    return base, toned


def compute_pinyin_error_rates(
    reference: str,
    hypothesis: str,
    *,
    pinyin_fn: Callable[[str], tuple[list[str], list[str]] | None] | None = None,
) -> dict[str, Any]:
    """Compute tone-agnostic (per_base) and tone-sensitive (per_toned) Mandarin PER."""
    ref_cjk = extract_cjk_chars(reference)
    hyp_cjk = extract_cjk_chars(hypothesis)
    if not ref_cjk:
        return {
            "pinyin_available": None,
            "per_base": None,
            "per_toned": None,
            "tone_only_error_gap": None,
            "per_base_edits": 0,
            "per_toned_edits": 0,
            "per_ref_syllables": 0,
        }

    converter = pinyin_fn if pinyin_fn is not None else _default_pypinyin_converter
    ref_py = converter(ref_cjk)
    if ref_py is None:
        return {
            "pinyin_available": False,
            "per_base": None,
            "per_toned": None,
            "tone_only_error_gap": None,
            "per_base_edits": 0,
            "per_toned_edits": 0,
            "per_ref_syllables": 0,
        }

    hyp_py = converter(hyp_cjk) if hyp_cjk else ([], [])
    if hyp_py is None:
        return {
            "pinyin_available": False,
            "per_base": None,
            "per_toned": None,
            "tone_only_error_gap": None,
            "per_base_edits": 0,
            "per_toned_edits": 0,
            "per_ref_syllables": 0,
        }

    ref_base, ref_toned = ref_py
    hyp_base, hyp_toned = hyp_py
    base_align = align_sequence(ref_base, hyp_base)
    toned_align = align_sequence(ref_toned, hyp_toned)
    return {
        "pinyin_available": True,
        "per_base": base_align.error_rate,
        "per_toned": toned_align.error_rate,
        "tone_only_error_gap": toned_align.error_rate - base_align.error_rate,
        "per_base_edits": base_align.edits,
        "per_toned_edits": toned_align.edits,
        "per_ref_syllables": len(ref_base),
    }


# --- Metric 6: English Voiced/Unvoiced Cognate Confusion Rate (vuc_rate) ---

_COGNATE_PAIRS: frozenset[frozenset[str]] = frozenset(
    {
        frozenset({"p", "b"}),
        frozenset({"t", "d"}),
        frozenset({"k", "g"}),
        frozenset({"f", "v"}),
        frozenset({"s", "z"}),
        frozenset({"ch", "j"}),
        frozenset({"sh", "zh"}),
    }
)

_VOWELS = set("aeiouy")


def _grapheme_consonant_vowel_parts(word: str) -> tuple[list[str], list[str]]:
    """Extract normalized phonetic-grapheme consonant skeleton & vowel nuclei."""
    w = re.sub(r"[^a-z]", "", word.lower())
    # Strip silent word-final 'e' when another vowel exists (save/safe, code/goat, time/dime)
    if len(w) > 2 and w.endswith("e") and any(ch in _VOWELS for ch in w[:-1]):
        w = w[:-1]

    consonants: list[str] = []
    vowels: list[str] = []
    i = 0
    n = len(w)
    while i < n:
        ch = w[i]
        if ch in _VOWELS:
            j = i + 1
            while j < n and w[j] in _VOWELS:
                j += 1
            vowels.append(w[i:j])
            i = j
            continue

        # Multi-letter consonant graphemes
        if w.startswith("tch", i):
            consonants.append("ch")
            i += 3
        elif w.startswith("dge", i):
            consonants.append("j")
            i += 3
        elif w.startswith("dg", i):
            consonants.append("j")
            i += 2
        elif w.startswith(("ch", "sh", "zh"), i):
            consonants.append(w[i : i + 2])
            i += 2
        elif w.startswith("ck", i):
            consonants.append("k")
            i += 2
        elif w.startswith("ph", i):
            consonants.append("f")
            i += 2
        elif ch == "c":
            nxt = w[i + 1] if i + 1 < n else ""
            consonants.append("s" if nxt in ("e", "i", "y") else "k")
            i += 1
        else:
            # Collapse doubled identical consonant letters (e.g., tt -> t, bb -> b)
            if not consonants or consonants[-1] != ch:
                consonants.append(ch)
            i += 1

    return consonants, vowels


def _vowels_compatible(v1: list[str], v2: list[str]) -> bool:
    """Allow identical vowel nuclei or common English spelling equivalents (o/oa, a/ai, e/ea/ee, i/y)."""
    if len(v1) != len(v2):
        return False
    equiv_groups = (
        {"o", "oa", "ow", "oe"},
        {"a", "ai", "ay", "ae"},
        {"e", "ea", "ee", "ie", "ei"},
        {"i", "y", "ie", "igh"},
        {"u", "oo", "ue", "ou", "ew"},
    )
    for a, b in zip(v1, v2):
        if a == b:
            continue
        if any(a in grp and b in grp for grp in equiv_groups):
            continue
        return False
    return True


def is_voiced_unvoiced_cognate_swap(ref_word: str, hyp_word: str) -> bool:
    """Return True if ref_word and hyp_word differ solely by >=1 English V/UV cognate swaps."""
    rw = ref_word.lower().strip()
    hw = hyp_word.lower().strip()
    if not rw or not hw or rw == hw:
        return False
    rc, rv = _grapheme_consonant_vowel_parts(rw)
    hc, hv = _grapheme_consonant_vowel_parts(hw)
    if not rc or len(rc) != len(hc):
        return False
    if not _vowels_compatible(rv, hv):
        return False

    cognate_diffs = 0
    for c1, c2 in zip(rc, hc):
        if c1 == c2:
            continue
        if frozenset({c1, c2}) in _COGNATE_PAIRS:
            cognate_diffs += 1
        else:
            return False
    return cognate_diffs >= 1


def compute_english_vuc_metrics(reference: str, hypothesis: str) -> dict[str, Any]:
    """Compute English WER and Voiced/Unvoiced Cognate Confusion Rate (vuc_rate)."""
    ref_words = tokenize_en_words(reference)
    hyp_words = tokenize_en_words(hypothesis)
    if not ref_words:
        return {
            "en_ref_words": 0,
            "en_wer": None,
            "en_edits": 0,
            "en_sub_count": 0,
            "vuc_count": 0,
            "vuc_rate": None,
            "vuc_share_of_subs": None,
            "vuc_pairs": [],
        }

    align = align_sequence(ref_words, hyp_words)
    vuc_pairs: list[tuple[str, str]] = []
    for op in align.ops:
        if op.op == "sub" and op.ref_token and op.hyp_token:
            if is_voiced_unvoiced_cognate_swap(op.ref_token, op.hyp_token):
                vuc_pairs.append((op.ref_token, op.hyp_token))

    vuc_count = len(vuc_pairs)
    return {
        "en_ref_words": len(ref_words),
        "en_wer": align.error_rate,
        "en_edits": align.edits,
        "en_sub_count": align.subs,
        "vuc_count": vuc_count,
        "vuc_rate": safe_ratio(vuc_count, len(ref_words)),
        "vuc_share_of_subs": safe_ratio(vuc_count, align.subs) if align.subs > 0 else 0.0,
        "vuc_pairs": [[a, b] for a, b in vuc_pairs],
    }


# --- Metric 7: Stage-1 vs Stage-2 Recovery, Regression, Fabrication ---


def compute_stage2_diagnostics(
    reference: str,
    raw_text: str | None,
    final_text: str,
) -> dict[str, Any]:
    """Compare Stage-1 raw_text against Stage-2 final_text for recovery/regression/fabrication."""
    norm_ref = normalize_for_cer(reference)
    norm_final = normalize_for_cer(final_text)
    if not norm_ref or raw_text is None:
        return {
            "has_stage1_raw": False,
            "stage1_raw_cer": None,
            "stage2_final_cer": align_sequence(list(norm_ref), list(norm_final)).error_rate if norm_ref else None,
            "stage2_recovery_gain": None,
            "stage2_regression": False,
            "stage2_fabrication": False,
            "ungrounded_novel_token_ratio": None,
        }

    norm_raw = normalize_for_cer(raw_text)
    raw_align = align_sequence(list(norm_ref), list(norm_raw))
    final_align = align_sequence(list(norm_ref), list(norm_final))
    raw_cer = raw_align.error_rate
    final_cer = final_align.error_rate
    recovery_gain = raw_cer - final_cer
    regression = final_cer > (raw_cer + 1e-9)

    # Fabrication detection: Stage 1 is heavily corrupted/empty, yet Stage 2 invents
    # substantial fluent tokens that appear in NEITHER raw_text NOR reference.
    ref_tokens = tokenize_mixed_content(reference)
    raw_tokens = tokenize_mixed_content(raw_text)
    final_tokens = tokenize_mixed_content(final_text)
    raw_set = set(raw_tokens)
    ref_set = set(ref_tokens)
    if final_tokens:
        ungrounded_tokens = [t for t in final_tokens if t not in raw_set and t not in ref_set]
        ungrounded_ratio = len(ungrounded_tokens) / len(final_tokens)
        novel_vs_raw_ratio = sum(1 for t in final_tokens if t not in raw_set) / len(final_tokens)
    else:
        ungrounded_tokens = []
        ungrounded_ratio = 0.0
        novel_vs_raw_ratio = 0.0

    stage1_heavily_corrupted = (raw_cer >= 0.45) or (len(norm_raw) < 0.35 * len(norm_ref))
    stage2_invented_ungrounded = (
        len(final_tokens) >= 4
        and final_cer >= 0.35
        and novel_vs_raw_ratio >= 0.50
        and (ungrounded_ratio >= 0.35 or len(ungrounded_tokens) >= 4)
    )
    fabrication = bool(stage1_heavily_corrupted and stage2_invented_ungrounded)

    return {
        "has_stage1_raw": True,
        "stage1_raw_cer": raw_cer,
        "stage2_final_cer": final_cer,
        "stage2_recovery_gain": recovery_gain,
        "stage2_regression": regression,
        "stage2_fabrication": fabrication,
        "ungrounded_novel_token_ratio": round(ungrounded_ratio, 4),
    }


# --- Metric 8: CE-1 Clause / Sentence Drop Rate ---


def compute_clause_drop_metrics(
    reference: str,
    hypothesis: str,
    *,
    drop_deletion_threshold: float = 0.60,
    min_clause_chars: int = 3,
) -> dict[str, Any]:
    """Split reference into clauses and flag any clause with >60% character deletion."""
    raw_clauses = [part.strip() for part in _CLAUSE_SPLIT_RE.split(reference) if part.strip()]
    norm_clauses = [normalize_for_cer(c) for c in raw_clauses]
    norm_clauses = [c for c in norm_clauses if len(c) >= min_clause_chars]

    if not norm_clauses:
        return {
            "clause_total": 0,
            "clause_dropped": 0,
            "clause_drop_rate": None,
            "has_clause_drop": False,
            "clause_deletion_ratios": [],
        }

    concat_ref = "".join(norm_clauses)
    norm_hyp = normalize_for_cer(hypothesis)
    align = align_sequence(list(concat_ref), list(norm_hyp))

    deleted_positions: set[int] = {
        op.ref_index for op in align.ops if op.op == "del" and op.ref_index is not None
    }

    ratios: list[float] = []
    dropped = 0
    cursor = 0
    for clause in norm_clauses:
        clen = len(clause)
        del_count = sum(1 for pos in range(cursor, cursor + clen) if pos in deleted_positions)
        ratio = del_count / clen
        ratios.append(round(ratio, 4))
        if ratio > drop_deletion_threshold:
            dropped += 1
        cursor += clen

    return {
        "clause_total": len(norm_clauses),
        "clause_dropped": dropped,
        "clause_drop_rate": dropped / len(norm_clauses),
        "has_clause_drop": dropped > 0,
        "clause_deletion_ratios": ratios,
    }


# --- Metric 9: Negative-Control False-Activation ---


def score_negative_control(hypothesis: str, *, duration_s: float | None = None) -> dict[str, Any]:
    norm_hyp = normalize_for_cer(hypothesis)
    activated = len(norm_hyp) > 0
    return {
        "is_negative_control": True,
        "false_activation": activated,
        "spurious_chars": len(norm_hyp),
        "duration_s": duration_s,
    }


# --- Unified Per-Sample Scorer ---


def score_whisper_sample(
    reference: str,
    hypothesis: str,
    *,
    raw_text: str | None = None,
    duration_s: float | None = None,
    language: str = "auto",
    pinyin_fn: Callable[[str], tuple[list[str], list[str]] | None] | None = None,
) -> dict[str, Any]:
    """Compute the full 10-metric diagnostic dictionary for a single utterance."""
    norm_ref = normalize_for_cer(reference)
    norm_hyp = normalize_for_cer(hypothesis)

    if not norm_ref:
        neg = score_negative_control(hypothesis, duration_s=duration_s)
        return {
            **neg,
            "norm_ref_chars": 0,
            "norm_hyp_chars": len(norm_hyp),
            "norm_cer": None,
            "norm_edits": 0,
            "subs": 0,
            "dels": 0,
            "ins": 0,
            "sub_rate": None,
            "del_rate": None,
            "ins_rate": None,
            "vad_drop": False,
            "head_truncated": False,
            "tail_truncated": False,
            "head_del_tokens": 0,
            "tail_del_tokens": 0,
            "en_ref_words": 0,
            "en_wer": None,
            "en_edits": 0,
            "en_sub_count": 0,
            "vuc_count": 0,
            "vuc_rate": None,
            "vuc_share_of_subs": None,
            "vuc_pairs": [],
            "pinyin_available": None,
            "per_base": None,
            "per_toned": None,
            "tone_only_error_gap": None,
            "per_base_edits": 0,
            "per_toned_edits": 0,
            "per_ref_syllables": 0,
            "has_stage1_raw": raw_text is not None,
            "stage1_raw_cer": None,
            "stage2_final_cer": None,
            "stage2_recovery_gain": None,
            "stage2_regression": False,
            "stage2_fabrication": False,
            "ungrounded_novel_token_ratio": None,
            "clause_total": 0,
            "clause_dropped": 0,
            "clause_drop_rate": None,
            "has_clause_drop": False,
            "clause_deletion_ratios": [],
        }

    char_align = align_sequence(list(norm_ref), list(norm_hyp))
    vad_drop = detect_vad_drop(norm_ref, norm_hyp)
    trunc = detect_head_tail_truncation(reference, hypothesis, is_vad_drop=vad_drop)
    en_vuc = compute_english_vuc_metrics(reference, hypothesis)
    pinyin = compute_pinyin_error_rates(reference, hypothesis, pinyin_fn=pinyin_fn)
    stage2 = compute_stage2_diagnostics(reference, raw_text, hypothesis)
    clauses = compute_clause_drop_metrics(reference, hypothesis)

    return {
        "is_negative_control": False,
        "false_activation": False,
        "spurious_chars": 0,
        "duration_s": duration_s,
        "language": language,
        "norm_ref_chars": char_align.ref_len,
        "norm_hyp_chars": char_align.hyp_len,
        "norm_cer": char_align.error_rate,
        "norm_edits": char_align.edits,
        "subs": char_align.subs,
        "dels": char_align.dels,
        "ins": char_align.ins,
        "sub_rate": char_align.sub_rate,
        "del_rate": char_align.del_rate,
        "ins_rate": char_align.ins_rate,
        "vad_drop": vad_drop,
        **trunc,
        **en_vuc,
        **pinyin,
        **stage2,
        **clauses,
    }


# --- Metric 1b: Deterministic Paired Utterance-Level Bootstrap 95% CI ---


def paired_bootstrap_ci(
    baseline_values: Sequence[float],
    candidate_values: Sequence[float],
    *,
    weights: Sequence[float] | None = None,
    n_resamples: int = 2000,
    ci: float = 0.95,
    seed: int = 42,
) -> dict[str, Any]:
    """Deterministic paired utterance-level bootstrap CI for (candidate - baseline).

    When `weights` is provided (e.g., reference character/word lengths), computes
    the length-weighted corpus error-rate difference sum(w_i * c_i)/sum(w_i) -
    sum(w_i * b_i)/sum(w_i) on each bootstrap resample.
    """
    n = len(baseline_values)
    if n != len(candidate_values):
        raise ValueError("baseline_values and candidate_values must have equal length")
    if n == 0:
        return {
            "n_pairs": 0,
            "delta": None,
            "ci_low": None,
            "ci_high": None,
            "p_value_two_sided": None,
            "significant": False,
            "n_resamples": n_resamples,
            "seed": seed,
        }
    if weights is not None and len(weights) != n:
        raise ValueError("weights must match length of baseline_values")

    b_arr = [float(v) for v in baseline_values]
    c_arr = [float(v) for v in candidate_values]
    w_arr = [float(w) for w in weights] if weights is not None else None

    def _stat(indices: Sequence[int]) -> float:
        if w_arr is not None:
            num_b = sum(w_arr[i] * b_arr[i] for i in indices)
            num_c = sum(w_arr[i] * c_arr[i] for i in indices)
            den = sum(w_arr[i] for i in indices)
            return safe_ratio(num_c - num_b, den)
        return sum(c_arr[i] - b_arr[i] for i in indices) / len(indices)

    observed = _stat(range(n))
    rng = random.Random(seed)
    deltas: list[float] = []
    for _ in range(n_resamples):
        sample_idx = [rng.randrange(n) for _ in range(n)]
        deltas.append(_stat(sample_idx))
    deltas.sort()

    alpha = 1.0 - ci
    lo_pct = (alpha / 2.0) * 100.0
    hi_pct = (1.0 - alpha / 2.0) * 100.0
    ci_low = percentile(deltas, lo_pct)
    ci_high = percentile(deltas, hi_pct)
    assert ci_low is not None and ci_high is not None

    ge_zero = sum(1 for d in deltas if d >= 0.0) / n_resamples
    le_zero = sum(1 for d in deltas if d <= 0.0) / n_resamples
    p_two_sided = min(1.0, 2.0 * min(ge_zero, le_zero))
    significant = (ci_low > 0.0) or (ci_high < 0.0)

    return {
        "n_pairs": n,
        "delta": observed,
        "ci_low": ci_low,
        "ci_high": ci_high,
        "p_value_two_sided": p_two_sided,
        "significant": significant,
        "n_resamples": n_resamples,
        "seed": seed,
    }


# --- Metric 10: Billing Extraction & Arm Aggregation ---


def extract_billing_costs(billing: Any) -> dict[str, float]:
    """Extract total, ASR, and polish CNY costs from backend final_result.billing."""
    if not isinstance(billing, Mapping):
        return {"total_cost_cny": 0.0, "asr_cost_cny": 0.0, "polish_cost_cny": 0.0}
    total = float(billing.get("total_cost_cny") or 0.0)
    asr_obj = billing.get("asr")
    polish_obj = billing.get("polish")
    asr = float(asr_obj.get("cost_cny") or 0.0) if isinstance(asr_obj, Mapping) else 0.0
    polish = float(polish_obj.get("cost_cny") or 0.0) if isinstance(polish_obj, Mapping) else 0.0
    if total == 0.0 and (asr > 0.0 or polish > 0.0):
        total = asr + polish
    return {
        "total_cost_cny": total,
        "asr_cost_cny": asr,
        "polish_cost_cny": polish,
    }


def _infer_duration_bucket(row: Mapping[str, Any]) -> str:
    bucket = str(row.get("bucket") or "").strip()
    if bucket:
        return bucket
    dur = row.get("duration_s")
    if dur is None:
        return "unknown"
    d = float(dur)
    if d < 10.0:
        return "L1"
    if d < 35.0:
        return "L2"
    return "L3"


def aggregate_arm_results(arm_name: str, rows: Sequence[Mapping[str, Any]]) -> dict[str, Any]:
    """Aggregate all 10+ metrics across an arm's evaluated utterances."""
    ok = [r for r in rows if r.get("status", "success") == "success"]
    failed = [r for r in rows if r.get("status") == "failed"]

    pos = [r for r in ok if not r["metrics"]["is_negative_control"]]
    neg = [r for r in ok if r["metrics"]["is_negative_control"]]

    norm_edits = sum(int(r["metrics"]["norm_edits"]) for r in pos)
    norm_ref_chars = sum(int(r["metrics"]["norm_ref_chars"]) for r in pos)
    subs = sum(int(r["metrics"]["subs"]) for r in pos)
    dels = sum(int(r["metrics"]["dels"]) for r in pos)
    ins = sum(int(r["metrics"]["ins"]) for r in pos)

    en_edits = sum(int(r["metrics"]["en_edits"]) for r in pos)
    en_ref_words = sum(int(r["metrics"]["en_ref_words"]) for r in pos)
    en_subs = sum(int(r["metrics"]["en_sub_count"]) for r in pos)
    vuc_count = sum(int(r["metrics"]["vuc_count"]) for r in pos)

    vad_drops = sum(1 for r in pos if r["metrics"]["vad_drop"])
    head_truncs = sum(1 for r in pos if r["metrics"]["head_truncated"])
    tail_truncs = sum(1 for r in pos if r["metrics"]["tail_truncated"])

    py_rows = [r for r in pos if r["metrics"].get("pinyin_available") is True and r["metrics"].get("per_ref_syllables", 0) > 0]
    if py_rows:
        py_base_edits = sum(int(r["metrics"]["per_base_edits"]) for r in py_rows)
        py_toned_edits = sum(int(r["metrics"]["per_toned_edits"]) for r in py_rows)
        py_ref_syls = sum(int(r["metrics"]["per_ref_syllables"]) for r in py_rows)
        per_base = safe_ratio(py_base_edits, py_ref_syls)
        per_toned = safe_ratio(py_toned_edits, py_ref_syls)
        tone_gap = per_toned - per_base
        pinyin_available: bool | None = True
    else:
        any_unavail = any(r["metrics"].get("pinyin_available") is False for r in pos)
        pinyin_available = False if any_unavail else None
        per_base = None
        per_toned = None
        tone_gap = None

    s2_rows = [r for r in pos if r["metrics"].get("has_stage1_raw")]
    if s2_rows:
        # Ref-length weighted Stage-1 CER and Stage-2 CER
        s1_num = sum(float(r["metrics"]["stage1_raw_cer"]) * int(r["metrics"]["norm_ref_chars"]) for r in s2_rows)
        s2_num = sum(float(r["metrics"]["stage2_final_cer"]) * int(r["metrics"]["norm_ref_chars"]) for r in s2_rows)
        s2_den = sum(int(r["metrics"]["norm_ref_chars"]) for r in s2_rows)
        stage1_raw_cer = safe_ratio(s1_num, s2_den)
        stage2_final_cer = safe_ratio(s2_num, s2_den)
        stage2_recovery_gain = stage1_raw_cer - stage2_final_cer
        stage2_regression_rate = sum(1 for r in s2_rows if r["metrics"]["stage2_regression"]) / len(s2_rows)
        stage2_fabrication_count = sum(1 for r in s2_rows if r["metrics"]["stage2_fabrication"])
        stage2_fabrication_rate = stage2_fabrication_count / len(s2_rows)
    else:
        stage1_raw_cer = None
        stage2_final_cer = None
        stage2_recovery_gain = None
        stage2_regression_rate = None
        stage2_fabrication_count = 0
        stage2_fabrication_rate = None

    clause_total = sum(int(r["metrics"]["clause_total"]) for r in pos)
    clause_dropped = sum(int(r["metrics"]["clause_dropped"]) for r in pos)
    clause_drop_rate = safe_ratio(clause_dropped, clause_total) if clause_total > 0 else None

    fa_count = sum(1 for r in neg if r["metrics"]["false_activation"])
    neg_total = len(neg)
    fa_rate = (fa_count / neg_total) if neg_total > 0 else None
    neg_duration_s = sum(
        float(r.get("duration_s") or r["metrics"].get("duration_s") or 0.0)
        for r in neg
    )
    fa_per_hour = (fa_count / (neg_duration_s / 3600.0)) if neg_duration_s > 0 else None

    latencies_all = [
        float(r["stop_to_final_ms"])
        for r in ok
        if r.get("stop_to_final_ms") is not None
    ]
    latencies_by_bucket: dict[str, list[float]] = {}
    for r in ok:
        if r.get("stop_to_final_ms") is None:
            continue
        b = _infer_duration_bucket(r)
        latencies_by_bucket.setdefault(b, []).append(float(r["stop_to_final_ms"]))

    latency_by_bucket_summary = {
        b: {
            "count": len(vals),
            "p50_ms": percentile(vals, 50.0),
            "p95_ms": percentile(vals, 95.0),
            "mean_ms": sum(vals) / len(vals),
        }
        for b, vals in sorted(latencies_by_bucket.items())
    }

    total_cost = 0.0
    asr_cost = 0.0
    polish_cost = 0.0
    for r in ok:
        costs = extract_billing_costs(r.get("billing"))
        total_cost += costs["total_cost_cny"]
        asr_cost += costs["asr_cost_cny"]
        polish_cost += costs["polish_cost_cny"]

    return {
        "arm": arm_name,
        "sample_count": len(rows),
        "success_count": len(ok),
        "failed_count": len(failed),
        "positive_count": len(pos),
        "negative_count": neg_total,
        "norm_cer": safe_ratio(norm_edits, norm_ref_chars) if norm_ref_chars > 0 else None,
        "sub_rate": safe_ratio(subs, norm_ref_chars) if norm_ref_chars > 0 else None,
        "del_rate": safe_ratio(dels, norm_ref_chars) if norm_ref_chars > 0 else None,
        "ins_rate": safe_ratio(ins, norm_ref_chars) if norm_ref_chars > 0 else None,
        "norm_wer_en": safe_ratio(en_edits, en_ref_words) if en_ref_words > 0 else None,
        "en_ref_words": en_ref_words,
        "vad_drop_count": vad_drops,
        "vad_drop_rate": (vad_drops / len(pos)) if pos else None,
        "head_truncation_rate": (head_truncs / len(pos)) if pos else None,
        "tail_truncation_rate": (tail_truncs / len(pos)) if pos else None,
        "pinyin_available": pinyin_available,
        "per_base": per_base,
        "per_toned": per_toned,
        "tone_only_error_gap": tone_gap,
        "vuc_count": vuc_count,
        "vuc_rate": safe_ratio(vuc_count, en_ref_words) if en_ref_words > 0 else None,
        "vuc_share_of_subs": safe_ratio(vuc_count, en_subs) if en_subs > 0 else (0.0 if en_ref_words > 0 else None),
        "stage1_raw_cer": stage1_raw_cer,
        "stage2_final_cer": stage2_final_cer,
        "stage2_recovery_gain": stage2_recovery_gain,
        "stage2_regression_rate": stage2_regression_rate,
        "stage2_fabrication_count": stage2_fabrication_count,
        "stage2_fabrication_rate": stage2_fabrication_rate,
        "clause_total": clause_total,
        "clause_dropped": clause_dropped,
        "clause_drop_rate": clause_drop_rate,
        "fa_count": fa_count,
        "fa_rate": fa_rate,
        "fa_hr": fa_per_hour,
        "stop_to_final_ms_p50": percentile(latencies_all, 50.0),
        "stop_to_final_ms_p95": percentile(latencies_all, 95.0),
        "stop_to_final_ms_mean": (sum(latencies_all) / len(latencies_all)) if latencies_all else None,
        "latency_by_bucket": latency_by_bucket_summary,
        "billing": {
            "currency": "CNY",
            "total_cost_cny": round(total_cost, 6),
            "asr_cost_cny": round(asr_cost, 6),
            "polish_cost_cny": round(polish_cost, 6),
            "mean_cost_cny": round(total_cost / len(ok), 6) if ok else 0.0,
        },
    }


def compute_paired_arm_comparisons(
    arm_results: Mapping[str, Sequence[Mapping[str, Any]]],
    *,
    baseline_arm: str,
    n_resamples: int = 2000,
    seed: int = 42,
) -> dict[str, dict[str, Any]]:
    """Compute paired bootstrap 95% CIs for CER and EN WER against baseline_arm."""
    if baseline_arm not in arm_results:
        return {}
    base_map = {
        r["sample_id"]: r
        for r in arm_results[baseline_arm]
        if r.get("status", "success") == "success" and not r["metrics"]["is_negative_control"]
    }
    comparisons: dict[str, dict[str, Any]] = {}
    for arm_name, rows in arm_results.items():
        if arm_name == baseline_arm:
            continue
        cand_map = {
            r["sample_id"]: r
            for r in rows
            if r.get("status", "success") == "success" and not r["metrics"]["is_negative_control"]
        }
        matched = [sid for sid in base_map if sid in cand_map]
        cer_b = [float(base_map[sid]["metrics"]["norm_cer"]) for sid in matched]
        cer_c = [float(cand_map[sid]["metrics"]["norm_cer"]) for sid in matched]
        cer_w = [float(base_map[sid]["metrics"]["norm_ref_chars"]) for sid in matched]

        en_ids = [sid for sid in matched if base_map[sid]["metrics"]["en_ref_words"] > 0]
        wer_b = [float(base_map[sid]["metrics"]["en_wer"]) for sid in en_ids]
        wer_c = [float(cand_map[sid]["metrics"]["en_wer"]) for sid in en_ids]
        wer_w = [float(base_map[sid]["metrics"]["en_ref_words"]) for sid in en_ids]

        comparisons[arm_name] = {
            "baseline": baseline_arm,
            "matched_positive_samples": len(matched),
            "norm_cer_bootstrap": paired_bootstrap_ci(
                cer_b, cer_c, weights=cer_w, n_resamples=n_resamples, seed=seed
            ),
            "norm_wer_en_bootstrap": paired_bootstrap_ci(
                wer_b, wer_c, weights=wer_w, n_resamples=n_resamples, seed=seed + 1
            ),
        }
    return comparisons


# ---------------------------------------------------------------------------
# Manifest Loading & JSON-RPC Backend Client (Production-Aligned)
# ---------------------------------------------------------------------------


@dataclass(frozen=True)
class WhisperClip:
    id: str
    audio: str
    reference: str
    bucket: str = "L1"
    category: str = "general"
    split: str = "dev"
    language: str = "auto"
    style: str = "unvoiced_whisper"
    duration_s: float | None = None


@dataclass(frozen=True)
class WhisperManifest:
    path: Path
    suite_id: str
    clips: tuple[WhisperClip, ...]


def load_whisper_manifest(path: str | Path) -> WhisperManifest:
    manifest_path = Path(path).expanduser().resolve()
    raw = yaml.safe_load(manifest_path.read_text(encoding="utf-8"))
    if not isinstance(raw, dict):
        raise ValueError(f"Manifest {manifest_path} must be a YAML mapping")
    raw_clips = raw.get("clips") or raw.get("samples")
    if not isinstance(raw_clips, list) or not raw_clips:
        raise ValueError(f"Manifest {manifest_path} requires a non-empty 'clips' list")

    clips: list[WhisperClip] = []
    seen: set[str] = set()
    for idx, entry in enumerate(raw_clips):
        if not isinstance(entry, dict):
            raise ValueError(f"Clip at index {idx} must be a mapping")
        cid = str(entry.get("id") or "").strip()
        if not cid or cid in seen:
            raise ValueError(f"Clip at index {idx} has missing or duplicate id: {cid!r}")
        seen.add(cid)
        audio = str(entry.get("audio") or "").strip()
        if not audio:
            raise ValueError(f"Clip {cid} is missing 'audio'")
        ref = entry.get("reference")
        if ref is None:
            ref = entry.get("reference_text", "")
        clips.append(
            WhisperClip(
                id=cid,
                audio=audio,
                reference=str(ref if ref is not None else ""),
                bucket=str(entry.get("bucket") or "L1").strip(),
                category=str(entry.get("category") or "general").strip(),
                split=str(entry.get("split") or "dev").strip(),
                language=str(entry.get("language") or "auto").strip(),
                style=str(entry.get("style") or "unvoiced_whisper").strip(),
                duration_s=float(entry["duration_s"]) if entry.get("duration_s") is not None else None,
            )
        )
    return WhisperManifest(
        path=manifest_path,
        suite_id=str(raw.get("suite_id") or manifest_path.stem),
        clips=tuple(clips),
    )


class BackendRpcError(RuntimeError):
    """Raised on JSON-RPC failure, timeout, or premature backend exit."""


class JsonRpcBackendClient:
    """Line-delimited JSON-RPC 2.0 client over stdin/stdout for vocal-more-backend."""

    def __init__(
        self,
        command: Sequence[str],
        *,
        env: Mapping[str, str] | None = None,
        cwd: Path | None = None,
    ) -> None:
        self._proc = subprocess.Popen(
            list(command),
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

        self._stdout_thread = threading.Thread(target=self._read_stdout, daemon=True)
        self._stderr_thread = threading.Thread(target=self._read_stderr, daemon=True)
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
        return "\n".join(list(self._stderr_tail)[-15:])

    def call(self, method: str, params: dict[str, Any] | None = None, *, timeout: float = 30.0) -> Any:
        if self._eof.is_set():
            raise BackendRpcError(f"Backend exited before {method!r}. {self.stderr_summary()}")
        waiter: queue.Queue[dict[str, Any] | None] = queue.Queue(maxsize=1)
        with self._write_lock:
            req_id = self._next_id
            self._next_id += 1
            with self._pending_lock:
                self._pending[req_id] = waiter
            payload = {"jsonrpc": "2.0", "id": req_id, "method": method, "params": params or {}}
            assert self._proc.stdin is not None
            try:
                self._proc.stdin.write(json.dumps(payload, ensure_ascii=False) + "\n")
                self._proc.stdin.flush()
            except OSError as exc:
                with self._pending_lock:
                    self._pending.pop(req_id, None)
                raise BackendRpcError(f"Failed writing RPC {method!r}: {exc}") from exc

        try:
            reply = waiter.get(timeout=timeout)
        except queue.Empty as exc:
            with self._pending_lock:
                self._pending.pop(req_id, None)
            raise BackendRpcError(f"RPC {method!r} timed out after {timeout:.1f}s") from exc

        if reply is None:
            raise BackendRpcError(f"Backend closed stdout during {method!r}. {self.stderr_summary()}")
        if reply.get("error") is not None:
            err = reply["error"]
            msg = err.get("message") if isinstance(err, dict) else str(err)
            raise BackendRpcError(f"RPC {method!r} failed: {msg}")
        return reply.get("result")

    def drain_events(self) -> None:
        while True:
            try:
                item = self._events.get_nowait()
            except queue.Empty:
                break
            if item is None:
                self._events.put(None)
                break

    def wait_for_final_result(self, generation: int, *, timeout: float = 90.0) -> tuple[dict[str, Any], float]:
        deadline = time.monotonic() + timeout
        while True:
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                raise BackendRpcError(f"Timed out waiting for final_result (gen={generation})")
            try:
                item = self._events.get(timeout=remaining)
            except queue.Empty as exc:
                raise BackendRpcError(f"Timed out waiting for final_result (gen={generation})") from exc
            if item is None:
                raise BackendRpcError(f"Backend exited before final_result (gen={generation}). {self.stderr_summary()}")
            frame, received_at = item
            method = frame.get("method")
            params = frame.get("params") if isinstance(frame.get("params"), dict) else {}
            event_gen = params.get("generation")
            if method == "final_result" and (event_gen is None or int(event_gen) == generation):
                return params, received_at
            if method == "error" and (event_gen is None or int(event_gen) == generation):
                raise BackendRpcError(f"Backend error (gen={generation}): {params.get('message')}")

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


def resolve_backend_bin(explicit: Path | None, *, build: bool = False, repo_root: Path = ROOT) -> Path:
    if explicit is not None:
        p = explicit.expanduser().resolve()
        if not p.is_file():
            raise FileNotFoundError(f"Backend binary not found: {p}")
        return p
    release_bin = repo_root / "rust" / "target" / "release" / "vocal-more-backend"
    debug_bin = repo_root / "rust" / "target" / "debug" / "vocal-more-backend"
    if build:
        subprocess.run(
            ["cargo", "build", "--manifest-path", str(repo_root / "rust" / "Cargo.toml"), "--bin", "vocal-more-backend"],
            check=True,
        )
        if debug_bin.is_file():
            return debug_bin
    for candidate in (release_bin, debug_bin):
        if candidate.is_file():
            return candidate
    raise FileNotFoundError("Could not locate vocal-more-backend; pass --backend-bin or --build")


def load_api_key(config_file: Path | None) -> str | None:
    env_key = os.environ.get("DASHSCOPE_API_KEY", "").strip()
    if env_key:
        return env_key
    if config_file is None:
        return None
    parsed = yaml.safe_load(config_file.expanduser().resolve().read_text(encoding="utf-8"))
    if isinstance(parsed, dict) and isinstance(parsed.get("api_key"), str) and parsed["api_key"].strip():
        return parsed["api_key"].strip()
    return None


def replay_clip_on_backend(
    client: JsonRpcBackendClient,
    clip: WhisperClip,
    arm: ArmSpec,
    *,
    pcm16_bytes: bytes,
    duration_s: float,
    pace_realtime: bool,
    chunk_interval_ms: float,
    sample_timeout_s: float,
    sleep: Callable[[float], None] = time.sleep,
) -> dict[str, Any]:
    """Stream 16 kHz PCM16 through vocal-more-backend and score the returned transcript."""
    client.drain_events()
    try:
        start_reply = client.call("start", {"source": {"kind": "stream"}}, timeout=sample_timeout_s)
        if not isinstance(start_reply, dict) or "generation" not in start_reply:
            raise BackendRpcError(f"Unexpected start reply: {start_reply!r}")
        generation = int(start_reply["generation"])

        for offset in range(0, len(pcm16_bytes), PCM_CHUNK_BYTES):
            chunk = pcm16_bytes[offset : offset + PCM_CHUNK_BYTES]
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

        finish_sent = time.perf_counter()
        client.call("finish", {}, timeout=sample_timeout_s)
        final_payload, final_received = client.wait_for_final_result(generation, timeout=sample_timeout_s)
        stop_to_final_ms = max(0.0, (final_received - finish_sent) * 1000.0)

        final_text = str(final_payload.get("text") or "")
        raw_text_val = final_payload.get("raw_text")
        raw_text = str(raw_text_val) if raw_text_val is not None else ""
        primary_hyp = raw_text if arm.score_raw_text else final_text
        billing = final_payload.get("billing")

        metrics = score_whisper_sample(
            clip.reference,
            primary_hyp,
            raw_text=(None if arm.score_raw_text or not arm.enable_polish else raw_text),
            duration_s=duration_s,
            language=clip.language,
        )
        return {
            "sample_id": clip.id,
            "arm": arm.name,
            "bucket": clip.bucket,
            "category": clip.category,
            "split": clip.split,
            "language": clip.language,
            "style": clip.style,
            "duration_s": round(duration_s, 3),
            "status": "success",
            "reference": clip.reference,
            "hypothesis": primary_hyp,
            "final_text": final_text,
            "raw_text": raw_text,
            "stop_to_final_ms": round(stop_to_final_ms, 2),
            "billing": billing,
            "audio_discontinuity": bool(final_payload.get("audio_discontinuity", False)),
            "metrics": metrics,
            "error": "",
        }
    except Exception as exc:
        try:
            client.call("cancel", {}, timeout=5.0)
        except Exception:
            pass
        return {
            "sample_id": clip.id,
            "arm": arm.name,
            "bucket": clip.bucket,
            "category": clip.category,
            "split": clip.split,
            "language": clip.language,
            "style": clip.style,
            "duration_s": round(duration_s, 3),
            "status": "failed",
            "reference": clip.reference,
            "hypothesis": "",
            "final_text": "",
            "raw_text": "",
            "stop_to_final_ms": None,
            "billing": None,
            "audio_discontinuity": False,
            "metrics": score_whisper_sample(clip.reference, "", duration_s=duration_s, language=clip.language),
            "error": f"{type(exc).__name__}: {exc}",
        }


def derive_sidecar_raw_arm(
    arm: ArmSpec,
    source_rows: Sequence[Mapping[str, Any]],
    *,
    pinyin_fn: Callable[[str], tuple[list[str], list[str]] | None] | None = None,
) -> list[dict[str, Any]]:
    """Create M7 sidecar rows by scoring source arm's raw_text without extra API calls."""
    derived: list[dict[str, Any]] = []
    for row in source_rows:
        raw_text = str(row.get("raw_text") if row.get("raw_text") is not None else row.get("hypothesis", ""))
        ref = str(row.get("reference") or "")
        dur = row.get("duration_s")
        metrics = score_whisper_sample(
            ref,
            raw_text,
            raw_text=None,
            duration_s=float(dur) if dur is not None else None,
            language=str(row.get("language") or "auto"),
            pinyin_fn=pinyin_fn,
        )
        derived.append(
            {
                **row,
                "arm": arm.name,
                "hypothesis": raw_text,
                "billing": None,
                "metrics": metrics,
            }
        )
    return derived


# ---------------------------------------------------------------------------
# Offline Re-Scoring (--score-results)
# ---------------------------------------------------------------------------


def score_offline_results(
    payload: Mapping[str, Any],
    *,
    baseline_arm: str | None = None,
    bootstrap_resamples: int = 2000,
    bootstrap_seed: int = 42,
    pinyin_fn: Callable[[str], tuple[list[str], list[str]] | None] | None = None,
) -> dict[str, Any]:
    """Re-score saved arm results offline without invoking the backend or any API."""
    raw_results = payload.get("results") or payload.get("arms")
    if not isinstance(raw_results, Mapping) or not raw_results:
        raise ValueError("Results JSON must contain a non-empty 'results' or 'arms' mapping")

    scored_results: dict[str, list[dict[str, Any]]] = {}
    summaries: dict[str, dict[str, Any]] = {}

    for arm_name, rows in raw_results.items():
        if not isinstance(rows, list):
            raise ValueError(f"Results for arm {arm_name!r} must be a list")
        rescored_rows: list[dict[str, Any]] = []
        for idx, row in enumerate(rows):
            if not isinstance(row, Mapping):
                raise ValueError(f"Row {idx} in arm {arm_name!r} must be a mapping")
            sample_id = str(row.get("sample_id") or row.get("id") or f"sample-{idx + 1}")
            ref = str(row.get("reference") if row.get("reference") is not None else row.get("reference_text", ""))
            hyp = str(row.get("hypothesis") if row.get("hypothesis") is not None else row.get("text", ""))
            raw_txt = row.get("raw_text")
            raw_str = str(raw_txt) if raw_txt is not None else None
            dur = float(row["duration_s"]) if row.get("duration_s") is not None else None
            lang = str(row.get("language") or "auto")
            status = str(row.get("status") or "success")
            metrics = score_whisper_sample(
                ref,
                hyp,
                raw_text=raw_str,
                duration_s=dur,
                language=lang,
                pinyin_fn=pinyin_fn,
            )
            rescored_rows.append(
                {
                    "sample_id": sample_id,
                    "arm": arm_name,
                    "bucket": str(row.get("bucket") or _infer_duration_bucket(row)),
                    "category": str(row.get("category") or "general"),
                    "split": str(row.get("split") or "dev"),
                    "language": lang,
                    "style": str(row.get("style") or "unvoiced_whisper"),
                    "duration_s": dur,
                    "status": status,
                    "reference": ref,
                    "hypothesis": hyp,
                    "raw_text": raw_str,
                    "stop_to_final_ms": row.get("stop_to_final_ms"),
                    "billing": row.get("billing"),
                    "error": str(row.get("error") or ""),
                    "metrics": metrics,
                }
            )
        scored_results[arm_name] = rescored_rows
        summaries[arm_name] = aggregate_arm_results(arm_name, rescored_rows)

    arm_names = list(scored_results.keys())
    base = baseline_arm if (baseline_arm and baseline_arm in scored_results) else arm_names[0]
    comparisons = compute_paired_arm_comparisons(
        scored_results,
        baseline_arm=base,
        n_resamples=bootstrap_resamples,
        seed=bootstrap_seed,
    )

    return {
        "schema_version": 1,
        "suite_id": str(payload.get("suite_id") or "offline-rescore"),
        "timestamp_utc": datetime.now(timezone.utc).isoformat(),
        "mode": "offline_rescore",
        "config": {
            **(payload.get("config") if isinstance(payload.get("config"), Mapping) else {}),
            "arms": arm_names,
            "baseline_arm": base,
            "bootstrap_resamples": bootstrap_resamples,
            "bootstrap_seed": bootstrap_seed,
        },
        "summaries": summaries,
        "paired_comparisons": comparisons,
        "results": scored_results,
    }


# ---------------------------------------------------------------------------
# Full Live / Fixture Replay Orchestrator
# ---------------------------------------------------------------------------


def evaluate_arms(
    manifest: WhisperManifest,
    arms: Sequence[ArmSpec],
    *,
    dsp_variant: str,
    native_dsp: NativeAudioDsp | None,
    client_factory: Callable[[ArmSpec, Path], JsonRpcBackendClient],
    pace_realtime: bool = True,
    chunk_interval_ms: float = 0.0,
    sample_timeout_s: float = 90.0,
    baseline_arm: str | None = None,
    bootstrap_resamples: int = 2000,
    bootstrap_seed: int = 42,
    mode: str = "live",
    sleep: Callable[[float], None] = time.sleep,
) -> dict[str, Any]:
    """Prepare offline-DSP 16 kHz PCM once per clip, then evaluate every arm."""
    prepared_pcm: dict[str, tuple[bytes, float, str]] = {}
    dsp_engines: set[str] = set()
    for clip in manifest.clips:
        audio_path = (manifest.path.parent / clip.audio).resolve()
        samples, sr, _ = load_audio_mono(audio_path)
        dur = clip.duration_s if clip.duration_s is not None else (samples.size / float(sr))
        pcm_bytes, engine = apply_offline_dsp_to_pcm16(samples, sr, dsp_variant, native_dsp=native_dsp)
        prepared_pcm[clip.id] = (pcm_bytes, dur, engine)
        dsp_engines.add(engine)

    arm_results: dict[str, list[dict[str, Any]]] = {}
    arm_summaries: dict[str, dict[str, Any]] = {}

    for arm in arms:
        # Derive sidecar M7 directly if its source arm already ran
        derived_source = next((src for src in arm.derive_from if src in arm_results), None)
        if derived_source is not None:
            rows = derive_sidecar_raw_arm(arm, arm_results[derived_source])
            arm_results[arm.name] = rows
            arm_summaries[arm.name] = aggregate_arm_results(arm.name, rows)
            continue

        with tempfile.TemporaryDirectory(prefix=f"vm-whisper-eval-{arm.name}-") as tmp_dir:
            with client_factory(arm, Path(tmp_dir)) as client:
                client.call("set_config_batch", {"updates": arm.to_config_updates()})
                rows = []
                for clip in manifest.clips:
                    pcm_bytes, dur, _ = prepared_pcm[clip.id]
                    rows.append(
                        replay_clip_on_backend(
                            client,
                            clip,
                            arm,
                            pcm16_bytes=pcm_bytes,
                            duration_s=dur,
                            pace_realtime=pace_realtime,
                            chunk_interval_ms=chunk_interval_ms,
                            sample_timeout_s=sample_timeout_s,
                            sleep=sleep,
                        )
                    )
        arm_results[arm.name] = rows
        arm_summaries[arm.name] = aggregate_arm_results(arm.name, rows)

    arm_names = [a.name for a in arms]
    base = baseline_arm if (baseline_arm and baseline_arm in arm_results) else arm_names[0]
    comparisons = compute_paired_arm_comparisons(
        arm_results,
        baseline_arm=base,
        n_resamples=bootstrap_resamples,
        seed=bootstrap_seed,
    )

    return {
        "schema_version": 1,
        "suite_id": manifest.suite_id,
        "manifest_path": str(manifest.path),
        "timestamp_utc": datetime.now(timezone.utc).isoformat(),
        "mode": mode,
        "config": {
            "arms": arm_names,
            "dsp_variant": dsp_variant,
            "dsp_engines_used": sorted(dsp_engines),
            "pace_realtime": pace_realtime,
            "chunk_interval_ms": chunk_interval_ms,
            "baseline_arm": base,
            "bootstrap_resamples": bootstrap_resamples,
            "bootstrap_seed": bootstrap_seed,
        },
        "summaries": arm_summaries,
        "paired_comparisons": comparisons,
        "results": arm_results,
    }


# ---------------------------------------------------------------------------
# Markdown Report Rendering
# ---------------------------------------------------------------------------


def _fmt_pct(val: float | None, *, signed: bool = False) -> str:
    if val is None:
        return "n/a"
    return f"{val * 100:+.2f}%" if signed else f"{val * 100:.2f}%"


def _fmt_ms(val: float | None) -> str:
    return "n/a" if val is None else f"{val:.1f}ms"


def render_markdown_report(report: Mapping[str, Any]) -> str:
    cfg = report.get("config", {})
    summaries = report.get("summaries", {})
    arm_names = list(cfg.get("arms") or summaries.keys())

    lines: list[str] = [
        f"# Whisper A/B Diagnostic Report — {report.get('suite_id', '')}",
        "",
        f"- **Timestamp (UTC)**: `{report.get('timestamp_utc', '')}`",
        (
            f"- **Mode**: `{report.get('mode', '')}` | "
            f"**DSP**: `{cfg.get('dsp_variant', 'n/a')}` | "
            f"**Pacing**: `{'realtime (40ms)' if cfg.get('pace_realtime') else 'fast'}`"
        ),
        "",
        "## Core Accuracy, S/D/I, VAD & Linguistic Diagnostics",
        "",
        (
            "| Arm | Ok/Fail | CER | S / D / I | EN WER | VUC | VAD Drop | "
            "Head/Tail Trunc | PER (Base/Tone) | CE-1 Clause Drop | Neg FA (Rate/Hr) |"
        ),
        "| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |",
    ]

    for name in arm_names:
        s = summaries[name]
        sdi = f"{_fmt_pct(s['sub_rate'])}/{_fmt_pct(s['del_rate'])}/{_fmt_pct(s['ins_rate'])}"
        trunc = f"{_fmt_pct(s['head_truncation_rate'])}/{_fmt_pct(s['tail_truncation_rate'])}"
        per = (
            f"{_fmt_pct(s['per_base'])}/{_fmt_pct(s['per_toned'])}"
            if s.get("pinyin_available")
            else "n/a"
        )
        fa_hr = f"{s['fa_hr']:.1f}/hr" if s.get("fa_hr") is not None else "n/a"
        fa = f"{_fmt_pct(s['fa_rate'])} ({fa_hr})" if s.get("negative_count", 0) > 0 else "n/a"
        lines.append(
            f"| `{name}` | {s['success_count']}/{s['failed_count']} | "
            f"{_fmt_pct(s['norm_cer'])} | {sdi} | {_fmt_pct(s['norm_wer_en'])} | "
            f"{_fmt_pct(s['vuc_rate'])} | {_fmt_pct(s['vad_drop_rate'])} | "
            f"{trunc} | {per} | {_fmt_pct(s['clause_drop_rate'])} | {fa} |"
        )

    lines.extend(
        [
            "",
            "## Stage-2 Diagnostics, Latency & Billing",
            "",
            "| Arm | S1 Raw CER | S2 Final CER | Recovery Gain | S2 Regress | S2 Fabricate | p50 / p95 Latency | Total Cost (CNY) |",
            "| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |",
        ]
    )
    for name in arm_names:
        s = summaries[name]
        bill = s.get("billing", {})
        lat = f"{_fmt_ms(s['stop_to_final_ms_p50'])} / {_fmt_ms(s['stop_to_final_ms_p95'])}"
        lines.append(
            f"| `{name}` | {_fmt_pct(s['stage1_raw_cer'])} | {_fmt_pct(s['stage2_final_cer'])} | "
            f"{_fmt_pct(s['stage2_recovery_gain'], signed=True)} | "
            f"{_fmt_pct(s['stage2_regression_rate'])} | "
            f"{_fmt_pct(s['stage2_fabrication_rate'])} ({s['stage2_fabrication_count']}) | "
            f"{lat} | ¥{float(bill.get('total_cost_cny') or 0.0):.5f} |"
        )

    comparisons = report.get("paired_comparisons") or {}
    if comparisons:
        base = cfg.get("baseline_arm", "M1")
        lines.extend(
            [
                "",
                f"## Paired Bootstrap 95% CI vs `{base}`",
                "",
                "| Arm | Matched | Δ CER [95% CI] | p-value | Sig? | Δ EN WER [95% CI] |",
                "| --- | ---: | ---: | ---: | :---: | ---: |",
            ]
        )
        for name, comp in comparisons.items():
            cb = comp["norm_cer_bootstrap"]
            wb = comp["norm_wer_en_bootstrap"]
            cer_str = (
                f"{_fmt_pct(cb['delta'], signed=True)} "
                f"[{_fmt_pct(cb['ci_low'], signed=True)}, {_fmt_pct(cb['ci_high'], signed=True)}]"
                if cb["delta"] is not None
                else "n/a"
            )
            wer_str = (
                f"{_fmt_pct(wb['delta'], signed=True)} "
                f"[{_fmt_pct(wb['ci_low'], signed=True)}, {_fmt_pct(wb['ci_high'], signed=True)}]"
                if wb["delta"] is not None
                else "n/a"
            )
            pval = f"{cb['p_value_two_sided']:.4f}" if cb["p_value_two_sided"] is not None else "n/a"
            sig = "YES" if cb["significant"] else "no"
            lines.append(
                f"| `{name}` | {comp['matched_positive_samples']} | {cer_str} | {pval} | {sig} | {wer_str} |"
            )

    lines.append("")
    return "\n".join(lines)


def write_report_files(report: Mapping[str, Any], output_dir: Path) -> tuple[Path, Path]:
    output_dir.mkdir(parents=True, exist_ok=True)
    json_path = output_dir / "report.json"
    md_path = output_dir / "report.md"

    json_tmp = json_path.with_suffix(".json.tmp")
    json_tmp.write_text(json.dumps(report, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
    json_tmp.replace(json_path)

    md_tmp = md_path.with_suffix(".md.tmp")
    md_tmp.write_text(render_markdown_report(report), encoding="utf-8")
    md_tmp.replace(md_path)
    return json_path, md_path


# ---------------------------------------------------------------------------
# CLI
# ---------------------------------------------------------------------------


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--manifest", type=Path, default=None, help="Path to whisper corpus manifest.yaml")
    parser.add_argument(
        "--score-results",
        type=Path,
        default=None,
        help="Offline re-score mode: path to saved results JSON (skips backend & API calls)",
    )
    parser.add_argument(
        "--arms",
        default=",".join(DEFAULT_ARMS),
        help=f"Comma-separated Exp 3A arms (default: {','.join(DEFAULT_ARMS)})",
    )
    parser.add_argument("--arms-config", type=Path, default=None, help="Optional custom JSON arm definitions")
    parser.add_argument("--baseline-arm", default=None, help="Baseline arm for paired bootstrap CI (default: first arm)")
    parser.add_argument(
        "--dsp",
        default="prod_whisper",
        help="Offline DSP transform (raw|prod_whisper|anti_pump|gain_18db|gain_12db|gain_24db|prod_whisper_gate)",
    )
    parser.add_argument(
        "--dsp-engine",
        choices=("auto", "native", "python"),
        default="auto",
        help="Use libvocal_more_audio.dylib (native) or exact Python fallback (default: auto)",
    )
    parser.add_argument("--native-dylib", type=Path, default=None, help="Explicit path to libvocal_more_audio.dylib")
    parser.add_argument("--backend-bin", type=Path, default=None, help="Path to vocal-more-backend binary")
    parser.add_argument("--build", action="store_true", help="Build vocal-more-backend before running")
    parser.add_argument("--fixture-http", default=None, help="Loopback fixture HTTP endpoint")
    parser.add_argument("--fixture-websocket", default=None, help="Loopback fixture WebSocket endpoint")
    parser.add_argument("--config-file", type=Path, default=None, help="Optional config YAML for DashScope api_key")
    parser.add_argument(
        "--pace-realtime",
        action=argparse.BooleanOptionalAction,
        default=True,
        help="Pace PCM chunks at authentic real-time 40ms speed (default: True; use --no-pace-realtime for fixtures)",
    )
    parser.add_argument("--chunk-interval-ms", type=float, default=0.0, help="Chunk interval when --no-pace-realtime")
    parser.add_argument("--sample-timeout-s", type=float, default=90.0)
    parser.add_argument("--split", default="", help="Optional split filter: dev or held_out")
    parser.add_argument("--only", default="", help="Optional comma-separated clip IDs to run")
    parser.add_argument("--bootstrap-resamples", type=int, default=2000)
    parser.add_argument("--bootstrap-seed", type=int, default=42)
    parser.add_argument("--output-dir", type=Path, default=None, help="Output directory for report.json and report.md")
    return parser


def main(argv: Sequence[str] | None = None) -> int:
    args = build_parser().parse_args(argv)

    if args.score_results is not None:
        raw_payload = json.loads(args.score_results.expanduser().resolve().read_text(encoding="utf-8"))
        report = score_offline_results(
            raw_payload,
            baseline_arm=args.baseline_arm,
            bootstrap_resamples=args.bootstrap_resamples,
            bootstrap_seed=args.bootstrap_seed,
        )
        if args.output_dir is not None:
            json_path, md_path = write_report_files(report, args.output_dir.expanduser().resolve())
            sys.stdout.write(render_markdown_report(report))
            sys.stdout.write(f"\nReports written to:\n- {json_path}\n- {md_path}\n")
        else:
            sys.stdout.write(render_markdown_report(report))
        return 0

    if args.manifest is None:
        raise SystemExit("Either --manifest <manifest.yaml> or --score-results <results.json> is required")

    manifest = load_whisper_manifest(args.manifest)
    clips = list(manifest.clips)
    if args.split.strip():
        clips = [c for c in clips if c.split == args.split.strip()]
    if args.only.strip():
        wanted = {s.strip() for s in args.only.split(",") if s.strip()}
        clips = [c for c in clips if c.id in wanted]
    if not clips:
        raise SystemExit("No clips matched the requested --split / --only filters")
    manifest = WhisperManifest(path=manifest.path, suite_id=manifest.suite_id, clips=tuple(clips))

    arms = parse_arms(args.arms, arms_config_path=args.arms_config)

    native_dsp: NativeAudioDsp | None = None
    if args.dsp_engine in ("auto", "native"):
        dylib_path = find_native_audio_dylib(args.native_dylib)
        if dylib_path is not None:
            native_dsp = NativeAudioDsp(dylib_path)
        elif args.dsp_engine == "native":
            raise SystemExit("Requested --dsp-engine native, but libvocal_more_audio.dylib was not found")

    is_fixture = bool(args.fixture_http or args.fixture_websocket)
    if is_fixture and not (args.fixture_http and args.fixture_websocket):
        raise SystemExit("--fixture-http and --fixture-websocket must be provided together")

    api_key: str | None = None
    if not is_fixture:
        api_key = load_api_key(args.config_file)
        if not api_key:
            raise SystemExit(
                "DASHSCOPE_API_KEY is required for live replay. Set DASHSCOPE_API_KEY, "
                "pass --config-file, or use --fixture-http/--fixture-websocket."
            )

    backend_bin = resolve_backend_bin(args.backend_bin, build=args.build)

    def client_factory(_arm: ArmSpec, data_dir: Path) -> JsonRpcBackendClient:
        cmd = [str(backend_bin), "--data-dir", str(data_dir), "--allow-test-sources"]
        if is_fixture:
            cmd.extend(["--fixture-http", args.fixture_http, "--fixture-websocket", args.fixture_websocket])
        env = dict(os.environ)
        if api_key is not None:
            env["DASHSCOPE_API_KEY"] = api_key
        return JsonRpcBackendClient(cmd, env=env)

    report = evaluate_arms(
        manifest,
        arms,
        dsp_variant=args.dsp,
        native_dsp=native_dsp,
        client_factory=client_factory,
        pace_realtime=args.pace_realtime,
        chunk_interval_ms=args.chunk_interval_ms,
        sample_timeout_s=args.sample_timeout_s,
        baseline_arm=args.baseline_arm,
        bootstrap_resamples=args.bootstrap_resamples,
        bootstrap_seed=args.bootstrap_seed,
        mode="fixture" if is_fixture else "live",
    )

    output_dir = args.output_dir
    if output_dir is None:
        stamp = datetime.now(timezone.utc).strftime("%Y%m%d-%H%M%S")
        output_dir = Path(tempfile.gettempdir()) / f"vocal-more-whisper-eval-{stamp}"

    json_path, md_path = write_report_files(report, output_dir.expanduser().resolve())
    sys.stdout.write(render_markdown_report(report))
    sys.stdout.write(f"\nReports written to:\n- {json_path}\n- {md_path}\n")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
