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
    result.language = language(&format!(
        "{} {} {}",
        s.cursor.before_cursor, s.cursor.selected_text, s.cursor.after_cursor
    ));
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
        Domain::Chat | Domain::Email => (Reply, "保持口述语气，不自行补充称呼或回复。"),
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

pub fn refine_for_transcript(prediction: &InputPrediction, transcript: &str) -> Vec<String> {
    let plain = compact(transcript);
    if plain.is_empty() {
        return vec![];
    }
    let words: Vec<_> = transcript
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(compact)
        .collect();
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
            || (plain.chars().count() >= 3 && key.contains(&plain))
        {
            return 2;
        }
        if key.chars().count() >= 4 && words.iter().any(|w| close(&key, w)) {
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
}
