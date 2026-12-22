// SPDX-License-Identifier: GPL-3.0-only
use super::{privacy, types::*};
use crate::{config::Config, context::CursorContext, dictionary::Entry};
use regex::Regex;
use serde_json::{Map, Value, json};
use std::{
    collections::{HashMap, HashSet},
    sync::LazyLock,
};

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
    Regex::new(r"(?-u:\b(?:Objective-C\+\+|C\+\+|C#|[a-zA-Z_][a-zA-Z0-9_]*(?:(?:::|[.-])[a-zA-Z0-9_]+)+\b|[a-zA-Z][a-zA-Z0-9]*_[a-zA-Z0-9_]+\b|[A-Z]{2,12}[0-9]*\b|[A-Z][0-9]{1,4}[a-zA-Z0-9]{0,4}\b|[a-zA-Z]+[A-Z][a-zA-Z0-9]*\b))")
        .unwrap()
});
static CJK_QUOTED_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"《([^》\n]{2,15})》|「([^」\n]{2,15})」|『([^』\n]{2,15})』|“([^”\n]{2,15})”|【([^】\n]{2,15})】")
        .unwrap()
});
static TITLE_SEP_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\s+(?:—|–|-|\||/)\s+|—|–").unwrap());
static PROPER_NOUN_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?-u:\b([A-Z][a-z]{2,24}[0-9]*)\b)").unwrap());

pub(super) fn is_cjk(ch: char) -> bool {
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
        "redacted",
    ]
    .iter()
    .any(|word| token.eq_ignore_ascii_case(word))
}

fn push_hotword(result: &mut Vec<String>, seen: &mut HashSet<String>, limit: usize, raw: &str) {
    if result.len() >= limit {
        return;
    }
    let cleaned = raw.trim().trim_matches(|c: char| {
        !c.is_alphanumeric() && c != '_' && c != '-' && c != '.' && c != '+' && c != '#'
    });
    if !privacy::safe_term(raw)
        || !cleaned.chars().any(char::is_alphabetic)
        || cleaned.chars().count() < 2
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
    extract(&privacy::redact_cursor(ctx), limit)
}

fn extract(ctx: &CursorContext, limit: usize) -> Vec<String> {
    let mut result = Vec::new();
    let mut seen = HashSet::new();

    // Priority order within each tier: selected text > window title > before cursor > after cursor > visible text
    let sources = [
        ctx.selected_text.as_str(),
        ctx.window_title.as_str(),
        ctx.before_cursor.as_str(),
        ctx.after_cursor.as_str(),
        ctx.visible_text.as_str(),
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
        for m in TECH_TOKEN_RE.find_iter(source) {
            push_hotword(&mut result, &mut seen, limit, m.as_str());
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

#[derive(Default)]
struct Candidate {
    term: String,
    sources: u16,
    best: u16,
    dictionary_hit: bool,
    aliases: Vec<String>,
}

fn word_hit(text: &str, word: &str) -> bool {
    if word.is_empty() {
        return false;
    }
    let is_word = |b: &u8| b.is_ascii_alphanumeric() || *b == b'_';
    text.match_indices(word).any(|(i, _)| {
        (!word.starts_with(|c: char| c.is_ascii_alphanumeric())
            || !text.as_bytes()[..i].last().is_some_and(is_word))
            && (!word.ends_with(|c: char| c.is_ascii_alphanumeric())
                || !text.as_bytes()[i + word.len()..]
                    .first()
                    .is_some_and(is_word))
    })
}

pub(super) fn rank(p: &PreparedContext, domain: Domain, entries: &[Entry]) -> Vec<RankedTerm> {
    let mut candidates: HashMap<String, Candidate> = HashMap::new();
    let mut sources = Vec::new();
    if let Some(s) = &p.snapshot {
        let c = &s.cursor;
        sources.extend([
            (c.selected_text.as_str(), 90, 1),
            (s.line_prefix.as_str(), 70, 2),
            (s.line_suffix.as_str(), 65, 2),
            (
                &c.before_cursor[..c.before_cursor.len() - s.line_prefix.len()],
                40,
                4,
            ),
            (&c.after_cursor[s.line_suffix.len()..], 35, 4),
            (c.window_title.as_str(), 48, 8),
            (c.visible_text.as_str(), 56, 128),
        ]);
    }
    sources.extend([
        (p.scene.as_str(), 57, 16),
        (p.manual_context.as_str(), 50, 16),
        (p.semantic_memory.as_str(), 36, 32),
    ]);
    for (i, turn) in p.recent_turns.iter().rev().enumerate() {
        sources.push((turn, 32 - i as u16, 64));
    }
    sources.retain(|(s, _, _)| !s.trim().is_empty());
    for &(text, weight, source) in &sources {
        let mut c = CursorContext::default();
        match source {
            1 => c.selected_text = text.into(),
            8 => c.window_title = text.into(),
            128 => c.visible_text = text.into(),
            _ => c.before_cursor = text.into(),
        }
        let mut terms = extract(&c, 64);
        if source == 1
            && text.split_whitespace().count() <= 3
            && text.is_ascii()
            && !is_backtick_clause_noise(text)
            && !is_common_proper_noun_stopword(text)
        {
            push_hotword(&mut terms, &mut HashSet::new(), 65, text);
        }
        for term in terms {
            let tech = TECH_TOKEN_RE.is_match(&term);
            let quoted = text.contains(&format!("`{term}`"))
                || text.contains(&format!("《{term}》"))
                || text.contains(&format!("「{term}」"));
            let score = weight
                + if tech || quoted { 20 } else { 0 }
                + if tech && matches!(domain, Domain::Code | Domain::Terminal) {
                    12
                } else {
                    0
                };
            let candidate = candidates.entry(term.to_ascii_lowercase()).or_default();
            if score > candidate.best {
                candidate.term = term;
                candidate.best = score;
            }
            candidate.sources |= source;
        }
    }

    // A large dictionary should not require a full scan of every source for
    // every alias. Index overlapping byte prefixes once. This is only a negative
    // filter: all hits still undergo the full, word-boundary-aware comparison.
    let lower: Vec<_> = sources
        .iter()
        .map(|(text, weight, bit)| (text.to_ascii_lowercase(), *weight, *bit))
        .collect();
    const PREFIX: usize = 6;
    let prefixes: Option<HashSet<&[u8]>> = (entries.len() >= 64).then(|| {
        lower
            .iter()
            .flat_map(|(text, _, _)| text.as_bytes().windows(PREFIX))
            .collect()
    });
    for entry in entries {
        let term = entry.term.trim();
        if !is_valid_hotword(term) {
            continue;
        }
        let mut hits = 0;
        let mut best = 0;
        for variant in std::iter::once(&entry.term).chain(&entry.aliases) {
            let variant = variant.trim();
            if let Some(index) = &prefixes
                && let Some(prefix) = variant.as_bytes().first_chunk::<PREFIX>()
                && !index.contains(&prefix.map(|b| b.to_ascii_lowercase())[..])
            {
                continue;
            }
            let word = variant.to_ascii_lowercase();
            for (text, weight, source) in &lower {
                if word_hit(text, &word) {
                    hits |= source;
                    best = best.max(*weight);
                }
            }
        }
        if hits == 0 || !privacy::safe_term(term) {
            continue;
        }
        let key = term.to_ascii_lowercase();
        let c = candidates.entry(key).or_default();
        c.term = term.into();
        c.sources |= hits;
        c.best = c.best.max(best);
        c.dictionary_hit = true;
        c.aliases = entry
            .aliases
            .iter()
            .filter(|a| is_valid_hotword(a) && privacy::safe_term(a))
            .cloned()
            .collect();
    }
    let mut terms: Vec<_> = candidates
        .into_values()
        .map(|c| RankedTerm {
            term: c.term,
            score: c.best
                + if c.dictionary_hit { 120 } else { 0 }
                + 15 * (c.sources.count_ones() as u16 - 1),
            dictionary_hit: c.dictionary_hit,
            aliases: c.aliases,
        })
        .collect();
    terms.sort_by(|a, b| b.score.cmp(&a.score).then_with(|| a.term.cmp(&b.term)));
    terms.truncate(60);
    terms
}

pub fn build_vocabulary(
    p: &PreparedContext,
    config: &Config,
    entries: &[Entry],
    allow_super: bool,
) -> Map<String, Value> {
    build_vocabulary_with_overrides(p, config, entries, allow_super, None, &[])
}

pub fn build_vocabulary_with_overrides(
    p: &PreparedContext,
    config: &Config,
    entries: &[Entry],
    allow_super: bool,
    vocabulary_entries_order: Option<&[usize]>,
    semantic_memory_hotwords: &[String],
) -> Map<String, Value> {
    let mut result = Map::new();
    if p.access == ContextAccess::Revoked {
        return result;
    }
    let dict = config.get("asr.use_dictionary_corpus") == true;
    let mut seen = HashSet::new();
    let mut boosted = 0;
    let mut add = |term: &str, super_limit| {
        let term = term.trim();
        if is_valid_hotword(term)
            && privacy::safe_term(term)
            && seen.insert(term.to_ascii_lowercase())
        {
            let weight = if allow_super && boosted < super_limit {
                boosted += 1;
                50
            } else {
                4
            };
            result.insert(term.into(), json!(weight));
        }
        result.len() >= 2000
    };
    let dynamic = p.policy.dynamic_hotwords_enabled
        && config.get("smart_context.dynamic_hotwords_enabled") != false;
    if dynamic {
        for t in p
            .ranked_terms
            .iter()
            .filter(|t| dict || !t.dictionary_hit)
            .take(15)
        {
            add(&t.term, 50);
        }
    }
    if dict {
        let ordered_indices: Vec<usize> = match vocabulary_entries_order {
            Some(order) if order.len() == entries.len() => order.to_vec(),
            _ => (0..entries.len()).collect(),
        };
        for idx in ordered_indices {
            let Some(entry) = entries.get(idx) else {
                continue;
            };
            if add(&entry.term, 50) {
                return result;
            }
        }
    }
    if dynamic {
        for t in p.ranked_terms.iter().filter(|t| dict || !t.dictionary_hit) {
            if add(&t.term, 50) {
                return result;
            }
        }
    }
    for term in semantic_memory_hotwords {
        if add(term, 50) {
            return result;
        }
    }
    if dict {
        for term in config
            .get("asr.extra_corpus_terms")
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
        {
            if add(term, 0) {
                break;
            }
        }
    }
    result
}

pub(super) fn warm_up() {
    for re in [
        &BACKTICK_RE,
        &TECH_TOKEN_RE,
        &CJK_QUOTED_RE,
        &TITLE_SEP_RE,
        &PROPER_NOUN_RE,
    ] {
        LazyLock::force(re);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::smart_context::SmartContextEngine;
    #[test]
    fn bilingual_identifiers_preserve_symbols_and_hide_secrets() {
        let c=CursorContext{before_cursor:"用C++ C# Objective-C++ tokio::task::spawn foo_bar test-id file.rs `fooBar` “声学模型” ghp_secret123 token=SecretName".into(),..Default::default()};
        let terms = extract_dynamic_hotwords(&c, 30);
        for term in [
            "C++",
            "C#",
            "Objective-C++",
            "tokio::task::spawn",
            "foo_bar",
            "test-id",
            "file.rs",
            "fooBar",
            "声学模型",
        ] {
            assert!(terms.iter().any(|t| t == term), "{term}: {terms:?}");
        }
        assert!(
            !terms
                .iter()
                .any(|t| t.contains("Secret") || t.contains("ghp") || t.contains(privacy::MASK))
        );
        assert!(is_valid_hotword(&"a".repeat(64)) && !is_valid_hotword(&"a".repeat(65)));
        assert!(is_valid_hotword(&"字".repeat(15)) && !is_valid_hotword(&"字".repeat(16)));
    }
    #[test]
    fn alias_promotes_canonical_and_ranking_is_stable() {
        let config = Config::default();
        let entries = [Entry {
            term: "DashScope".into(),
            aliases: vec!["百炼".into()],
        }];
        let raw = json!({"selected_text":"FooBar","before_cursor":"百炼 RustAnalyzer TestTool"});
        let input = ContextInput {
            snapshot: Some(&raw),
            scene: "RustAnalyzer Kafka",
            semantic_memory: "Tokio",
            recent_turns: &["Mercury".into()],
            entries: &entries,
            ..Default::default()
        };
        let p = SmartContextEngine::prepare(&config, input);
        assert_eq!(
            p.ranked_terms,
            SmartContextEngine::prepare(&config, input).ranked_terms
        );
        assert_eq!(p.ranked_terms[0].term, "DashScope");
        let index = |term: &str| p.ranked_terms.iter().position(|t| t.term == term).unwrap();
        assert!(index("RustAnalyzer") < index("TestTool"));
        for t in ["FooBar", "Kafka", "Tokio", "Mercury"] {
            index(t);
        }
        assert_eq!(
            build_vocabulary(&p, &config, &entries, true)["DashScope"],
            50
        );
    }
    #[test]
    fn prefix_index_preserves_unicode_and_case_insensitive_aliases() {
        let config = Config::default();
        let entries = vec![
            Entry {
                term: "DashScope".into(),
                aliases: vec!["百炼".into()],
            },
            Entry {
                term: "VocalMore".into(),
                aliases: vec!["VOICE input".into()],
            },
            Entry {
                term: "FalseHit".into(),
                aliases: vec!["Voic".into()],
            },
        ];
        let mut large = entries.clone();
        large.extend((0..100).map(|i| Entry {
            term: format!("OtherTerm{i}"),
            aliases: vec![],
        }));
        let input = ContextInput {
            scene: "使用百炼和 voice INPUT",
            entries: &entries,
            ..Default::default()
        };
        let small = SmartContextEngine::prepare(&config, input);
        let indexed = SmartContextEngine::prepare(
            &config,
            ContextInput {
                entries: &large,
                ..input
            },
        );
        assert_eq!(small.ranked_terms, indexed.ranked_terms);
        assert!(!indexed.ranked_terms.iter().any(|t| t.term == "FalseHit"));
        assert!(
            indexed
                .ranked_terms
                .iter()
                .any(|t| t.term == "DashScope" && t.dictionary_hit)
        );
        assert!(
            indexed
                .ranked_terms
                .iter()
                .any(|t| t.term == "VocalMore" && t.dictionary_hit)
        );
    }

    #[test]
    fn vocabulary_respects_caps_toggles_and_case() {
        let mut config = Config::default();
        let entries: Vec<_> = (0..2100)
            .map(|i| Entry {
                term: format!("Dict{i}"),
                aliases: vec![],
            })
            .collect();
        let raw = json!({"before_cursor":"FooBar FOOBAR"});
        let p = SmartContextEngine::prepare(
            &config,
            ContextInput {
                snapshot: Some(&raw),
                ..Default::default()
            },
        );
        let v = build_vocabulary(&p, &config, &entries, true);
        assert_eq!(v.len(), 2000);
        assert_eq!(v.values().filter(|v| **v == 50).count(), 50);
        assert_eq!(
            v.keys()
                .filter(|k| k.eq_ignore_ascii_case("foobar"))
                .count(),
            1
        );
        config
            .apply_update("asr.use_dictionary_corpus", &json!(false))
            .unwrap();
        let v = build_vocabulary(&p, &config, &entries, false);
        assert_eq!(v.len(), 1);
        assert!(v.values().all(|v| *v == 4));
        config
            .apply_update("smart_context.dynamic_hotwords_enabled", &json!(false))
            .unwrap();
        assert!(build_vocabulary(&p, &config, &entries, true).is_empty());
    }

    #[test]
    fn extracts_short_product_tokens_and_visible_text_terms_on_empty_composer() {
        let config = Config::default();
        let raw = json!({
            "app_name": "T3 Code",
            "app_bundle_id": "dev.t3tools.t3code",
            "window_title": "T3 Code — vocal-more",
            "before_cursor": "",
            "visible_text": "使用 T3 和 M4 在 S3 部署 V2 模型\n检查 `ScreenContextCache` 与 tokio::sync::watch 的 tail_padding_ms\n参考 《声学模型》 和 「语义记忆」 以及 Antigravity"
        });
        let p = SmartContextEngine::prepare(
            &config,
            ContextInput {
                snapshot: Some(&raw),
                ..Default::default()
            },
        );
        let ranked: Vec<&str> = p.ranked_terms.iter().map(|t| t.term.as_str()).collect();
        for expected in [
            "T3",
            "M4",
            "S3",
            "V2",
            "ScreenContextCache",
            "tokio::sync::watch",
            "tail_padding_ms",
            "声学模型",
            "语义记忆",
            "Antigravity",
        ] {
            assert!(
                ranked.contains(&expected),
                "missing {expected} in ranked_terms: {ranked:?}"
            );
        }
        let predicted: Vec<&str> = p
            .prediction
            .predicted_terms
            .iter()
            .map(|t| t.term.as_str())
            .collect();
        assert!(predicted.contains(&"ScreenContextCache"));
        assert!(predicted.contains(&"T3"));
        let vocab = build_vocabulary(&p, &config, &[], true);
        assert_eq!(vocab["ScreenContextCache"], 50);
        assert_eq!(vocab["T3"], 50);
        assert_eq!(vocab["声学模型"], 50);
    }
}
