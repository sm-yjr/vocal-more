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
