// SPDX-License-Identifier: GPL-3.0-only
use super::{terms::is_cjk, types::*};
use regex::Regex;
use std::sync::LazyLock;

static TECH: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
    r"`[^`\n]*`|(?-u:https?://[!-~]+|[a-zA-Z0-9_.:-]*[/\\][!-~]*|[a-zA-Z0-9]+(?:[_:.\-]+[a-zA-Z0-9]+)+|[a-zA-Z0-9]*[a-z][A-Z][a-zA-Z0-9]*|[A-Z]{2,}[0-9]*)"
).unwrap()
});

pub(super) fn warm_up() {
    LazyLock::force(&TECH);
}

fn language(text: &str) -> LanguageHint {
    let plain = TECH.replace_all(text, " ");
    let zh = plain.chars().filter(|c| is_cjk(*c)).count();
    let en = plain.bytes().filter(u8::is_ascii_alphabetic).count();
    match (zh, en) {
        (0, 0) => LanguageHint::Unknown,
        (0, _) => LanguageHint::English,
        (_, 0) => LanguageHint::Chinese,
        _ if en < zh || en < 4 => LanguageHint::Chinese,
        _ => LanguageHint::BilingualZhEn,
    }
}

fn position(s: &CursorSnapshot) -> InputPosition {
    use InputPosition::*;
    if s.range_quality == RangeQuality::NonText {
        Unknown
    } else if s.has_selection {
        ReplaceSelection
    } else if s.at_document_start && s.at_document_end {
        EmptyInput
    } else if !s.at_document_start
        && s.line_prefix.trim().is_empty()
        && s.cursor.before_cursor.contains('\n')
    {
        NewLine
    } else if s.at_document_end {
        Append
    } else if !s.cursor.after_cursor.is_empty() || !s.cursor.before_cursor.is_empty() {
        InsertMiddle
    } else {
        Unknown
    }
}

pub(super) fn predict(p: &PreparedContext, domain: Domain) -> InputPrediction {
    let mut result = InputPrediction::default();
    if let Some(s) = &p.snapshot {
        result.boundary_plan = BoundaryPlan {
            enabled: p.policy.boundary_adjustment_enabled,
            range_quality: s.range_quality,
            before_cursor: s.cursor.before_cursor.clone(),
            after_cursor: s.cursor.after_cursor.clone(),
            single_line_search: s.single_line && domain == Domain::Search,
            list_marker: s.boundary.list_marker.clone(),
            code: s.boundary.in_code_span || matches!(domain, Domain::Terminal | Domain::Code),
        };
    }
    if !p.policy.prediction_enabled {
        return result;
    }
    result.domain = domain;
    result.predicted_terms = p.ranked_terms.iter().take(16).cloned().collect();
    let Some(s) = &p.snapshot else {
        return result;
    };
    result.position = position(s);
    let composer_text = format!(
        "{} {} {}",
        s.cursor.before_cursor, s.cursor.selected_text, s.cursor.after_cursor
    );
    result.language = if composer_text.trim().is_empty() {
        let visible_head = super::snapshot::head(&s.cursor.visible_text, 300);
        language(&format!("{visible_head} {}", s.cursor.window_title))
    } else {
        language(&composer_text)
    };
    let list = s.boundary.list_marker.is_some();
    let comment = domain == Domain::Code
        && ["//", "/*", "* ", "# "]
            .iter()
            .any(|m| s.line_prefix.trim_start().starts_with(m));
    result.format = match domain {
        Domain::Search => FormatHint::SingleLine,
        Domain::Terminal => FormatHint::TerminalCommand,
        _ if s.single_line => FormatHint::SingleLine,
        _ if list => FormatHint::MarkdownList,
        Domain::Code if !comment => FormatHint::CodeOrIdentifier,
        _ => FormatHint::NaturalProse,
    };
    use InputIntent::*;
    let (intent, guide) = match domain {
        Domain::Search => (Search, "当前为搜索框，输出紧凑单行查询词，不加句末句号。"),
        _ if s.has_selection
            && (1..=15).contains(&s.selection_length)
            && !s.cursor.selected_text.contains(['\n', '。', '！', '？']) =>
        {
            (TermReplacement, "仅输出口述替换词，保留术语拼写。")
        }
        _ if s.has_selection => (RewriteSelection, "仅输出口述替换内容，不自行改写选区。"),
        _ if list => (
            ContinueList,
            "当前位于 Markdown 列表项中，直接续写条目内容，不重复列表符号。",
        ),
        _ if comment => (
            CodeComment,
            "当前位于代码注释中，保留标识符，不重复注释符。",
        ),
        Domain::Code | Domain::Terminal => (
            TechnicalDictation,
            "保留口述的标识符与符号，不自行生成代码或命令。",
        ),
        Domain::Chat | Domain::Email => (Reply, "不要自行补充称呼或替用户回复。"),
        _ if matches!(
            result.position,
            InputPosition::Append | InputPosition::InsertMiddle | InputPosition::NewLine
        ) =>
        {
            (ProseContinuation, "仅衔接口述内容，不推测下文。")
        }
        _ => (General, ""),
    };
    result.intent = intent;
    if !guide.is_empty() {
        result.guidance.push(guide.into());
    }
    if result.position == InputPosition::InsertMiddle && domain != Domain::Search {
        result
            .guidance
            .push("当前位于句中光标处，自然衔接前后文，不重复前文末尾和后文开头。".into());
    }
    result.confidence = if domain == Domain::Search
        || (s.range_quality == RangeQuality::Exact && (list || s.has_selection || comment))
    {
        PredictionConfidence::High
    } else if result.position != InputPosition::Unknown || domain != Domain::General {
        PredictionConfidence::Medium
    } else {
        PredictionConfidence::Low
    };
    result
}

fn compact(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_alphanumeric() || matches!(c, '+' | '#'))
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

// At most one insertion, deletion or substitution. Operates on Unicode scalars.
fn close(a: &str, b: &str) -> bool {
    let mut a = a.chars().peekable();
    let mut b = b.chars().peekable();
    while a.peek().is_some() && a.peek() == b.peek() {
        a.next();
        b.next();
    }
    a.clone().skip(1).eq(b.clone()) || a.clone().eq(b.clone().skip(1)) || a.skip(1).eq(b.skip(1))
}

fn split_transcript_words(transcript: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut current = String::new();
    let mut prev_is_ascii = None;
    for ch in transcript.chars() {
        if !ch.is_alphanumeric() {
            if !current.is_empty() {
                words.push(compact(&current));
                current.clear();
            }
            prev_is_ascii = None;
            continue;
        }
        let is_ascii = ch.is_ascii_alphanumeric();
        if prev_is_ascii.is_some_and(|prev| prev != is_ascii) && !current.is_empty() {
            words.push(compact(&current));
            current.clear();
        }
        current.push(ch);
        prev_is_ascii = Some(is_ascii);
    }
    if !current.is_empty() {
        words.push(compact(&current));
    }
    words.retain(|w| !w.is_empty());
    words
}

fn split_identifier_parts(term: &str) -> Vec<String> {
    let mut parts = Vec::new();
    for segment in term.split(|c: char| !c.is_ascii_alphanumeric()) {
        if segment.is_empty() {
            continue;
        }
        let chars: Vec<char> = segment.chars().collect();
        let mut start = 0;
        for i in 1..chars.len() {
            let prev = chars[i - 1];
            let curr = chars[i];
            let next = chars.get(i + 1).copied();
            let boundary = (prev.is_ascii_lowercase() && curr.is_ascii_uppercase())
                || (prev.is_ascii_digit() && curr.is_ascii_alphabetic())
                || (prev.is_ascii_alphabetic() && curr.is_ascii_digit())
                || (prev.is_ascii_uppercase()
                    && curr.is_ascii_uppercase()
                    && next.is_some_and(|n| n.is_ascii_lowercase()));
            if boundary {
                let part: String = chars[start..i]
                    .iter()
                    .map(|c| c.to_ascii_lowercase())
                    .collect();
                if !part.is_empty() {
                    parts.push(part);
                }
                start = i;
            }
        }
        let tail: String = chars[start..]
            .iter()
            .map(|c| c.to_ascii_lowercase())
            .collect();
        if !tail.is_empty() {
            parts.push(tail);
        }
    }
    parts
}

pub fn refine_for_transcript(prediction: &InputPrediction, transcript: &str) -> Vec<String> {
    let plain = compact(transcript);
    if plain.is_empty() {
        return vec![];
    }
    let plain_chars: Vec<char> = plain.chars().collect();
    let words = split_transcript_words(transcript);
    let relevance = |term: &str| {
        let key = compact(term);
        if key.is_empty() {
            return 0;
        }
        if plain.contains(&key) {
            return 3;
        }
        let initials: String = term
            .chars()
            .filter(char::is_ascii_uppercase)
            .map(|c| c.to_ascii_lowercase())
            .collect();
        if (initials.len() >= 2 && words.contains(&initials))
            || (plain_chars.len() >= 3 && key.contains(&plain))
        {
            return 2;
        }
        let parts = split_identifier_parts(term);
        if parts.len() >= 2 {
            let mut matched = 0usize;
            let mut seen_parts = std::collections::HashSet::new();
            for part in &parts {
                if part.len() < 4 || !seen_parts.insert(part.as_str()) {
                    continue;
                }
                if plain.contains(part.as_str())
                    || (part.len() >= 5 && words.iter().any(|w| close(part, w)))
                {
                    matched += 1;
                }
            }
            if matched >= 2 {
                return 2;
            }
            if matched == 1 {
                return 1;
            }
        }
        let key_chars: Vec<char> = key.chars().collect();
        if key_chars.iter().any(|&c| is_cjk(c)) {
            if key_chars.len() >= 3
                && plain_chars.len() >= key_chars.len()
                && plain_chars.windows(key_chars.len()).any(|window| {
                    key_chars
                        .iter()
                        .zip(window.iter())
                        .filter(|(a, b)| a != b)
                        .count()
                        <= 1
                })
            {
                return 1;
            }
            return 0;
        }
        if key_chars.len() >= 4 && words.iter().any(|w| close(&key, w)) {
            return 1;
        }
        0
    };
    let mut hits: Vec<_> = prediction
        .predicted_terms
        .iter()
        .filter_map(|term| {
            let score = std::iter::once(&term.term)
                .chain(&term.aliases)
                .map(|v| relevance(v))
                .max()?;
            (score > 0).then_some((score, term))
        })
        .collect();
    hits.sort_by_key(|(score, t)| std::cmp::Reverse((*score, t.score)));
    hits.into_iter()
        .take(8)
        .map(|(_, t)| t.term.clone())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{config::Config, dictionary::Entry, smart_context::SmartContextEngine};
    use serde_json::{Value, json};
    fn infer(s: Value) -> InputPrediction {
        SmartContextEngine::prepare(
            &Config::default(),
            ContextInput {
                snapshot: Some(&s),
                ..Default::default()
            },
        )
        .prediction
    }
    #[test]
    fn position_intent_and_guidance() {
        for (raw, pos, intent) in [
            (
                json!({"before_cursor":"","field_kind":"search","single_line":true}),
                InputPosition::EmptyInput,
                InputIntent::Search,
            ),
            (
                json!({"before_cursor":"- next"}),
                InputPosition::Append,
                InputIntent::ContinueList,
            ),
            (
                json!({"before_cursor":"// foo","app_name":"Cursor"}),
                InputPosition::Append,
                InputIntent::CodeComment,
            ),
            (
                json!({"before_cursor":"Hello","after_cursor":"world"}),
                InputPosition::InsertMiddle,
                InputIntent::ProseContinuation,
            ),
            (
                json!({"selected_text":"Tokio"}),
                InputPosition::ReplaceSelection,
                InputIntent::TermReplacement,
            ),
            (
                json!({"selected_text":"这是完整的一句话。"}),
                InputPosition::ReplaceSelection,
                InputIntent::RewriteSelection,
            ),
            (
                json!({"before_cursor":"上段\n  ","app_name":"Slack"}),
                InputPosition::NewLine,
                InputIntent::Reply,
            ),
        ] {
            let p = infer(raw);
            assert_eq!((p.position, p.intent), (pos, intent));
            assert!(!p.guidance.is_empty());
        }
        assert_eq!(
            infer(json!({"range_quality":"non_text"})).position,
            InputPosition::Unknown
        );
    }
    #[test]
    fn language_ignores_technical_noise() {
        assert_eq!(
            language("我们测试 FooBarXYZ foo_bar /a/path/file.rs https://domain.example/abc"),
            LanguageHint::Chinese
        );
        assert_eq!(language("hello there"), LanguageHint::English);
        assert_eq!(language("今天 please review"), LanguageHint::BilingualZhEn);
    }
    #[test]
    fn spoken_matches_include_alias_initials_and_typos() {
        let entries = [Entry {
            term: "DashScope".into(),
            aliases: vec!["百炼".into()],
        }];
        let p = SmartContextEngine::prepare(
            &Config::default(),
            ContextInput {
                scene: "百炼 SpeechAnalyzer Tokio Unrelated",
                entries: &entries,
                ..Default::default()
            },
        );
        let hits = refine_for_transcript(&p.prediction, "百炼 SA Tokjo");
        assert_eq!(hits, ["DashScope", "SpeechAnalyzer", "Tokio"]);
        assert!(refine_for_transcript(&p.prediction, "无关内容").is_empty());
    }

    #[test]
    fn empty_composer_infers_language_from_visible_text_and_window_title() {
        let zh = infer(json!({
            "app_name": "T3 Code",
            "window_title": "声学模型设计",
            "before_cursor": "",
            "visible_text": "请检查低声耳语模式下的降噪链路和缓冲延迟"
        }));
        assert_eq!(zh.language, LanguageHint::Chinese);

        let en = infer(json!({
            "app_name": "T3 Code",
            "window_title": "Session Overview",
            "before_cursor": "",
            "visible_text": "Review the latency benchmark before shipping the release."
        }));
        assert_eq!(en.language, LanguageHint::English);
    }

    #[test]
    fn refine_recalls_cjk_homophones_and_split_identifiers_without_false_positives() {
        let p = SmartContextEngine::prepare(
            &Config::default(),
            ContextInput {
                snapshot: Some(&json!({
                    "app_name": "T3 Code",
                    "before_cursor": "",
                    "visible_text": "模块：ButterworthHighpass、ScreenContextCache、《声学模型》、《语义记忆》、「百炼」"
                })),
                ..Default::default()
            },
        );
        // CJK 1-char homophone substitutions (>= 3 chars)
        let hits = refine_for_transcript(&p.prediction, "请检查一下升学模型的参数");
        assert!(hits.contains(&"声学模型".to_string()), "{hits:?}");
        let hits = refine_for_transcript(&p.prediction, "把语意记忆打开");
        assert!(hits.contains(&"语义记忆".to_string()), "{hits:?}");
        // 2-char CJK word does NOT match on 1-char mismatch (50% difference is too noisy)
        let hits = refine_for_transcript(&p.prediction, "打开百练控制台");
        assert!(!hits.contains(&"百炼".to_string()), "{hits:?}");
        // Split-identifier component matches
        let hits = refine_for_transcript(&p.prediction, "把 butter worth high pass 调低");
        assert!(hits.contains(&"ButterworthHighpass".to_string()), "{hits:?}");
        let hits = refine_for_transcript(&p.prediction, "清理一下 screen context 缓存");
        assert!(hits.contains(&"ScreenContextCache".to_string()), "{hits:?}");
        let hits = refine_for_transcript(&p.prediction, "调一下 high pass 参数");
        assert!(hits.contains(&"ButterworthHighpass".to_string()), "{hits:?}");
        // Unrelated transcript MUST stay empty
        assert!(refine_for_transcript(&p.prediction, "无关内容").is_empty());
    }
}
