"""Unit & integration tests for Phase 0 Whisper capture & A/B diagnostic toolkit."""

from __future__ import annotations

import json
import math
from pathlib import Path
import stat
import sys

import numpy as np
import pytest
import yaml

ROOT = Path(__file__).resolve().parents[1]
SCRIPTS_DIR = ROOT / "scripts"
if str(SCRIPTS_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPTS_DIR))

import capture_whisper_raw_corpus as cap  # noqa: E402
import eval_whisper_ab as ev  # noqa: E402


# ---------------------------------------------------------------------------
# 1. Exact S/D/I Decomposition, VAD Drop, Head/Tail Truncation
# ---------------------------------------------------------------------------


def test_sdi_exact_decomposition() -> None:
    # ref = "abcdefg", hyp = "abXdfgY" has a unique optimal edit distance of 3:
    # c -> X (1 sub), e -> deleted (1 del), Y -> inserted (1 ins), hits = 5 (a,b,d,f,g)
    stats = ev.align_sequence(list("abcdefg"), list("abXdfgY"))
    assert stats.ref_len == 7
    assert stats.hits == 5
    assert stats.subs == 1
    assert stats.dels == 1
    assert stats.ins == 1
    assert stats.edits == 3
    assert math.isclose(stats.error_rate, 3 / 7)
    assert math.isclose(stats.sub_rate, 1 / 7)
    assert math.isclose(stats.del_rate, 1 / 7)
    assert math.isclose(stats.ins_rate, 1 / 7)


def test_vad_drop_empty_and_short_collapse() -> None:
    ref = "今天下午四点前确认发货"
    # Empty output -> VAD drop
    m_empty = ev.score_whisper_sample(ref, "")
    assert m_empty["vad_drop"] is True
    assert m_empty["head_truncated"] is False
    assert m_empty["tail_truncated"] is False

    # <15% length (1 char out of 11 -> 9.1%) -> VAD drop
    m_short = ev.score_whisper_sample(ref, "发")
    assert m_short["vad_drop"] is True

    # Reasonable recognition -> not VAD drop
    m_ok = ev.score_whisper_sample(ref, "今天下午四点确认")
    assert m_ok["vad_drop"] is False


def test_head_and_tail_truncation_detection() -> None:
    ref = "首先说一下声学前端的平滑处理"
    # Head deleted ("首先"), middle intact
    m_head = ev.score_whisper_sample(ref, "说一下声学前端的平滑处理")
    assert m_head["head_truncated"] is True
    assert m_head["head_del_tokens"] == 2
    assert m_head["tail_truncated"] is False

    # Tail deleted ("处理"), middle intact
    m_tail = ev.score_whisper_sample(ref, "首先说一下声学前端的平滑")
    assert m_tail["head_truncated"] is False
    assert m_tail["tail_truncated"] is True
    assert m_tail["tail_del_tokens"] == 2

    # Both head and tail deleted while middle recognized
    m_both = ev.score_whisper_sample(ref, "说一下声学前端的平")
    assert m_both["head_truncated"] is True
    assert m_both["tail_truncated"] is True

    # Exact match -> no truncation
    m_exact = ev.score_whisper_sample(ref, ref)
    assert m_exact["head_truncated"] is False
    assert m_exact["tail_truncated"] is False


# ---------------------------------------------------------------------------
# 2. English Voiced/Unvoiced Cognate Confusion Rate (vuc_rate)
# ---------------------------------------------------------------------------


@pytest.mark.parametrize(
    ("ref_w", "hyp_w", "expected"),
    [
        ("pack", "back", True),
        ("back", "pack", True),
        ("time", "dime", True),
        ("save", "safe", True),
        ("code", "goat", True),
        ("cap", "gap", True),
        ("sip", "zip", True),
        ("fan", "van", True),
        ("choke", "joke", True),
        ("batch", "badge", True),
        # Non-cognate substitutions must NOT be flagged
        ("cat", "dog", False),
        ("back", "book", False),
        ("pack", "pack", False),
        ("apple", "orange", False),
        ("time", "line", False),
    ],
)
def test_vuc_cognate_pair_classifier(ref_w: str, hyp_w: str, expected: bool) -> None:
    assert ev.is_voiced_unvoiced_cognate_swap(ref_w, hyp_w) is expected


def test_english_vuc_rate_in_utterance() -> None:
    ref = "pack the time and save the code"
    hyp = "back the dime and safe the goat"
    res = ev.compute_english_vuc_metrics(ref, hyp)
    assert res["en_ref_words"] == 7
    assert res["en_sub_count"] == 4
    assert res["vuc_count"] == 4
    assert math.isclose(res["vuc_rate"], 4 / 7)
    assert math.isclose(res["vuc_share_of_subs"], 1.0)
    assert res["vuc_pairs"] == [
        ["pack", "back"],
        ["time", "dime"],
        ["save", "safe"],
        ["code", "goat"],
    ]


# ---------------------------------------------------------------------------
# 3. Mandarin Tone-Agnostic vs Tone-Sensitive PER (per_base vs per_toned)
# ---------------------------------------------------------------------------


def test_mandarin_per_base_vs_per_toned_with_mock_pinyin() -> None:
    # 买 (mai3) vs 卖 (mai4), 通知 (tong1 zhi1) vs 同志 (tong2 zhi4)
    mapping = {
        "买": ("mai", "mai3"),
        "卖": ("mai", "mai4"),
        "进": ("jin", "jin4"),
        "通": ("tong", "tong1"),
        "知": ("zhi", "zhi1"),
        "同": ("tong", "tong2"),
        "志": ("zhi", "zhi4"),
    }

    def mock_pinyin(cjk: str) -> tuple[list[str], list[str]]:
        base = [mapping[ch][0] for ch in cjk]
        toned = [mapping[ch][1] for ch in cjk]
        return base, toned

    # Tone-only whisper errors: 通知买进 -> 同志卖进
    res = ev.compute_pinyin_error_rates("通知买进", "同志卖进", pinyin_fn=mock_pinyin)
    assert res["pinyin_available"] is True
    assert res["per_base"] == 0.0
    assert math.isclose(res["per_toned"], 0.75)
    assert math.isclose(res["tone_only_error_gap"], 0.75)


def test_mandarin_per_graceful_fallback_when_pypinyin_absent() -> None:
    res = ev.compute_pinyin_error_rates("通知买进", "同志卖进", pinyin_fn=lambda _s: None)
    assert res["pinyin_available"] is False
    assert res["per_base"] is None
    assert res["per_toned"] is None
    assert res["tone_only_error_gap"] is None


# ---------------------------------------------------------------------------
# 4. CE-1 Multi-Clause Sentence Drop Detection
# ---------------------------------------------------------------------------


def test_ce1_clause_drop_detection() -> None:
    ref = (
        "今天早上我测了低声耳语链路，"
        "发现开头两个字偶尔会被切掉，"
        "爆破音之后的元音明显被压暗了，"
        "最后决定录一套四十八千赫兹干声。"
    )
    # Drop the entire 3rd clause ("爆破音之后的元音明显被压暗了") while keeping clauses 1, 2, 4
    hyp = (
        "今天早上我测了低声耳语链路，"
        "发现开头两个字偶尔会被切掉，"
        "最后决定录一套四十八千赫兹干声。"
    )
    res = ev.compute_clause_drop_metrics(ref, hyp)
    assert res["clause_total"] == 4
    assert res["clause_dropped"] == 1
    assert math.isclose(res["clause_drop_rate"], 0.25)
    assert res["has_clause_drop"] is True
    assert res["clause_deletion_ratios"][2] > 0.9
    assert res["clause_deletion_ratios"][0] < 0.1

    # Complete retention -> zero drops
    res_full = ev.compute_clause_drop_metrics(ref, ref)
    assert res_full["clause_dropped"] == 0
    assert res_full["clause_drop_rate"] == 0.0
    assert res_full["has_clause_drop"] is False


# ---------------------------------------------------------------------------
# 5. Stage-2 Recovery Gain, Regression Rate, and Fabrication Flag
# ---------------------------------------------------------------------------


def test_stage2_recovery_regression_and_fabrication() -> None:
    ref = "今天下午四点前确认是买进还是卖出"

    # Case A: Genuine Stage-2 recovery (fixes homophone errors -> positive gain, NO fabrication)
    rec = ev.compute_stage2_diagnostics(
        ref,
        raw_text="今天下午四点钱确认是卖进还是买出",
        final_text="今天下午四点前确认是买进还是卖出",
    )
    assert rec["stage1_raw_cer"] > 0.15
    assert rec["stage2_final_cer"] == 0.0
    assert rec["stage2_recovery_gain"] > 0.15
    assert rec["stage2_regression"] is False
    assert rec["stage2_fabrication"] is False

    # Case B: Stage-2 regression (Stage 1 was exact, Stage 2 mangled it)
    reg = ev.compute_stage2_diagnostics(
        ref,
        raw_text=ref,
        final_text="明天上午十点再确认是否卖出",
    )
    assert reg["stage2_recovery_gain"] < 0.0
    assert reg["stage2_regression"] is True

    # Case C: Stage-2 fabrication (Stage 1 nearly empty/garbled, Stage 2 hallucinates fluent sentence)
    fab = ev.compute_stage2_diagnostics(
        ref,
        raw_text="嗯呃",
        final_text="欢迎大家参加明天上午的产品评审会议请提前准备演示文稿",
    )
    assert fab["stage1_raw_cer"] >= 0.85
    assert fab["stage2_fabrication"] is True


# ---------------------------------------------------------------------------
# 6. Negative-Control Ambient False-Activation Rate (fa_rate & fa_hr)
# ---------------------------------------------------------------------------


def test_negative_control_fa_hr_scoring() -> None:
    rows = [
        {
            "sample_id": "N1-01",
            "bucket": "N1",
            "duration_s": 18.0,
            "status": "success",
            "reference": "",
            "hypothesis": "",
            "metrics": ev.score_whisper_sample("", "", duration_s=18.0),
        },
        {
            "sample_id": "N1-02",
            "bucket": "N1",
            "duration_s": 18.0,
            "status": "success",
            "reference": "",
            "hypothesis": "谢谢观看",
            "metrics": ev.score_whisper_sample("", "谢谢观看", duration_s=18.0),
        },
    ]
    agg = ev.aggregate_arm_results("M1", rows)
    assert agg["negative_count"] == 2
    assert agg["fa_count"] == 1
    assert math.isclose(agg["fa_rate"], 0.5)
    # 1 FA in 36s (= 0.01 hr) => 100.0 FA/hr
    assert math.isclose(agg["fa_hr"], 100.0)


# ---------------------------------------------------------------------------
# 7. Paired Bootstrap CI Determinism & Significance Detection
# ---------------------------------------------------------------------------


def test_paired_bootstrap_ci_determinism_and_significance() -> None:
    base = [0.30, 0.28, 0.35, 0.25, 0.32, 0.29, 0.31, 0.27, 0.34, 0.26]
    better = [0.10, 0.09, 0.12, 0.08, 0.11, 0.10, 0.09, 0.08, 0.12, 0.07]
    weights = [20, 22, 18, 25, 19, 21, 20, 24, 17, 23]

    r1 = ev.paired_bootstrap_ci(base, better, weights=weights, n_resamples=1000, seed=123)
    r2 = ev.paired_bootstrap_ci(base, better, weights=weights, n_resamples=1000, seed=123)
    assert r1 == r2
    assert r1["delta"] < -0.18
    assert r1["ci_high"] < 0.0
    assert r1["significant"] is True
    assert r1["p_value_two_sided"] < 0.01

    # Identical arms -> delta=0, not significant
    same = ev.paired_bootstrap_ci(base, base, weights=weights, n_resamples=500, seed=123)
    assert same["delta"] == 0.0
    assert same["significant"] is False


# ---------------------------------------------------------------------------
# 8. Offline DSP (prod_whisper vs anti_pump) & Acoustic Voicing Separation
# ---------------------------------------------------------------------------


def test_dsp_anti_pump_reduces_post_plosive_ducking() -> None:
    sr = 16000
    duration_s = 1.2
    t = np.arange(int(sr * duration_s)) / sr
    rng = np.random.default_rng(7)

    # Synthetic unvoiced whisper speech bed (~1800-3500 Hz fricative/formant) at quiet level
    whisper_bed = (
        0.012 * np.sin(2 * np.pi * 1900.0 * t)
        + 0.008 * np.sin(2 * np.pi * 3100.0 * t)
        + 0.004 * rng.standard_normal(t.size)
    )
    # Inject two strong sub-350 Hz plosive bursts (/p/, /b/) at 0.30s and 0.75s (25ms each)
    signal = whisper_bed.copy()
    for onset in (0.30, 0.75):
        start = int(onset * sr)
        burst_len = int(0.025 * sr)
        burst_t = np.arange(burst_len) / sr
        env = np.hanning(burst_len)
        # 310 Hz plosive thump passes 220 Hz HPF but is caught by 400 Hz split-band crossover
        signal[start : start + burst_len] += 0.18 * env * np.sin(2 * np.pi * 310.0 * burst_t)

    report = cap.analyze_waveform(signal, sr, run_dsp_simulation=True)
    dsp = report["dsp_simulation"]
    d1 = dsp["D1_prod_whisper"]
    d2 = dsp["D2_anti_pump_whisper"]

    # Broadband DRC (D1) ducks the >400 Hz whisper bed after each 280 Hz plosive;
    # Split-band anti-pump (D2) isolates the plosive and eliminates >80% of ducking.
    assert d1["post_transient_ducking_db"] > 1.5
    assert d2["post_transient_ducking_db"] < d1["post_transient_ducking_db"] * 0.25
    assert dsp["comparison_d2_vs_d1"]["ducking_reduction_db"] > 1.0
    assert d2["clipping_pct"] == 0.0


def test_voicing_estimator_separates_unvoiced_whisper_from_voiced_speech() -> None:
    sr = 16000
    t = np.arange(sr * 2) / sr
    rng = np.random.default_rng(42)

    # Synthetic voiced speech: periodic 150 Hz fundamental + harmonics
    voiced = (
        0.12 * np.sin(2 * np.pi * 150.0 * t)
        + 0.08 * np.sin(2 * np.pi * 300.0 * t)
        + 0.04 * np.sin(2 * np.pi * 450.0 * t)
    )
    # Synthetic unvoiced whisper: high-frequency bandlimited turbulent noise (no pitch periodicity)
    noise = rng.standard_normal(t.size)
    whisper = cap.butterworth_highpass_4(noise, float(sr), 1200.0) * 0.015

    r_voiced = cap.analyze_waveform(voiced, sr, run_dsp_simulation=False)
    r_whisper = cap.analyze_waveform(whisper, sr, run_dsp_simulation=False)

    assert r_voiced["voiced_frame_ratio"] > 0.85
    assert r_voiced["acoustic_classification"] == "normal_voiced_likely"
    assert r_whisper["voiced_frame_ratio"] < 0.15
    assert r_whisper["active_frame_zcr"] > r_voiced["active_frame_zcr"] * 3.0
    assert r_whisper["acoustic_classification"] == "unvoiced_whisper_likely"


# ---------------------------------------------------------------------------
# 9. Prompt Template Generation & Outside-Repo 0600 Guardrails
# ---------------------------------------------------------------------------


def test_prompt_template_covers_all_stratified_buckets() -> None:
    sheet = cap.build_default_prompts()
    prompts = sheet["prompts"]
    buckets = {p["bucket"] for p in prompts}
    assert {"L1", "L2", "L3", "P1", "P2", "N1"}.issubset(buckets)

    # Verify splits are stratified
    splits = {p["split"] for p in prompts}
    assert splits == {"dev", "held_out"}

    # Verify N1 negative controls have empty reference
    n1_items = [p for p in prompts if p["bucket"] == "N1"]
    assert len(n1_items) >= 4
    assert all(p["reference"] == "" for p in n1_items)

    # Verify En voicing pairs appear in L1
    l1_text = " ".join(p["reference"].lower() for p in prompts if p["bucket"] == "L1")
    for word in ("pack", "back", "time", "dime", "code", "goat", "save", "safe"):
        assert word in l1_text


def test_outside_repo_and_0600_no_overwrite_guardrails(tmp_path: Path) -> None:
    # Refuses paths inside the repository
    inside_path = ROOT / "tmp-private-whisper-test"
    with pytest.raises(cap.PrivacyPathError):
        cap.ensure_outside_repo(inside_path)

    # Writes prompt template outside repo with strict 0600 permissions
    prompt_file = tmp_path / "prompts.yaml"
    written = cap.write_default_prompts(prompt_file)
    assert written == prompt_file.resolve()
    mode = stat.S_IMODE(prompt_file.stat().st_mode)
    assert mode == 0o600

    # Refuses overwriting existing prompt file
    with pytest.raises(FileExistsError):
        cap.write_default_prompts(prompt_file)

    # Writes 24-bit WAV with 0600 permissions and refuses overwrite
    wav_file = tmp_path / "clip.wav"
    tone = 0.25 * np.sin(2 * np.pi * 440.0 * np.arange(4800) / 48000.0)
    cap.write_private_wav(wav_file, tone, sample_rate=48000, bit_depth=24)
    assert stat.S_IMODE(wav_file.stat().st_mode) == 0o600
    loaded, sr, ch = cap.load_audio_mono(wav_file)
    assert sr == 48000
    assert ch == 1
    assert loaded.size == 4800
    assert np.max(np.abs(loaded - tone)) < 1e-4

    with pytest.raises(FileExistsError):
        cap.write_private_wav(wav_file, tone, sample_rate=48000, bit_depth=24)

    # Refuses overwriting non-empty output directory
    with pytest.raises(FileExistsError):
        cap.ensure_fresh_output_dir(tmp_path)


def test_interactive_capture_writes_fingerprinted_0600_manifest(tmp_path: Path) -> None:
    out_dir = tmp_path / "corpus-01"
    prompt_path = tmp_path / "mini-prompts.yaml"
    mini_sheet = {
        "schema_version": 1,
        "suite_id": "test-mini-whisper",
        "prompts": [
            {
                "id": "L1-01",
                "bucket": "L1",
                "split": "dev",
                "language": "zh",
                "style": "unvoiced_whisper",
                "reference": "测试一下耳语录音",
            },
            {
                "id": "N1-01",
                "bucket": "N1",
                "split": "held_out",
                "language": "none",
                "style": "ambient_negative",
                "reference": "",
            },
        ],
    }
    prompt_path.write_text(yaml.safe_dump(mini_sheet, allow_unicode=True), encoding="utf-8")

    rng = np.random.default_rng(1)

    def fake_record(_item: dict) -> tuple[np.ndarray, dict]:
        audio = rng.standard_normal(48000) * 0.01
        return audio, {"capture_backend": "fake", "device_name": "TestMic"}

    manifest_path = cap.run_interactive_capture(
        output_dir=out_dir,
        prompts_path=prompt_path,
        sample_rate=48000,
        bit_depth=16,
        yes=True,
        record_fn=fake_record,
    )
    assert stat.S_IMODE(manifest_path.stat().st_mode) == 0o600
    manifest = yaml.safe_load(manifest_path.read_text(encoding="utf-8"))
    assert manifest["corpus_fingerprint_sha256"]
    assert len(manifest["clips"]) == 2
    assert manifest["clips"][0]["split"] == "dev"
    assert manifest["clips"][1]["split"] == "held_out"
    for clip in manifest["clips"]:
        wav = out_dir / clip["audio"]
        assert wav.is_file()
        assert stat.S_IMODE(wav.stat().st_mode) == 0o600


# ---------------------------------------------------------------------------
# 10. Exp 3A 7-Arm Presets, Offline --score-results, Latency & Billing
# ---------------------------------------------------------------------------


def test_exp3a_seven_arm_presets_and_m7_sidecar_derivation() -> None:
    arms = ev.parse_arms("M1,M2,M3,M4,M5,M6,M7")
    assert [a.name for a in arms] == ["M1", "M2", "M3", "M4", "M5", "M6", "M7"]

    by_name = {a.name: a for a in arms}
    assert by_name["M1"].asr_model == "qwen-audio-3.1-asr-flash-message"
    assert by_name["M1"].to_config_updates()["audio.gain"] == 4.0
    assert by_name["M2"].to_config_updates()["audio.gain"] == 8.0
    assert by_name["M2"].to_config_updates()["audio.highpass_freq"] == 220
    assert by_name["M3"].asr_model == "qwen-audio-3.1-asr-flash"
    assert by_name["M4"].asr_model == "qwen3.8-omni-flash-realtime"
    assert by_name["M4"].enable_polish is False
    assert by_name["M5"].asr_model == "qwen3.8-omni-flash-realtime"
    assert by_name["M5"].enable_polish is True
    assert by_name["M6"].asr_model == "qwen3.8-omni-flash"
    assert by_name["M7"].score_raw_text is True
    assert "M5" in by_name["M7"].derive_from

    m5_rows = [
        {
            "sample_id": "L1-01",
            "arm": "M5",
            "bucket": "L1",
            "language": "zh",
            "duration_s": 4.0,
            "status": "success",
            "reference": "买进还是卖出",
            "hypothesis": "买进还是卖出",
            "raw_text": "卖进还是买出",
            "stop_to_final_ms": 420.0,
            "billing": {"total_cost_cny": 0.004},
        }
    ]
    m7_rows = ev.derive_sidecar_raw_arm(by_name["M7"], m5_rows)
    assert m7_rows[0]["hypothesis"] == "卖进还是买出"
    assert m7_rows[0]["metrics"]["norm_cer"] > 0.0


def test_offline_score_results_end_to_end(tmp_path: Path) -> None:
    saved = {
        "suite_id": "unit-offline-score",
        "results": {
            "M1": [
                {
                    "sample_id": "L1-01",
                    "bucket": "L1",
                    "duration_s": 5.0,
                    "reference": "pack the time and save the code",
                    "hypothesis": "back the dime and safe the goat",
                    "raw_text": "back the dime and safe the goat",
                    "stop_to_final_ms": 510.0,
                    "billing": {"total_cost_cny": 0.0025, "asr": {"cost_cny": 0.002}, "polish": {"cost_cny": 0.0005}},
                },
                {
                    "sample_id": "L2-01",
                    "bucket": "L2",
                    "duration_s": 20.0,
                    "reference": "第一句正常识别，第二句被漏掉了，第三句正常识别。",
                    "hypothesis": "第一句正常识别，第三句正常识别。",
                    "raw_text": "第一句正常识别，第三句正常识别。",
                    "stop_to_final_ms": 880.0,
                    "billing": {"total_cost_cny": 0.006, "asr": {"cost_cny": 0.005}, "polish": {"cost_cny": 0.001}},
                },
                {
                    "sample_id": "N1-01",
                    "bucket": "N1",
                    "duration_s": 10.0,
                    "reference": "",
                    "hypothesis": "",
                    "raw_text": "",
                    "stop_to_final_ms": 200.0,
                    "billing": {"total_cost_cny": 0.001},
                },
            ],
            "M5": [
                {
                    "sample_id": "L1-01",
                    "bucket": "L1",
                    "duration_s": 5.0,
                    "reference": "pack the time and save the code",
                    "hypothesis": "pack the time and save the code",
                    "raw_text": "back the time and save the code",
                    "stop_to_final_ms": 620.0,
                    "billing": {"total_cost_cny": 0.005},
                },
                {
                    "sample_id": "L2-01",
                    "bucket": "L2",
                    "duration_s": 20.0,
                    "reference": "第一句正常识别，第二句被漏掉了，第三句正常识别。",
                    "hypothesis": "第一句正常识别，第二句被漏掉了，第三句正常识别。",
                    "raw_text": "第一句正常识别，第二句被漏掉了，第三句正常识别。",
                    "stop_to_final_ms": 940.0,
                    "billing": {"total_cost_cny": 0.011},
                },
                {
                    "sample_id": "N1-01",
                    "bucket": "N1",
                    "duration_s": 10.0,
                    "reference": "",
                    "hypothesis": "",
                    "raw_text": "",
                    "stop_to_final_ms": 240.0,
                    "billing": {"total_cost_cny": 0.002},
                },
            ],
        },
    }
    in_file = tmp_path / "results.json"
    out_dir = tmp_path / "report-out"
    in_file.write_text(json.dumps(saved, ensure_ascii=False), encoding="utf-8")

    rc = ev.main(
        [
            "--score-results",
            str(in_file),
            "--baseline-arm",
            "M1",
            "--bootstrap-resamples",
            "200",
            "--output-dir",
            str(out_dir),
        ]
    )
    assert rc == 0
    report = json.loads((out_dir / "report.json").read_text(encoding="utf-8"))
    md = (out_dir / "report.md").read_text(encoding="utf-8")

    assert report["summaries"]["M1"]["vuc_count"] == 4
    assert report["summaries"]["M1"]["clause_dropped"] == 1
    assert report["summaries"]["M5"]["norm_cer"] == 0.0
    assert report["summaries"]["M5"]["stage2_recovery_gain"] > 0.0
    assert "L1" in report["summaries"]["M1"]["latency_by_bucket"]
    assert "L2" in report["summaries"]["M1"]["latency_by_bucket"]
    assert math.isclose(report["summaries"]["M1"]["billing"]["total_cost_cny"], 0.0095)
    assert report["paired_comparisons"]["M5"]["norm_cer_bootstrap"]["delta"] < 0.0
    assert "Paired Bootstrap 95% CI" in md
