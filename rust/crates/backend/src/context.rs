// SPDX-License-Identifier: GPL-3.0-only
//! Privacy-bounded cursor context and dynamic technical hotword extraction
//! for ASR accuracy enhancement.

pub use crate::smart_context::{
    pack::{build_prompt_context_appendix, build_recognition_context_turns},
    privacy::{bundle_id_is_excluded, snapshot_is_excluded},
    snapshot::parse_cursor_context,
    terms::{extract_dynamic_hotwords, is_valid_hotword},
};
use serde::{Deserialize, Serialize};
#[cfg(test)]
use serde_json::json;

pub const MAX_BEFORE_CURSOR_CHARS: usize = 200;
pub const MAX_AFTER_CURSOR_CHARS: usize = 100;
pub const MAX_SELECTED_CHARS: usize = 200;
pub const MAX_WINDOW_TITLE_CHARS: usize = 120;
pub const MAX_DOCUMENT_PATH_CHARS: usize = 100;
pub const MAX_PAGE_URL_CHARS: usize = 120;
pub const MAX_VISIBLE_TEXT_CHARS: usize = 2400;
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
    pub document_path: String,
    #[serde(default)]
    pub page_url: String,
    #[serde(default)]
    pub before_cursor: String,
    #[serde(default)]
    pub after_cursor: String,
    #[serde(default)]
    pub selected_text: String,
    #[serde(default)]
    pub visible_text: String,
}

impl CursorContext {
    pub fn is_empty(&self) -> bool {
        self.window_title.is_empty()
            && self.document_path.is_empty()
            && self.page_url.is_empty()
            && self.before_cursor.is_empty()
            && self.after_cursor.is_empty()
            && self.selected_text.is_empty()
            && self.visible_text.is_empty()
    }

    /// Build a compact semantic query string describing the current desktop
    /// context for Embedding-based memory and dictionary retrieval.
    pub fn semantic_query(&self) -> String {
        let before_tail = take_tail_chars(&self.before_cursor, 120);
        let selected_head = take_head_chars(&self.selected_text, 100);
        let visible_head = take_head_chars(&self.visible_text, 240);
        [
            self.app_name.as_str(),
            self.window_title.as_str(),
            self.document_path.as_str(),
            self.page_url.as_str(),
            selected_head.as_str(),
            before_tail.as_str(),
            visible_head.as_str(),
        ]
        .into_iter()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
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

pub fn sanitize_document_path(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let path_str = if let Ok(parsed) = url::Url::parse(trimmed) {
        if parsed.scheme() == "file" {
            parsed
                .to_file_path()
                .ok()
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_else(|| parsed.path().to_owned())
        } else {
            return String::new();
        }
    } else {
        trimmed.to_owned()
    };
    // Keep only the last 2 path components (e.g. `vocal-more/dsp.rs`) to avoid leaking home dirs.
    let components: Vec<&str> = path_str
        .split(['/', '\\'])
        .map(str::trim)
        .filter(|seg| !seg.is_empty())
        .collect();
    let compact = if components.len() >= 2 {
        format!(
            "{}/{}",
            components[components.len() - 2],
            components[components.len() - 1]
        )
    } else {
        components.last().copied().unwrap_or("").to_owned()
    };
    take_head_chars(&collapse_whitespace(&compact), MAX_DOCUMENT_PATH_CHARS)
}

fn is_sensitive_url_route_prefix(seg: &str) -> bool {
    matches!(
        seg.to_ascii_lowercase().as_str(),
        "reset"
            | "reset-password"
            | "token"
            | "tokens"
            | "auth"
            | "oauth"
            | "oauth2"
            | "login"
            | "signin"
            | "sso"
            | "invite"
            | "invitations"
            | "verify"
            | "confirm"
            | "callback"
            | "session"
            | "sessions"
            | "key"
            | "keys"
            | "secret"
            | "secrets"
            | "password"
            | "magic"
            | "share"
    )
}

fn looks_like_opaque_url_token(seg: &str) -> bool {
    let len = seg.len();
    if len >= 24 {
        return true;
    }
    if seg.contains('%') && len >= 12 {
        return true;
    }
    let has_digit = seg.bytes().any(|b| b.is_ascii_digit());
    let has_alpha = seg.bytes().any(|b| b.is_ascii_alphabetic());
    let has_upper = seg.bytes().any(|b| b.is_ascii_uppercase());
    let has_lower = seg.bytes().any(|b| b.is_ascii_lowercase());
    let all_token_chars = seg
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'));
    // Reject mixed-alphanumeric IDs/tokens, uppercase secret slugs, and hex strings >= 12 chars.
    if all_token_chars
        && ((len >= 12 && has_digit && has_alpha)
            || (len >= 12 && seg.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-'))
            || (len >= 10 && has_upper && !has_lower && seg.contains('_')))
    {
        return true;
    }
    false
}

pub fn sanitize_page_url(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let Ok(parsed) = url::Url::parse(trimmed) else {
        return String::new();
    };
    if !matches!(parsed.scheme(), "http" | "https") {
        return String::new();
    }
    let Some(host) = parsed.host_str() else {
        return String::new();
    };
    let mut safe_segments: Vec<&str> = Vec::new();
    for seg in parsed.path().split('/').filter(|s| !s.is_empty()) {
        if is_sensitive_url_route_prefix(seg) {
            // Stop before any secret token following a sensitive route prefix.
            break;
        }
        if looks_like_opaque_url_token(seg) {
            break;
        }
        safe_segments.push(seg);
        if safe_segments.len() >= 2 {
            break;
        }
    }
    let combined = if safe_segments.is_empty() {
        host.to_owned()
    } else {
        format!("{host}/{}", safe_segments.join("/"))
    };
    take_head_chars(&collapse_whitespace(&combined), MAX_PAGE_URL_CHARS)
}

fn format_budgeted_cursor_fields(
    fields: &[(&str, &str, bool, usize)],
    separator: &str,
    max_chars: usize,
) -> String {
    let present: Vec<(usize, &str, &str, bool, usize, usize)> = fields
        .iter()
        .enumerate()
        .filter_map(|(idx, &(prefix, raw, from_tail, weight))| {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some((
                    idx,
                    prefix,
                    trimmed,
                    from_tail,
                    weight,
                    trimmed.chars().count(),
                ))
            }
        })
        .collect();
    if present.is_empty() {
        return String::new();
    }
    let sep_chars = separator.chars().count();
    let overhead: usize = present
        .iter()
        .map(|(_, prefix, _, _, _, _)| prefix.chars().count())
        .sum::<usize>()
        + sep_chars.saturating_mul(present.len().saturating_sub(1));
    let body_budget = max_chars.saturating_sub(overhead);
    let total_body: usize = present.iter().map(|(_, _, _, _, _, len)| *len).sum();

    let mut alloc = vec![0usize; present.len()];
    if total_body <= body_budget {
        for (i, (_, _, _, _, _, len)) in present.iter().enumerate() {
            alloc[i] = *len;
        }
    } else {
        let weight_sum: usize = present
            .iter()
            .map(|(_, _, _, _, w, _)| *w)
            .sum::<usize>()
            .max(1);
        let mut remaining = body_budget;
        for (i, (_, _, _, _, w, len)) in present.iter().enumerate() {
            let share = (body_budget.saturating_mul(*w) / weight_sum).min(*len);
            alloc[i] = share;
            remaining = remaining.saturating_sub(share);
        }
        let mut order: Vec<usize> = (0..present.len()).collect();
        order.sort_by(|&a, &b| present[b].4.cmp(&present[a].4).then_with(|| a.cmp(&b)));
        for i in order {
            if remaining == 0 {
                break;
            }
            let cap = present[i].5.saturating_sub(alloc[i]);
            let extra = cap.min(remaining);
            alloc[i] += extra;
            remaining -= extra;
        }
    }

    present
        .iter()
        .enumerate()
        .filter_map(|(i, (_, prefix, text, from_tail, _, _))| {
            let limit = alloc[i];
            if limit == 0 {
                return None;
            }
            let slice = if *from_tail {
                take_tail_chars(text, limit)
            } else {
                take_head_chars(text, limit)
            };
            Some(format!("{prefix}{slice}"))
        })
        .collect::<Vec<_>>()
        .join(separator)
}

pub fn format_cursor_context_turn(cursor: &CursorContext, max_chars: usize) -> String {
    let location = if !cursor.document_path.is_empty() {
        cursor.document_path.as_str()
    } else {
        cursor.page_url.as_str()
    };
    let fields = [
        ("窗口：", cursor.window_title.as_str(), false, 14usize),
        ("位置：", location, false, 10usize),
        ("选中：", cursor.selected_text.as_str(), false, 28usize),
        ("光标前：", cursor.before_cursor.as_str(), true, 40usize),
        ("光标后：", cursor.after_cursor.as_str(), false, 8usize),
    ];
    format_budgeted_cursor_fields(&fields, "\n", max_chars)
}

pub fn format_cursor_snippet(cursor: &CursorContext, max_chars: usize) -> String {
    let fields = [
        ("", cursor.selected_text.as_str(), false, 35usize),
        ("", cursor.before_cursor.as_str(), true, 50usize),
        ("", cursor.after_cursor.as_str(), false, 15usize),
    ];
    format_budgeted_cursor_fields(&fields, " ", max_chars)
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
            ..Default::default()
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
            ..Default::default()
        };
        let hotwords = extract_dynamic_hotwords(&ctx, 30);

        assert!(hotwords.contains(&"灵犀助手".to_string()));
        assert!(hotwords.contains(&"tail_padding_ms".to_string()));
        assert!(hotwords.contains(&"声纹降噪模块".to_string()));
        assert!(hotwords.contains(&"语音方案".to_string()));
        assert!(hotwords.contains(&"百炼".to_string()));
        assert!(hotwords.contains(&"耳语模式".to_string()));
        assert!(hotwords.contains(&"声学滤波设计".to_string()));
        assert!(!hotwords.contains(&"无标题".to_string()));
        assert!(!hotwords.contains(&"设置".to_string()));
        assert!(hotwords.contains(&"Cursor".to_string()));
        assert!(hotwords.contains(&"Rust".to_string()));
        assert!(hotwords.contains(&"Tokio".to_string()));
        assert!(hotwords.contains(&"Gemini".to_string()));
        assert!(hotwords.contains(&"Qwen3".to_string()));
        assert!(!hotwords.contains(&"Please".to_string()));
        assert!(!hotwords.contains(&"Settings".to_string()));
        assert!(!hotwords.contains(&"Monday".to_string()));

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

    #[test]
    fn preserves_namespaced_code_symbols_and_caret_tail_under_budget_pressure() {
        let ctx = CursorContext {
            app_name: "Cursor".into(),
            app_bundle_id: "com.todesktop.230313mzl4w4u92".into(),
            window_title: format!("{} — vocal-more", "long_workspace_title_".repeat(5)),
            selected_text: "RecentHistory::recent_for".into(),
            before_cursor: format!(
                "{} let target = build_session_context_v2(",
                "prefix ".repeat(35)
            ),
            after_cursor: "stream_id, cursor);".into(),
            ..Default::default()
        };

        let hotwords = extract_dynamic_hotwords(&ctx, 10);
        assert_eq!(
            hotwords.first().map(String::as_str),
            Some("RecentHistory::recent_for")
        );
        assert!(hotwords.contains(&"build_session_context_v2".to_string()));

        let crowded = CursorContext {
            window_title: "W".repeat(120),
            selected_text: "S".repeat(200),
            before_cursor: format!("{}caret_tail_symbol_xyz", "B".repeat(180)),
            after_cursor: "after_tail_abc".into(),
            ..ctx
        };
        let turn = format_cursor_context_turn(&crowded, MAX_CONTEXT_TURN_CHARS);
        assert!(turn.chars().count() <= MAX_CONTEXT_TURN_CHARS);
        assert!(
            turn.contains("caret_tail_symbol_xyz"),
            "turn lost caret tail: {turn}"
        );
        assert!(turn.contains("选中：SSS"));

        let snippet = format_cursor_snippet(&crowded, 200);
        assert!(snippet.chars().count() <= 200);
        assert!(
            snippet.contains("caret_tail_symbol_xyz"),
            "snippet lost caret tail: {snippet}"
        );

        assert_eq!(
            sanitize_document_path("file:///Users/alice/Projects/vocal-more/dsp.rs"),
            "vocal-more/dsp.rs"
        );
        assert_eq!(
            sanitize_page_url("https://user:secret@docs.example.com/api/realtime?token=abc#sec"),
            "docs.example.com/api/realtime"
        );
        assert_eq!(
            sanitize_page_url("https://example.com/reset/SECRET_TOKEN?x=1"),
            "example.com"
        );
        assert_eq!(
            sanitize_page_url("https://example.com/docs/a1b2c3d4e5f6a7b8c9d0"),
            "example.com/docs"
        );
        assert_eq!(sanitize_page_url("javascript:alert(1)"), "");
    }
}
