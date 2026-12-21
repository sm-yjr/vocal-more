#!/usr/bin/env python3
"""Phase 0 raw 48 kHz personal whisper corpus capture & acoustic diagnostics.

This toolkit enforces strict privacy guardrails:
- Refuses to write private microphone captures or manifests inside the repo.
- Creates private directories with 0700 and files with 0600 (atomic link publish).
- Refuses to overwrite existing capture outputs.

Usage examples:
    # 1. Generate default stratified prompt template
    uv run python scripts/capture_whisper_raw_corpus.py --init-prompts /tmp/whisper-prompts.yaml

    # 2. Run acoustic whisper diagnostic + offline DSP simulation on an audio file
    uv run python scripts/capture_whisper_raw_corpus.py --analyze-audio /path/to/clip.m4a

    # 3. Record raw 48 kHz mono WAV corpus interactively
    uv run python scripts/capture_whisper_raw_corpus.py capture \
        --prompts /tmp/whisper-prompts.yaml \
        --output-dir /tmp/vocal-more-whisper-corpus-01
"""

from __future__ import annotations

import argparse
from dataclasses import dataclass
import hashlib
import json
import math
import os
from pathlib import Path
import platform
import shutil
import subprocess
import sys
import tempfile
import threading
import time
from typing import Any, Callable, Mapping, Sequence
import wave

import numpy as np
import yaml


ROOT = Path(__file__).resolve().parents[1]

# Matches rust/crates/core/src/runtime.rs::SPEECH_RMS_THRESHOLD
SPEECH_RMS_THRESHOLD = 0.008
SPEECH_RMS_THRESHOLD_DBFS = 20.0 * math.log10(SPEECH_RMS_THRESHOLD)  # -41.9382 dBFS

# Matches native/audio/src/VocalMoreAudio.mm::ButterworthHighpass4
BUTTERWORTH4_Q1 = 0.541196100146197
BUTTERWORTH4_Q2 = 1.3065629648763766

# Matches native/audio/src/VocalMoreAudio.mm::LowVoiceDynamics
DRC_KNEE_START_LINEAR = 0.11220185
DRC_THRESHOLD_DB = -16.0
DRC_KNEE_WIDTH_DB = 6.0
DRC_HALF_KNEE_DB = DRC_KNEE_WIDTH_DB * 0.5
DRC_RATIO = 3.0
DRC_INV_SLOPE = (1.0 / DRC_RATIO) - 1.0
DRC_ATTACK_S = 0.005
DRC_RELEASE_S = 0.090
LIMITER_KNEE = 0.708       # -3.0 dBFS
LIMITER_CEILING = 0.944    # -0.5 dBFS
LIMITER_HEADROOM = LIMITER_CEILING - LIMITER_KNEE

TARGET_ASR_SAMPLE_RATE = 16000
DEFAULT_CAPTURE_SAMPLE_RATE = 48000


class PrivacyPathError(ValueError):
    """Raised when a private capture path violates outside-repo or overwrite rules."""


# ---------------------------------------------------------------------------
# Private file & outside-repo guardrails (aligned with capture_audio_quality_ab.py)
# ---------------------------------------------------------------------------


def ensure_outside_repo(path: Path, *, repo_root: Path = ROOT) -> Path:
    """Resolve path and raise PrivacyPathError if it lies inside the repository."""
    resolved = path.expanduser().resolve()
    resolved_root = repo_root.resolve()
    try:
        resolved.relative_to(resolved_root)
    except ValueError:
        return resolved
    raise PrivacyPathError(
        f"Refusing to store private audio/corpus files inside the repository "
        f"({resolved}); choose an outside-repo path such as /tmp/vocal-more-whisper-corpus"
    )


def _publish_private_temp(temporary: Path, destination: Path, *, kind: str) -> None:
    """Publish a 0600 temp file to destination without overwrite races."""
    try:
        os.link(temporary, destination)
    except FileExistsError:
        temporary.unlink(missing_ok=True)
        raise FileExistsError(
            f"Refusing to overwrite existing {kind}: {destination}"
        ) from None
    else:
        temporary.unlink(missing_ok=True)


def write_private_text(path: Path, content: str, *, allow_overwrite: bool = False) -> Path:
    """Atomically write UTF-8 text with 0600 permissions."""
    path.parent.mkdir(parents=True, exist_ok=True, mode=0o700)
    try:
        os.chmod(path.parent, 0o700)
    except OSError:
        pass
    temporary = path.with_name(f".{path.name}.{os.getpid()}.tmp")
    descriptor = os.open(temporary, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
    try:
        with os.fdopen(descriptor, "w", encoding="utf-8") as handle:
            handle.write(content)
        if allow_overwrite:
            os.replace(temporary, path)
            os.chmod(path, 0o600)
        else:
            _publish_private_temp(temporary, path, kind="private file")
    except BaseException:
        temporary.unlink(missing_ok=True)
        raise
    return path


def write_private_wav(
    path: Path,
    samples: np.ndarray,
    *,
    sample_rate: int = DEFAULT_CAPTURE_SAMPLE_RATE,
    bit_depth: int = 24,
) -> Path:
    """Write mono 16-bit or 24-bit PCM WAV with strict 0600 permissions and no overwrite."""
    if bit_depth not in (16, 24):
        raise ValueError(f"Unsupported bit_depth={bit_depth}; expected 16 or 24")
    clipped = np.clip(np.asarray(samples, dtype=np.float64), -1.0, 1.0)
    if bit_depth == 16:
        pcm_bytes = np.round(clipped * 32767.0).astype("<i2").tobytes()
        sampwidth = 2
    else:
        int32_vals = np.round(clipped * 8388607.0).astype("<i4")
        raw4 = int32_vals.view(np.uint8).reshape(-1, 4)
        pcm_bytes = raw4[:, :3].tobytes()
        sampwidth = 3

    path.parent.mkdir(parents=True, exist_ok=True, mode=0o700)
    try:
        os.chmod(path.parent, 0o700)
    except OSError:
        pass
    temporary = path.with_name(f".{path.name}.{os.getpid()}.tmp")
    descriptor = os.open(temporary, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
    try:
        with os.fdopen(descriptor, "wb") as raw_output:
            with wave.open(raw_output, "wb") as wav_out:
                wav_out.setnchannels(1)
                wav_out.setsampwidth(sampwidth)
                wav_out.setframerate(int(sample_rate))
                wav_out.writeframes(pcm_bytes)
        _publish_private_temp(temporary, path, kind="capture WAV")
    except BaseException:
        temporary.unlink(missing_ok=True)
        raise
    return path


def ensure_fresh_output_dir(output_dir: Path) -> None:
    """Refuse overwriting an existing non-empty or already-initialized output directory."""
    if output_dir.exists():
        if not output_dir.is_dir():
            raise FileExistsError(f"Output path exists and is not a directory: {output_dir}")
        entries = list(output_dir.iterdir())
        if entries:
            preview = ", ".join(p.name for p in entries[:3])
            raise FileExistsError(
                f"Refusing to overwrite existing output directory {output_dir} "
                f"(contains {preview}); choose a new directory"
            )


def sha256_file(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as handle:
        for chunk in iter(lambda: handle.read(65536), b""):
            digest.update(chunk)
    return digest.hexdigest()


# ---------------------------------------------------------------------------
# Stratified Prompt Template Generator
# ---------------------------------------------------------------------------


def build_default_prompts() -> dict[str, Any]:
    """Return the default Phase 0 stratified prompt template."""
    prompts: list[dict[str, Any]] = [
        # --- L1: Short Unvoiced Whisper (3-8s) ---
        {
            "id": "L1-zh-tone-01",
            "bucket": "L1",
            "category": "zh_homophone_tone",
            "split": "dev",
            "language": "zh",
            "style": "unvoiced_whisper",
            "expected_duration_s": 5.0,
            "reference": "请通知相关同事，今天下午四点前确认是买进还是卖出。",
            "notes": "Whisper without vocal-fold vibration; stresses 通知/同志 and 买/卖 tone minimal pairs.",
        },
        {
            "id": "L1-zh-tone-02",
            "bucket": "L1",
            "category": "zh_homophone_tone",
            "split": "held_out",
            "language": "zh",
            "style": "unvoiced_whisper",
            "expected_duration_s": 5.0,
            "reference": "这份期中报告要把事实依据和实施方案分开写清楚。",
            "notes": "Stresses 期中/期终 and 事实/实施 Mandarin tone pairs under unvoiced whisper.",
        },
        {
            "id": "L1-en-vuc-01",
            "bucket": "L1",
            "category": "en_voicing_pairs",
            "split": "dev",
            "language": "en",
            "style": "unvoiced_whisper",
            "expected_duration_s": 6.0,
            "reference": "Pack the back bag on time for a dime, then save the safe code near the goat.",
            "notes": "Explicit English voiced/unvoiced cognate pairs: pack/back, time/dime, save/safe, code/goat.",
        },
        {
            "id": "L1-en-vuc-02",
            "bucket": "L1",
            "category": "en_voicing_pairs",
            "split": "held_out",
            "language": "en",
            "style": "unvoiced_whisper",
            "expected_duration_s": 6.0,
            "reference": "Check the cap and gap before we zip the sip file and fan the van.",
            "notes": "Held-out English cognate pairs: cap/gap, zip/sip, fan/van.",
        },
        {
            "id": "L1-mixed-code-01",
            "bucket": "L1",
            "category": "zh_en_code_identifiers",
            "split": "dev",
            "language": "mixed",
            "style": "unvoiced_whisper",
            "expected_duration_s": 6.0,
            "reference": "帮我把 AudioQueue 的回调改成异步锁，然后跑一下 git rebase 和 pytest。",
            "notes": "Mixed Zh/En developer dictation with camelCase and CLI identifiers.",
        },
        {
            "id": "L1-mixed-code-02",
            "bucket": "L1",
            "category": "zh_en_code_identifiers",
            "split": "held_out",
            "language": "mixed",
            "style": "unvoiced_whisper",
            "expected_duration_s": 6.0,
            "reference": "在 PostgreSQL 里检查一下 latency_ms 索引，再把 useEffect 里的重试次数降到三次。",
            "notes": "Held-out mixed Zh/En identifiers.",
        },
        {
            "id": "L1-fricative-01",
            "bucket": "L1",
            "category": "soft_fricative_onset",
            "split": "dev",
            "language": "zh",
            "style": "unvoiced_whisper",
            "expected_duration_s": 5.0,
            "reference": "首先说一下声学前端的平滑处理，特别是开头轻音不要被截断。",
            "notes": "Soft voiceless fricative onset (首先说) and quiet tail to expose VAD head/tail clipping.",
        },
        {
            "id": "L1-fricative-02",
            "bucket": "L1",
            "category": "soft_fricative_onset",
            "split": "held_out",
            "language": "en",
            "style": "unvoiced_whisper",
            "expected_duration_s": 5.0,
            "reference": "Sixteen soft signals shift swiftly past the filter threshold.",
            "notes": "Soft English fricative onset and sibilant cascade.",
        },
        # --- L2: Medium Unvoiced Whisper (15-25s, 4-5 clauses — CE-1 drop stress) ---
        {
            "id": "L2-ce1-zh-01",
            "bucket": "L2",
            "category": "multi_clause_ce1_stress",
            "split": "dev",
            "language": "zh",
            "style": "unvoiced_whisper",
            "expected_duration_s": 20.0,
            "reference": (
                "今天早上我重新测了一遍低声耳语链路，发现开头两个字偶尔会被切掉，"
                "而且在说到爆破音之后后面的元音明显被压暗了，"
                "所以我们打算先录一套原始四十八千赫兹干声，"
                "再离线对比不同高通滤波和动态压缩参数对识别率的影响，"
                "最后看要不要把语音端点检测的阈值再放宽一点。"
            ),
            "notes": "5 clauses, ~20s unvoiced whisper; stresses CE-1 mid-utterance clause retention.",
        },
        {
            "id": "L2-ce1-mixed-02",
            "bucket": "L2",
            "category": "multi_clause_ce1_stress",
            "split": "held_out",
            "language": "mixed",
            "style": "unvoiced_whisper",
            "expected_duration_s": 20.0,
            "reference": (
                "关于这次发布计划，前端这边已经把悬浮胶囊的动画延迟压到了三十毫秒以内，"
                "后端这边正在验证 qwen3.8-omni-flash-realtime 的流式稳定性，"
                "不过如果用户在开放办公区用气声说话，我们还要确认润色阶段不会把漏掉的半句话自己编出来，"
                "所以明天下午先跑一轮小样本盲测，拿到数据后再决定默认模型怎么切。"
            ),
            "notes": "Held-out 4-5 clause bilingual dictation for CE-1 drop & Stage-2 fabrication stress.",
        },
        # --- L3: Long Unvoiced Whisper (40-60s, numbered list + fillers + self-correction) ---
        {
            "id": "L3-long-ce1-01",
            "bucket": "L3",
            "category": "long_list_self_correction",
            "split": "dev",
            "language": "zh",
            "style": "unvoiced_whisper",
            "expected_duration_s": 48.0,
            "reference": (
                "我整理一下这周耳语专项要验证的四件事。"
                "第一，先采集个人原始干声语料，覆盖短句、中长句和静音负样本，确保所有对比实验用同一份音频源。"
                "第二，把现在生产环境的宽带压缩和新的分频抗抽吸方案放在一起做离线对照，重点看爆破音后面有没有把清辅音一起压掉。"
                "第三，嗯，那个，测试流式识别和离线接口在长时间停顿下的表现，不对，应该是同时记录首字截断和尾字丢失的比例。"
                "第四，检查二阶段润色模型在原稿出错比较多的时候，到底是能正确纠偏，还是会擅自改写甚至编造原话里没有的内容。"
                "如果这四项指标都清楚了，我们下周一就能定下最终架构方案。"
            ),
            "notes": "40-60s unvoiced whisper with numbered list, filler ('嗯，那个'), and self-correction ('不对，应该是').",
        },
        {
            "id": "L3-long-ce1-02",
            "bucket": "L3",
            "category": "long_list_self_correction",
            "split": "held_out",
            "language": "mixed",
            "style": "unvoiced_whisper",
            "expected_duration_s": 48.0,
            "reference": (
                "给团队同步一下下个版本的三个核心改动。"
                "第一，音频前端保持零空闲唤醒，只在按键触发后才启动低延迟采集，避免常亮麦克风状态灯带来的功耗和隐私焦虑。"
                "第二，针对咖啡厅和工位场景，我们把低声模式单独拆出来评估，就是说，不只是简单拉高增益，还要确认高频清音和英文清浊辅音能被稳定保留。"
                "第三，评测脚本会统一输出字符错误率、英文词错误率、清浊音混淆率，哦不对，还要加上端到端停麦到上屏的延迟分位数和单条成本。"
                "等这批真实录音跑完七组模型对照，我们就按数据挑出性价比最高的默认组合。"
            ),
            "notes": "Held-out 40-60s long unvoiced whisper with numbered list, filler, and self-correction.",
        },
        # --- P1/P2: Normal & Quiet Voiced Preservation Controls ---
        {
            "id": "P1-normal-zh-01",
            "bucket": "P1",
            "category": "normal_voiced_control",
            "split": "dev",
            "language": "zh",
            "style": "normal_voiced",
            "expected_duration_s": 6.0,
            "reference": "请通知相关同事，今天下午四点前确认是买进还是卖出。",
            "notes": "Normal speaking volume control (matched text to L1-zh-tone-01).",
        },
        {
            "id": "P1-normal-en-02",
            "bucket": "P1",
            "category": "normal_voiced_control",
            "split": "held_out",
            "language": "en",
            "style": "normal_voiced",
            "expected_duration_s": 6.0,
            "reference": "Pack the back bag on time for a dime, then save the safe code near the goat.",
            "notes": "Normal speaking volume English control (matched text to L1-en-vuc-01).",
        },
        {
            "id": "P2-quiet-voiced-01",
            "bucket": "P2",
            "category": "quiet_voiced_control",
            "split": "dev",
            "language": "mixed",
            "style": "quiet_voiced",
            "expected_duration_s": 7.0,
            "reference": "帮我把 AudioQueue 的回调改成异步锁，然后跑一下 git rebase 和 pytest。",
            "notes": "Low-volume voiced speech (with vocal-fold vibration, NOT unvoiced whisper).",
        },
        {
            "id": "P2-quiet-voiced-02",
            "bucket": "P2",
            "category": "quiet_voiced_control",
            "split": "held_out",
            "language": "zh",
            "style": "quiet_voiced",
            "expected_duration_s": 7.0,
            "reference": "首先说一下声学前端的平滑处理，特别是开头轻音不要被截断。",
            "notes": "Held-out quiet voiced control.",
        },
        # --- N1: Ambient / Exhale / Keyboard / Coworker Negative Controls ---
        {
            "id": "N1-ambient-room-01",
            "bucket": "N1",
            "category": "ambient_silence",
            "split": "dev",
            "language": "none",
            "style": "ambient_negative",
            "expected_duration_s": 5.0,
            "reference": "",
            "notes": "Do NOT speak. Record 5s of ambient room/cafe background noise only.",
        },
        {
            "id": "N1-exhale-breath-02",
            "bucket": "N1",
            "category": "close_exhale",
            "split": "dev",
            "language": "none",
            "style": "ambient_negative",
            "expected_duration_s": 5.0,
            "reference": "",
            "notes": "Do NOT speak. Exhale softly or sigh twice near the microphone.",
        },
        {
            "id": "N1-keyboard-typing-03",
            "bucket": "N1",
            "category": "keyboard_typing",
            "split": "held_out",
            "language": "none",
            "style": "ambient_negative",
            "expected_duration_s": 5.0,
            "reference": "",
            "notes": "Do NOT speak. Type naturally on keyboard for 5s.",
        },
        {
            "id": "N1-coworker-chatter-04",
            "bucket": "N1",
            "category": "distant_coworker",
            "split": "held_out",
            "language": "none",
            "style": "ambient_negative",
            "expected_duration_s": 6.0,
            "reference": "",
            "notes": "Do NOT speak. Record distant coworker speech or cafe chatter without user speech.",
        },
    ]
    return {
        "schema_version": 1,
        "suite_id": "phase0-personal-whisper-raw-48k",
        "description": (
            "Stratified Phase 0 unvoiced whisper corpus prompt sheet "
            "(L1/L2/L3 unvoiced whisper + P1/P2 voiced controls + N1 negative controls)."
        ),
        "capture_defaults": {
            "sample_rate_hz": DEFAULT_CAPTURE_SAMPLE_RATE,
            "channels": 1,
            "bit_depth": 24,
        },
        "prompts": prompts,
    }


def write_default_prompts(out_path: Path, *, allow_inside_repo: bool = False) -> Path:
    """Write the default stratified prompt YAML to out_path."""
    target = out_path.expanduser().resolve()
    if not allow_inside_repo:
        ensure_outside_repo(target)
    payload = build_default_prompts()
    text = yaml.safe_dump(payload, allow_unicode=True, sort_keys=False)
    return write_private_text(target, text, allow_overwrite=False)


# ---------------------------------------------------------------------------
# Audio Loading (WAV + macOS afconvert / ffmpeg fallback) & Bandlimited Resample
# ---------------------------------------------------------------------------


def _read_wav_float64(path: Path) -> tuple[np.ndarray, int, int]:
    """Read PCM WAV (16-bit, 24-bit, or 32-bit) and return (mono_float64, sample_rate, orig_channels)."""
    with wave.open(str(path), "rb") as wav_in:
        channels = wav_in.getnchannels()
        sampwidth = wav_in.getsampwidth()
        sample_rate = wav_in.getframerate()
        nframes = wav_in.getnframes()
        raw = wav_in.readframes(nframes)

    if channels <= 0 or sample_rate <= 0:
        raise ValueError(f"Invalid WAV metadata in {path}: {sample_rate}Hz, {channels}ch")

    if sampwidth == 2:
        data = np.frombuffer(raw, dtype="<i2").astype(np.float64) / 32768.0
    elif sampwidth == 3:
        raw_u8 = np.frombuffer(raw, dtype=np.uint8).reshape(-1, 3)
        padded = np.zeros((raw_u8.shape[0], 4), dtype=np.uint8)
        padded[:, :3] = raw_u8
        # Sign-extend bit 23 into byte 3
        padded[:, 3] = np.where((raw_u8[:, 2] & 0x80) != 0, 0xFF, 0x00)
        data = padded.view("<i4").reshape(-1).astype(np.float64) / 8388608.0
    elif sampwidth == 4:
        data = np.frombuffer(raw, dtype="<i4").astype(np.float64) / 2147483648.0
    else:
        raise ValueError(f"Unsupported WAV sample width {sampwidth * 8}-bit in {path}")

    if channels > 1:
        usable = (data.size // channels) * channels
        data = data[:usable].reshape(-1, channels).mean(axis=1)
    return data, sample_rate, channels


def load_audio_mono(path: str | Path) -> tuple[np.ndarray, int, int]:
    """Load WAV directly or decode compressed audio (.m4a, etc.) via afconvert/ffmpeg."""
    audio_path = Path(path).expanduser().resolve()
    if not audio_path.is_file():
        raise FileNotFoundError(f"Audio file not found: {audio_path}")

    if audio_path.suffix.lower() == ".wav":
        return _read_wav_float64(audio_path)

    with tempfile.TemporaryDirectory(prefix="vm-audio-decode-") as tmp_dir:
        decoded_wav = Path(tmp_dir) / "decoded.wav"
        afconvert_bin = shutil.which("afconvert")
        ffmpeg_bin = shutil.which("ffmpeg")
        if afconvert_bin:
            cmd = [
                afconvert_bin,
                "-f",
                "WAVE",
                "-d",
                "LEI16",
                str(audio_path),
                str(decoded_wav),
            ]
        elif ffmpeg_bin:
            cmd = [
                ffmpeg_bin,
                "-y",
                "-v",
                "error",
                "-i",
                str(audio_path),
                "-c:a",
                "pcm_s16le",
                str(decoded_wav),
            ]
        else:
            raise RuntimeError(
                f"Cannot decode {audio_path.suffix} audio: neither 'afconvert' nor 'ffmpeg' was found"
            )
        proc = subprocess.run(cmd, capture_output=True, text=True)
        if proc.returncode != 0 or not decoded_wav.is_file():
            raise RuntimeError(
                f"Failed decoding {audio_path} with {cmd[0]}: {proc.stderr.strip()}"
            )
        return _read_wav_float64(decoded_wav)


def resample_bandlimited(
    samples: np.ndarray,
    src_rate: int,
    dst_rate: int,
) -> np.ndarray:
    """Pure-numpy bandlimited FFT resampler (no scipy dependency)."""
    x = np.asarray(samples, dtype=np.float64)
    if src_rate == dst_rate or x.size == 0:
        return x.copy()
    if src_rate <= 0 or dst_rate <= 0:
        raise ValueError(f"Invalid sample rates: {src_rate} -> {dst_rate}")

    dst_len = max(1, int(round(x.size * (float(dst_rate) / float(src_rate)))))
    spectrum = np.fft.rfft(x)
    dst_bins = dst_len // 2 + 1
    out_spec = np.zeros(dst_bins, dtype=np.complex128)
    copy_bins = min(spectrum.size, dst_bins)
    out_spec[:copy_bins] = spectrum[:copy_bins]
    # Preserve Nyquist bin symmetry when downsampling to even length
    if dst_len % 2 == 0 and copy_bins == dst_bins and spectrum.size > dst_bins:
        out_spec[-1] = out_spec[-1].real
    scale = float(dst_len) / float(x.size)
    resampled = np.fft.irfft(out_spec, n=dst_len) * scale
    return resampled


# ---------------------------------------------------------------------------
# Pure Python/Numpy Reference DSP (matching VocalMoreAudio.mm + D2 Anti-Pump)
# ---------------------------------------------------------------------------


def _biquad_highpass_coeffs(sample_rate: float, cutoff_hz: float, q: float) -> tuple[float, float, float, float, float]:
    clamped_hz = max(20.0, min(float(cutoff_hz), sample_rate * 0.45))
    w0 = 2.0 * math.pi * clamped_hz / sample_rate
    cos_w0 = math.cos(w0)
    sin_w0 = math.sin(w0)
    alpha = sin_w0 / (2.0 * q)
    a0 = 1.0 + alpha
    b0 = ((1.0 + cos_w0) * 0.5) / a0
    b1 = -(1.0 + cos_w0) / a0
    b2 = ((1.0 + cos_w0) * 0.5) / a0
    a1 = (-2.0 * cos_w0) / a0
    a2 = (1.0 - alpha) / a0
    return b0, b1, b2, a1, a2


def _biquad_lowpass_coeffs(sample_rate: float, cutoff_hz: float, q: float) -> tuple[float, float, float, float, float]:
    clamped_hz = max(20.0, min(float(cutoff_hz), sample_rate * 0.45))
    w0 = 2.0 * math.pi * clamped_hz / sample_rate
    cos_w0 = math.cos(w0)
    sin_w0 = math.sin(w0)
    alpha = sin_w0 / (2.0 * q)
    a0 = 1.0 + alpha
    b0 = ((1.0 - cos_w0) * 0.5) / a0
    b1 = (1.0 - cos_w0) / a0
    b2 = ((1.0 - cos_w0) * 0.5) / a0
    a1 = (-2.0 * cos_w0) / a0
    a2 = (1.0 - alpha) / a0
    return b0, b1, b2, a1, a2


def _apply_biquad_df2t(
    samples: np.ndarray,
    b0: float,
    b1: float,
    b2: float,
    a1: float,
    a2: float,
) -> np.ndarray:
    """Exact Direct Form II Transposed biquad matching VocalMoreAudio.mm."""
    out = np.empty(samples.size, dtype=np.float64)
    z1 = 0.0
    z2 = 0.0
    src = samples.tolist()
    dst = [0.0] * len(src)
    for idx, x in enumerate(src):
        y = b0 * x + z1
        z1 = b1 * x - a1 * y + z2
        z2 = b2 * x - a2 * y
        dst[idx] = y
    out[:] = dst
    return out


def butterworth_highpass_4(
    samples: np.ndarray,
    sample_rate: float,
    cutoff_hz: float,
) -> np.ndarray:
    """4th-order Butterworth high-pass (-24 dB/oct) matching VocalMoreAudio.mm."""
    x = np.asarray(samples, dtype=np.float64)
    if x.size == 0 or cutoff_hz <= 0.0:
        return x.copy()
    c1 = _biquad_highpass_coeffs(sample_rate, cutoff_hz, BUTTERWORTH4_Q1)
    c2 = _biquad_highpass_coeffs(sample_rate, cutoff_hz, BUTTERWORTH4_Q2)
    y1 = _apply_biquad_df2t(x, *c1)
    return _apply_biquad_df2t(y1, *c2)


def butterworth_lowpass_2(
    samples: np.ndarray,
    sample_rate: float,
    cutoff_hz: float,
) -> np.ndarray:
    """2nd-order Butterworth low-pass (Q = 1/sqrt(2)) for split-band crossover."""
    x = np.asarray(samples, dtype=np.float64)
    if x.size == 0:
        return x.copy()
    c = _biquad_lowpass_coeffs(sample_rate, cutoff_hz, math.sqrt(0.5))
    return _apply_biquad_df2t(x, *c)


def apply_low_voice_dynamics(
    samples: np.ndarray,
    sample_rate: float,
    *,
    attack_s: float = DRC_ATTACK_S,
    release_s: float = DRC_RELEASE_S,
    threshold_db: float = DRC_THRESHOLD_DB,
    knee_width_db: float = DRC_KNEE_WIDTH_DB,
    ratio: float = DRC_RATIO,
    limiter_knee: float = LIMITER_KNEE,
    limiter_ceiling: float = LIMITER_CEILING,
    apply_limiter: bool = True,
) -> tuple[np.ndarray, np.ndarray]:
    """Exact port of VocalMoreAudio.mm::LowVoiceDynamics; returns (output, gain_trace)."""
    x = np.asarray(samples, dtype=np.float64)
    if x.size == 0:
        return x.copy(), np.ones(0, dtype=np.float64)

    rate = max(8000.0, float(sample_rate))
    attack = math.exp(-1.0 / (attack_s * rate))
    release = math.exp(-1.0 / (release_s * rate))
    one_minus_attack = 1.0 - attack
    one_minus_release = 1.0 - release

    half_knee = knee_width_db * 0.5
    knee_start_linear = math.pow(10.0, (threshold_db - half_knee) / 20.0)
    inv_slope = (1.0 / ratio) - 1.0
    two_knee = 2.0 * knee_width_db
    db_to_ln = 0.11512925464970229
    headroom = limiter_ceiling - limiter_knee

    env = 0.0
    src = x.tolist()
    dst = [0.0] * len(src)
    gains = [1.0] * len(src)
    log10 = math.log10
    exp = math.exp
    tanh = math.tanh
    isfinite = math.isfinite

    for idx, sample in enumerate(src):
        if not isfinite(sample):
            sample = 0.0
        level = sample if sample >= 0.0 else -sample
        if level > env:
            env = attack * env + one_minus_attack * level
        else:
            env = release * env + one_minus_release * level

        g = 1.0
        if env > knee_start_linear:
            env_db = 20.0 * log10(env)
            over_db = env_db - threshold_db
            if over_db >= half_knee:
                gain_db = inv_slope * over_db
            elif over_db > -half_knee:
                delta = over_db + half_knee
                gain_db = inv_slope * (delta * delta) / two_knee
            else:
                gain_db = 0.0
            if gain_db < 0.0:
                g = exp(gain_db * db_to_ln)
                sample *= g

        if apply_limiter:
            abs_s = sample if sample >= 0.0 else -sample
            if abs_s > limiter_knee:
                excess = (abs_s - limiter_knee) / headroom
                limited = limiter_knee + headroom * tanh(excess)
                sample = limited if sample >= 0.0 else -limited

        dst[idx] = sample
        gains[idx] = g

    return np.asarray(dst, dtype=np.float64), np.asarray(gains, dtype=np.float64)


def apply_noise_gate_expander(
    samples: np.ndarray,
    sample_rate: float,
    *,
    threshold_db: float = -38.0,
) -> np.ndarray:
    """Exact port of VocalMoreAudio.mm::NoiseGateExpander."""
    x = np.asarray(samples, dtype=np.float64)
    if x.size == 0:
        return x.copy()
    threshold_db = max(-65.0, min(-15.0, float(threshold_db)))
    rate = max(8000.0, float(sample_rate))
    env_attack = math.exp(-1.0 / (0.003 * rate))
    env_release = math.exp(-1.0 / (0.045 * rate))
    gain_attack = math.exp(-1.0 / (0.003 * rate))
    gain_release = math.exp(-1.0 / (0.140 * rate))
    hold_samples = int(round(0.160 * rate))

    ratio = 4.0
    exp_slope = ratio - 1.0
    knee_width = 6.0
    half_knee = 3.0
    floor_db = -24.0
    floor_linear = 0.063095734
    hysteresis_db = 2.0
    db_to_ln = 0.11512925464970229

    env = 0.0
    g = floor_linear
    hold = 0
    src = x.tolist()
    dst = [0.0] * len(src)
    log10 = math.log10
    exp = math.exp
    isfinite = math.isfinite

    for idx, sample in enumerate(src):
        if not isfinite(sample):
            sample = 0.0
        level = sample if sample >= 0.0 else -sample
        env_coeff = env_attack if level > env else env_release
        env = env_coeff * env + (1.0 - env_coeff) * level
        env_db = 20.0 * log10(env) if env > 1.0e-7 else -140.0

        target_gain = 1.0
        if env_db >= threshold_db or (hold > 0 and env_db >= threshold_db - hysteresis_db):
            hold = hold_samples
        elif hold > 0:
            hold -= 1
        else:
            under_db = threshold_db - env_db
            if under_db > -half_knee:
                if under_db >= half_knee:
                    gain_db = -exp_slope * under_db
                else:
                    delta = under_db + half_knee
                    gain_db = -exp_slope * (delta * delta) / (2.0 * knee_width)
                if gain_db < floor_db:
                    gain_db = floor_db
                target_gain = max(floor_linear, exp(gain_db * db_to_ln))

        gain_coeff = gain_attack if target_gain > g else gain_release
        g = gain_coeff * g + (1.0 - gain_coeff) * target_gain
        dst[idx] = sample * g

    return np.asarray(dst, dtype=np.float64)


def apply_tanh_ceiling_limiter(
    samples: np.ndarray,
    *,
    knee: float = LIMITER_KNEE,
    ceiling: float = LIMITER_CEILING,
) -> np.ndarray:
    """Vectorized thresholded tanh soft ceiling limiter."""
    x = np.asarray(samples, dtype=np.float64)
    abs_x = np.abs(x)
    headroom = max(1e-6, ceiling - knee)
    excess = np.maximum(0.0, abs_x - knee) / headroom
    limited = np.where(abs_x > knee, knee + headroom * np.tanh(excess), abs_x)
    return np.copysign(limited, x)


def quantize_pcm16(samples: np.ndarray) -> tuple[np.ndarray, bytes]:
    """Clip to [-1, 1], quantize to int16 PCM, return (float64_quantized, pcm_bytes)."""
    clipped = np.clip(np.asarray(samples, dtype=np.float64), -1.0, 1.0)
    int16 = np.trunc(clipped * 32767.0).astype("<i2")
    return int16.astype(np.float64) / 32768.0, int16.tobytes()


@dataclass(frozen=True)
class DspSimulationOutput:
    name: str
    samples: np.ndarray          # float64 quantized 16 kHz output
    pcm16_bytes: bytes
    highband_gain_trace: np.ndarray  # gain trace applied to >400 Hz speech band (for ducking measurement)


def simulate_dsp_variant(
    samples_16k: np.ndarray,
    variant: str,
    *,
    sample_rate: int = TARGET_ASR_SAMPLE_RATE,
) -> DspSimulationOutput:
    """Run offline DSP pipeline on 16 kHz mono float64 waveform."""
    x = np.asarray(samples_16k, dtype=np.float64)
    n = x.size

    if variant in ("D0_raw_16k", "raw"):
        q, pcm = quantize_pcm16(x)
        return DspSimulationOutput(variant, q, pcm, np.ones(n, dtype=np.float64))

    if variant in ("D1_prod_whisper", "prod_whisper"):
        hp = butterworth_highpass_4(x, sample_rate, 220.0)
        gained = hp * 8.0
        dyn, gain_trace = apply_low_voice_dynamics(gained, sample_rate)
        q, pcm = quantize_pcm16(dyn)
        return DspSimulationOutput(variant, q, pcm, gain_trace)

    if variant in ("D2_anti_pump_whisper", "anti_pump"):
        hp = butterworth_highpass_4(x, sample_rate, 220.0)
        gained = hp * 8.0
        # Complementary 400 Hz split-band crossover: isolates sub-400 Hz plosive thumps
        # from >400 Hz unvoiced whisper consonants/formants so plosives never pump speech.
        low_band = butterworth_lowpass_2(gained, sample_rate, 400.0)
        high_band = gained - low_band
        low_tamed, _ = apply_low_voice_dynamics(
            low_band,
            sample_rate,
            attack_s=0.001,
            release_s=0.025,
            threshold_db=-18.0,
            knee_width_db=6.0,
            ratio=4.0,
            apply_limiter=False,
        )
        high_tamed, high_gain_trace = apply_low_voice_dynamics(
            high_band,
            sample_rate,
            attack_s=0.003,
            release_s=0.020,
            threshold_db=-10.0,
            knee_width_db=6.0,
            ratio=2.0,
            apply_limiter=False,
        )
        recombined = apply_tanh_ceiling_limiter(
            low_tamed + high_tamed,
            knee=0.75,
            ceiling=0.95,
        )
        q, pcm = quantize_pcm16(recombined)
        return DspSimulationOutput(variant, q, pcm, high_gain_trace)

    if variant == "gain_18db":
        hp = butterworth_highpass_4(x, sample_rate, 220.0)
        gained = hp * 8.0
        limited = apply_tanh_ceiling_limiter(gained)
        q, pcm = quantize_pcm16(limited)
        return DspSimulationOutput(variant, q, pcm, np.ones(n, dtype=np.float64))

    if variant == "gain_12db":
        hp = butterworth_highpass_4(x, sample_rate, 200.0)
        gained = hp * 4.0
        dyn, gain_trace = apply_low_voice_dynamics(gained, sample_rate)
        q, pcm = quantize_pcm16(dyn)
        return DspSimulationOutput(variant, q, pcm, gain_trace)

    if variant == "gain_24db":
        hp = butterworth_highpass_4(x, sample_rate, 220.0)
        gained = hp * 16.0
        low_band = butterworth_lowpass_2(gained, sample_rate, 400.0)
        high_band = gained - low_band
        low_tamed, _ = apply_low_voice_dynamics(
            low_band,
            sample_rate,
            attack_s=0.001,
            release_s=0.025,
            threshold_db=-18.0,
            ratio=4.0,
            apply_limiter=False,
        )
        high_tamed, high_gain_trace = apply_low_voice_dynamics(
            high_band,
            sample_rate,
            attack_s=0.003,
            release_s=0.020,
            threshold_db=-10.0,
            ratio=2.0,
            apply_limiter=False,
        )
        recombined = apply_tanh_ceiling_limiter(low_tamed + high_tamed, knee=0.75, ceiling=0.95)
        q, pcm = quantize_pcm16(recombined)
        return DspSimulationOutput(variant, q, pcm, high_gain_trace)

    if variant == "prod_whisper_gate":
        hp = butterworth_highpass_4(x, sample_rate, 220.0)
        gained = hp * 8.0
        gated = apply_noise_gate_expander(gained, sample_rate, threshold_db=-38.0)
        dyn, gain_trace = apply_low_voice_dynamics(gated, sample_rate)
        q, pcm = quantize_pcm16(dyn)
        return DspSimulationOutput(variant, q, pcm, gain_trace)

    raise ValueError(
        f"Unknown DSP variant {variant!r}; expected one of: "
        "D0_raw_16k, D1_prod_whisper, D2_anti_pump_whisper, raw, prod_whisper, "
        "anti_pump, gain_18db, gain_12db, gain_24db, prod_whisper_gate"
    )


# ---------------------------------------------------------------------------
# Acoustic Whisper 体检 Report
# ---------------------------------------------------------------------------


def _dbfs(linear: float, *, floor_db: float = -120.0) -> float:
    if linear <= 0.0 or not math.isfinite(linear):
        return floor_db
    return max(floor_db, 20.0 * math.log10(linear))


def _frame_matrix(samples: np.ndarray, frame_len: int, hop_len: int) -> np.ndarray:
    """Slice 1D signal into 2D overlapping frames [num_frames, frame_len]."""
    x = np.asarray(samples, dtype=np.float64)
    if x.size == 0:
        return np.zeros((0, frame_len), dtype=np.float64)
    if x.size < frame_len:
        padded = np.zeros(frame_len, dtype=np.float64)
        padded[: x.size] = x
        return padded.reshape(1, frame_len)
    n_frames = 1 + (x.size - frame_len) // hop_len
    strides = (x.strides[0] * hop_len, x.strides[0])
    return np.lib.stride_tricks.as_strided(x, shape=(n_frames, frame_len), strides=strides).copy()


def estimate_voicing_and_zcr(
    samples: np.ndarray,
    sample_rate: int,
    *,
    frame_ms: float = 30.0,
    hop_ms: float = 10.0,
    min_f0_hz: float = 80.0,
    max_f0_hz: float = 400.0,
    voicing_ac_threshold: float = 0.55,
) -> dict[str, Any]:
    """Pure-numpy unbiased normalized autocorrelation voicing-ratio & active-frame ZCR.

    Applies a gentle 100 Hz high-pass before periodicity estimation so sub-100 Hz
    HVAC/cafe rumble cannot masquerade as vocal-fold fundamental periodicity while
    preserving genuine voice F0 harmonics.
    """
    x = np.asarray(samples, dtype=np.float64)
    frame_len = max(32, int(round(sample_rate * frame_ms / 1000.0)))
    hop_len = max(16, int(round(sample_rate * hop_ms / 1000.0)))

    # Remove sub-100 Hz rumble for periodicity/ZCR while keeping voice F0 & harmonics
    x_clean = butterworth_highpass_4(x, float(sample_rate), 100.0) if x.size > 0 else x
    frames = _frame_matrix(x_clean, frame_len, hop_len)
    if frames.shape[0] == 0:
        return {
            "active_frame_count": 0,
            "total_frame_count": 0,
            "active_frame_ratio": 0.0,
            "active_frame_zcr": 0.0,
            "voiced_frame_ratio": 0.0,
            "mean_active_periodicity": 0.0,
            "p90_active_periodicity": 0.0,
            "high_to_low_spectral_ratio_db": 0.0,
        }

    # DC remove per frame
    frames = frames - frames.mean(axis=1, keepdims=True)
    frame_rms = np.sqrt(np.mean(frames * frames, axis=1))
    frame_db = np.where(frame_rms > 1e-9, 20.0 * np.log10(np.maximum(frame_rms, 1e-9)), -120.0)

    # Adaptive active-frame threshold: speech frames above quiet floor, while
    # never excluding continuous/tightly-trimmed speech clips with no long silence.
    noise_floor_db = float(np.percentile(frame_db, 15))
    peak_frame_db = float(np.percentile(frame_db, 98))
    if (peak_frame_db - noise_floor_db) > 12.0:
        active_thresh_db = max(noise_floor_db + 6.0, peak_frame_db - 26.0, -68.0)
    else:
        active_thresh_db = max(peak_frame_db - 20.0, -68.0)
    active_mask = (frame_db >= active_thresh_db) & (frame_rms > 1e-5)

    active_frames = frames[active_mask]
    total_count = int(frames.shape[0])
    active_count = int(active_frames.shape[0])
    if active_count == 0:
        return {
            "active_frame_count": 0,
            "total_frame_count": total_count,
            "active_frame_ratio": 0.0,
            "active_frame_zcr": 0.0,
            "voiced_frame_ratio": 0.0,
            "mean_active_periodicity": 0.0,
            "p90_active_periodicity": 0.0,
            "high_to_low_spectral_ratio_db": 0.0,
        }

    # Zero-crossing rate on active frames
    signs = np.signbit(active_frames)
    zcr_per_frame = np.mean(signs[:, 1:] != signs[:, :-1], axis=1)
    active_zcr = float(np.mean(zcr_per_frame))

    # Exact segment-energy-normalized autocorrelation via FFT + prefix cumulative energies:
    # norm_ac[lag] = sum(x[:-lag] * x[lag:]) / sqrt(sum(x[:-lag]^2) * sum(x[lag:]^2))
    nfft = 1 << int(math.ceil(math.log2(2 * frame_len)))
    spec_rect = np.fft.rfft(active_frames, n=nfft, axis=1)
    ac = np.fft.irfft((spec_rect.real ** 2) + (spec_rect.imag ** 2), n=nfft, axis=1)

    lag_min = max(2, int(math.floor(sample_rate / max_f0_hz)))
    lag_max = min(frame_len - 2, int(math.ceil(sample_rate / min_f0_hz)))
    if lag_max > lag_min:
        sq = active_frames * active_frames
        cumsum = np.concatenate(
            [np.zeros((active_count, 1), dtype=np.float64), np.cumsum(sq, axis=1)],
            axis=1,
        )
        total_e = cumsum[:, -1:]
        lags = np.arange(lag_min, lag_max + 1)
        e_left = cumsum[:, frame_len - lags]
        e_right = total_e - cumsum[:, lags]
        denom = np.sqrt(np.maximum(e_left * e_right, 1e-24))
        norm_ac = np.clip(ac[:, lags] / denom, -1.0, 1.0)
        peak_ac = np.max(norm_ac, axis=1)
    else:
        peak_ac = np.zeros(active_count, dtype=np.float64)

    # Spectral energy ratio: high (>1000 Hz) vs low (100-500 Hz) on Hann-windowed active frames
    window = np.hanning(frame_len)
    spec_win = np.fft.rfft(active_frames * window[None, :], n=nfft, axis=1)
    power_win = (spec_win.real ** 2) + (spec_win.imag ** 2)
    freqs = np.fft.rfftfreq(nfft, d=1.0 / sample_rate)
    low_mask = (freqs >= 100.0) & (freqs <= 500.0)
    high_mask = (freqs >= 1000.0) & (freqs <= min(7500.0, sample_rate * 0.48))
    low_energy = np.sum(power_win[:, low_mask], axis=1) + 1e-12
    high_energy = np.sum(power_win[:, high_mask], axis=1) + 1e-12
    hl_ratio_db = float(np.mean(10.0 * np.log10(high_energy / low_energy)))

    voiced_mask = peak_ac >= voicing_ac_threshold
    voiced_ratio = float(np.mean(voiced_mask))

    return {
        "active_frame_count": active_count,
        "total_frame_count": total_count,
        "active_frame_ratio": active_count / total_count,
        "active_frame_zcr": active_zcr,
        "voiced_frame_ratio": voiced_ratio,
        "mean_active_periodicity": float(np.mean(peak_ac)),
        "p90_active_periodicity": float(np.percentile(peak_ac, 90)),
        "high_to_low_spectral_ratio_db": hl_ratio_db,
    }


def _measure_post_transient_ducking(
    raw_16k: np.ndarray,
    sim: DspSimulationOutput,
    *,
    sample_rate: int = TARGET_ASR_SAMPLE_RATE,
) -> dict[str, float]:
    """Measure gain-reduction ducking lingering 20-80 ms after transient peaks.

    In broadband DRC (`D1_prod_whisper`, release=90ms), a loud plosive burst or
    brief peak pulls down the >400 Hz speech band for 20-80 ms after the burst.
    In split-band anti-pump (`D2_anti_pump_whisper`), sub-400 Hz plosives are
    isolated and high-band release is 20ms, drastically reducing ducking.
    """
    n = raw_16k.size
    if n < int(0.1 * sample_rate):
        return {
            "transient_event_count": 0.0,
            "post_transient_ducking_db": 0.0,
            "mean_highband_gr_db": 0.0,
            "max_highband_gr_db": 0.0,
        }

    # Reference transient envelope on HPF(220Hz) + 8x signal so D1 and D2 share exact event locations
    hp_gained = butterworth_highpass_4(raw_16k, sample_rate, 220.0) * 8.0
    win_10ms = max(1, int(round(0.010 * sample_rate)))
    n_blocks = n // win_10ms
    if n_blocks < 10:
        return {
            "transient_event_count": 0.0,
            "post_transient_ducking_db": 0.0,
            "mean_highband_gr_db": 0.0,
            "max_highband_gr_db": 0.0,
        }

    block_peaks = np.max(np.abs(hp_gained[: n_blocks * win_10ms].reshape(n_blocks, win_10ms)), axis=1)
    # Identify local transient peaks that exceed DRC threshold (-16 dBFS -> 0.1585)
    # and stand above their trailing neighborhood
    thresh = max(0.18, float(np.percentile(block_peaks, 85)))
    peak_indices: list[int] = []
    idx = 0
    while idx < n_blocks - 8:
        if block_peaks[idx] >= thresh:
            # Find local peak within next 30 ms
            local_end = min(n_blocks - 8, idx + 3)
            best = idx + int(np.argmax(block_peaks[idx : local_end + 1]))
            peak_indices.append(best)
            idx = best + 8  # refractory 80 ms
        else:
            idx += 1

    gr_db_trace = -20.0 * np.log10(np.maximum(sim.highband_gain_trace, 1e-6))
    mean_gr_db = float(np.mean(gr_db_trace))
    max_gr_db = float(np.max(gr_db_trace))

    if not peak_indices:
        return {
            "transient_event_count": 0.0,
            "post_transient_ducking_db": 0.0,
            "mean_highband_gr_db": mean_gr_db,
            "max_highband_gr_db": max_gr_db,
        }

    post_start_off = int(round(0.020 * sample_rate))
    post_end_off = int(round(0.080 * sample_rate))
    ducking_samples: list[float] = []
    for blk in peak_indices:
        center = blk * win_10ms + (win_10ms // 2)
        start = min(n, center + post_start_off)
        end = min(n, center + post_end_off)
        if end > start:
            ducking_samples.append(float(np.mean(gr_db_trace[start:end])))

    return {
        "transient_event_count": float(len(peak_indices)),
        "post_transient_ducking_db": float(np.mean(ducking_samples)) if ducking_samples else 0.0,
        "mean_highband_gr_db": mean_gr_db,
        "max_highband_gr_db": max_gr_db,
    }


def _summarize_dsp_output(
    raw_16k: np.ndarray,
    sim: DspSimulationOutput,
    *,
    sample_rate: int = TARGET_ASR_SAMPLE_RATE,
) -> dict[str, Any]:
    y = sim.samples
    overall_rms = float(np.sqrt(np.mean(y * y))) if y.size else 0.0
    peak = float(np.max(np.abs(y))) if y.size else 0.0
    frame_len = int(round(0.020 * sample_rate))
    frames = _frame_matrix(y, frame_len, frame_len)
    frame_rms = np.sqrt(np.mean(frames * frames, axis=1)) if frames.shape[0] else np.zeros(1)
    frame_db = np.where(frame_rms > 1e-9, 20.0 * np.log10(np.maximum(frame_rms, 1e-9)), -120.0)
    pct_below_thresh = float(np.mean(frame_rms < SPEECH_RMS_THRESHOLD) * 100.0)
    clipping_pct = float(np.mean(np.abs(y) >= (32766.0 / 32768.0)) * 100.0) if y.size else 0.0
    ducking = _measure_post_transient_ducking(raw_16k, sim, sample_rate=sample_rate)

    return {
        "variant": sim.name,
        "overall_rms_dbfs": round(_dbfs(overall_rms), 2),
        "peak_dbfs": round(_dbfs(peak), 2),
        "frame_rms_p10_dbfs": round(float(np.percentile(frame_db, 10)), 2),
        "frame_rms_p50_dbfs": round(float(np.percentile(frame_db, 50)), 2),
        "frame_rms_p90_dbfs": round(float(np.percentile(frame_db, 90)), 2),
        "frame_rms_p99_dbfs": round(float(np.percentile(frame_db, 99)), 2),
        "pct_frames_below_speech_rms_threshold": round(pct_below_thresh, 2),
        "clipping_pct": round(clipping_pct, 4),
        "mean_highband_gr_db": round(ducking["mean_highband_gr_db"], 3),
        "max_highband_gr_db": round(ducking["max_highband_gr_db"], 3),
        "post_transient_ducking_db": round(ducking["post_transient_ducking_db"], 3),
        "transient_event_count": int(ducking["transient_event_count"]),
    }


def analyze_waveform(
    samples: np.ndarray,
    sample_rate: int,
    *,
    orig_channels: int = 1,
    source_label: str = "<waveform>",
    run_dsp_simulation: bool = True,
) -> dict[str, Any]:
    """Compute full acoustic whisper 体检 report and optional 16 kHz DSP comparison."""
    x = np.asarray(samples, dtype=np.float64)
    duration_s = float(x.size) / float(sample_rate) if sample_rate > 0 else 0.0
    overall_rms = float(np.sqrt(np.mean(x * x))) if x.size else 0.0
    peak = float(np.max(np.abs(x))) if x.size else 0.0

    # 20 ms non-overlapping frames for RMS percentiles and SPEECH_RMS_THRESHOLD check
    frame_len = max(1, int(round(0.020 * sample_rate)))
    frames = _frame_matrix(x, frame_len, frame_len)
    frame_rms = np.sqrt(np.mean(frames * frames, axis=1)) if frames.shape[0] else np.zeros(1)
    frame_db = np.where(frame_rms > 1e-9, 20.0 * np.log10(np.maximum(frame_rms, 1e-9)), -120.0)

    p10 = float(np.percentile(frame_db, 10))
    p50 = float(np.percentile(frame_db, 50))
    p90 = float(np.percentile(frame_db, 90))
    p99 = float(np.percentile(frame_db, 99))
    peak_db = _dbfs(peak)
    pct_below_speech_rms = float(np.mean(frame_rms < SPEECH_RMS_THRESHOLD) * 100.0)

    # Voicing & ZCR on 16 kHz bandlimited signal for cross-file comparability
    x_16k = resample_bandlimited(x, sample_rate, TARGET_ASR_SAMPLE_RATE)
    voicing = estimate_voicing_and_zcr(x_16k, TARGET_ASR_SAMPLE_RATE)

    if overall_rms < 1e-4:
        acoustic_class = "near_silence"
    elif voicing["voiced_frame_ratio"] < 0.30 and voicing["high_to_low_spectral_ratio_db"] > -12.0:
        acoustic_class = "unvoiced_whisper_likely"
    elif voicing["voiced_frame_ratio"] >= 0.50:
        acoustic_class = "normal_voiced_likely"
    else:
        acoustic_class = "quiet_voiced_or_mixed"

    report: dict[str, Any] = {
        "source": source_label,
        "duration_s": round(duration_s, 3),
        "sample_rate_hz": int(sample_rate),
        "channels": int(orig_channels),
        "overall_rms_linear": round(overall_rms, 6),
        "overall_rms_dbfs": round(_dbfs(overall_rms), 2),
        "peak_linear": round(peak, 6),
        "peak_dbfs": round(peak_db, 2),
        "frame_rms_dbfs": {
            "p10": round(p10, 2),
            "p50": round(p50, 2),
            "p90": round(p90, 2),
            "p99": round(p99, 2),
        },
        "peak_to_median_spread_db": round(peak_db - p50, 2),
        "p99_to_p50_spread_db": round(p99 - p50, 2),
        "speech_rms_threshold_dbfs": round(SPEECH_RMS_THRESHOLD_DBFS, 2),
        "pct_frames_below_speech_rms_threshold": round(pct_below_speech_rms, 2),
        "active_frame_ratio": round(voicing["active_frame_ratio"], 4),
        "active_frame_zcr": round(voicing["active_frame_zcr"], 4),
        "voiced_frame_ratio": round(voicing["voiced_frame_ratio"], 4),
        "mean_active_periodicity": round(voicing["mean_active_periodicity"], 4),
        "p90_active_periodicity": round(voicing["p90_active_periodicity"], 4),
        "high_to_low_spectral_ratio_db": round(voicing["high_to_low_spectral_ratio_db"], 2),
        "acoustic_classification": acoustic_class,
    }

    if run_dsp_simulation:
        sims: dict[str, dict[str, Any]] = {}
        for variant in ("D0_raw_16k", "D1_prod_whisper", "D2_anti_pump_whisper"):
            sim = simulate_dsp_variant(x_16k, variant, sample_rate=TARGET_ASR_SAMPLE_RATE)
            sims[variant] = _summarize_dsp_output(x_16k, sim, sample_rate=TARGET_ASR_SAMPLE_RATE)

        d1_duck = sims["D1_prod_whisper"]["post_transient_ducking_db"]
        d2_duck = sims["D2_anti_pump_whisper"]["post_transient_ducking_db"]
        sims["comparison_d2_vs_d1"] = {
            "ducking_reduction_db": round(d1_duck - d2_duck, 3),
            "ducking_reduction_pct": (
                round(((d1_duck - d2_duck) / d1_duck) * 100.0, 2) if d1_duck > 1e-6 else 0.0
            ),
            "clipping_delta_pct": round(
                sims["D2_anti_pump_whisper"]["clipping_pct"]
                - sims["D1_prod_whisper"]["clipping_pct"],
                4,
            ),
            "below_speech_rms_delta_pct": round(
                sims["D2_anti_pump_whisper"]["pct_frames_below_speech_rms_threshold"]
                - sims["D1_prod_whisper"]["pct_frames_below_speech_rms_threshold"],
                2,
            ),
        }
        report["dsp_simulation"] = sims

    return report


def analyze_audio_file(path: str | Path) -> dict[str, Any]:
    """Load an audio file (.wav/.m4a/...) and return its full acoustic report."""
    audio_path = Path(path).expanduser().resolve()
    samples, sr, channels = load_audio_mono(audio_path)
    return analyze_waveform(
        samples,
        sr,
        orig_channels=channels,
        source_label=str(audio_path),
        run_dsp_simulation=True,
    )


def format_analysis_report(report: Mapping[str, Any]) -> str:
    """Format an acoustic 体检 report for readable terminal display."""
    fr = report["frame_rms_dbfs"]
    lines = [
        f"=== Acoustic Whisper 体检 Report: {Path(str(report['source'])).name} ===",
        f"Duration: {report['duration_s']:.3f}s | Sample rate: {report['sample_rate_hz']} Hz | Channels: {report['channels']}",
        f"Overall RMS: {report['overall_rms_dbfs']:.2f} dBFS | Peak: {report['peak_dbfs']:.2f} dBFS",
        (
            f"Frame RMS percentiles (20ms): "
            f"p10={fr['p10']:.2f} | p50={fr['p50']:.2f} | p90={fr['p90']:.2f} | p99={fr['p99']:.2f} dBFS"
        ),
        (
            f"Peak-to-median spread: {report['peak_to_median_spread_db']:.2f} dB "
            f"(p99-p50: {report['p99_to_p50_spread_db']:.2f} dB)"
        ),
        (
            f"Frames < SPEECH_RMS_THRESHOLD ({report['speech_rms_threshold_dbfs']:.2f} dBFS): "
            f"{report['pct_frames_below_speech_rms_threshold']:.2f}%"
        ),
        (
            f"Active frames: {report['active_frame_ratio'] * 100:.1f}% | "
            f"Active ZCR: {report['active_frame_zcr']:.4f} | "
            f"Voiced-frame ratio (AC): {report['voiced_frame_ratio'] * 100:.1f}% "
            f"(mean={report['mean_active_periodicity']:.3f}, p90={report['p90_active_periodicity']:.3f})"
        ),
        (
            f"High(>1kHz)/Low(100-500Hz) spectral ratio: "
            f"{report['high_to_low_spectral_ratio_db']:+.2f} dB | "
            f"Classification: {report['acoustic_classification']}"
        ),
    ]
    dsp = report.get("dsp_simulation")
    if isinstance(dsp, Mapping):
        lines.append("")
        lines.append("--- Offline 16 kHz DSP Simulation ---")
        lines.append(
            f"{'Variant':<22} {'RMS':>8} {'Peak':>8} {'p50':>8} {'p90':>8} "
            f"{'<Thr%':>7} {'Clip%':>7} {'PostDuck':>9} {'MeanGR':>8}"
        )
        for key in ("D0_raw_16k", "D1_prod_whisper", "D2_anti_pump_whisper"):
            row = dsp.get(key)
            if not row:
                continue
            lines.append(
                f"{key:<22} {row['overall_rms_dbfs']:>7.2f}d {row['peak_dbfs']:>7.2f}d "
                f"{row['frame_rms_p50_dbfs']:>7.2f}d {row['frame_rms_p90_dbfs']:>7.2f}d "
                f"{row['pct_frames_below_speech_rms_threshold']:>6.1f}% "
                f"{row['clipping_pct']:>6.3f}% "
                f"{row['post_transient_ducking_db']:>7.2f}dB "
                f"{row['mean_highband_gr_db']:>6.2f}dB"
            )
        cmp = dsp.get("comparison_d2_vs_d1")
        if cmp:
            lines.append(
                f"D2 vs D1 post-transient ducking reduction: "
                f"{cmp['ducking_reduction_db']:+.2f} dB ({cmp['ducking_reduction_pct']:+.1f}%) | "
                f"Clipping delta: {cmp['clipping_delta_pct']:+.4f}%"
            )
    return "\n".join(lines)


# ---------------------------------------------------------------------------
# Interactive Capture Backends (sounddevice / afrecord / ffmpeg)
# ---------------------------------------------------------------------------


def _record_with_sounddevice(
    *,
    sample_rate: int,
    device: str | int | None,
    duration_s: float | None,
    wait_stop: Callable[[], None],
) -> tuple[np.ndarray, dict[str, Any]]:
    import sounddevice as sd  # type: ignore[import-not-found]

    chunks: list[np.ndarray] = []
    stop_event = threading.Event()
    overflow_count = 0

    def callback(indata: np.ndarray, _frames: int, _time_info: Any, status: Any) -> None:
        nonlocal overflow_count
        if getattr(status, "input_overflow", False):
            overflow_count += 1
        chunks.append(indata[:, 0].astype(np.float64, copy=True))

    device_info = sd.query_devices(device, kind="input")
    stream = sd.InputStream(
        samplerate=sample_rate,
        channels=1,
        dtype="float32",
        device=device,
        callback=callback,
    )
    with stream:
        if duration_s is not None:
            time.sleep(duration_s)
        else:
            wait_stop()
        stop_event.set()

    audio = np.concatenate(chunks) if chunks else np.zeros(0, dtype=np.float64)
    meta = {
        "capture_backend": "sounddevice",
        "device_name": str(device_info.get("name", "unknown")),
        "input_overflows": overflow_count,
    }
    return audio, meta


def _record_with_subprocess(
    backend: str,
    *,
    sample_rate: int,
    duration_s: float | None,
    wait_stop: Callable[[], None],
) -> tuple[np.ndarray, dict[str, Any]]:
    binary = shutil.which(backend)
    if not binary:
        raise RuntimeError(f"Capture backend {backend!r} is not installed")
    with tempfile.TemporaryDirectory(prefix="vm-capture-subproc-") as tmp_dir:
        tmp_wav = Path(tmp_dir) / "capture.wav"
        if backend == "afrecord":
            cmd = [binary, "-f", "WAVE", "-d", f"LEI24@{sample_rate}", "-c", "1", str(tmp_wav)]
            if duration_s is not None:
                cmd.extend(["-t", str(duration_s)])
        elif backend == "ffmpeg":
            cmd = [
                binary,
                "-y",
                "-v",
                "error",
                "-f",
                "avfoundation",
                "-i",
                ":0",
                "-ac",
                "1",
                "-ar",
                str(sample_rate),
                "-c:a",
                "pcm_s24le",
            ]
            if duration_s is not None:
                cmd.extend(["-t", str(duration_s)])
            cmd.append(str(tmp_wav))
        else:
            raise ValueError(f"Unsupported subprocess capture backend: {backend}")

        proc = subprocess.Popen(cmd, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
        try:
            if duration_s is not None:
                proc.wait(timeout=duration_s + 10.0)
            else:
                wait_stop()
                if backend == "ffmpeg" and proc.stdin is not None:
                    try:
                        proc.stdin.write(b"q\n")
                        proc.stdin.flush()
                    except OSError:
                        proc.terminate()
                else:
                    proc.terminate()
                proc.wait(timeout=10.0)
        except BaseException:
            proc.kill()
            proc.wait()
            raise

        if not tmp_wav.is_file() or tmp_wav.stat().st_size == 0:
            stderr = proc.stderr.read().decode("utf-8", errors="replace") if proc.stderr else ""
            raise RuntimeError(f"{backend} failed to capture audio: {stderr.strip()}")
        samples, sr, _ = _read_wav_float64(tmp_wav)
        if sr != sample_rate:
            samples = resample_bandlimited(samples, sr, sample_rate)
        return samples, {"capture_backend": backend, "device_name": "system_default"}


def select_capture_backend(requested: str = "auto") -> str:
    if requested != "auto":
        if requested == "sounddevice":
            try:
                import sounddevice  # noqa: F401
                return "sounddevice"
            except ImportError as exc:
                raise RuntimeError("sounddevice is not installed in the active Python environment") from exc
        if shutil.which(requested):
            return requested
        raise RuntimeError(f"Requested capture backend {requested!r} was not found on PATH")

    try:
        import sounddevice  # noqa: F401
        return "sounddevice"
    except ImportError:
        pass
    for candidate in ("afrecord", "ffmpeg"):
        if shutil.which(candidate):
            return candidate
    raise RuntimeError(
        "No microphone capture backend available. Install 'sounddevice' or ensure "
        "'afrecord' or 'ffmpeg' is available on PATH."
    )


def load_prompt_sheet(path: Path) -> tuple[dict[str, Any], list[dict[str, Any]]]:
    raw = yaml.safe_load(path.read_text(encoding="utf-8"))
    if not isinstance(raw, dict) or not isinstance(raw.get("prompts"), list) or not raw["prompts"]:
        raise ValueError(f"Prompt sheet {path} must be a YAML mapping with a non-empty 'prompts' list")
    prompts: list[dict[str, Any]] = []
    seen: set[str] = set()
    for idx, item in enumerate(raw["prompts"]):
        if not isinstance(item, dict):
            raise ValueError(f"Prompt at index {idx} must be a mapping")
        pid = str(item.get("id") or "").strip()
        if not pid or pid in seen:
            raise ValueError(f"Prompt at index {idx} has missing or duplicate id: {pid!r}")
        seen.add(pid)
        prompts.append(
            {
                "id": pid,
                "bucket": str(item.get("bucket") or "L1").strip(),
                "category": str(item.get("category") or "general").strip(),
                "split": str(item.get("split") or ("dev" if idx % 2 == 0 else "held_out")).strip(),
                "language": str(item.get("language") or "zh").strip(),
                "style": str(item.get("style") or "unvoiced_whisper").strip(),
                "expected_duration_s": float(item.get("expected_duration_s") or 6.0),
                "reference": str(item.get("reference") if item.get("reference") is not None else ""),
                "notes": str(item.get("notes") or "").strip(),
            }
        )
    return raw, prompts


def run_interactive_capture(
    *,
    output_dir: Path,
    prompts_path: Path | None,
    sample_rate: int = DEFAULT_CAPTURE_SAMPLE_RATE,
    bit_depth: int = 24,
    backend: str = "auto",
    device: str | int | None = None,
    fixed_duration_s: float | None = None,
    room: str = "unspecified",
    ambient_condition: str = "unspecified",
    distance_cm: float | None = None,
    yes: bool = False,
    record_fn: Callable[[dict[str, Any]], tuple[np.ndarray, dict[str, Any]]] | None = None,
    input_fn: Callable[[str], str] = input,
) -> Path:
    """Capture a raw 48 kHz personal whisper corpus and write fingerprinted manifest.yaml."""
    resolved_out = ensure_outside_repo(output_dir)
    ensure_fresh_output_dir(resolved_out)

    if prompts_path is not None:
        sheet_meta, prompts = load_prompt_sheet(prompts_path.expanduser().resolve())
        suite_id = str(sheet_meta.get("suite_id") or "phase0-personal-whisper-raw-48k")
    else:
        default_sheet = build_default_prompts()
        suite_id = str(default_sheet["suite_id"])
        prompts = list(default_sheet["prompts"])

    chosen_backend = "custom" if record_fn is not None else select_capture_backend(backend)

    if not yes:
        reply = input_fn(
            f"This will record {len(prompts)} private raw {sample_rate} Hz {bit_depth}-bit WAV clips "
            f"to {resolved_out} (0600 permissions, never uploaded).\n"
            "Type RECORD to continue: "
        ).strip()
        if reply != "RECORD":
            raise SystemExit("Capture cancelled.")

    resolved_out.mkdir(parents=True, exist_ok=True, mode=0o700)
    os.chmod(resolved_out, 0o700)
    raw_dir = resolved_out / "raw_48k"
    raw_dir.mkdir(parents=True, exist_ok=True, mode=0o700)
    os.chmod(raw_dir, 0o700)

    recorded_clips: list[dict[str, Any]] = []
    prompt_hash = hashlib.sha256(
        json.dumps(prompts, ensure_ascii=False, sort_keys=True).encode("utf-8")
    ).hexdigest()

    for idx, item in enumerate(prompts, start=1):
        while True:
            print(
                f"\n[{idx}/{len(prompts)}] {item['id']} | bucket={item['bucket']} | "
                f"split={item['split']} | style={item['style']}"
            )
            if item["notes"]:
                print(f"  Note: {item['notes']}")
            if item["reference"]:
                print(f"  Prompt: {item['reference']}")
            else:
                print("  Prompt: <NEGATIVE CONTROL — DO NOT SPEAK>")

            if not yes:
                input_fn("  Keep 0.5s quiet before/after. Press Enter to START recording...")

            if record_fn is not None:
                samples, rec_meta = record_fn(item)
            elif chosen_backend == "sounddevice":
                samples, rec_meta = _record_with_sounddevice(
                    sample_rate=sample_rate,
                    device=device,
                    duration_s=fixed_duration_s,
                    wait_stop=lambda: input_fn("  Recording... Press Enter to STOP."),
                )
            else:
                samples, rec_meta = _record_with_subprocess(
                    chosen_backend,
                    sample_rate=sample_rate,
                    duration_s=fixed_duration_s,
                    wait_stop=lambda: input_fn("  Recording... Press Enter to STOP."),
                )

            qc = analyze_waveform(
                samples,
                sample_rate,
                orig_channels=1,
                source_label=item["id"],
                run_dsp_simulation=False,
            )
            warnings: list[str] = []
            if qc["duration_s"] < 0.8:
                warnings.append(f"very short duration ({qc['duration_s']:.2f}s)")
            if qc["peak_dbfs"] >= -0.3:
                warnings.append(f"clipping risk (peak={qc['peak_dbfs']:.2f} dBFS)")
            if item["style"] == "unvoiced_whisper" and qc["voiced_frame_ratio"] > 0.35:
                warnings.append(
                    f"high voiced_frame_ratio={qc['voiced_frame_ratio'] * 100:.1f}% "
                    "(sounds voiced rather than unvoiced whisper)"
                )
            print(
                f"  QC: dur={qc['duration_s']:.2f}s | rms={qc['overall_rms_dbfs']:.1f} dBFS | "
                f"peak={qc['peak_dbfs']:.1f} dBFS | voiced={qc['voiced_frame_ratio'] * 100:.1f}% | "
                f"class={qc['acoustic_classification']}"
            )
            if warnings:
                print(f"  WARNING: {'; '.join(warnings)}")
            if not yes:
                decision = input_fn("  Press Enter to KEEP, or type 'r' to RE-RECORD: ").strip().lower()
                if decision == "r":
                    continue
            break

        rel_audio = f"raw_48k/{item['id']}.wav"
        wav_path = resolved_out / rel_audio
        write_private_wav(wav_path, samples, sample_rate=sample_rate, bit_depth=bit_depth)
        audio_sha = sha256_file(wav_path)
        recorded_clips.append(
            {
                "id": item["id"],
                "audio": rel_audio,
                "audio_sha256": audio_sha,
                "bucket": item["bucket"],
                "category": item["category"],
                "split": item["split"],
                "language": item["language"],
                "style": item["style"],
                "reference": item["reference"],
                "notes": item["notes"],
                "duration_s": qc["duration_s"],
                "sample_rate_hz": sample_rate,
                "bit_depth": bit_depth,
                "capture_meta": rec_meta,
                "acoustic_check": {
                    "overall_rms_dbfs": qc["overall_rms_dbfs"],
                    "peak_dbfs": qc["peak_dbfs"],
                    "pct_frames_below_speech_rms_threshold": qc["pct_frames_below_speech_rms_threshold"],
                    "active_frame_zcr": qc["active_frame_zcr"],
                    "voiced_frame_ratio": qc["voiced_frame_ratio"],
                    "high_to_low_spectral_ratio_db": qc["high_to_low_spectral_ratio_db"],
                    "acoustic_classification": qc["acoustic_classification"],
                },
            }
        )

    corpus_fingerprint = hashlib.sha256(
        json.dumps(
            [(c["id"], c["audio_sha256"]) for c in recorded_clips],
            sort_keys=True,
        ).encode("utf-8")
    ).hexdigest()

    manifest = {
        "schema_version": 1,
        "suite_id": suite_id,
        "corpus_fingerprint_sha256": corpus_fingerprint,
        "prompt_sheet_sha256": prompt_hash,
        "capture_format": {
            "sample_rate_hz": sample_rate,
            "channels": 1,
            "bit_depth": bit_depth,
            "raw_unprocessed": True,
        },
        "environment": {
            "os": platform.platform(),
            "capture_backend": chosen_backend,
            "room": room,
            "ambient_condition": ambient_condition,
            **({"distance_cm": distance_cm} if distance_cm is not None else {}),
        },
        "clips": recorded_clips,
    }
    manifest_path = resolved_out / "manifest.yaml"
    write_private_text(
        manifest_path,
        yaml.safe_dump(manifest, allow_unicode=True, sort_keys=False),
        allow_overwrite=False,
    )
    return manifest_path


# ---------------------------------------------------------------------------
# CLI Entrypoint
# ---------------------------------------------------------------------------


def _build_capture_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        prog="capture_whisper_raw_corpus.py capture",
        description="Interactively capture raw 48 kHz mono WAV whisper corpus outside the repo.",
    )
    parser.add_argument("--output-dir", type=Path, required=True, help="New outside-repo output directory")
    parser.add_argument("--prompts", type=Path, default=None, help="Prompt sheet YAML (uses built-in defaults if omitted)")
    parser.add_argument("--sample-rate", type=int, default=DEFAULT_CAPTURE_SAMPLE_RATE, help="Capture sample rate Hz (default: 48000)")
    parser.add_argument("--bit-depth", type=int, choices=(16, 24), default=24, help="WAV PCM bit depth (16 or 24, default: 24)")
    parser.add_argument("--backend", choices=("auto", "sounddevice", "afrecord", "ffmpeg"), default="auto")
    parser.add_argument("--device", default=None, help="Optional input device name or index (for sounddevice)")
    parser.add_argument("--duration", type=float, default=None, help="Optional fixed duration in seconds per clip")
    parser.add_argument("--room", default="unspecified")
    parser.add_argument("--ambient-condition", default="unspecified")
    parser.add_argument("--distance-cm", type=float, default=None)
    parser.add_argument("--yes", action="store_true", help="Skip interactive confirmation prompts")
    return parser


def main(argv: Sequence[str] | None = None) -> int:
    args_list = list(sys.argv[1:] if argv is None else argv)

    if args_list and args_list[0] == "capture":
        cargs = _build_capture_parser().parse_args(args_list[1:])
        device: str | int | None = cargs.device
        if isinstance(device, str) and device.isdigit():
            device = int(device)
        manifest_path = run_interactive_capture(
            output_dir=cargs.output_dir,
            prompts_path=cargs.prompts,
            sample_rate=cargs.sample_rate,
            bit_depth=cargs.bit_depth,
            backend=cargs.backend,
            device=device,
            fixed_duration_s=cargs.duration,
            room=cargs.room,
            ambient_condition=cargs.ambient_condition,
            distance_cm=cargs.distance_cm,
            yes=cargs.yes,
        )
        print(f"\nCorpus manifest written (0600): {manifest_path}")
        return 0

    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--init-prompts",
        type=Path,
        default=None,
        help="Write default stratified whisper prompt template YAML to this outside-repo path",
    )
    parser.add_argument(
        "--analyze-audio",
        type=Path,
        default=None,
        help="Run acoustic whisper 体检 report & offline DSP simulation on a WAV/M4A audio file",
    )
    parser.add_argument(
        "--json",
        action="store_true",
        help="Emit machine-readable JSON for --analyze-audio",
    )
    ns = parser.parse_args(args_list)

    if ns.init_prompts is not None:
        out = write_default_prompts(ns.init_prompts)
        print(f"Wrote stratified prompt template (0600): {out}")
        return 0

    if ns.analyze_audio is not None:
        report = analyze_audio_file(ns.analyze_audio)
        if ns.json:
            print(json.dumps(report, ensure_ascii=False, indent=2))
        else:
            print(format_analysis_report(report))
        return 0

    parser.print_help()
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
