"""Tests for smart text polishing."""

from types import SimpleNamespace

import pytest
import yaml


def _mock_generation_response(text: str):
    return SimpleNamespace(
        status_code=200,
        usage=SimpleNamespace(prompt_tokens=10, completion_tokens=5, total_tokens=15),
        output=SimpleNamespace(
            choices=[SimpleNamespace(message=SimpleNamespace(content=text))]
        ),
    )


def _mock_multimodal_response(text: str):
    return SimpleNamespace(
        status_code=200,
        usage=SimpleNamespace(prompt_tokens=10, completion_tokens=5, total_tokens=15),
        output=SimpleNamespace(
            choices=[
                SimpleNamespace(
                    message=SimpleNamespace(content=[{"text": text}])
                )
            ]
        ),
    )


def test_polish_uses_llm_for_short_text_when_enabled(tmp_path, monkeypatch):
    """With only an on/off switch, short utterances should still use the LLM."""
    from vocal_more.config import Config, reload_config
    from vocal_more.core.text_polisher import TextPolisher

    config_path = tmp_path / "config.yaml"
    monkeypatch.setattr(Config, "get_config_dir", classmethod(lambda cls: tmp_path))
    monkeypatch.setattr(Config, "get_config_path", classmethod(lambda cls: config_path))

    with open(config_path, "w") as f:
        yaml.dump({}, f)

    reload_config()

    called = False

    def fake_mm_call(**_kwargs):
        nonlocal called
        called = True
        return _mock_multimodal_response("好的。")

    def fake_gen_call(**_kwargs):
        nonlocal called
        called = True
        return _mock_generation_response("好的。")

    monkeypatch.setattr("vocal_more.core.text_polisher.MultiModalConversation.call", fake_mm_call)
    monkeypatch.setattr("vocal_more.core.text_polisher.Generation.call", fake_gen_call)

    polisher = TextPolisher()
    result = polisher.polish("好的")

    assert called is True
    assert result.polished_text == "好的。"
    assert result.used_llm is True


def test_polish_uses_llm_with_no_thinking(tmp_path, monkeypatch):
    """Qwen3.5 models should use multimodal API with thinking disabled."""
    from vocal_more.config import Config, reload_config
    from vocal_more.dictionary import reload_dictionary
    from vocal_more.core.text_polisher import TextPolisher

    config_path = tmp_path / "config.yaml"
    dict_path = tmp_path / "dictionary.yaml"

    monkeypatch.setattr(Config, "get_config_dir", classmethod(lambda cls: tmp_path))
    monkeypatch.setattr(Config, "get_config_path", classmethod(lambda cls: config_path))

    with open(config_path, "w") as f:
        yaml.dump(
            {
                "llm": {
                    "model": "qwen3.8-flash",
                    "enable_thinking": False,
                    "temperature": 0.0,
                    "max_tokens": 65536,
                }
            },
            f,
        )

    with open(dict_path, "w") as f:
        yaml.dump(
            {"entries": [{"term": "Vocal More", "aliases": ["vocal mall"]}]},
            f,
            allow_unicode=True,
        )

    reload_config()
    reload_dictionary()

    captured = {}

    def fake_call(**kwargs):
        captured.update(kwargs)
        return _mock_multimodal_response("Vocal More 已经接好了。")

    monkeypatch.setattr(
        "vocal_more.core.text_polisher.MultiModalConversation.call", fake_call
    )

    polisher = TextPolisher()
    result = polisher.polish("嗯 vocal mall 已经接好了")

    assert captured["enable_thinking"] is False
    assert captured["temperature"] == 0.0
    assert captured["max_tokens"] == 65536
    system_prompt = captured["messages"][0]["content"][0]["text"]
    user_prompt = captured["messages"][1]["content"][0]["text"]
    assert "用户定义的专有名词词典" not in system_prompt
    assert "用户定义的专有名词词典" in user_prompt
    assert "Vocal More（可能被误识别为：vocal mall）" in user_prompt
    assert "<transcript>\n嗯 Vocal More 已经接好了\n</transcript>" in user_prompt
    assert result.polished_text == "Vocal More 已经接好了。"
    assert result.used_llm is True
    assert result.billing["cost_cny"] > 0


def test_polish_non_catalog_model_uses_generation_api(tmp_path, monkeypatch):
    """Models not in the catalog should fall back to Generation.call."""
    from vocal_more.config import Config, reload_config
    from vocal_more.core.text_polisher import TextPolisher

    config_path = tmp_path / "config.yaml"
    monkeypatch.setattr(Config, "get_config_dir", classmethod(lambda cls: tmp_path))
    monkeypatch.setattr(Config, "get_config_path", classmethod(lambda cls: config_path))

    # Use a model id not in LLM_MODEL_CATALOG — _parse_llm_model falls back
    # to default, so we monkeypatch _parse_llm_model to pass it through.
    monkeypatch.setattr("vocal_more.config._parse_llm_model", lambda raw: raw)
    monkeypatch.setattr("vocal_more.domain.config_models._parse_llm_model", lambda raw: raw)

    with open(config_path, "w") as f:
        yaml.dump({"llm": {"model": "qwen-legacy"}}, f)

    reload_config()

    captured = {}

    def fake_call(**kwargs):
        captured.update(kwargs)
        return _mock_generation_response("整理后的文本。")

    monkeypatch.setattr("vocal_more.core.text_polisher.Generation.call", fake_call)

    polisher = TextPolisher()
    result = polisher.polish("嗯 这是测试")

    assert captured["model"] == "qwen-legacy"
    assert captured["temperature"] == 0.0
    assert captured["max_tokens"] == 1024
    assert captured["enable_thinking"] is False
    assert result.polished_text == "整理后的文本。"


@pytest.mark.parametrize(
    "model_id",
    ["qwen3.6-plus", "qwen3.7-plus", "qwen3.7-flash"],
)
def test_modern_qwen_models_route_to_multimodal_api(
    tmp_path, monkeypatch, model_id
):
    """Modern Qwen polish models should use MultiModalConversation.call."""
    from vocal_more.config import Config, reload_config
    from vocal_more.core.text_polisher import TextPolisher

    config_path = tmp_path / "config.yaml"
    monkeypatch.setattr(Config, "get_config_dir", classmethod(lambda cls: tmp_path))
    monkeypatch.setattr(Config, "get_config_path", classmethod(lambda cls: config_path))

    with open(config_path, "w") as f:
        yaml.dump({"llm": {"model": model_id}}, f)

    reload_config()

    captured = {}

    def fake_call(**kwargs):
        captured.update(kwargs)
        return _mock_multimodal_response("整理后的文本。")

    # Generation.call should NOT be called
    gen_called = False

    def fake_gen_call(**kwargs):
        nonlocal gen_called
        gen_called = True
        return _mock_generation_response("should not be used")

    monkeypatch.setattr(
        "vocal_more.core.text_polisher.MultiModalConversation.call", fake_call
    )
    monkeypatch.setattr(
        "vocal_more.core.text_polisher.Generation.call", fake_gen_call
    )

    polisher = TextPolisher()
    result = polisher.polish("嗯 这是测试")

    assert gen_called is False
    assert captured["model"] == model_id
    assert captured["enable_thinking"] is False
    assert captured["temperature"] == 0.0
    assert captured["max_tokens"] == 1024
    assert result.polished_text == "整理后的文本。"
    assert result.used_llm is True


def test_polish_logs_selected_model(tmp_path, monkeypatch, capsys):
    """CLI logs should show which LLM model is used for polishing."""
    from vocal_more.config import Config, reload_config
    from vocal_more.core.text_polisher import TextPolisher

    config_path = tmp_path / "config.yaml"
    monkeypatch.setattr(Config, "get_config_dir", classmethod(lambda cls: tmp_path))
    monkeypatch.setattr(Config, "get_config_path", classmethod(lambda cls: config_path))

    with open(config_path, "w") as f:
        yaml.dump({"llm": {"model": "qwen3.6-plus"}}, f)

    reload_config()

    def fake_call(**kwargs):
        return _mock_multimodal_response("整理后的文本。")

    monkeypatch.setattr(
        "vocal_more.core.text_polisher.MultiModalConversation.call", fake_call
    )

    polisher = TextPolisher()
    polisher.polish("嗯 这是测试")

    out = capsys.readouterr().out
    assert "[Polisher] Calling model=qwen3.6-plus" in out


def test_structured_flag_adds_instructions_to_prompt(tmp_path, monkeypatch):
    """When structured=True, the system prompt should include structured formatting instructions."""
    from vocal_more.config import Config, LLMConfig, reload_config
    from vocal_more.core.text_polisher import build_polish_system_prompt

    config_path = tmp_path / "config.yaml"
    monkeypatch.setattr(Config, "get_config_dir", classmethod(lambda cls: tmp_path))
    monkeypatch.setattr(Config, "get_config_path", classmethod(lambda cls: config_path))

    with open(config_path, "w") as f:
        yaml.dump({}, f)

    reload_config()

    prompt_off = build_polish_system_prompt(LLMConfig(structured=False))
    assert "结构化格式要求" not in prompt_off

    prompt_on = build_polish_system_prompt(LLMConfig(structured=True))
    assert "结构化格式要求" in prompt_on
    assert "序号" in prompt_on
    assert "换行" in prompt_on


def test_prompt_polish_mode_builds_task_prompt_instructions():
    from vocal_more.config import LLMConfig
    from vocal_more.core.text_polisher import build_polish_system_prompt

    prompt = build_polish_system_prompt(LLMConfig(polish_mode="prompt"))

    assert "GPT-5.5" not in prompt
    assert "# Goal" in prompt
    assert "# Context" in prompt
    assert "# Output" in prompt
    assert "# Constraints" in prompt
    assert "不输出 Open questions" in prompt
    assert "不补写用户没有提供的事实" in prompt
    assert "不要为了填满模板而推断" in prompt


def test_custom_prompt_fragments_override_each_dictation_category():
    from vocal_more.config import LLMConfig
    from vocal_more.core.text_polisher import build_polish_system_prompt

    markers = {
        "output_type": "CUSTOM OUTPUT TYPE",
        "level": "CUSTOM LEVEL",
        "structured": "CUSTOM STRUCTURE",
        "tone": "CUSTOM TONE",
        "persona": "CUSTOM PERSONA",
    }
    config = LLMConfig(
        structured=True,
        prompt_overrides={
            category: {"enabled": True, "prompt": marker}
            for category, marker in markers.items()
        },
    )

    prompt = build_polish_system_prompt(config)

    for marker in markers.values():
        assert marker in prompt


def test_disabled_custom_prompt_keeps_draft_without_affecting_runtime_prompt():
    from vocal_more.config import LLMConfig
    from vocal_more.core.text_polisher import build_polish_system_prompt

    prompt = build_polish_system_prompt(
        LLMConfig(
            tone="gentle",
            prompt_overrides={
                "tone": {"enabled": False, "prompt": "SAVED TONE DRAFT"},
            },
        )
    )

    assert "SAVED TONE DRAFT" not in prompt
    assert "更温和、委婉" in prompt


def test_custom_prompt_fragments_do_not_enter_omni_prompt_output_mode():
    from vocal_more.config import LLMConfig
    from vocal_more.core.text_polisher import build_omni_inline_polish_instructions

    prompt = build_omni_inline_polish_instructions(
        LLMConfig(
            polish_mode="prompt",
            prompt_overrides={
                "output_type": {"enabled": True, "prompt": "CUSTOM PROMPT SHAPE"},
                "persona": {"enabled": True, "prompt": "CUSTOM PROMPT PERSONA"},
            },
        )
    )

    assert "CUSTOM PROMPT SHAPE" not in prompt
    assert "CUSTOM PROMPT PERSONA" not in prompt
    assert "不输出 Open questions" in prompt
    assert "GPT-5.5" not in prompt


def test_prompt_polish_mode_routes_text_polisher_messages(tmp_path, monkeypatch):
    from vocal_more.config import Config, reload_config
    from vocal_more.core.text_polisher import TextPolisher
    from vocal_more.dictionary import reload_dictionary

    config_path = tmp_path / "config.yaml"
    monkeypatch.setattr(Config, "get_config_dir", classmethod(lambda cls: tmp_path))
    monkeypatch.setattr(Config, "get_config_path", classmethod(lambda cls: config_path))

    with open(config_path, "w") as f:
        yaml.dump({"llm": {"polish_mode": "prompt"}}, f)

    reload_config()
    reload_dictionary()
    polisher = TextPolisher()
    messages = polisher._build_messages("帮我让模型分析这个 bug 怎么修")

    assert messages[0]["role"] == "system"
    assert "任务式 Prompt" in messages[0]["content"]
    assert messages[1] == {
        "role": "user",
        "content": "<transcript>\n帮我让模型分析这个 bug 怎么修\n</transcript>",
    }


def test_second_stage_prompt_includes_terms_without_aliases(tmp_path, monkeypatch):
    from vocal_more.config import Config, reload_config
    from vocal_more.dictionary import reload_dictionary
    from vocal_more.core.text_polisher import TextPolisher

    config_path = tmp_path / "config.yaml"
    dictionary_path = tmp_path / "dictionary.yaml"
    monkeypatch.setattr(Config, "get_config_dir", classmethod(lambda cls: tmp_path))
    monkeypatch.setattr(Config, "get_config_path", classmethod(lambda cls: config_path))
    config_path.write_text("{}", encoding="utf-8")
    dictionary_path.write_text(
        "entries:\n  - term: Fun-ASR Realtime\n",
        encoding="utf-8",
    )

    reload_config()
    reload_dictionary()

    messages = TextPolisher()._build_messages("新增防御赛模型")

    assert "用户定义的专有名词词典" not in messages[0]["content"]
    assert "用户定义的专有名词词典" in messages[1]["content"]
    assert "Fun-ASR Realtime" in messages[1]["content"]


def test_prompt_polish_mode_routes_omni_inline_instructions(tmp_path, monkeypatch):
    from vocal_more.config import Config, reload_config
    from vocal_more.core.text_polisher import build_omni_inline_polish_instructions

    config_path = tmp_path / "config.yaml"
    monkeypatch.setattr(Config, "get_config_dir", classmethod(lambda cls: tmp_path))
    monkeypatch.setattr(Config, "get_config_path", classmethod(lambda cls: config_path))

    with open(config_path, "w") as f:
        yaml.dump({"llm": {"polish_mode": "prompt"}}, f)

    config = reload_config()
    prompt = build_omni_inline_polish_instructions(config.llm)

    assert "你会收到用户口述的音频内容" in prompt
    assert "把口语化输入转换成任务式 Prompt" in prompt
    assert "不输出 Open questions" in prompt


def test_structured_is_independent_of_level(tmp_path, monkeypatch):
    """Structured can be combined with any level."""
    from vocal_more.config import Config, LLMConfig, reload_config
    from vocal_more.core.text_polisher import build_polish_system_prompt

    config_path = tmp_path / "config.yaml"
    monkeypatch.setattr(Config, "get_config_dir", classmethod(lambda cls: tmp_path))
    monkeypatch.setattr(Config, "get_config_path", classmethod(lambda cls: config_path))

    with open(config_path, "w") as f:
        yaml.dump({}, f)

    reload_config()

    for level in ("minimal", "balanced", "strong"):
        prompt = build_polish_system_prompt(LLMConfig(level=level, structured=True))
        assert "结构化格式要求" in prompt
        assert level_label(level) in prompt


def level_label(level: str) -> str:
    from vocal_more.core.text_polisher import LEVEL_INSTRUCTIONS
    return LEVEL_INSTRUCTIONS[level][:10]


def test_structured_list_spacing_splits_ordered_items():
    """Structured polish should not leave obvious list items glued together."""
    from vocal_more.config import LLMConfig
    from vocal_more.core.text_polisher import normalize_structured_list_spacing

    text = "今天要做三件事：1.修复测试 2.验证会议模式 3.准备润色增强"

    assert normalize_structured_list_spacing(text, LLMConfig(structured=True)) == (
        "今天要做三件事：\n"
        "1.修复测试\n"
        "2.验证会议模式\n"
        "3.准备润色增强"
    )


def test_structured_list_spacing_does_not_split_versions_or_when_disabled():
    """Version-like decimals should remain intact, and the feature obeys the setting."""
    from vocal_more.config import LLMConfig
    from vocal_more.core.text_polisher import normalize_structured_list_spacing

    text = "版本 0.2.1 已发布 1.修复测试 2.更新打包"

    assert normalize_structured_list_spacing(text, LLMConfig(structured=True)) == (
        "版本 0.2.1 已发布\n"
        "1.修复测试\n"
        "2.更新打包"
    )
    assert normalize_structured_list_spacing(text, LLMConfig(structured=False)) == text


@pytest.mark.parametrize("level", ["minimal", "balanced", "strong"])
@pytest.mark.parametrize("mode", ["dictation", "prompt"])
def test_every_polish_level_shares_cleanup_without_losing_meaning(level, mode):
    from vocal_more.config import LLMConfig
    from vocal_more.core.text_polisher import (
        build_polish_system_prompt, build_omni_inline_polish_instructions,
    )
    for build in (build_polish_system_prompt, build_omni_inline_polish_instructions):
        prompt = build(LLMConfig(level=level, polish_mode=mode))
        assert "删除不承载信息的口头填充词" in prompt
        assert "合并口吃和无意义的相邻重复" in prompt
        assert "只采用最终明确说法" in prompt
        assert "那个版本" in prompt
        assert "非常非常重要" in prompt
        assert "没有明确更正时不擅自裁决冲突" in prompt
        assert "minimal 默认保留" not in prompt


def test_polish_strength_controls_rewriting_after_shared_cleanup():
    from vocal_more.core.text_polisher import LEVEL_INSTRUCTIONS
    assert "明显改写通顺句式" in LEVEL_INSTRUCTIONS["minimal"]
    assert "适度调整句式" in LEVEL_INSTRUCTIONS["balanced"]
    assert "更积极地压缩冗余" in LEVEL_INSTRUCTIONS["strong"]


def test_context_instruction_is_appended_without_app_identity():
    from vocal_more.config import LLMConfig
    from vocal_more.core.text_polisher import (
        build_omni_inline_polish_instructions,
        build_polish_system_prompt,
        build_polish_user_message,
    )

    context_instruction = (
        "当前是开发场景。保护代码、命令、API 名、路径和英文标识符。"
    )

    second_stage_system = build_polish_system_prompt(
        LLMConfig(),
        context_instruction=context_instruction,
    )
    second_stage_user = build_polish_user_message(
        "测试口述",
        context_instruction=context_instruction,
    )
    inline = build_omni_inline_polish_instructions(
        LLMConfig(),
        context_instruction=context_instruction,
    )

    assert context_instruction not in second_stage_system
    assert context_instruction in second_stage_user
    assert context_instruction in inline
    assert "com.microsoft.VSCode" not in second_stage_user
    assert "com.microsoft.VSCode" not in inline


def test_text_polisher_uses_per_session_context_instruction():
    from vocal_more.core.text_polisher import TextPolisher

    polisher = TextPolisher()
    polisher.set_context_instruction("当前是即时沟通场景。保留自然聊天语气。")

    messages = polisher._build_messages("你好")

    assert "当前是即时沟通场景" not in messages[0]["content"]
    assert "当前是即时沟通场景" in messages[1]["content"]
    assert messages[1]["content"].endswith("<transcript>\n你好\n</transcript>")


def test_auto_output_language_keeps_default_rule_block_unchanged():
    from vocal_more.config import LLMConfig
    from vocal_more.core.text_polisher import _build_polish_rule_block
    assert _build_polish_rule_block(LLMConfig(output_language="auto")) == (
        _build_polish_rule_block(LLMConfig())
    )


def test_auto_output_language_keeps_prompts_free_of_language_block():
    from vocal_more.config import LLMConfig
    from vocal_more.core.text_polisher import (
        build_omni_inline_polish_instructions,
        build_polish_system_prompt,
    )

    for output_language in ("auto", None):
        config = (
            LLMConfig()
            if output_language is None
            else LLMConfig(output_language=output_language)
        )
        system_prompt = build_polish_system_prompt(config)
        inline_prompt = build_omni_inline_polish_instructions(config)
        assert "输出语言要求" not in system_prompt
        assert "输出语言要求" not in inline_prompt


def test_output_language_zh_and_en_add_translation_block_to_both_paths():
    from vocal_more.config import LLMConfig
    from vocal_more.core.text_polisher import (
        build_omni_inline_polish_instructions,
        build_polish_system_prompt,
    )

    expectations = {"zh": "中文", "en": "英文"}

    for output_language, target in expectations.items():
        config = LLMConfig(output_language=output_language)
        for prompt in (
            build_polish_system_prompt(config),
            build_omni_inline_polish_instructions(config),
        ):
            assert "输出语言要求" in prompt
            assert f"将整理后的全部输出翻译为{target}" in prompt
            assert "这条要求优先于“保持用户原本的语言”" in prompt
            assert "不得意译" in prompt
            assert "不要添加原文没有的内容" in prompt


def test_output_language_block_applies_only_to_dictation_mode_rules():
    from vocal_more.config import LLMConfig
    from vocal_more.core.text_polisher import _build_polish_rule_block

    prompt = _build_polish_rule_block(LLMConfig(output_language="en"))

    assert "输出语言要求" in prompt
    assert prompt.index("输出类型要求") < prompt.index("输出语言要求")
    assert prompt.index("输出语言要求") < prompt.index("润色强度要求")


def test_prompt_mode_ignores_legacy_structured_default():
    from vocal_more.config import LLMConfig
    from vocal_more.core.text_polisher import (
        STRUCTURED_INSTRUCTIONS,
        build_polish_system_prompt,
    )

    prompt = build_polish_system_prompt(
        LLMConfig(polish_mode="prompt", structured=True)
    )

    assert "# Goal" in prompt
    assert STRUCTURED_INSTRUCTIONS not in prompt
    assert "不要使用 Markdown 语法" not in prompt


def test_prompt_mode_ignores_explicit_structured_override():
    from vocal_more.config import LLMConfig
    from vocal_more.core.text_polisher import (
        build_omni_inline_polish_instructions,
        build_polish_system_prompt,
    )

    marker = "CUSTOM PROMPT STRUCTURE"
    config = LLMConfig(
        polish_mode="prompt",
        structured=True,
        prompt_overrides={
            "structured": {"enabled": True, "prompt": marker},
        },
    )

    assert marker not in build_polish_system_prompt(config)
    assert marker not in build_omni_inline_polish_instructions(config)
