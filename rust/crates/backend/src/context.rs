// SPDX-License-Identifier: GPL-3.0-only
//! Privacy-bounded cursor context and dynamic technical hotword extraction
//! for ASR accuracy enhancement.

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{collections::HashSet, sync::LazyLock};

pub const MAX_BEFORE_CURSOR_CHARS: usize = 200;
pub const MAX_AFTER_CURSOR_CHARS: usize = 100;
pub const MAX_SELECTED_CHARS: usize = 200;
pub const MAX_WINDOW_TITLE_CHARS: usize = 120;
pub const MAX_CONTEXT_TURN_CHARS: usize = 400;
pub const MAX_CONTEXT_TURNS: usize = 5;

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CursorContext {
    #[serde(default)]
    pub app_name: String,
    #[serde(default)]
    pub app_bundle_id: String,
    #[serde(default)]
    pub window_title: String,
    #[serde(default)]
    pub before_cursor: String,
    #[serde(default)]
    pub after_cursor: String,
    #[serde(default)]
    pub selected_text: String,
}

impl CursorContext {
    pub fn is_empty(&self) -> bool {
        self.window_title.is_empty()
            && self.before_cursor.is_empty()
            && self.after_cursor.is_empty()
            && self.selected_text.is_empty()
    }
}

fn collapse_whitespace(input: &str) -> String {
    input.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn take_head_chars(text: &str, limit: usize) -> String {
    text.chars().take(limit).collect()
}

fn take_tail_chars(text: &str, limit: usize) -> String {
    let start = text
        .char_indices()
        .rev()
        .nth(limit)
        .map_or(0, |(i, ch)| i + ch.len_utf8());
    text[start..].into()
}

pub(crate) fn bundle_id_is_excluded(bundle: &str, excluded_bundle_ids: &[String]) -> bool {
    let bundle = bundle.trim();
    !bundle.is_empty()
        && excluded_bundle_ids
            .iter()
            .map(|excluded| excluded.trim())
            .any(|excluded| !excluded.is_empty() && excluded.eq_ignore_ascii_case(bundle))
}

pub(crate) fn snapshot_is_excluded(snapshot: &Value, excluded_bundle_ids: &[String]) -> bool {
    snapshot["excluded"] == true
        || snapshot["is_secure"] == true
        || snapshot["app_bundle_id"]
            .as_str()
            .is_some_and(|bundle| bundle_id_is_excluded(bundle, excluded_bundle_ids))
}

/// Parse a pre-dictation Accessibility snapshot into a bounded `CursorContext`.
/// Fails closed on secure fields or excluded bundle IDs.
pub fn parse_cursor_context(
    snapshot: &Value,
    excluded_bundle_ids: &[String],
) -> Option<CursorContext> {
    if !snapshot.is_object()
        || snapshot["is_secure"] == true
        || snapshot_is_excluded(snapshot, excluded_bundle_ids)
    {
        return None;
    }
    let app_bundle_id = snapshot["app_bundle_id"]
        .as_str()
        .unwrap_or("")
        .trim()
        .to_string();
    let app_name = take_head_chars(snapshot["app_name"].as_str().unwrap_or("").trim(), 80);
    let window_title = take_head_chars(
        &collapse_whitespace(snapshot["window_title"].as_str().unwrap_or("")),
        MAX_WINDOW_TITLE_CHARS,
    );

    let (before_cursor, after_cursor, selected_text) = if snapshot.get("before_cursor").is_some()
        || snapshot.get("after_cursor").is_some()
        || snapshot.get("selected_text").is_some()
    {
        (
            take_tail_chars(
                &collapse_whitespace(snapshot["before_cursor"].as_str().unwrap_or("")),
                MAX_BEFORE_CURSOR_CHARS,
            ),
            take_head_chars(
                &collapse_whitespace(snapshot["after_cursor"].as_str().unwrap_or("")),
                MAX_AFTER_CURSOR_CHARS,
            ),
            take_head_chars(
                &collapse_whitespace(snapshot["selected_text"].as_str().unwrap_or("")),
                MAX_SELECTED_CHARS,
            ),
        )
    } else if let Some(full) = snapshot["value"].as_str() {
        let start_chars = snapshot["selection_start"].as_u64().unwrap_or(u64::MAX) as usize;
        let start = full
            .char_indices()
            .nth(start_chars)
            .map_or(full.len(), |(i, _)| i);
        let selection_chars = snapshot["selection_length"].as_u64().unwrap_or(0) as usize;
        let end = start
            + full[start..]
                .char_indices()
                .nth(selection_chars)
                .map_or(full.len() - start, |(i, _)| i);
        let before_start = full[..start]
            .char_indices()
            .rev()
            .nth(MAX_BEFORE_CURSOR_CHARS)
            .map_or(0, |(i, ch)| i + ch.len_utf8());
        let after_end = end
            + full[end..]
                .char_indices()
                .nth(MAX_AFTER_CURSOR_CHARS)
                .map_or(full.len() - end, |(i, _)| i);
        let before = &full[before_start..start];
        let selected = &full[start..end];
        let after = &full[end..after_end];
        (
            take_tail_chars(&collapse_whitespace(before), MAX_BEFORE_CURSOR_CHARS),
            take_head_chars(&collapse_whitespace(after), MAX_AFTER_CURSOR_CHARS),
            take_head_chars(&collapse_whitespace(selected), MAX_SELECTED_CHARS),
        )
    } else {
        (String::new(), String::new(), String::new())
    };

    let ctx = CursorContext {
        app_name,
        app_bundle_id,
        window_title,
        before_cursor,
        after_cursor,
        selected_text,
    };
    (!ctx.is_empty()).then_some(ctx)
}

/// Validates DashScope/Bailian hotword length rules:
/// - Contains non-ASCII: total scalar chars <= 15
/// - ASCII only: <= 7 whitespace-separated segments, total <= 64 chars
pub fn is_valid_hotword(term: &str) -> bool {
    let trimmed = term.trim();
    if trimmed.is_empty() {
        return false;
    }
    if trimmed.is_ascii() {
        trimmed.len() <= 64 && trimmed.split_whitespace().count() <= 7
    } else {
        trimmed.chars().count() <= 15
    }
}

static BACKTICK_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"`([^\n`]{2,40})`").unwrap());
static TECH_TOKEN_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\b([A-Za-z][A-Za-z0-9]*(?:[._-][A-Za-z0-9]+)+|[A-Z]{2,12}\d*|[a-z]+[A-Z][A-Za-z0-9]*|[A-Z][a-z]+[A-Z][A-Za-z0-9]*)\b")
        .unwrap()
});
static CJK_QUOTED_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"《([^》\n]{2,15})》|「([^」\n]{2,15})」|『([^』\n]{2,15})』|“([^”\n]{2,15})”|【([^】\n]{2,15})】")
        .unwrap()
});
static TITLE_SEP_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\s+(?:—|–|-|\||/)\s+|—|–").unwrap());
static PROPER_NOUN_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\b([A-Z][a-z]{2,24}\d*)\b").unwrap());

fn is_cjk(ch: char) -> bool {
    matches!(
        ch,
        '\u{3400}'..='\u{4DBF}'
            | '\u{4E00}'..='\u{9FFF}'
            | '\u{F900}'..='\u{FAFF}'
            | '\u{20000}'..='\u{2A6DF}'
    )
}

fn contains_cjk(text: &str) -> bool {
    text.chars().any(is_cjk)
}

fn has_sentence_punct(text: &str) -> bool {
    text.chars()
        .any(|c| matches!(c, '，' | '。' | '！' | '？' | '；' | '：' | '\n'))
}

fn is_backtick_clause_noise(text: &str) -> bool {
    text.chars().any(|c| {
        matches!(
            c,
            '，' | '。'
                | '！'
                | '？'
                | '；'
                | '：'
                | ','
                | ';'
                | '!'
                | '?'
                | '('
                | ')'
                | '{'
                | '}'
                | '['
                | ']'
                | '='
                | '\n'
        )
    })
}

fn is_generic_cjk_chrome(term: &str) -> bool {
    matches!(
        term,
        "无标题"
            | "新建标签页"
            | "新标签页"
            | "设置"
            | "偏好设置"
            | "主页"
            | "首页"
            | "收件箱"
            | "搜索"
            | "文档"
            | "浏览器"
            | "访达"
            | "终端"
            | "桌面"
            | "全部文件"
    )
}

fn is_common_proper_noun_stopword(token: &str) -> bool {
    matches!(
        token,
        "The"
            | "This"
            | "That"
            | "With"
            | "From"
            | "Into"
            | "Your"
            | "When"
            | "Where"
            | "What"
            | "Which"
            | "While"
            | "There"
            | "Their"
            | "These"
            | "Those"
            | "About"
            | "After"
            | "Before"
            | "Could"
            | "Should"
            | "Would"
            | "Please"
            | "Thank"
            | "Thanks"
            | "Hello"
            | "Note"
            | "Notes"
            | "Warning"
            | "Error"
            | "Info"
            | "True"
            | "False"
            | "None"
            | "Null"
            | "Return"
            | "Default"
            | "Value"
            | "String"
            | "Option"
            | "Result"
            | "Index"
            | "Input"
            | "Output"
            | "Start"
            | "Stop"
            | "Open"
            | "Close"
            | "Save"
            | "Edit"
            | "View"
            | "File"
            | "Help"
            | "Window"
            | "Settings"
            | "Untitled"
            | "Document"
            | "Message"
            | "Messages"
            | "Search"
            | "Filter"
            | "Update"
            | "Delete"
            | "Create"
            | "Check"
            | "Test"
            | "Build"
            | "Release"
            | "Debug"
            | "Local"
            | "Global"
            | "System"
            | "Status"
            | "Ready"
            | "Loading"
            | "Cancel"
            | "Confirm"
            | "Continue"
            | "Next"
            | "Back"
            | "Done"
            | "Monday"
            | "Tuesday"
            | "Wednesday"
            | "Thursday"
            | "Friday"
            | "Saturday"
            | "Sunday"
            | "January"
            | "February"
            | "March"
            | "April"
            | "May"
            | "June"
            | "July"
            | "August"
            | "September"
            | "October"
            | "November"
            | "December"
    )
}

fn is_common_code_noise(token: &str) -> bool {
    [
        "true", "false", "null", "none", "todo", "fixme", "http", "https", "utf-8", "json", "yaml",
        "html", "self", "this", "that", "from", "with", "into", "return", "const", "let", "var",
        "function", "class", "struct", "impl", "pub", "async", "await", "import", "export",
    ]
    .iter()
    .any(|word| token.eq_ignore_ascii_case(word))
}

fn push_hotword(result: &mut Vec<String>, seen: &mut HashSet<String>, limit: usize, raw: &str) {
    if result.len() >= limit {
        return;
    }
    let cleaned = raw
        .trim()
        .trim_matches(|c: char| !c.is_alphanumeric() && c != '_' && c != '-' && c != '.');
    if cleaned.chars().count() < 2
        || cleaned.chars().all(|c| c.is_ascii_digit() || c == '.')
        || is_common_code_noise(cleaned)
        || !is_valid_hotword(cleaned)
    {
        return;
    }
    let key = cleaned.to_ascii_lowercase();
    if seen.insert(key) {
        result.push(cleaned.to_string());
    }
}

/// Extract technical identifiers, high-signal CJK terms, and capitalized English
/// proper nouns from cursor context for session-scoped instant hotword boosting.
pub fn extract_dynamic_hotwords(ctx: &CursorContext, limit: usize) -> Vec<String> {
    let mut result = Vec::new();
    let mut seen = HashSet::new();

    // Priority order within each tier: selected text > window title > before cursor > after cursor
    let sources = [
        ctx.selected_text.as_str(),
        ctx.window_title.as_str(),
        ctx.before_cursor.as_str(),
        ctx.after_cursor.as_str(),
    ];

    // Priority 1: Backtick symbols and technical identifiers always take the earliest slots.
    for source in sources {
        if source.is_empty() {
            continue;
        }
        for cap in BACKTICK_RE.captures_iter(source) {
            if let Some(m) = cap.get(1) {
                let candidate = m.as_str().trim();
                if !is_backtick_clause_noise(candidate) {
                    push_hotword(&mut result, &mut seen, limit, candidate);
                }
            }
        }
        for cap in TECH_TOKEN_RE.captures_iter(source) {
            if let Some(m) = cap.get(1) {
                push_hotword(&mut result, &mut seen, limit, m.as_str());
            }
        }
    }
    if result.len() >= limit {
        return result;
    }

    // Priority 2: High-signal Chinese / CJK terms (selected phrase, quoted terms, window title).
    let selected = ctx.selected_text.trim();
    if !selected.is_empty() && contains_cjk(selected) {
        let char_len = selected.chars().count();
        let has_ending_punct = selected
            .chars()
            .any(|c| matches!(c, '。' | '！' | '？' | '；' | '\n'));
        if (2..=15).contains(&char_len) && !has_ending_punct {
            push_hotword(&mut result, &mut seen, limit, selected);
        } else {
            for seg in selected.split(|c: char| {
                c.is_whitespace()
                    || matches!(
                        c,
                        '，' | '。'
                            | '！'
                            | '？'
                            | '；'
                            | '：'
                            | '、'
                            | ','
                            | '!'
                            | '?'
                            | ';'
                            | ':'
                            | '('
                            | ')'
                            | '（'
                            | '）'
                            | '《'
                            | '》'
                            | '「'
                            | '」'
                            | '『'
                            | '』'
                            | '“'
                            | '”'
                            | '【'
                            | '】'
                            | '"'
                            | '\''
                            | '/'
                            | '|'
                            | '—'
                            | '–'
                    )
            }) {
                let seg = seg.trim();
                let seg_len = seg.chars().count();
                if (2..=12).contains(&seg_len) && contains_cjk(seg) {
                    push_hotword(&mut result, &mut seen, limit, seg);
                }
            }
        }
    }

    for source in sources {
        if source.is_empty() {
            continue;
        }
        for cap in CJK_QUOTED_RE.captures_iter(source) {
            if let Some(inner) = (1..=5).find_map(|i| cap.get(i)).map(|m| m.as_str().trim()) {
                let inner_len = inner.chars().count();
                if (2..=15).contains(&inner_len)
                    && contains_cjk(inner)
                    && !has_sentence_punct(inner)
                {
                    push_hotword(&mut result, &mut seen, limit, inner);
                }
            }
        }
    }

    if !ctx.window_title.is_empty() {
        for raw_seg in TITLE_SEP_RE.split(&ctx.window_title) {
            let seg = raw_seg.trim();
            let seg_len = seg.chars().count();
            if (2..=12).contains(&seg_len)
                && contains_cjk(seg)
                && !has_sentence_punct(seg)
                && !is_generic_cjk_chrome(seg)
            {
                push_hotword(&mut result, &mut seen, limit, seg);
            }
        }
    }
    if result.len() >= limit {
        return result;
    }

    // Priority 3: Single-hump capitalized English proper nouns.
    for source in sources {
        if source.is_empty() {
            continue;
        }
        for cap in PROPER_NOUN_RE.captures_iter(source) {
            if let Some(m) = cap.get(1) {
                let token = m.as_str();
                if !is_common_proper_noun_stopword(token) {
                    push_hotword(&mut result, &mut seen, limit, token);
                }
            }
        }
    }

    result
}

/// Build Bailian `input.context` messages (max 5 turns, <= 400 chars per turn)
/// combining pinned scene/context, semantic memory, and cursor context with
/// trimmed recent dictation turns.
pub fn build_recognition_context_turns(
    scene: &str,
    manual_context: &str,
    semantic_memory: &str,
    cursor: Option<&CursorContext>,
    recent_turns: &[String],
) -> Vec<Value> {
    let mut pinned: Vec<String> = Vec::new();

    let base = [scene.trim(), manual_context.trim()]
        .into_iter()
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("\n");
    if !base.is_empty() {
        pinned.push(take_head_chars(&base, MAX_CONTEXT_TURN_CHARS));
    }

    let memory = semantic_memory.trim();
    if !memory.is_empty() {
        pinned.push(take_head_chars(memory, MAX_CONTEXT_TURN_CHARS));
    }

    if let Some(cursor) = cursor.filter(|c| !c.is_empty()) {
        let mut parts = Vec::new();
        if !cursor.window_title.is_empty() {
            parts.push(format!("窗口：{}", cursor.window_title));
        }
        if !cursor.selected_text.is_empty() {
            parts.push(format!("选中：{}", cursor.selected_text));
        }
        if !cursor.before_cursor.is_empty() {
            parts.push(format!("光标前：{}", cursor.before_cursor));
        }
        if !cursor.after_cursor.is_empty() {
            parts.push(format!("光标后：{}", cursor.after_cursor));
        }
        if !parts.is_empty() {
            pinned.push(take_head_chars(&parts.join("\n"), MAX_CONTEXT_TURN_CHARS));
        }
    }

    let recent_budget = MAX_CONTEXT_TURNS.saturating_sub(pinned.len());
    let mut recent: Vec<String> = recent_turns
        .iter()
        .map(|turn| turn.trim())
        .filter(|turn| !turn.is_empty())
        .map(|turn| take_head_chars(turn, MAX_CONTEXT_TURN_CHARS))
        .collect();
    if recent.len() > recent_budget {
        recent.drain(..recent.len() - recent_budget);
    }

    pinned.extend(recent);
    pinned
        .into_iter()
        .map(|text| {
            json!({
                "role": "user",
                "content": [{
                    "type": "input_text",
                    "text": text
                }]
            })
        })
        .collect()
}

/// Format bounded cursor + recent-turn context for Omni Realtime or second-stage LLM prompts.
pub fn build_prompt_context_appendix(
    cursor: Option<&CursorContext>,
    recent_turns: &[String],
) -> String {
    let mut sections = Vec::new();
    if let Some(cursor) = cursor.filter(|c| !c.is_empty()) {
        let mut lines = Vec::new();
        if !cursor.app_name.is_empty() || !cursor.window_title.is_empty() {
            lines.push(
                format!("- 当前窗口：{} {}", cursor.app_name, cursor.window_title)
                    .trim()
                    .to_string(),
            );
        }
        if !cursor.selected_text.is_empty() {
            lines.push(format!("- 当前选中文本：{}", cursor.selected_text));
        }
        if !cursor.before_cursor.is_empty() {
            lines.push(format!("- 光标前文本：{}", cursor.before_cursor));
        }
        if !cursor.after_cursor.is_empty() {
            lines.push(format!("- 光标后文本：{}", cursor.after_cursor));
        }
        if !lines.is_empty() {
            sections.push(format!(
                "当前输入位置上下文（仅用于判断术语、代码标识符、同音词和标点衔接；严禁复述或把上下文当成本次口述输出）：\n{}",
                lines.join("\n")
            ));
        }
    }
    let valid_recent: Vec<&str> = recent_turns
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .collect();
    if !valid_recent.is_empty() {
        let numbered = valid_recent
            .iter()
            .enumerate()
            .map(|(idx, line)| format!("{}. {line}", idx + 1))
            .collect::<Vec<_>>()
            .join("\n");
        sections.push(format!(
            "最近几轮听写前文（仅用于保持人名和术语拼写一致，严禁重复输出前文）：\n{numbered}"
        ));
    }
    sections.join("\n\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secure_and_excluded_snapshots_fail_closed() {
        let secure = json!({
            "is_secure": true,
            "app_bundle_id": "com.apple.Notes",
            "value": "secret-password",
            "selection_start": 6,
            "selection_length": 0
        });
        assert!(parse_cursor_context(&secure, &[]).is_none());
        assert!(snapshot_is_excluded(&secure, &[]));

        let excluded = json!({
            "is_secure": false,
            "app_bundle_id": "com.1password.1password",
            "value": "vault text",
            "selection_start": 4,
            "selection_length": 0
        });
        assert!(parse_cursor_context(&excluded, &["com.1password.1password".into()]).is_none());
        assert!(parse_cursor_context(&excluded, &[" COM.1PASSWORD.1PASSWORD ".into()]).is_none());
        assert!(snapshot_is_excluded(
            &excluded,
            &["COM.1PASSWORD.1PASSWORD".into()]
        ));
        let mut flagged = excluded;
        flagged["excluded"] = json!(true);
        assert!(parse_cursor_context(&flagged, &[]).is_none());
    }

    #[test]
    fn extracts_code_identifiers_and_enforces_hotword_limits() {
        let ctx = CursorContext {
            app_name: "Cursor".into(),
            app_bundle_id: "com.todesktop.230313mzl4w4u92".into(),
            window_title: "provider.rs — vocal-more".into(),
            before_cursor: "检查 `SpeechAnalyzer` 和 AudioRecorder 的 tail_padding_ms 参数".into(),
            after_cursor: "确保 QwenAudio3 和 VAD 正常工作".into(),
            selected_text: "VocalMoreAudio".into(),
        };
        let hotwords = extract_dynamic_hotwords(&ctx, 20);
        assert!(hotwords.contains(&"VocalMoreAudio".to_string()));
        assert!(hotwords.contains(&"provider.rs".to_string()));
        assert!(hotwords.contains(&"vocal-more".to_string()));
        assert!(hotwords.contains(&"SpeechAnalyzer".to_string()));
        assert!(hotwords.contains(&"AudioRecorder".to_string()));
        assert!(hotwords.contains(&"tail_padding_ms".to_string()));
        assert!(hotwords.contains(&"VAD".to_string()));
        assert!(hotwords.iter().all(|w| is_valid_hotword(w)));
        assert!(!is_valid_hotword("一二三四五六七八九十一二三四五六"));
        assert!(!is_valid_hotword("one two three four five six seven eight"));
    }

    #[test]
    fn extracts_cjk_terms_and_proper_nouns_behind_technical_identifiers() {
        let ctx = CursorContext {
            app_name: "Cursor".into(),
            app_bundle_id: "com.todesktop.cursor".into(),
            window_title: "无标题 — 声学滤波设计 — 设置 | Cursor".into(),
            before_cursor: "Please review 《语音方案》 和 「百炼」 与 `灵犀助手` on Monday in Rust with Tokio and tail_padding_ms".into(),
            after_cursor: "Settings for Gemini and Qwen3 in 『耳语模式』".into(),
            selected_text: "声纹降噪模块".into(),
        };
        let hotwords = extract_dynamic_hotwords(&ctx, 30);

        // Priority 1: backtick (including CJK) and technical identifiers
        assert!(hotwords.contains(&"灵犀助手".to_string()));
        assert!(hotwords.contains(&"tail_padding_ms".to_string()));

        // Priority 2: CJK selected phrases, quoted terms, and non-chrome window title segments
        assert!(hotwords.contains(&"声纹降噪模块".to_string()));
        assert!(hotwords.contains(&"语音方案".to_string()));
        assert!(hotwords.contains(&"百炼".to_string()));
        assert!(hotwords.contains(&"耳语模式".to_string()));
        assert!(hotwords.contains(&"声学滤波设计".to_string()));
        assert!(!hotwords.contains(&"无标题".to_string()));
        assert!(!hotwords.contains(&"设置".to_string()));

        // Priority 3: single-hump proper nouns, excluding common English stopwords
        assert!(hotwords.contains(&"Cursor".to_string()));
        assert!(hotwords.contains(&"Rust".to_string()));
        assert!(hotwords.contains(&"Tokio".to_string()));
        assert!(hotwords.contains(&"Gemini".to_string()));
        assert!(hotwords.contains(&"Qwen3".to_string()));
        assert!(!hotwords.contains(&"Please".to_string()));
        assert!(!hotwords.contains(&"Settings".to_string()));
        assert!(!hotwords.contains(&"Monday".to_string()));

        // Priority ordering: technical identifiers ahead of secondary CJK & proper nouns
        let tech_pos = hotwords
            .iter()
            .position(|w| w == "tail_padding_ms")
            .unwrap();
        let cjk_pos = hotwords.iter().position(|w| w == "声纹降噪模块").unwrap();
        let proper_pos = hotwords.iter().position(|w| w == "Tokio").unwrap();
        assert!(
            tech_pos < cjk_pos,
            "technical identifier must precede CJK term: {hotwords:?}"
        );
        assert!(
            cjk_pos < proper_pos,
            "CJK term must precede proper noun: {hotwords:?}"
        );

        // Longer CJK selection with sentence punctuation splits into CJK segments
        let long_ctx = CursorContext {
            selected_text: "检查低声耳语模式。确保回声消除正常工作".into(),
            ..Default::default()
        };
        let split_hotwords = extract_dynamic_hotwords(&long_ctx, 10);
        assert!(split_hotwords.contains(&"检查低声耳语模式".to_string()));
        assert!(split_hotwords.contains(&"确保回声消除正常工作".to_string()));
        assert!(hotwords.iter().all(|w| is_valid_hotword(w)));
    }

    #[test]
    fn recognition_context_pins_scene_memory_and_cursor_while_trimming_oldest_recent_turns() {
        let long_scene = "a".repeat(600);
        let memory_block = "个人语义记忆：\n- 全局画像：Rust 桌面语音输入法\n- 当前应用（Cursor）记忆：Omni（易误听为欧米）";
        let ctx = CursorContext {
            window_title: "main.rs".into(),
            before_cursor: "b".repeat(250),
            ..Default::default()
        };
        let recent = vec![
            "turn1".into(),
            "turn2".into(),
            "turn3".into(),
            "turn4".into(),
            "turn5".into(),
        ];
        let turns =
            build_recognition_context_turns(&long_scene, "dev", memory_block, Some(&ctx), &recent);
        assert_eq!(turns.len(), MAX_CONTEXT_TURNS);
        let texts: Vec<&str> = turns
            .iter()
            .map(|turn| turn["content"][0]["text"].as_str().unwrap())
            .collect();
        for text in &texts {
            assert!(text.chars().count() <= MAX_CONTEXT_TURN_CHARS);
        }
        assert!(texts[0].starts_with("aaaa"));
        assert_eq!(texts[1], memory_block);
        assert!(texts[2].contains("窗口：main.rs"));
        assert_eq!(&texts[3..], &["turn4", "turn5"]);

        // Empty semantic memory omits the memory turn and gives the extra slot to recent turns.
        let turns_no_mem =
            build_recognition_context_turns(&long_scene, "dev", "", Some(&ctx), &recent);
        assert_eq!(turns_no_mem.len(), MAX_CONTEXT_TURNS);
        let texts_no_mem: Vec<&str> = turns_no_mem
            .iter()
            .map(|turn| turn["content"][0]["text"].as_str().unwrap())
            .collect();
        assert!(texts_no_mem[0].starts_with("aaaa"));
        assert!(texts_no_mem[1].contains("窗口：main.rs"));
        assert_eq!(&texts_no_mem[2..], &["turn3", "turn4", "turn5"]);
    }
}
