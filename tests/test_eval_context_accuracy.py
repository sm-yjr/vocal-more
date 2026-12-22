from __future__ import annotations

import json
from pathlib import Path
import struct
import sys
import wave

import pytest
import yaml

from scripts import eval_context_accuracy as ev


REPO_ROOT = Path(__file__).resolve().parents[1]
MANIFEST_PATH = REPO_ROOT / "eval" / "context-accuracy-manifest.yaml"


def _write_pcm16_wav(path: Path, *, duration_ms: int = 120) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    num_samples = int(ev.SAMPLE_RATE_HZ * duration_ms / 1000)
    frames = struct.pack("<" + "h" * num_samples, *([1000] * num_samples))
    with wave.open(str(path), "wb") as wav:
        wav.setnchannels(1)
        wav.setsampwidth(2)
        wav.setframerate(ev.SAMPLE_RATE_HZ)
        wav.writeframes(frames)


def test_real_context_manifest_schema_and_coverage() -> None:
    manifest = ev.load_context_manifest(MANIFEST_PATH)

    assert manifest.schema_version == 1
    assert manifest.suite_id == "vocal-more-context-accuracy-v1"
    assert len(manifest.samples) == 23

    ids = [sample.id for sample in manifest.samples]
    assert len(set(ids)) == 23

    ide_samples = [s for s in manifest.samples if "ide" in s.tags]
    single_hump_samples = [s for s in manifest.samples if "single_hump_en" in s.tags]
    zh_proper_samples = [
        s
        for s in manifest.samples
        if "zh_proper_noun" in s.tags
        and "cross_turn" not in s.tags
        and "visible_ui" not in s.tags
    ]
    selected_samples = [s for s in manifest.samples if "selected_text" in s.tags]
    cross_turn_samples = [s for s in manifest.samples if "cross_turn" in s.tags]
    anti_context_samples = [s for s in manifest.samples if "anti_context" in s.tags]
    visible_ui_samples = [s for s in manifest.samples if "visible_ui" in s.tags]

    assert len(ide_samples) == 4
    assert len(single_hump_samples) == 3
    assert len(zh_proper_samples) == 4
    assert len(selected_samples) == 3
    assert len(cross_turn_samples) == 2
    assert len(anti_context_samples) == 5
    assert len(visible_ui_samples) == 3

    for sample in manifest.samples:
        assert sample.audio.startswith("generated/context/")
        assert sample.audio.endswith(".wav")
        assert sample.tts_voice in {"Tingting", "Samantha"}
        assert sample.expected_terms or sample.forbidden_terms
        assert sample.cursor_context.app_name
        assert sample.cursor_context.app_bundle_id
        assert sample.cursor_context.has_content()
        for term in sample.expected_terms:
            assert term in sample.reference_text
        for term in sample.forbidden_terms:
            assert term.casefold() not in sample.reference_text.casefold()

    for sample in anti_context_samples:
        assert sample.forbidden_terms

    # Selected-text samples must actually populate selected_text
    for sample in selected_samples:
        assert sample.cursor_context.selected_text
        assert not sample.cursor_context.before_cursor

    # Visible UI samples must use empty composer + populated visible_text
    visible_ui_ids = {sample.id for sample in visible_ui_samples}
    assert visible_ui_ids == {
        "zh_t3code_read_visible_ui",
        "zh_t3code_visible_ui_anti_bias",
        "zh_electron_visible_ui_homophone",
    }
    for sample in visible_ui_samples:
        assert sample.cursor_context.before_cursor == ""
        assert sample.cursor_context.after_cursor == ""
        assert sample.cursor_context.selected_text == ""
        assert sample.cursor_context.visible_text.strip()
        if "anti_context" in sample.tags:
            for term in sample.forbidden_terms:
                assert term in sample.cursor_context.visible_text
        else:
            for term in sample.expected_terms:
                assert term in sample.cursor_context.visible_text
                assert term not in sample.cursor_context.window_title

    # Cross-turn pair must share turn_group & app_bundle_id, and turn 2 relies on recent_turns
    turn1, turn2 = sorted(cross_turn_samples, key=lambda s: s.turn_index or 0)
    assert turn1.turn_group and turn1.turn_group == turn2.turn_group
    assert turn1.cursor_context.app_bundle_id == turn2.cursor_context.app_bundle_id
    assert turn1.cursor_context.before_cursor
    assert turn2.cursor_context.before_cursor == ""
    assert turn2.cursor_context.selected_text == ""
    for term in turn2.expected_terms:
        assert term not in turn2.cursor_context.window_title


def test_manifest_validation_rejects_malformed_entries(tmp_path: Path) -> None:
    bad_manifest = tmp_path / "bad.yaml"
    bad_manifest.write_text(
        yaml.safe_dump(
            {
                "schema_version": 1,
                "suite_id": "bad",
                "samples": [
                    {
                        "id": "dup",
                        "audio": "a.wav",
                        "reference_text": "hello",
                        "expected_terms": [],
                        "tags": ["ide"],
                        "cursor_context": {
                            "app_name": "Cursor",
                            "app_bundle_id": "com.test",
                            "window_title": "a.rs",
                            "before_cursor": "",
                            "after_cursor": "",
                            "selected_text": "",
                        },
                    }
                ],
            }
        ),
        encoding="utf-8",
    )
    with pytest.raises(ev.ManifestError, match="expected_terms"):
        ev.load_context_manifest(bad_manifest)

    bad_visible = tmp_path / "bad_visible.yaml"
    bad_visible.write_text(
        yaml.safe_dump(
            {
                "schema_version": 1,
                "suite_id": "bad-visible",
                "samples": [
                    {
                        "id": "v1",
                        "audio": "a.wav",
                        "reference_text": "hello VisibleTextBlock",
                        "expected_terms": ["VisibleTextBlock"],
                        "tags": ["visible_ui"],
                        "cursor_context": {
                            "app_name": "T3 Code",
                            "app_bundle_id": "com.t3tools.t3code",
                            "window_title": "T3 Code",
                            "before_cursor": "",
                            "after_cursor": "",
                            "selected_text": "",
                            "visible_text": ["not", "a", "string"],
                        },
                    }
                ],
            }
        ),
        encoding="utf-8",
    )
    with pytest.raises(ev.ManifestError, match="visible_text"):
        ev.load_context_manifest(bad_visible)


def test_cer_and_term_hit_scoring() -> None:
    assert ev.normalize_for_cer("把 ButterworthHighpass4 调低一点！") == "把butterworthhighpass4调低一点"

    # Identical when normalized (punctuation/case differs), non-zero raw CER
    score_case_diff = ev.score_sample(
        reference="把 ButterworthHighpass4 调低一点。",
        hypothesis="把 butterworthhighpass4 调低一点",
        expected_terms=["ButterworthHighpass4"],
    )
    assert score_case_diff["normalized_cer"] == 0.0
    assert score_case_diff["raw_cer"] > 0.0
    assert score_case_diff["term_hit_exact_hits"] == 0
    assert score_case_diff["term_hit_exact_rate"] == 0.0
    assert score_case_diff["term_hit_ci_hits"] == 1
    assert score_case_diff["term_hit_ci_rate"] == 1.0
    assert score_case_diff["missed_terms_exact"] == ["ButterworthHighpass4"]
    assert score_case_diff["missed_terms_ci"] == []

    # Exact match hits both exact and case-insensitive
    score_exact = ev.score_sample(
        reference="在 provider.rs 检查 tail_padding_ms。",
        hypothesis="在 provider.rs 检查 tail_padding_ms。",
        expected_terms=["provider.rs", "tail_padding_ms"],
    )
    assert score_exact["raw_cer"] == 0.0
    assert score_exact["normalized_cer"] == 0.0
    assert score_exact["unbiased_cer"] == 0.0
    assert score_exact["term_hit_exact_rate"] == 1.0
    assert score_exact["term_hit_ci_rate"] == 1.0
    assert score_exact["false_alarm_rate"] is None

    # Anti-context false alarm + unbiased background CER detection
    score_overbias = ev.score_sample(
        reference="We are flying to Tokyo next week.",
        hypothesis="We are flying to Tokio next week.",
        expected_terms=["Tokyo"],
        forbidden_terms=["Tokio", "Sparkle"],
    )
    assert score_overbias["term_hit_exact_rate"] == 0.0
    assert score_overbias["false_alarm_hits"] == 1
    assert score_overbias["false_alarm_total"] == 2
    assert score_overbias["false_alarm_rate"] == pytest.approx(0.5)
    assert score_overbias["triggered_forbidden_terms"] == ["Tokio"]

    # Over-correction on unbiased background words (like zh_feishu_bitable) raises unbiased_cer
    score_overcorrect = ev.score_sample(
        reference="压测结果整理完以后直接同步到飞书多维表格里。",
        hypothesis="压测结果整理完后，直接同步到飞书多维表格。",
        expected_terms=["飞书多维表格"],
    )
    assert score_overcorrect["term_hit_exact_rate"] == 1.0
    assert score_overcorrect["unbiased_cer"] > 0.1

    # Misrecognizing a biased term must NOT leak into unbiased background CER
    score_biased_only_miss = ev.score_sample(
        reference="把 ButterworthHighpass4 的截止频率调低一点，再检查 tail_padding_ms 参数。",
        hypothesis="把 Butterworth Highpass 的截止频率调低一点，再检查 tail padding ms 参数。",
        expected_terms=["ButterworthHighpass4", "tail_padding_ms"],
    )
    assert score_biased_only_miss["term_hit_exact_hits"] == 0
    assert score_biased_only_miss["normalized_cer"] > 0.0
    assert score_biased_only_miss["unbiased_cer"] == 0.0


def test_percentile_and_markdown_rendering() -> None:
    assert ev.percentile([], 50.0) is None
    assert ev.percentile([42.0], 95.0) == 42.0
    assert ev.percentile([10.0, 20.0, 30.0, 40.0], 50.0) == pytest.approx(25.0)
    assert ev.percentile([10.0, 20.0, 30.0, 40.0], 95.0) == pytest.approx(38.5)

    sample_off = {
        "sample_id": "s1",
        "profile": "off",
        "status": "success",
        "skip_reason": "",
        "reference_text": "用 Tokio 跑任务。",
        "hypothesis": "用 tokio 跑任务",
        "raw_text": "用 tokio 跑任务",
        "expected_terms": ["Tokio"],
        "tags": ["proper_noun"],
        "stop_to_final_ms": 120.0,
        "context_accepted": None,
        "metrics": ev.score_sample("用 Tokio 跑任务。", "用 tokio 跑任务", ["Tokio"]),
        "error": "",
    }
    sample_async = {
        "sample_id": "s1",
        "profile": "cursor_async",
        "status": "success",
        "skip_reason": "",
        "reference_text": "用 Tokio 跑任务。",
        "hypothesis": "用 Tokio 跑任务。",
        "raw_text": "用 Tokio 跑任务。",
        "expected_terms": ["Tokio"],
        "tags": ["proper_noun"],
        "stop_to_final_ms": 125.0,
        "context_accepted": True,
        "metrics": ev.score_sample("用 Tokio 跑任务。", "用 Tokio 跑任务。", ["Tokio"]),
        "error": "",
    }
    sample_screen_skip = {
        "sample_id": "s1",
        "profile": "screen",
        "status": "skipped",
        "skip_reason": "no screen_image configured for sample",
        "reference_text": "用 Tokio 跑任务。",
        "hypothesis": "",
        "raw_text": "",
        "expected_terms": ["Tokio"],
        "tags": ["proper_noun"],
        "stop_to_final_ms": None,
        "context_accepted": None,
        "error": "",
    }

    results = {
        "off": [sample_off],
        "cursor_async": [sample_async],
        "screen": [sample_screen_skip],
    }
    summaries = {name: ev.aggregate_profile(name, rows) for name, rows in results.items()}
    deltas = ev.compute_deltas(results, baseline="off")

    assert deltas["cursor_async"]["matched_samples"] == 1
    assert deltas["cursor_async"]["term_hit_exact_rate_delta"] == pytest.approx(1.0)
    assert deltas["cursor_async"]["stop_to_final_ms_p50_delta"] == pytest.approx(5.0)
    assert deltas["screen"]["matched_samples"] == 0

    report = {
        "schema_version": 1,
        "suite_id": "unit-test-suite",
        "timestamp_utc": "2026-12-11T00:00:00+00:00",
        "mode": "fixture",
        "config": {
            "profiles": ["off", "cursor_async", "screen"],
            "context_delay_ms": 15.0,
            "chunk_interval_ms": 0.0,
            "pace_realtime": False,
        },
        "summaries": summaries,
        "deltas_vs_off": deltas,
        "results": results,
    }
    md = ev.render_markdown_report(report)
    assert "## Profile Summary" in md
    assert "## Delta vs `off`" in md
    assert "## Per-Sample Breakdown" in md
    assert "skipped 1 sample(s) without `screen_image`" in md
    assert "+100.00%" in md


def test_load_api_key_prefers_env_and_reads_config_file(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    cfg = tmp_path / "config.yaml"
    cfg.write_text("api_key: sk-from-config\n", encoding="utf-8")

    monkeypatch.delenv("DASHSCOPE_API_KEY", raising=False)
    assert ev.load_api_key(cfg) == "sk-from-config"

    monkeypatch.setenv("DASHSCOPE_API_KEY", "sk-from-env")
    assert ev.load_api_key(cfg) == "sk-from-env"


MOCK_BACKEND_SCRIPT = r"""
import base64
import json
import sys

config = {
    "cursor_context_enabled": False,
    "screen_context_enabled": False,
    "enable_polish": True,
    "llm.level": "minimal",
}
generation = 0
active = None
recent_turns = {}  # app_bundle_id -> list[str]


def send(obj):
    sys.stdout.write(json.dumps(obj, ensure_ascii=False) + "\n")
    sys.stdout.flush()


for raw_line in sys.stdin:
    line = raw_line.strip()
    if not line:
        continue
    req = json.loads(line)
    req_id = req.get("id")
    method = req.get("method")
    params = req.get("params") or {}

    if method == "shutdown":
        send({"jsonrpc": "2.0", "id": req_id, "result": {"ok": True, "closed": True}})
        break

    if method == "set_config_batch":
        updates = params.get("updates") or {}
        if isinstance(updates, dict):
            config.update(updates)
        send({"jsonrpc": "2.0", "id": req_id, "result": {"ok": True}})
        continue

    if method == "start":
        generation += 1
        active = {
            "generation": generation,
            "source": params.get("source"),
            "cursor_context": params.get("cursor_context") if config.get("cursor_context_enabled") else None,
            "await_cursor_context": bool(params.get("await_cursor_context")),
            "screen_context": bool(params.get("screen_context")),
            "screen_frames": 0,
            "pcm_bytes": 0,
        }
        send({"jsonrpc": "2.0", "id": req_id, "result": {"ok": True, "generation": generation}})
        continue

    if method == "append_screen_frame":
        assert active is not None and active["screen_context"]
        assert params.get("generation") == active["generation"]
        raw_img = base64.b64decode(params["jpeg_base64"])
        assert len(raw_img) > 0
        active["screen_frames"] += 1
        send({"jsonrpc": "2.0", "id": req_id, "result": {"accepted": True}})
        continue

    if method == "update_session_context":
        if (
            active is None
            or params.get("generation") != active["generation"]
            or not config.get("cursor_context_enabled")
        ):
            send({"jsonrpc": "2.0", "id": req_id, "result": {"accepted": False}})
            continue
        active["cursor_context"] = params.get("snapshot")
        send({"jsonrpc": "2.0", "id": req_id, "result": {"accepted": True}})
        continue

    if method == "append":
        assert active is not None
        assert params.get("generation") == active["generation"]
        b64 = params["pcm_base64"]
        assert len(b64) <= 1712
        active["pcm_bytes"] += len(base64.b64decode(b64))
        send({"jsonrpc": "2.0", "id": req_id, "result": {"accepted": True}})
        continue

    if method == "finish":
        assert active is not None
        gen = active["generation"]
        ctx = active["cursor_context"] or {}
        bundle = ctx.get("app_bundle_id") or ""
        blob = " ".join(
            [
                ctx.get("window_title", ""),
                ctx.get("before_cursor", ""),
                ctx.get("selected_text", ""),
                ctx.get("visible_text", ""),
                *recent_turns.get(bundle, []),
            ]
        )
        polish = config.get("llm.level") == "balanced"
        send({"jsonrpc": "2.0", "id": req_id, "result": {"ok": True}})

        # Synthesize deterministic A/B outcomes based on actual context received:
        if active["screen_frames"] > 0:
            raw_text = "检查 ButterworthHighpass4 参数"
            final_text = "检查 ButterworthHighpass4 参数。"
        elif "VisibleTextBlock" in ctx.get("visible_text", ""):
            if active["pcm_bytes"] == 8960:
                raw_text = "今晚去老城区吃砂锅粥。"
                final_text = raw_text
            else:
                raw_text = "把 VisibleTextBlock 传给模型。"
                final_text = raw_text
        elif "ButterworthHighpass4" in blob:
            raw_text = "检查 butterworthhighpass4 参数"
            final_text = "检查 ButterworthHighpass4 参数。" if polish else "检查 ButterworthHighpass4 参数"
        elif "启明声学引擎" in blob and not ctx.get("before_cursor"):
            # Turn 2 resolved via cross-turn recent_turns!
            raw_text = "让沈知秋核对启明声学引擎延迟"
            final_text = "让沈知秋核对启明声学引擎延迟。"
        elif "启明声学引擎" in blob:
            # Turn 1 resolved via before_cursor!
            raw_text = "沈知秋发布了启明声学引擎"
            final_text = "沈知秋发布了启明声学引擎。"
        elif ctx.get("window_title") == "#release-notes":
            # Turn 2 without context / off
            raw_text = "让陈知秋核对启明引擎延迟"
            final_text = raw_text
        else:
            # Sample 1, Turn 1, or visible_text samples with context disabled (`off`)
            if active["pcm_bytes"] == 3840:
                raw_text = "检查 butterworth highpass 4 参数"
            elif active["pcm_bytes"] == 5120:
                raw_text = "陈知秋发布了起名声学引擎"
            elif active["pcm_bytes"] == 7680:
                raw_text = "把 visible text block 传给模型。"
            elif active["pcm_bytes"] == 8960:
                raw_text = "今晚去老城区吃砂锅粥。"
            else:
                raw_text = "让陈知秋核对起名引擎延迟"
            final_text = raw_text

        if config.get("cursor_context_enabled") and bundle:
            recent_turns.setdefault(bundle, []).append(final_text)

        send(
            {
                "jsonrpc": "2.0",
                "method": "final_result",
                "params": {
                    "generation": gen,
                    "text": final_text,
                    "raw_text": raw_text,
                },
            }
        )
        active = None
        continue

    if method == "cancel":
        active = None
        send({"jsonrpc": "2.0", "id": req_id, "result": {"ok": True}})
        continue

    send(
        {
            "jsonrpc": "2.0",
            "id": req_id,
            "error": {"code": -32601, "message": f"unknown method: {method}"},
        }
    )
"""


def test_end_to_end_jsonrpc_evaluation_and_cross_turn_profiles(tmp_path: Path) -> None:
    mock_backend = tmp_path / "mock_backend.py"
    mock_backend.write_text(MOCK_BACKEND_SCRIPT, encoding="utf-8")

    # Distinct PCM durations so mock backend identifies samples cleanly when `off`:
    # 120ms = 3840 bytes, 160ms = 5120 bytes, 200ms = 6400 bytes
    _write_pcm16_wav(tmp_path / "audio" / "s_ide.wav", duration_ms=120)
    _write_pcm16_wav(tmp_path / "audio" / "s_t1.wav", duration_ms=160)
    _write_pcm16_wav(tmp_path / "audio" / "s_t2.wav", duration_ms=200)

    screen_jpg = tmp_path / "screens" / "s_ide.jpg"
    screen_jpg.parent.mkdir(parents=True, exist_ok=True)
    screen_jpg.write_bytes(b"\xff\xd8\xff\xe0MOCKJPEG\xff\xd9")

    manifest_file = tmp_path / "manifest.yaml"
    manifest_file.write_text(
        yaml.safe_dump(
            {
                "schema_version": 1,
                "suite_id": "mock-e2e-suite",
                "truth_version": "2026-12-11",
                "samples": [
                    {
                        "id": "s_ide",
                        "audio": "audio/s_ide.wav",
                        "tts_voice": "Tingting",
                        "tts_text": "检查 ButterworthHighpass4 参数。",
                        "reference_text": "检查 ButterworthHighpass4 参数。",
                        "expected_terms": ["ButterworthHighpass4"],
                        "tags": ["ide"],
                        "cursor_context": {
                            "app_name": "Cursor",
                            "app_bundle_id": "com.cursor",
                            "window_title": "dsp.rs",
                            "before_cursor": "ButterworthHighpass4::new()",
                            "after_cursor": "",
                            "selected_text": "",
                        },
                        "screen_image": "screens/s_ide.jpg",
                    },
                    {
                        "id": "s_t1",
                        "audio": "audio/s_t1.wav",
                        "tts_voice": "Tingting",
                        "tts_text": "沈知秋发布了启明声学引擎。",
                        "reference_text": "沈知秋发布了启明声学引擎。",
                        "expected_terms": ["沈知秋", "启明声学引擎"],
                        "tags": ["cross_turn", "turn_1"],
                        "turn_group": "qiming",
                        "turn_index": 1,
                        "cursor_context": {
                            "app_name": "Slack",
                            "app_bundle_id": "com.slack",
                            "window_title": "#release-notes",
                            "before_cursor": "启明声学引擎 负责人 沈知秋",
                            "after_cursor": "",
                            "selected_text": "",
                        },
                        "screen_image": None,
                    },
                    {
                        "id": "s_t2",
                        "audio": "audio/s_t2.wav",
                        "tts_voice": "Tingting",
                        "tts_text": "让沈知秋核对启明声学引擎延迟。",
                        "reference_text": "让沈知秋核对启明声学引擎延迟。",
                        "expected_terms": ["沈知秋", "启明声学引擎"],
                        "tags": ["cross_turn", "turn_2"],
                        "turn_group": "qiming",
                        "turn_index": 2,
                        "cursor_context": {
                            "app_name": "Slack",
                            "app_bundle_id": "com.slack",
                            "window_title": "#release-notes",
                            "before_cursor": "",
                            "after_cursor": "",
                            "selected_text": "",
                        },
                        "screen_image": None,
                    },
                ],
            },
            allow_unicode=True,
        ),
        encoding="utf-8",
    )

    manifest = ev.load_context_manifest(manifest_file)
    profiles = ev.parse_profiles("off,cursor_sync,cursor_async,cursor_polish,screen")

    def client_factory(_profile: ev.ProfileSpec, _data_dir: Path) -> ev.JsonRpcBackendClient:
        return ev.JsonRpcBackendClient([sys.executable, "-u", str(mock_backend)])

    report = ev.evaluate_profiles(
        manifest,
        profiles,
        client_factory=client_factory,
        context_delay_ms=5.0,
        chunk_interval_ms=0.0,
        pace_realtime=False,
        sample_timeout_s=10.0,
        mode="fixture",
    )

    summaries = report["summaries"]
    assert summaries["off"]["success_count"] == 3
    assert summaries["off"]["term_hit_exact_rate"] == 0.0

    # Sync, async, and polish all recover both IDE term and cross-turn pair!
    for prof_name in ("cursor_sync", "cursor_async", "cursor_polish"):
        assert summaries[prof_name]["success_count"] == 3
        assert summaries[prof_name]["failed_count"] == 0
        assert summaries[prof_name]["term_hit_exact_rate"] == 1.0
        assert summaries[prof_name]["normalized_cer"] == 0.0
        assert summaries[prof_name]["stop_to_final_ms_p50"] is not None

    # Polish achieves 0 raw CER (fixes trailing period), strictly better than cursor_async
    assert summaries["cursor_polish"]["raw_cer"] == 0.0
    assert summaries["cursor_polish"]["raw_cer"] < summaries["cursor_async"]["raw_cer"]

    # Async profiles actually sent update_session_context and got accepted=True
    for row in report["results"]["cursor_async"]:
        assert row["context_accepted"] is True

    # Screen profile ran on s_ide (which has screen_image) and cleanly skipped the other 2
    assert summaries["screen"]["success_count"] == 1
    assert summaries["screen"]["skipped_count"] == 2
    assert summaries["screen"]["term_hit_exact_rate"] == 1.0

    # Deltas vs off: positive term hit gain and negative CER delta
    deltas = report["deltas_vs_off"]
    assert deltas["cursor_async"]["matched_samples"] == 3
    assert deltas["cursor_async"]["term_hit_exact_rate_delta"] == pytest.approx(1.0)
    assert deltas["cursor_async"]["normalized_cer_delta"] < 0.0
    assert deltas["screen"]["matched_samples"] == 1
    assert deltas["screen"]["term_hit_exact_rate_delta"] == pytest.approx(1.0)

    # Write JSON and Markdown reports cleanly
    out_dir = tmp_path / "out"
    json_path, md_path = ev.write_report_files(report, out_dir)
    loaded = json.loads(json_path.read_text(encoding="utf-8"))
    assert loaded["suite_id"] == "mock-e2e-suite"
    md_text = md_path.read_text(encoding="utf-8")
    assert "mock-e2e-suite" in md_text
    assert "`cursor_async`" in md_text
    assert "`cursor_polish`" in md_text
    assert "skipped 2 sample(s)" in md_text


def test_visible_text_forwarding_and_slice_report(tmp_path: Path) -> None:
    snap_without = ev.CursorContextSnapshot(
        app_name="T3 Code",
        app_bundle_id="com.t3tools.t3code",
        window_title="",
        before_cursor="",
        after_cursor="",
        selected_text="",
    )
    assert not snap_without.has_content()
    assert "visible_text" not in snap_without.to_dict()

    snap_with = ev.CursorContextSnapshot(
        app_name="T3 Code",
        app_bundle_id="com.t3tools.t3code",
        window_title="",
        before_cursor="",
        after_cursor="",
        selected_text="",
        visible_text="VisibleTextBlock payload",
    )
    assert snap_with.has_content()
    assert snap_with.to_dict()["visible_text"] == "VisibleTextBlock payload"

    mock_backend = tmp_path / "mock_backend.py"
    mock_backend.write_text(MOCK_BACKEND_SCRIPT, encoding="utf-8")

    # 240ms = 7680 bytes (target visible_ui), 280ms = 8960 bytes (anti_bias visible_ui)
    _write_pcm16_wav(tmp_path / "audio" / "s_vis_target.wav", duration_ms=240)
    _write_pcm16_wav(tmp_path / "audio" / "s_vis_anti.wav", duration_ms=280)

    manifest_file = tmp_path / "visible_manifest.yaml"
    manifest_file.write_text(
        yaml.safe_dump(
            {
                "schema_version": 1,
                "suite_id": "mock-visible-ui-suite",
                "truth_version": "2026-12-22",
                "samples": [
                    {
                        "id": "s_vis_target",
                        "audio": "audio/s_vis_target.wav",
                        "tts_voice": "Tingting",
                        "tts_text": "把 VisibleTextBlock 传给模型。",
                        "reference_text": "把 VisibleTextBlock 传给模型。",
                        "expected_terms": ["VisibleTextBlock"],
                        "tags": ["visible_ui", "electron"],
                        "cursor_context": {
                            "app_name": "T3 Code (Nightly)",
                            "app_bundle_id": "com.t3tools.t3code",
                            "window_title": "vocal-more — T3 Code",
                            "before_cursor": "",
                            "after_cursor": "",
                            "selected_text": "",
                            "visible_text": "pub struct VisibleTextBlock { pub text: String }",
                        },
                        "screen_image": None,
                    },
                    {
                        "id": "s_vis_anti",
                        "audio": "audio/s_vis_anti.wav",
                        "tts_voice": "Tingting",
                        "tts_text": "今晚去老城区吃砂锅粥。",
                        "reference_text": "今晚去老城区吃砂锅粥。",
                        "expected_terms": ["砂锅粥"],
                        "forbidden_terms": ["VisibleTextBlock"],
                        "tags": ["visible_ui", "anti_context", "electron"],
                        "cursor_context": {
                            "app_name": "T3 Code (Nightly)",
                            "app_bundle_id": "com.t3tools.t3code",
                            "window_title": "vocal-more — T3 Code",
                            "before_cursor": "",
                            "after_cursor": "",
                            "selected_text": "",
                            "visible_text": "pub struct VisibleTextBlock { pub text: String }",
                        },
                        "screen_image": None,
                    },
                ],
            },
            allow_unicode=True,
        ),
        encoding="utf-8",
    )

    manifest = ev.load_context_manifest(manifest_file)
    profiles = ev.parse_profiles("off,cursor_sync,cursor_async")

    def client_factory(_profile: ev.ProfileSpec, _data_dir: Path) -> ev.JsonRpcBackendClient:
        return ev.JsonRpcBackendClient([sys.executable, "-u", str(mock_backend)])

    report = ev.evaluate_profiles(
        manifest,
        profiles,
        client_factory=client_factory,
        context_delay_ms=5.0,
        chunk_interval_ms=0.0,
        pace_realtime=False,
        sample_timeout_s=10.0,
        mode="fixture",
    )

    visible_slice = report["slices"]["visible_ui"]
    assert visible_slice["summaries"]["off"]["term_hit_exact_hits"] == 1
    assert visible_slice["summaries"]["off"]["term_total"] == 2
    assert visible_slice["summaries"]["cursor_sync"]["term_hit_exact_rate"] == 1.0
    assert visible_slice["summaries"]["cursor_async"]["term_hit_exact_rate"] == 1.0
    assert visible_slice["summaries"]["cursor_async"]["false_alarm_rate"] == 0.0
    assert visible_slice["summaries"]["cursor_async"]["unbiased_cer"] == 0.0
    assert visible_slice["deltas_vs_off"]["cursor_async"]["term_hit_exact_rate_delta"] == pytest.approx(0.5)

    md = ev.render_markdown_report(report)
    assert "## Visible UI Slice (`visible_text`)" in md
    assert "`s_vis_target`" in md
    assert "`s_vis_anti`" in md
