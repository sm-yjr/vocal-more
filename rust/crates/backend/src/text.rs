// SPDX-License-Identifier: GPL-3.0-only
use crate::{catalog::CONTRACT, config::Config};
use regex::Regex;
use std::sync::LazyLock;

#[derive(Clone, Copy)]
pub enum PromptKind {
    System,
    Inline,
    Native,
}

fn builtin(category: &str, key: &str) -> &'static str {
    CONTRACT["prompt_presets"][category][key]
        .as_str()
        .unwrap_or("")
}
fn constant(name: &str) -> &'static str {
    CONTRACT["prompt_constants"][name].as_str().unwrap_or("")
}
fn setting<'a>(config: &'a Config, key: &str) -> &'a str {
    config.0["llm"][key].as_str().unwrap_or("")
}
fn custom<'a>(config: &'a Config, category: &str) -> Option<&'a str> {
    let item = &config.0["llm"]["prompt_overrides"][category];
    item["enabled"].as_bool().filter(|b| *b)?;
    item["prompt"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
}
fn instruction<'a>(config: &'a Config, category: &str, key: &str) -> &'a str {
    custom(config, category).unwrap_or_else(|| builtin(category, key))
}

pub fn rules(config: &Config) -> String {
    let mut blocks = vec![
        constant("SPOKEN_TEXT_BASELINE").to_string(),
        format!(
            "输出类型要求：\n{}",
            instruction(config, "output_type", setting(config, "polish_mode"))
        ),
    ];
    let language = match setting(config, "output_language") {
        "zh" => Some("中文"),
        "en" => Some("英文"),
        _ => None,
    };
    if let Some(language) = language {
        blocks.push(format!("输出语言要求：\n1. 将整理后的全部输出翻译为{language}；这条要求优先于“保持用户原本的语言”\n2. 专有名词、代码、命令、路径、API 名、模型名和产品名保持原样，不翻译；用户词典中的术语尤其不得意译\n3. 只做翻译和整理，不要添加原文没有的内容"));
    }
    blocks.extend([
        format!(
            "润色强度要求：\n{}",
            instruction(config, "level", setting(config, "level"))
        ),
        format!(
            "语气要求：\n{}",
            instruction(config, "tone", setting(config, "tone"))
        ),
        format!(
            "表达人格要求：\n{}",
            instruction(config, "persona", setting(config, "persona"))
        ),
    ]);
    if config.0["llm"]["structured"] == true {
        blocks.push(format!(
            "结构化格式要求：\n{}",
            instruction(config, "structured", "enabled")
        ));
    }
    blocks.push(constant("COMMON_POLISH_RULES").into());
    if custom(config, "level").is_none() {
        blocks.push(
            CONTRACT["prompt_constants"]["POLISH_EXAMPLES"][setting(config, "level")]
                .as_str()
                .unwrap_or("")
                .into(),
        );
    }
    if config.0["llm"]["structured"] == true && custom(config, "structured").is_none() {
        let example = constant("STRUCTURED_POLISH_EXAMPLE");
        if !example.is_empty() {
            blocks.push(example.into());
        }
    }
    blocks.join("\n\n")
}

pub fn build_prompt(config: &Config, kind: PromptKind, dictionary: &str, context: &str) -> String {
    build_prompt_with_scene(config, kind, dictionary, context, "")
}

pub const WHISPER_PHONETIC_HINT: &str = "音频特征提示：本条转写来自无声带振动的气声/耳语输入，中文声调可能中和（优先结合语境修正同音同韵异调误字），英文清浊辅音对（b/p、d/t、g/k、v/f、z/s）可能互混。\n校准边界：仅做基于语境的最小同音/清浊音修正，严禁凭空脑补未说内容或删减有效实词。";

pub fn build_polish_user_message(
    transcript: &str,
    dictionary: &str,
    context: &str,
    scene: &str,
) -> String {
    build_polish_user_message_with_whisper_hint(transcript, dictionary, context, scene, false)
}

pub fn build_polish_user_message_with_whisper_hint(
    transcript: &str,
    dictionary: &str,
    context: &str,
    scene: &str,
    whisper_hint: bool,
) -> String {
    let mut parts = Vec::new();
    let dict = dictionary.trim();
    if !dict.is_empty() {
        parts.push(dict.to_owned());
    }
    let ctx = context.trim();
    if !ctx.is_empty() {
        parts.push(format!(
            "当前上下文参考（窗口、光标周边、界面可见文字与语境线索）：\n{ctx}"
        ));
    }
    let scene = scene.trim();
    if !scene.is_empty() {
        parts.push(format!(
            "用户提供的听写场景（仅用于校准专有名词和同音词，不复述）：\n{scene}"
        ));
    }
    if whisper_hint {
        parts.push(WHISPER_PHONETIC_HINT.to_owned());
    }
    if parts.is_empty() {
        format!("<transcript>\n{transcript}\n</transcript>")
    } else {
        format!(
            "<context>\n{}\n</context>\n<transcript>\n{transcript}\n</transcript>",
            parts.join("\n\n")
        )
    }
}

pub(crate) fn build_prompt_with_scene(
    config: &Config,
    kind: PromptKind,
    dictionary: &str,
    context: &str,
    scene: &str,
) -> String {
    let key = match kind {
        PromptKind::Native => "native".into(),
        PromptKind::System => format!("{}_system", setting(config, "polish_mode")),
        PromptKind::Inline => format!("{}_inline", setting(config, "polish_mode")),
    };
    let template = CONTRACT["prompt_templates"][key].as_str().unwrap_or("");
    let rules = rules(config);
    let dictionary = if dictionary.is_empty() {
        String::new()
    } else {
        format!("\n\n{dictionary}")
    };
    let mut context = if context.trim().is_empty() {
        String::new()
    } else {
        format!(
            "\n\n当前上下文参考（窗口、光标周边、界面可见文字与语境线索）：\n{}",
            context.trim()
        )
    };
    if !scene.is_empty() {
        context.push_str(&format!(
            "\n\n用户提供的听写场景，仅用于判断语境、专有名词和同音词。只处理实际听到或给出的内容，不要复述场景或补入其中的事实：\n{scene}"
        ));
    }
    static PLACEHOLDER: LazyLock<Regex> =
        LazyLock::new(|| Regex::new("@(RULES|DICTIONARY|CONTEXT)@").unwrap());
    PLACEHOLDER
        .replace_all(template, |captures: &regex::Captures| match &captures[1] {
            "RULES" => rules.as_str(),
            "DICTIONARY" => dictionary.as_str(),
            _ => context.as_str(),
        })
        .into_owned()
}

static HEADING: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\s*#{1,6}\s*(.*?)\s*$").unwrap());
static HEADING_SPACING: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[\s_-]+").unwrap());
static INTERNAL_LINE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^\s*(?:[-*]\s*)?(?:当前场景|格式保护|专有名词修正|润色强度要求|语气要求|表达人格要求|结构化格式要求)\s*[：:]").unwrap()
});
static INTERNAL_TEXT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"用户定义的专有名词词典|当前使用场景（仅为本地映射出的抽象类别）|当前上下文参考（窗口、光标周边、界面可见文字与语境线索）|严格执行以下映射修正",
    )
    .unwrap()
});

fn forbidden(heading: &str) -> bool {
    let normalized = HEADING_SPACING
        .replace_all(heading.trim().trim_end_matches([':', '：', '?', '？']), " ")
        .to_lowercase();
    normalized.starts_with("open question")
        || [
            "question",
            "questions",
            "clarifying question",
            "clarifying questions",
            "missing information",
            "information needed",
            "stop rule",
            "stop rules",
            "待确认",
            "待确认事项",
            "待确认信息",
            "待补充",
            "待补充信息",
            "澄清问题",
            "需要确认的信息",
            "需要用户确认",
        ]
        .contains(&normalized.as_str())
}

pub fn sanitize_prompt(text: &str) -> String {
    let mut lines = Vec::new();
    let mut skipping = false;
    for raw in text.lines() {
        let line = raw.trim_end();
        if let Some(heading) = HEADING.captures(line) {
            skipping = forbidden(&heading[1]);
        }
        if skipping || INTERNAL_LINE.is_match(line) || INTERNAL_TEXT.is_match(line) {
            continue;
        }
        lines.push(line);
    }
    let mut filtered = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        if !HEADING.is_match(lines[i]) {
            filtered.push(lines[i]);
            i += 1;
            continue;
        }
        let mut end = i + 1;
        while end < lines.len() && !HEADING.is_match(lines[end]) {
            end += 1;
        }
        if lines[i + 1..end].iter().any(|l| !l.trim().is_empty()) {
            filtered.extend_from_slice(&lines[i..end]);
        }
        i = end;
    }
    let mut compact = Vec::new();
    for line in filtered {
        if line.trim().is_empty() {
            if !compact.is_empty() && compact.last() != Some(&"") {
                compact.push("");
            }
        } else {
            compact.push(line);
        }
    }
    compact.join("\n").trim().into()
}

static PROTECTED: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"`[^`]*`|\S*[/\\]\S*|www\.\S*").unwrap());

fn bilingual_segment(text: &str) -> String {
    fn cjk(ch: char) -> bool {
        ('\u{3400}'..='\u{4dbf}').contains(&ch) || ('\u{4e00}'..='\u{9fff}').contains(&ch)
    }
    let mut result = String::new();
    let mut previous: Option<char> = None;
    for mut ch in text.chars() {
        if ('０'..='９').contains(&ch) || ('Ａ'..='Ｚ').contains(&ch) || ('ａ'..='ｚ').contains(&ch)
        {
            ch = char::from_u32(ch as u32 - 0xfee0).unwrap();
        }
        if let Some(prev) = previous {
            if prev == ch && "。！？，、".contains(ch) {
                continue;
            }
            if (cjk(prev) && ch.is_ascii_alphanumeric())
                || (prev.is_ascii_alphanumeric() && cjk(ch))
            {
                result.push(' ');
            }
        }
        result.push(ch);
        previous = Some(ch);
    }
    result
}

pub fn bilingual(text: &str) -> String {
    let mut output = String::new();
    let mut cursor = 0;
    for segment in PROTECTED.find_iter(text) {
        output.push_str(&bilingual_segment(&text[cursor..segment.start()]));
        output.push_str(segment.as_str());
        cursor = segment.end();
    }
    output.push_str(&bilingual_segment(&text[cursor..]));
    output
}

static NUMBERED_MARKER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^((?:\d{1,2}|[一二三四五六七八九十]+)[.、．]\s*)\D").unwrap());
static BULLET_MARKER: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[•·]\s*").unwrap());
static DASH_MARKER: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\s+(-\s+)").unwrap());
static STAR_MARKER: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\s+(\*\s+)").unwrap());
static REGEX_SPACE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\s+").unwrap());

fn split_inline_markers(line: &str, numbered: bool) -> String {
    let mut result = String::with_capacity(line.len());
    let mut previous = None;
    let mut copied = 0;
    let mut next_match = 0;
    for (start, ch) in line.char_indices() {
        let preceding = previous.replace(ch);
        if start < next_match || preceding.is_none_or(|ch: char| ch == '\n' || ch.is_whitespace()) {
            continue;
        }
        let separator = if ch.is_whitespace() {
            REGEX_SPACE
                .find(&line[start..])
                .map_or(0, |space| space.end())
        } else {
            0
        };
        if separator == 0 && !(numbered && matches!(preceding, Some(':' | '：'))) {
            continue;
        }
        let marker_start = start + separator;
        let tail = &line[marker_start..];
        let marker = if numbered {
            NUMBERED_MARKER
                .captures(tail)
                .and_then(|captures| captures.get(1))
        } else {
            BULLET_MARKER.find(tail)
        };
        if let Some(marker) = marker {
            next_match = marker_start + marker.end();
            result.push_str(&line[copied..start]);
            result.push('\n');
            result.push_str(marker.as_str());
            copied = next_match;
        }
    }
    result.push_str(&line[copied..]);
    result
}

pub fn structured(text: &str, config: &Config) -> String {
    if setting(config, "polish_mode") == "prompt" {
        return sanitize_prompt(text);
    }
    if config.0["llm"]["structured"] != true {
        return text.trim().into();
    }
    text.lines()
        .flat_map(|raw| {
            let mut line = split_inline_markers(raw.trim(), true);
            line = split_inline_markers(&line, false);
            for (separator, pattern) in [(" - ", &*DASH_MARKER), (" * ", &*STAR_MARKER)] {
                if line.matches(separator).take(2).count() == 2 {
                    line = pattern.replace_all(&line, "\n$1").into_owned();
                }
            }
            line.split('\n')
                .map(|s| s.trim().to_string())
                .collect::<Vec<_>>()
        })
        .collect::<Vec<_>>()
        .join("\n")
        .trim()
        .into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inline_list_scanner_preserves_numbered_and_bullet_boundaries() {
        for (input, expected) in [
            ("1. first", "1. first"),
            ("x\n2. second", "x\n2. second"),
            ("note:1. first 2. second", "note:\n1. first\n2. second"),
            ("备注：二、例子", "备注：\n二、例子"),
            ("说明\u{00a0}１２．例子", "说明\n１２．例子"),
            ("x\t 1. first", "x\n1. first"),
            ("x 123. too many digits", "x 123. too many digits"),
            ("x 1.9", "x 1.9"),
            ("x 1. 9", "x\n1. 9"),
            ("x 1.", "x 1."),
            ("• first", "• first"),
            ("x • first · second", "x\n• first\n· second"),
            ("note:• first", "note:• first"),
            ("x 1. first • more 2. last", "x\n1. first\n• more\n2. last"),
        ] {
            let numbered = split_inline_markers(input, true);
            assert_eq!(
                split_inline_markers(&numbered, false),
                expected,
                "{input:?}"
            );
        }
    }

    #[test]
    fn inline_dictation_places_context_before_rules_and_includes_structured_example() {
        let mut config = Config::default();
        config
            .apply_update("llm.level", &serde_json::json!("balanced"))
            .unwrap();
        config
            .apply_update("llm.structured", &serde_json::json!(true))
            .unwrap();
        let inline = build_prompt(&config, PromptKind::Inline, "", "当前窗口：ChatGPT");
        let ctx_pos = inline.find("当前窗口：ChatGPT").expect("context present");
        let rules_pos = inline.find("结构化格式要求：").expect("structured rules");
        let example_pos = inline.find("结构化示例：").expect("structured example");
        assert!(ctx_pos < rules_pos);
        assert!(rules_pos < example_pos);

        // System prompt is 100% static (zero per-turn context/dictionary) for LLM KV-cache hits.
        let system = build_prompt(
            &config,
            PromptKind::System,
            "自定义独有术语XYZ",
            "当前窗口：ChatGPT",
        );
        assert!(system.contains("结构化格式要求："));
        assert!(system.contains("结构化示例："));
        assert!(!system.contains("当前窗口：ChatGPT"));
        assert!(!system.contains("自定义独有术语XYZ"));

        // Per-turn dynamic context and transcript are framed in the user message.
        let user =
            build_polish_user_message("测试口述", "词典术语", "当前窗口：ChatGPT", "代码评审");
        assert!(user.starts_with("<context>\n"));
        assert!(user.contains("词典术语"));
        assert!(user.contains("当前窗口：ChatGPT"));
        assert!(user.contains("代码评审"));
        assert!(user.ends_with("</context>\n<transcript>\n测试口述\n</transcript>"));

        let plain_user = build_polish_user_message("测试口述", "", "", "");
        assert_eq!(plain_user, "<transcript>\n测试口述\n</transcript>");

        let whisper_user = build_polish_user_message_with_whisper_hint(
            "测试气声口述",
            "",
            "",
            "",
            true,
        );
        assert!(whisper_user.starts_with("<context>\n"));
        assert!(whisper_user.contains("b/p、d/t、g/k、v/f、z/s"));
        assert!(whisper_user.ends_with("</context>\n<transcript>\n测试气声口述\n</transcript>"));
        // Static system prompt remains completely free of whisper hint for KV prefix caching.
        assert!(!system.contains("音频特征提示"));

        // Turning structured off drops both the structured rules and example.
        config
            .apply_update("llm.structured", &serde_json::json!(false))
            .unwrap();
        let off = build_prompt(&config, PromptKind::Inline, "", "");
        assert!(!off.contains("结构化格式要求："));
        assert!(!off.contains("结构化示例："));

        // Both the updated and legacy context headers are stripped by sanitize_prompt.
        assert!(user.contains("当前上下文参考（窗口、光标周边、界面可见文字与语境线索）："));
        let leaked = "正文第一行\n当前使用场景（仅为本地映射出的抽象类别）：\n当前上下文参考（窗口、光标周边、界面可见文字与语境线索）：\n正文第二行";
        assert_eq!(sanitize_prompt(leaked), "正文第一行\n正文第二行");
    }
}
