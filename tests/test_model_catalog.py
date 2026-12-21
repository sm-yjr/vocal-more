"""Public dictation choices remain independent of legacy runtime lookup."""

from vocal_more.domain.model_catalog import (
    ASR_MODEL_CATALOG,
    LLM_MODEL_CATALOG,
    asr_model_handles_inline_polish,
    asr_model_uses_single_pass,
    get_asr_model_info,
    get_llm_model_info,
)


def test_dictation_choices_are_realtime_and_single_pass():
    ids = [model["id"] for model in ASR_MODEL_CATALOG]
    assert ids == [
        "qwen-audio-3.1-asr-flash-message",
        "qwen3.8-omni-flash-realtime",
        "qwen-audio-3.1-asr-flash-streaming",
        "qwen3.5-omni-plus-realtime",
        "qwen3.5-omni-flash-realtime",
        "qwen-audio-3.1-realtime-plus",
        "qwen-audio-3.1-realtime-flash",
    ]
    assert all(model["transport"] == "realtime_ws" for model in ASR_MODEL_CATALOG)
    assert all(asr_model_uses_single_pass(model_id) for model_id in ids)
    assert not asr_model_handles_inline_polish(ids[0])
    assert asr_model_handles_inline_polish(ids[1])
    assert not asr_model_handles_inline_polish(ids[2])
    assert get_asr_model_info(ids[0])["pipeline"] == "hybrid_asr"
    assert get_asr_model_info(ids[1])["pipeline"] == "inline_generation"
    assert get_asr_model_info(ids[0])["supports_super_hotwords"] is True
    assert get_asr_model_info(ids[0])["supports_native_disfluency_removal"] is True
    assert get_asr_model_info(ids[0])["supports_vad_tuning"] is True
    assert all(model["protocol"] for model in ASR_MODEL_CATALOG)


def test_hidden_models_remain_readable_for_saved_configs_and_recovery():
    for model_id in ("qwen3-asr-flash", "fun-asr-realtime", "qwen3.5-omni-plus"):
        assert get_asr_model_info(model_id) is not None
        assert model_id not in {model["id"] for model in ASR_MODEL_CATALOG}
    assert not asr_model_uses_single_pass("unknown-model")


def test_qwen38_realtime_routes_to_offline_sibling_for_long_audio():
    """The realtime model's offline fallback is derived by suffix removal."""
    from vocal_more.infrastructure.asr.routing import omni_offline_fallback_model

    assert omni_offline_fallback_model("qwen3.8-omni-flash-realtime") == "qwen3.8-omni-flash"
    assert get_asr_model_info("qwen3.8-omni-flash")["transport"] == "omni_offline"


def test_qwen38_exposes_verified_multimodal_context_capabilities():
    model = get_asr_model_info("qwen3.8-omni-flash-realtime")

    assert model["always_request_response"] is True
    assert model["supports_screen_context"] is True
    assert model["language_count"] == 74
    assert model["chinese_dialect_count"] == 39
    assert model["max_input_tokens"] == 196_608
    assert model["max_audio_turns"] == 100
    assert model["max_audio_seconds"] == 600
    assert model["rollover_audio_seconds"] == 540


def test_omni_realtime_models_use_the_supported_transcription_submodel():
    for model_id in (
        "qwen3.8-omni-flash-realtime",
        "qwen3.5-omni-plus-realtime",
        "qwen3.5-omni-flash-realtime",
    ):
        info = get_asr_model_info(model_id)
        assert info is not None
        assert info["input_audio_transcription_model"] == "qwen3-asr-flash-realtime"
        assert info["transport"] == "realtime_ws"
        assert info["protocol"] == "omni_realtime"
        assert info["handles_inline_polish"] is True


def test_legacy_fast_keeps_its_independent_dated_model_configuration():
    info = get_asr_model_info("qwen3-asr-flash-realtime-2026-02-10")
    assert info is not None
    assert info["id"] == "qwen3-asr-flash-realtime-2026-02-10"
    assert info["display_name"] == "Legacy Fast"
    assert info["supports_transcription_params"] is True
    assert info["input_audio_transcription_model"] is None


def test_llm_catalog_includes_qwen4_max_with_reasoning_effort():
    ids = [model["id"] for model in LLM_MODEL_CATALOG]
    assert ids[:4] == [
        "deepseek-v4.1-flash-1214",
        "qwen3.8-flash",
        "qwen4-max",
        "qwen3.8-max",
    ]

    ds = get_llm_model_info("deepseek-v4.1-flash-1214")
    assert ds["protocol"] == "compatible_chat"
    assert ds["supports_vision"] is True
    assert ds["supports_reasoning_effort"] is False

    info = get_llm_model_info("qwen4-max")
    assert info["id"] == "qwen4-max"
    assert info["display_name"] == "Qwen 4 Max"
    assert info["api"] == "multimodal_conversation"
    assert info["supports_thinking"] is True
    assert info["supports_reasoning_effort"] is True
