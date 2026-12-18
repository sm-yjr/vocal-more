// SPDX-License-Identifier: GPL-3.0-only
//! Deterministic correction eligibility, separate from model classification.
use crate::{catalog::CONTRACT, dictionary::Entry, provider::Provider};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    sync::LazyLock,
    time::Duration,
};
use tokio_util::sync::CancellationToken;
use unicode_casefold::UnicodeCaseFold;
use unicode_normalization::UnicodeNormalization;

pub const LEARNING_MODEL: &str = "deepseek-v4.1-flash-1017";
pub const LEARNING_PROMPT_VERSION: u32 = 5;

pub fn fold(value: &str) -> String {
    value.case_fold().collect()
}
pub fn identity(value: &str) -> String {
    value.nfc().case_fold().collect()
}
fn is_cjk(ch: char) -> bool {
    ('\u{3400}'..='\u{9fff}').contains(&ch)
}
fn is_identifier_sep(ch: char) -> bool {
    matches!(ch, ' ' | '-' | '_' | '/' | '.')
}
fn is_exterior_prose_sep(ch: char) -> bool {
    ch.is_whitespace()
        || matches!(
            ch,
            '，' | ',' | '。' | '！' | '!' | '？' | '?' | '；' | ';' | '：' | ':' | '、'
        )
}

/// Ordinary Chinese homophone / near-homophone word pairs and common pronoun or
/// wording swaps that must never be auto-promoted into global dictionary
/// replacement (even after repeated corrections).
const COMMON_HOMOPHONE_PAIRS: &[(&str, &str)] = &[
    ("登录", "登陆"),
    ("权利", "权力"),
    ("必须", "必需"),
    ("制定", "制订"),
    ("以致", "以至"),
    ("在座", "在做"),
    ("启用", "起用"),
    ("反应", "反映"),
    ("截止", "截至"),
    ("度过", "渡过"),
    ("原型", "原形"),
    ("账单", "帐单"),
    ("账号", "帐号"),
    ("部署", "部属"),
    ("启发", "激发"),
    ("作客", "做客"),
    ("侦查", "侦察"),
    ("检查", "检察"),
    ("熔化", "融化"),
    ("溶化", "融化"),
    ("包含", "包涵"),
    ("爆发", "暴发"),
    ("沟通", "勾通"),
    ("交代", "交待"),
    ("连接", "联结"),
    ("连接", "联接"),
    ("情景", "情境"),
    ("形式", "形势"),
    ("意味", "一味"),
    ("意气", "义气"),
    ("应用", "运用"),
    ("终生", "终身"),
    ("中止", "终止"),
    ("致力", "着力"),
    ("授权", "受权"),
    ("声明", "申明"),
    ("实验", "试验"),
    ("实事", "事实"),
    ("熟悉", "熟习"),
    ("推托", "推脱"),
    ("委曲", "委屈"),
    ("须要", "需要"),
    ("增值", "增殖"),
    ("我们", "你们"),
    ("我们", "他们"),
    ("你们", "他们"),
    ("这个", "那个"),
    ("这些", "那些"),
    ("可以", "行的"),
    ("觉得", "认为"),
    ("应该", "需要"),
    ("今天", "明天"),
    ("现在", "刚才"),
    ("开始", "结束"),
    ("时候", "时间"),
];

pub fn is_common_homophone_pair(a: &str, b: &str) -> bool {
    let a = fold(a.trim());
    let b = fold(b.trim());
    if a.is_empty() || b.is_empty() || a == b {
        return false;
    }
    let explains_by_pair = |src: &str, dst: &str, from: &str, to: &str| {
        src.match_indices(from).any(|(pos, _)| {
            let mut candidate = String::with_capacity(src.len() + to.len());
            candidate.push_str(&src[..pos]);
            candidate.push_str(to);
            candidate.push_str(&src[pos + from.len()..]);
            candidate == dst
        })
    };
    COMMON_HOMOPHONE_PAIRS.iter().any(|(left, right)| {
        explains_by_pair(&a, &b, left, right) || explains_by_pair(&a, &b, right, left)
    })
}

fn cjk_digit_value(ch: char) -> Option<u64> {
    match ch {
        '零' | '〇' => Some(0),
        '一' => Some(1),
        '二' | '两' => Some(2),
        '三' => Some(3),
        '四' => Some(4),
        '五' => Some(5),
        '六' => Some(6),
        '七' => Some(7),
        '八' => Some(8),
        '九' => Some(9),
        _ => None,
    }
}
fn cjk_scale_value(ch: char) -> Option<u64> {
    match ch {
        '十' => Some(10),
        '百' => Some(100),
        '千' => Some(1000),
        '万' => Some(10_000),
        '亿' => Some(100_000_000),
        _ => None,
    }
}
fn parse_cjk_integer(chars: &[char]) -> Option<String> {
    if chars.is_empty() {
        return None;
    }
    let has_scale = chars.iter().any(|ch| cjk_scale_value(*ch).is_some());
    if !has_scale {
        let mut out = String::with_capacity(chars.len());
        for &ch in chars {
            let digit = cjk_digit_value(ch)?;
            out.push(char::from_digit(digit as u32, 10)?);
        }
        return Some(out);
    }
    let mut total: u64 = 0;
    let mut section: u64 = 0;
    let mut current: Option<u64> = None;
    for &ch in chars {
        if let Some(d) = cjk_digit_value(ch) {
            if current.is_some() {
                // Reject approximate/ambiguous colloquial digits before a scale (e.g. "二三十").
                return None;
            }
            current = Some(d);
        } else {
            let scale = cjk_scale_value(ch)?;
            if scale >= 10_000 {
                section = section.checked_add(current.take().unwrap_or(0))?;
                if section == 0 {
                    section = 1;
                }
                total = total.checked_add(section.checked_mul(scale)?)?;
                section = 0;
            } else {
                let unit = current.take().unwrap_or(1);
                section = section.checked_add(unit.checked_mul(scale)?)?;
            }
        }
    }
    let value = total.checked_add(section.checked_add(current.unwrap_or(0))?)?;
    Some(value.to_string())
}
fn parse_cjk_number_span(span: &[char]) -> Option<String> {
    if span.is_empty() {
        return None;
    }
    // Never treat an isolated scale character like 千 in 千问 or 百 in 百炼 as a number.
    if span.len() == 1 && matches!(span[0], '百' | '千' | '万' | '亿') {
        return None;
    }
    if let Some(dot) = span.iter().position(|&ch| ch == '点') {
        let int_part = &span[..dot];
        let frac_part = &span[dot + 1..];
        if int_part.is_empty() || frac_part.is_empty() {
            return None;
        }
        let int_str = parse_cjk_integer(int_part)?;
        let mut frac_str = String::with_capacity(frac_part.len());
        for &ch in frac_part {
            let digit = cjk_digit_value(ch)?;
            frac_str.push(char::from_digit(digit as u32, 10)?);
        }
        Some(format!("{int_str}.{frac_str}"))
    } else {
        parse_cjk_integer(span)
    }
}

/// Normalize embedded Chinese numerals (e.g. `Qwen三点八` -> `Qwen3.8`, `K八s` -> `K8s`)
/// while leaving isolated brand morphemes like `千` in `千问` or `百` in `百炼` intact.
pub fn normalize_embedded_numerals(value: &str) -> String {
    let chars: Vec<char> = value.chars().collect();
    let mut out = String::with_capacity(value.len());
    let mut i = 0;
    while i < chars.len() {
        let ch = chars[i];
        let starts_cjk_num = cjk_digit_value(ch).is_some()
            || (ch == '十'
                && (i + 1 < chars.len() && cjk_digit_value(chars[i + 1]).is_some()
                    || i > 0 && chars[i - 1].is_ascii_alphanumeric()));
        if starts_cjk_num {
            let mut end = i + 1;
            while end < chars.len() {
                let next = chars[end];
                if cjk_digit_value(next).is_some()
                    || cjk_scale_value(next).is_some()
                    || (next == '点'
                        && end + 1 < chars.len()
                        && cjk_digit_value(chars[end + 1]).is_some())
                {
                    end += 1;
                } else {
                    break;
                }
            }
            // Trim a trailing isolated scale character that actually begins a
            // following Chinese word (no known valid number needs trailing 百/千/万/亿
            // only if preceded by nothing — already guarded above).
            if let Some(parsed) = parse_cjk_number_span(&chars[i..end]) {
                out.push_str(&parsed);
            } else {
                for &c in &chars[i..end] {
                    out.push(c);
                }
            }
            i = end;
            continue;
        }
        out.push(ch);
        i += 1;
    }
    out
}

/// Extract ordered numeric/version components preserving decimal structure so
/// `3.10` != `31.0`, `qwen3.5` != `qwen3.7`, while `千问三点八` == `Qwen3.8`
/// and `K八s` == `K8s`.
pub fn numeric_components(value: &str) -> Vec<String> {
    let normalized = normalize_embedded_numerals(value);
    let chars: Vec<char> = normalized.chars().collect();
    let mut result = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        if chars[i].is_ascii_digit() {
            let start = i;
            i += 1;
            while i < chars.len() {
                if chars[i].is_ascii_digit()
                    || (chars[i] == '.' && i + 1 < chars.len() && chars[i + 1].is_ascii_digit())
                {
                    i += 1;
                } else {
                    break;
                }
            }
            result.push(chars[start..i].iter().collect());
        } else {
            i += 1;
        }
    }
    result
}

/// Canonical skeleton for Latin/mixed identifiers ignoring case, whitespace,
/// and separator punctuation (`-`, `_`, `/`, `.`) while preserving meaningful
/// technical symbols like `+`, `#`, `@`.
fn identifier_skeleton(value: &str) -> String {
    normalize_embedded_numerals(value)
        .nfc()
        .case_fold()
        .filter(|ch| !is_identifier_sep(*ch))
        .collect()
}

fn fuzzy_pinyin_syllable(syllable: &str) -> String {
    let s = syllable.trim().to_ascii_lowercase();
    let s = if let Some(rest) = s.strip_prefix("zh") {
        format!("z{rest}")
    } else if let Some(rest) = s.strip_prefix("ch") {
        format!("c{rest}")
    } else if let Some(rest) = s.strip_prefix("sh") {
        format!("s{rest}")
    } else if let Some(rest) = s.strip_prefix('n') {
        format!("l{rest}")
    } else {
        s
    };
    if let Some(prefix) = s.strip_suffix("ang") {
        format!("{prefix}an")
    } else if let Some(prefix) = s.strip_suffix("eng") {
        format!("{prefix}en")
    } else if let Some(prefix) = s.strip_suffix("ing") {
        format!("{prefix}in")
    } else {
        s
    }
}

fn split_initial_final(syllable: &str) -> (&str, &str) {
    for initial in [
        "zh", "ch", "sh", "b", "p", "m", "f", "d", "t", "n", "l", "g", "k", "h", "j", "q", "x",
        "r", "z", "c", "s", "y", "w",
    ] {
        if let Some(rest) = syllable.strip_prefix(initial) {
            return (initial, rest);
        }
    }
    ("", syllable)
}

fn edit_distance_at_most_one(a: &str, b: &str) -> bool {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    let len_diff = a.len().abs_diff(b.len());
    if len_diff > 1 {
        return false;
    }
    let (mut i, mut j, mut edits) = (0, 0, 0);
    while i < a.len() && j < b.len() {
        if a[i] == b[j] {
            i += 1;
            j += 1;
        } else {
            edits += 1;
            if edits > 1 {
                return false;
            }
            if a.len() > b.len() {
                i += 1;
            } else if b.len() > a.len() {
                j += 1;
            } else {
                i += 1;
                j += 1;
            }
        }
    }
    edits + (a.len() - i) + (b.len() - j) <= 1
}

/// One allowed near-homophone syllable mismatch for >=3-character Chinese terms
/// (covers polyphonic characters and minor ASR initial/final confusions without
/// equating unrelated finals like `bei` and `bu`).
fn near_pinyin_syllable(a: &str, b: &str) -> bool {
    let fa = fuzzy_pinyin_syllable(a);
    let fb = fuzzy_pinyin_syllable(b);
    if fa == fb {
        return true;
    }
    if edit_distance_at_most_one(&fa, &fb) {
        return true;
    }
    let (ia, ra) = split_initial_final(&fa);
    let (ib, rb) = split_initial_final(&fb);
    if !ra.is_empty() && ra == rb {
        const NEAR_INITIALS: &[(&str, &str)] = &[
            ("b", "p"),
            ("d", "t"),
            ("g", "k"),
            ("j", "q"),
            ("z", "c"),
            ("f", "h"),
            ("l", "r"),
        ];
        if NEAR_INITIALS
            .iter()
            .any(|&(x, y)| (ia == x && ib == y) || (ia == y && ib == x))
        {
            return true;
        }
    }
    false
}

#[derive(Debug, PartialEq, Eq)]
enum TextPart {
    Cjk(String),
    Other(String),
}

fn split_cjk_parts(value: &str) -> Vec<TextPart> {
    let normalized = normalize_embedded_numerals(value);
    let mut parts: Vec<TextPart> = Vec::new();
    for ch in normalized.chars() {
        if is_cjk(ch) {
            if let Some(TextPart::Cjk(buf)) = parts.last_mut() {
                buf.push(ch);
            } else {
                parts.push(TextPart::Cjk(ch.to_string()));
            }
        } else if !is_identifier_sep(ch) {
            let folded: String = ch.to_string().nfc().case_fold().collect();
            if let Some(TextPart::Other(buf)) = parts.last_mut() {
                buf.push_str(&folded);
            } else {
                parts.push(TextPart::Other(folded));
            }
        }
    }
    parts
}

/// Compare two syllable vectors obtained from Foundation romanization.
/// Requires equal syllable counts. All syllables must match via exact or fuzzy
/// pinyin, except >=3-syllable terms which tolerate at most one near-homophone
/// syllable.
pub fn pinyin_syllables_match(before: &[&str], after: &[&str]) -> bool {
    if before.is_empty() || before.len() != after.len() {
        return false;
    }
    let mut non_fuzzy = 0usize;
    for (&a, &b) in before.iter().zip(after.iter()) {
        if fuzzy_pinyin_syllable(a) == fuzzy_pinyin_syllable(b) {
            continue;
        }
        if before.len() >= 3 && non_fuzzy == 0 && near_pinyin_syllable(a, b) {
            non_fuzzy += 1;
            continue;
        }
        return false;
    }
    true
}

pub fn same_identity(
    before: &str,
    after: &str,
    native: Option<&vocal_more_core::audio::NativeAudio>,
) -> bool {
    if is_common_homophone_pair(before, after) {
        return false;
    }
    if identity(before) == identity(after) {
        return true;
    }
    let skel_a = identifier_skeleton(before);
    let skel_b = identifier_skeleton(after);
    if length(&skel_a) >= 2 && skel_a == skel_b {
        return true;
    }
    if !before.chars().chain(after.chars()).any(is_cjk) {
        return false;
    }
    let Some(native) = native else { return false };
    // Syllable-aligned exact / fuzzy / near-homophone comparison for CJK segments.
    // Preserves syllable boundaries (preventing 西安 == 先) and keeps cross-language
    // transliterations (e.g. 露那 -> Luna, 克劳德 -> Claude) on 2-confirmation review.
    let parts_a = split_cjk_parts(before);
    let parts_b = split_cjk_parts(after);
    if parts_a.len() != parts_b.len() {
        return false;
    }
    let mut cjk_before: Vec<String> = Vec::new();
    let mut cjk_after: Vec<String> = Vec::new();
    for (pa, pb) in parts_a.iter().zip(parts_b.iter()) {
        match (pa, pb) {
            (TextPart::Other(a), TextPart::Other(b)) => {
                if a != b {
                    return false;
                }
            }
            (TextPart::Cjk(a), TextPart::Cjk(b)) => {
                if a.chars().count() != b.chars().count() {
                    return false;
                }
                let Some(ra) = native.transliterate(a) else {
                    return false;
                };
                let Some(rb) = native.transliterate(b) else {
                    return false;
                };
                let sa: Vec<String> = ra
                    .split_whitespace()
                    .map(identity)
                    .filter(|s| !s.is_empty())
                    .collect();
                let sb: Vec<String> = rb
                    .split_whitespace()
                    .map(identity)
                    .filter(|s| !s.is_empty())
                    .collect();
                if sa.len() != a.chars().count() || sb.len() != b.chars().count() {
                    return false;
                }
                cjk_before.extend(sa);
                cjk_after.extend(sb);
            }
            _ => return false,
        }
    }
    let refs_a: Vec<&str> = cjk_before.iter().map(String::as_str).collect();
    let refs_b: Vec<&str> = cjk_after.iter().map(String::as_str).collect();
    pinyin_syllables_match(&refs_a, &refs_b)
}

pub fn string<'a>(v: &'a Value, key: &str) -> &'a str {
    v[key].as_str().unwrap_or("")
}
fn chars(value: &str) -> Vec<char> {
    value.chars().collect()
}
pub(crate) fn slice(value: &str, start: usize, end: usize) -> String {
    value
        .chars()
        .skip(start)
        .take(end.saturating_sub(start))
        .collect()
}
pub(crate) fn length(value: &str) -> usize {
    value.chars().count()
}

pub fn evidence(payload: &Value) -> Result<Value> {
    ensure!(payload.is_object(), "learning evidence must be an object");
    let mut result = json!({});
    for (name, limit) in [
        ("raw_text", 8000),
        ("pasted_text", 8000),
        ("original_text", 8000),
        ("baseline_text", 8000),
        ("edited_text", 8000),
        ("app_bundle_id", 512),
        ("app_name", 512),
        ("window_title", 256),
        ("mode_name", 128),
        ("observation_id", 128),
        ("candidate_before_text", 8000),
        ("candidate_after_text", 8000),
    ] {
        result[name] = json!(
            payload
                .get(name)
                .map(crate::config::py_string)
                .unwrap_or_default()
                .chars()
                .take(limit)
                .collect::<String>()
        );
    }
    result["recording_id"] = if payload["recording_id"].is_null() {
        Value::Null
    } else {
        json!(
            crate::config::py_string(&payload["recording_id"])
                .chars()
                .take(512)
                .collect::<String>()
        )
    };
    result["candidate_index"] = json!(payload["candidate_index"].as_u64().unwrap_or(0));
    result["candidate_count"] = json!(payload["candidate_count"].as_u64().unwrap_or(1).max(1));
    for name in [
        "candidate_before_change_start",
        "candidate_before_change_end",
        "candidate_after_change_start",
        "candidate_after_change_end",
    ] {
        result[name] = payload[name]
            .as_i64()
            .map(|n| json!(n.max(0)))
            .unwrap_or(Value::Null);
    }
    Ok(result)
}

/// Ratcliff/Obershelp matching blocks, with difflib's earliest-start tie break
/// and autojunk disabled. All offsets count Unicode scalars, as Python does.
type Opcode = (&'static str, [usize; 4]);

pub(crate) struct DiffCache {
    pub before: String,
    pub after: String,
    pub before_chars: Vec<char>,
    pub after_chars: Vec<char>,
    pub ops: Vec<Opcode>,
    pub groups: Vec<[usize; 4]>,
}

impl DiffCache {
    pub fn new(before: &str, after: &str) -> Self {
        let before_chars = chars(before);
        let after_chars = chars(after);
        let ops = opcodes(&before_chars, &after_chars);
        let groups = group_opcodes(&before_chars, &after_chars, &ops);
        Self {
            before: before.to_owned(),
            after: after.to_owned(),
            before_chars,
            after_chars,
            ops,
            groups,
        }
    }
}

pub(crate) fn opcodes(a: &[char], b: &[char]) -> Vec<Opcode> {
    let prefix = a.iter().zip(b).take_while(|(a, b)| a == b).count();
    let suffix = a[prefix..]
        .iter()
        .rev()
        .zip(b[prefix..].iter().rev())
        .take_while(|(a, b)| a == b)
        .count();
    let (a_end, b_end) = (a.len() - suffix, b.len() - suffix);
    let mut matches = Vec::new();
    if prefix != 0 {
        matches.push((0, 0, prefix));
    }
    if suffix != 0 {
        matches.push((a_end, b_end, suffix));
    }
    if prefix < a_end && prefix < b_end {
        let mut index: HashMap<char, Vec<usize>> = HashMap::new();
        for (j, ch) in b.iter().enumerate().take(b_end).skip(prefix) {
            index.entry(*ch).or_default().push(j);
        }
        // A cell's row stamp makes stale lengths inert without clearing the
        // whole buffer for each character. Preserve earliest-match tie breaks.
        let mut lengths = vec![0u32; b_end - prefix + 1];
        let mut rows = vec![0usize; lengths.len()];
        let mut queue = vec![(prefix, a_end, prefix, b_end)];
        while let Some((alo, ahi, blo, bhi)) = queue.pop() {
            rows[blo - prefix..=bhi - prefix].fill(0);
            let (mut best_a, mut best_b, mut best_size) = (alo, blo, 0);
            for (i, ch) in a.iter().enumerate().take(ahi).skip(alo) {
                if let Some(positions) = index.get(ch) {
                    let lo = positions.partition_point(|&j| j < blo);
                    let hi = positions.partition_point(|&j| j < bhi);
                    let mut previous = (0, 0);
                    for &j in &positions[lo..hi] {
                        let k = j - prefix + 1;
                        let diagonal = if previous.0 == k - 1 {
                            previous.1
                        } else if rows[k - 1] == i && i > alo {
                            lengths[k - 1]
                        } else {
                            0
                        };
                        previous = (
                            k,
                            if rows[k] == i && i > alo {
                                lengths[k]
                            } else {
                                0
                            },
                        );
                        lengths[k] = diagonal + 1;
                        rows[k] = i + 1;
                        let size = lengths[k] as usize;
                        if size > best_size {
                            (best_a, best_b, best_size) = (i + 1 - size, j + 1 - size, size);
                        }
                    }
                }
            }
            if best_size == 0 {
                continue;
            }
            if alo < best_a && blo < best_b {
                queue.push((alo, best_a, blo, best_b));
            }
            if best_a + best_size < ahi && best_b + best_size < bhi {
                queue.push((best_a + best_size, ahi, best_b + best_size, bhi));
            }
            matches.push((best_a, best_b, best_size));
        }
    }
    matches.sort_unstable();
    matches.push((a.len(), b.len(), 0));
    let mut result = Vec::new();
    let (mut ai, mut bi) = (0, 0);
    for (aj, bj, size) in matches {
        if ai < aj || bi < bj {
            result.push((
                if ai < aj && bi < bj {
                    "replace"
                } else if ai < aj {
                    "delete"
                } else {
                    "insert"
                },
                [ai, aj, bi, bj],
            ));
        }
        if size > 0 {
            result.push(("equal", [aj, aj + size, bj, bj + size]));
        }
        ai = aj + size;
        bi = bj + size;
    }
    result
}

const CJK_BOUNDARY_PARTICLES: &[char] = &[
    '和', '与', '及', '或', '的', '了', '在', '是', '到', '把', '给', '被', '对', '跟', '为', '都',
    '也', '就', '但', '而', '并', '从', '向', '让', '用', '以',
];

fn is_clause_punctuation(ch: char) -> bool {
    matches!(
        ch,
        '\n' | '\r'
            | '。'
            | '，'
            | ','
            | '；'
            | ';'
            | '！'
            | '？'
            | '!'
            | '?'
            | '：'
            | ':'
            | '、'
            | '('
            | ')'
            | '（'
            | '）'
            | '['
            | ']'
            | '【'
            | '】'
            | '《'
            | '》'
            | '"'
            | '“'
            | '”'
    )
}

fn should_merge_hunks(before: &[char], after: &[char], prev: [usize; 4], curr: [usize; 4]) -> bool {
    let gap_len = curr[0].saturating_sub(prev[1]);
    if gap_len != curr[2].saturating_sub(prev[3]) {
        return false;
    }
    let merged_before_len = curr[1].saturating_sub(prev[0]);
    let merged_after_len = curr[3].saturating_sub(prev[2]);
    // Bound the entire merged span so pairwise merges cannot chain across a sentence.
    if merged_before_len.max(merged_after_len) > 36 {
        return false;
    }
    let gap = &before[prev[1]..curr[0]];
    if gap.iter().copied().any(is_clause_punctuation)
        || gap
            .windows(2)
            .any(|pair| pair == ['-', '-'] || pair == [' ', ' '])
    {
        return false;
    }
    // 1. Multi-word Latin/identifier casing & format fixes (e.g. "vocal more" -> "Vocal More",
    //    "visual studio" -> "Visual Studio", "cyber punk" -> "CyberPunk").
    let merged_before = &before[prev[0]..curr[1]];
    let merged_after = &after[prev[2]..curr[3]];
    let latin_gap = gap_len <= 10
        && !gap.is_empty()
        && gap.iter().copied().all(|ch| {
            ch.is_ascii_alphanumeric() || is_identifier_sep(ch) || matches!(ch, '+' | '#')
        })
        && gap.iter().filter(|&&ch| ch == ' ').count() <= 1
        && !merged_before.iter().copied().any(is_cjk)
        && !merged_after.iter().copied().any(is_cjk)
        && merged_before.iter().filter(|&&ch| ch == ' ').count() <= 2
        && merged_after.iter().filter(|&&ch| ch == ' ').count() <= 2;
    if latin_gap {
        return true;
    }
    // 2. Do not merge across Chinese conjunctions/particles (prevents merging
    //    adjacent independent fixes like "把范UI和白练" -> "把FanUI和百炼").
    if gap.iter().any(|ch| CJK_BOUNDARY_PARTICLES.contains(ch)) {
        return false;
    }
    if gap.iter().copied().any(is_cjk) {
        return gap_len <= 2;
    }
    gap_len <= 3
}

pub fn edit_groups(before: &str, after: &str) -> Vec<[usize; 4]> {
    DiffCache::new(before, after).groups
}

fn group_opcodes(before: &[char], after: &[char], ops: &[Opcode]) -> Vec<[usize; 4]> {
    let mut groups: Vec<[usize; 4]> = Vec::new();
    for &(tag, [a, b, c, d]) in ops {
        if tag == "equal" {
            continue;
        }
        if let Some(previous) = groups.last_mut()
            && should_merge_hunks(before, after, *previous, [a, b, c, d])
        {
            previous[1] = b;
            previous[3] = d;
        } else {
            groups.push([a, b, c, d]);
        }
    }
    groups
}

fn is_token_char(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || matches!(ch, '+' | '#' | '_')
}

fn expand_token_span(text: &[char], start: usize, end: usize) -> (usize, usize) {
    let mut s = start.min(text.len());
    let mut e = end.min(text.len());
    while s > 0 && is_token_char(text[s - 1]) {
        s -= 1;
    }
    while e < text.len() && is_token_char(text[e]) {
        e += 1;
    }
    (s, e)
}

fn is_identifier_internal_separator_edit(
    before_chars: &[char],
    after_chars: &[char],
    [a, b, c, d]: [usize; 4],
) -> bool {
    let removed: String = before_chars[a..b].iter().collect();
    let added: String = after_chars[c..d].iter().collect();
    if removed == added || (removed.is_empty() && added.is_empty()) {
        return false;
    }
    if !removed.chars().chain(added.chars()).all(is_identifier_sep) {
        return false;
    }
    let flanked_before = a > 0
        && b < before_chars.len()
        && before_chars[a - 1].is_alphanumeric()
        && before_chars[b].is_alphanumeric();
    let flanked_after = c > 0
        && d < after_chars.len()
        && after_chars[c - 1].is_alphanumeric()
        && after_chars[d].is_alphanumeric();
    flanked_before || flanked_after
}

pub fn split(evidence: &Value, observation_id: &str) -> Vec<Value> {
    let before = string(evidence, "baseline_text");
    let after = string(evidence, "edited_text");
    if before.is_empty() || after.is_empty() || before == after {
        return vec![];
    }
    let diff = DiffCache::new(before, after);
    split_cached(evidence, observation_id, &diff)
}

pub(crate) fn split_cached(evidence: &Value, observation_id: &str, diff: &DiffCache) -> Vec<Value> {
    let before_chars = &diff.before_chars;
    let after_chars = &diff.after_chars;
    let mut seen = HashSet::new();
    let groups: Vec<_> = diff
        .groups
        .iter()
        .copied()
        .filter(|&[a, b, c, d]| {
            let meaningful = before_chars[a..b]
                .iter()
                .copied()
                .chain(after_chars[c..d].iter().copied())
                .any(char::is_alphanumeric)
                || is_identifier_internal_separator_edit(before_chars, after_chars, [a, b, c, d]);
            if !meaningful {
                return false;
            }
            let (eb_s, eb_e) = expand_token_span(before_chars, a, b);
            let (ea_s, ea_e) = expand_token_span(after_chars, c, d);
            let key_before: String = before_chars[eb_s..eb_e].iter().collect();
            let key_after: String = after_chars[ea_s..ea_e].iter().collect();
            seen.insert((key_before, key_after))
        })
        .collect();
    if groups.len() > 5 {
        return vec![];
    }
    groups
        .iter()
        .enumerate()
        .map(|(index, [a, b, c, d])| {
            let mut candidate = evidence.clone();
            let before_start = a.saturating_sub(16);
            let after_start = c.saturating_sub(16);
            candidate["observation_id"] = json!(observation_id);
            candidate["candidate_index"] = json!(index);
            candidate["candidate_count"] = json!(groups.len());
            candidate["candidate_before_text"] = json!(
                before_chars[before_start..(*b + 16).min(before_chars.len())]
                    .iter()
                    .collect::<String>()
            );
            candidate["candidate_after_text"] = json!(
                after_chars[after_start..(*d + 16).min(after_chars.len())]
                    .iter()
                    .collect::<String>()
            );
            candidate["candidate_before_change_start"] = json!(a - before_start);
            candidate["candidate_before_change_end"] = json!(b - before_start);
            candidate["candidate_after_change_start"] = json!(c - after_start);
            candidate["candidate_after_change_end"] = json!(d - after_start);
            candidate
        })
        .collect()
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Decision {
    #[serde(alias = "decision")]
    pub action: String,
    #[serde(default)]
    pub term: String,
    #[serde(default)]
    pub aliases: Vec<String>,
    #[serde(default)]
    pub confidence: f64,
    #[serde(default)]
    pub reason_code: String,
    #[serde(default = "other")]
    pub term_type: String,
}
fn other() -> String {
    "other".into()
}
impl Decision {
    pub fn parse(payload: Value) -> Result<Self> {
        let value: Self =
            serde_json::from_value(payload).context("invalid dictionary-learning JSON")?;
        ensure!(
            ["add", "ignore", "review"].contains(&value.action.as_str()),
            "invalid decision"
        );
        ensure!(
            ["proper_name", "technical_term", "abbreviation", "other"]
                .contains(&value.term_type.as_str()),
            "invalid term type"
        );
        ensure!(
            value.confidence.is_finite() && (0.0..=1.0).contains(&value.confidence),
            "invalid confidence"
        );
        Ok(Self {
            reason_code: value.reason_code.chars().take(128).collect(),
            ..value
        })
    }
    pub fn ignore(reason: &str) -> Self {
        Self {
            action: "ignore".into(),
            term: String::new(),
            aliases: vec![],
            confidence: 0.0,
            reason_code: reason.into(),
            term_type: other(),
        }
    }
}

/// Strip at most one enclosing Markdown code fence (e.g. ```json ... ```)
/// before strict JSON deserialization.
pub fn parse_model_response(raw: &str) -> Result<Decision> {
    let trimmed = raw.trim();
    let body = if let Some(rest) = trimmed.strip_prefix("```") {
        let Some(newline) = rest.find('\n') else {
            anyhow::bail!("invalid dictionary-learning JSON");
        };
        let header = rest[..newline].trim();
        ensure!(
            header.is_empty() || header.eq_ignore_ascii_case("json"),
            "invalid dictionary-learning JSON fence"
        );
        let inner = &rest[newline + 1..];
        let Some(stripped) = inner.trim_end().strip_suffix("```") else {
            anyhow::bail!("unclosed dictionary-learning JSON fence");
        };
        stripped.trim()
    } else {
        trimmed
    };
    Decision::parse(serde_json::from_str(body).context("invalid dictionary-learning JSON")?)
}

fn occurrences(value: &str, text: &str) -> Vec<usize> {
    let a = chars(text);
    let b = chars(value);
    if b.is_empty() || b.len() > a.len() {
        return vec![];
    }
    a.windows(b.len())
        .enumerate()
        .filter_map(|(i, s)| (s == b).then_some(i))
        .collect()
}
fn overlap(value: &str, scope: &str, start: Option<u64>, end: Option<u64>) -> bool {
    let places = occurrences(value, scope);
    let (Some(start), Some(end)) = (start, end) else {
        return !places.is_empty();
    };
    let (start, end) = (start as usize, end as usize);
    places.iter().any(|&i| {
        if start == end {
            i <= start && start <= i + length(value)
        } else {
            i < end && i + length(value) > start
        }
    })
}

fn trim_exterior_span(text: &[char], start: usize, end: usize) -> (usize, usize) {
    let mut s = start;
    let mut e = end;
    while s < e && is_exterior_prose_sep(text[s]) {
        s += 1;
    }
    while e > s && is_exterior_prose_sep(text[e - 1]) {
        e -= 1;
    }
    if s == e { (start, end) } else { (s, e) }
}

fn explains(term: &str, alias: &str, evidence: &Value) -> bool {
    let before = if string(evidence, "candidate_before_text").is_empty() {
        string(evidence, "baseline_text")
    } else {
        string(evidence, "candidate_before_text")
    };
    let after = if string(evidence, "candidate_after_text").is_empty() {
        string(evidence, "edited_text")
    } else {
        string(evidence, "candidate_after_text")
    };
    let offsets = [
        "candidate_before_change_start",
        "candidate_before_change_end",
        "candidate_after_change_start",
        "candidate_after_change_end",
    ]
    .map(|k| evidence[k].as_u64());
    let [Some(bs), Some(be), Some(as_), Some(ae)] = offsets else {
        return occurrences(alias, before).iter().any(|&i| {
            format!(
                "{}{}{}",
                slice(before, 0, i),
                term,
                slice(before, i + length(alias), length(before))
            ) == after
        });
    };
    let (bs, be, as_, ae) = (bs as usize, be as usize, as_ as usize, ae as usize);
    let before_chars = chars(before);
    let after_chars = chars(after);
    if bs > be || be > before_chars.len() || as_ > ae || ae > after_chars.len() {
        return false;
    }
    let (core_bs, core_be) = trim_exterior_span(&before_chars, bs, be);
    let (core_as, core_ae) = trim_exterior_span(&after_chars, as_, ae);
    let alias_chars = chars(alias);
    let alias_len = alias_chars.len();
    let term_len = length(term);
    let alias_ascii_start = alias_chars.first().is_some_and(char::is_ascii_alphanumeric);
    let alias_ascii_end = alias_chars.last().is_some_and(char::is_ascii_alphanumeric);
    let term_occurrences = occurrences(term, after);
    occurrences(alias, before).iter().any(|&i| {
        let i_end = i + alias_len;
        if i > core_bs || i_end < core_be {
            return false;
        }
        // Mirror dictionary::normalize_text ASCII word-boundary rules so a
        // mid-identifier slice (e.g. `load -> Load` from `preload -> preLoad`)
        // cannot be validated when it would not even reproduce this edit.
        if alias_ascii_start && i > 0 && before_chars[i - 1].is_ascii_alphanumeric() {
            return false;
        }
        if alias_ascii_end
            && i_end < before_chars.len()
            && before_chars[i_end].is_ascii_alphanumeric()
        {
            return false;
        }
        term_occurrences.iter().any(|&j| {
            let j_end = j + term_len;
            if j > core_as || j_end < core_ae {
                return false;
            }
            let left_ok = if i <= bs && j <= as_ {
                before_chars[i..bs] == after_chars[j..as_]
            } else {
                let b_left = if i <= bs {
                    &before_chars[i..bs]
                } else {
                    &before_chars[bs..i]
                };
                let a_left = if j <= as_ {
                    &after_chars[j..as_]
                } else {
                    &after_chars[as_..j]
                };
                let skipped_b = if i > bs { &before_chars[bs..i] } else { &[] };
                let skipped_a = if j > as_ { &after_chars[as_..j] } else { &[] };
                skipped_b.iter().all(|&c| is_exterior_prose_sep(c))
                    && skipped_a.iter().all(|&c| is_exterior_prose_sep(c))
                    && (i > bs || j > as_ || b_left == a_left)
                    && (i >= bs || j >= as_ || before_chars[i..bs] == after_chars[j..as_])
                    && (if i < bs {
                        j < as_ && before_chars[i..bs] == after_chars[j..as_]
                    } else {
                        j >= as_
                    })
            };
            let right_ok = if i_end >= be && j_end >= ae {
                before_chars[be..i_end] == after_chars[ae..j_end]
            } else {
                let skipped_b = if i_end < be {
                    &before_chars[i_end..be]
                } else {
                    &[]
                };
                let skipped_a = if j_end < ae {
                    &after_chars[j_end..ae]
                } else {
                    &[]
                };
                skipped_b.iter().all(|&c| is_exterior_prose_sep(c))
                    && skipped_a.iter().all(|&c| is_exterior_prose_sep(c))
                    && (if i_end > be {
                        j_end > ae && before_chars[be..i_end] == after_chars[ae..j_end]
                    } else {
                        j_end <= ae
                    })
            };
            left_ok && right_ok
        })
    })
}

fn lexical(value: &str) -> bool {
    length(value) <= 60
        && value.split_whitespace().count() <= 5
        && !value.contains([
            '\n', '\r', '。', '，', ',', '；', ';', '！', '？', '!', '?', '：', ':',
        ])
        && value
            .chars()
            .filter(|ch| ('\u{4e00}'..='\u{9fff}').contains(ch))
            .count()
            <= 16
}
static NUMERIC: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(r"^[零〇一二两三四五六七八九十百千万亿\d年月日号点时分秒周星期礼拜上下午夜凌晨早晚:：./\-\s]+$").unwrap()
});

const FILLER_PHRASES: &[&str] = &[
    "嗯",
    "呃",
    "啊",
    "哦",
    "呢",
    "吧",
    "嘛",
    "那个",
    "就是",
    "就是说",
    "然后",
    "其实",
    "我觉得",
    "的话",
    "一下",
];

/// Cheap deterministic pre-filter executed before spending an LLM call on a
/// brand-new job (`job.result.is_none()`). Never run on recovered `applying`
/// jobs whose saved mutation metadata must be preserved.
pub fn prefilter(evidence: &Value, entries: &[Entry]) -> Option<Decision> {
    prefilter_indexed(evidence, &folded_index(entries))
}

pub(crate) fn prefilter_indexed(evidence: &Value, index: &FoldedIndex) -> Option<Decision> {
    let before = if string(evidence, "candidate_before_text").is_empty() {
        string(evidence, "baseline_text")
    } else {
        string(evidence, "candidate_before_text")
    };
    let after = if string(evidence, "candidate_after_text").is_empty() {
        string(evidence, "edited_text")
    } else {
        string(evidence, "candidate_after_text")
    };
    let (Some(bs), Some(be), Some(as_), Some(ae)) = (
        evidence["candidate_before_change_start"].as_u64(),
        evidence["candidate_before_change_end"].as_u64(),
        evidence["candidate_after_change_start"].as_u64(),
        evidence["candidate_after_change_end"].as_u64(),
    ) else {
        return None;
    };
    let (bs, be, as_, ae) = (bs as usize, be as usize, as_ as usize, ae as usize);
    let before_chars = chars(before);
    let after_chars = chars(after);
    if bs > be || be > before_chars.len() || as_ > ae || ae > after_chars.len() {
        return None;
    }
    let raw_removed: String = before_chars[bs..be].iter().collect();
    let raw_added: String = after_chars[as_..ae].iter().collect();
    // 1. Pure spoken filler deletion.
    if raw_added.trim().is_empty()
        && FILLER_PHRASES
            .iter()
            .any(|filler| raw_removed.trim() == *filler)
    {
        return Some(Decision::ignore("filler_removal"));
    }
    // Expand to surrounding identifier tokens before numeric or dictionary checks
    // so partial hunks like "八" -> "8" inside "K八s" -> "K8s" are evaluated in context.
    let (eb_s, eb_e) = expand_token_span(&before_chars, bs, be);
    let (ea_s, ea_e) = expand_token_span(&after_chars, as_, ae);
    let tok_before: String = before_chars[eb_s..eb_e].iter().collect();
    let tok_after: String = after_chars[ea_s..ea_e].iter().collect();
    let tb = tok_before.trim();
    let ta = tok_after.trim();
    if !tb.is_empty() && !ta.is_empty() {
        // 2. Pure numeric / date / time change.
        if NUMERIC.is_match(tb) && NUMERIC.is_match(ta) {
            return Some(Decision::ignore("numeric_or_date_change"));
        }
        // 3. Pure version / numeric identifier change (e.g. qwen3.5 -> qwen3.7)
        //    where both sides share the non-numeric stem and carry different numbers.
        let nb = numeric_components(tb);
        let na = numeric_components(ta);
        if !nb.is_empty() && !na.is_empty() && nb != na {
            let stem = |s: &str| {
                normalize_embedded_numerals(s)
                    .chars()
                    .filter(|ch| !ch.is_ascii_digit() && !is_identifier_sep(*ch))
                    .collect::<String>()
            };
            if fold(&stem(tb)) == fold(&stem(ta)) {
                return Some(Decision::ignore("numeric_identifier_change"));
            }
        }
        // 4. Exact mapping already exists in user's dictionary.
        let ftb = fold(tb);
        let fta = fold(ta);
        if index.aliases.contains(&(ftb, fta)) {
            return Some(Decision::ignore("already_in_dictionary"));
        }
    }
    None
}

pub(crate) struct FoldedIndex {
    targets: HashMap<String, String>,
    aliases: HashSet<(String, String)>,
}

pub(crate) fn folded_index(entries: &[Entry]) -> FoldedIndex {
    let mut targets = HashMap::new();
    let mut aliases = HashSet::new();
    for entry in entries {
        let canonical = fold(&entry.term);
        targets
            .entry(canonical.clone())
            .or_insert_with(|| canonical.clone());
        for alias in &entry.aliases {
            let alias = fold(alias);
            targets.insert(alias.clone(), canonical.clone());
            aliases.insert((alias, canonical.clone()));
        }
    }
    FoldedIndex { targets, aliases }
}

pub fn validate(decision: &Decision, evidence: &Value, entries: &[Entry]) -> Decision {
    validate_indexed(decision, evidence, &folded_index(entries))
}

pub(crate) fn validate_indexed(
    decision: &Decision,
    evidence: &Value,
    index: &FoldedIndex,
) -> Decision {
    if decision.action == "ignore" {
        return Decision::ignore(if decision.reason_code.is_empty() {
            "model_ignored"
        } else {
            &decision.reason_code
        });
    }
    let term = decision.term.trim();
    let mut seen = HashSet::new();
    let aliases: Vec<String> = decision
        .aliases
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty() && *s != term && seen.insert(fold(s)))
        .map(str::to_owned)
        .collect();
    let reject = |reason| Decision::ignore(reason);
    if term.is_empty() {
        return reject("empty_term");
    }
    if length(term) > 60 {
        return reject("term_too_long");
    }
    if aliases.is_empty() {
        return reject("empty_aliases");
    }
    if !term.chars().any(char::is_alphanumeric)
        || aliases
            .iter()
            .any(|a| !a.chars().any(char::is_alphanumeric))
    {
        return reject("non_lexical_mapping");
    }
    if term.contains(['\n', '\r', '。', '！', '？', '!', '?']) {
        return reject("sentence_sized_term");
    }
    let after = string(evidence, "candidate_after_text");
    let before = string(evidence, "candidate_before_text");
    if !after.is_empty()
        && !overlap(
            term,
            after,
            evidence["candidate_after_change_start"].as_u64(),
            evidence["candidate_after_change_end"].as_u64(),
        )
    {
        return reject("term_not_in_candidate");
    }
    if !string(evidence, "edited_text").contains(term) {
        return reject("term_not_in_edited_text");
    }
    if !before.is_empty()
        && aliases.iter().any(|a| {
            !overlap(
                a,
                before,
                evidence["candidate_before_change_start"].as_u64(),
                evidence["candidate_before_change_end"].as_u64(),
            )
        })
    {
        return reject("alias_not_in_candidate");
    }
    if aliases.iter().any(|a| {
        !string(evidence, "pasted_text").contains(a) && !string(evidence, "raw_text").contains(a)
    }) {
        return reject("alias_not_in_pasted_text");
    }
    if NUMERIC.is_match(term) && aliases.iter().all(|a| NUMERIC.is_match(a)) {
        return reject("numeric_or_date_change");
    }
    let term_nums = numeric_components(term);
    if aliases.iter().any(|a| numeric_components(a) != term_nums) {
        return reject("numeric_identifier_change");
    }
    if !lexical(term) || aliases.iter().any(|a| !lexical(a)) {
        return reject("non_lexical_phrase");
    }
    if aliases.iter().any(|a| length(a) < 2) {
        return reject("alias_too_broad");
    }
    if aliases.iter().any(|a| !explains(term, a, evidence)) {
        return reject("mapping_does_not_explain_edit");
    }
    if !["proper_name", "technical_term", "abbreviation"].contains(&decision.term_type.as_str()) {
        return reject("not_a_reusable_term");
    }
    let canonical = fold(term);
    if std::iter::once(term)
        .chain(aliases.iter().map(String::as_str))
        .any(|s| {
            index
                .targets
                .get(&fold(s))
                .is_some_and(|target| target != &canonical)
        })
    {
        return reject("dictionary_conflict");
    }
    Decision {
        term: term.into(),
        aliases,
        reason_code: if decision.reason_code.is_empty() {
            "model_classification".into()
        } else {
            decision.reason_code.clone()
        },
        ..decision.clone()
    }
}

pub fn related_dictionary_terms(evidence: &Value, entries: &[Entry], limit: usize) -> Vec<String> {
    if entries.is_empty() || limit == 0 {
        return vec![];
    }
    let before_context = string(evidence, "candidate_before_text");
    let after_context = string(evidence, "candidate_after_text");
    let before_full = string(evidence, "baseline_text");
    let after_full = string(evidence, "edited_text");
    let fallback_start = if before_context.is_empty() || after_context.is_empty() {
        before_full
            .chars()
            .zip(after_full.chars())
            .take_while(|(a, b)| a == b)
            .count()
            .saturating_sub(16)
    } else {
        0
    };
    let context = |candidate: &str, full: &str| {
        let (text, start) = if candidate.is_empty() {
            (full, fallback_start)
        } else {
            (candidate, 0)
        };
        fold(&text.chars().skip(start).take(60).collect::<String>())
    };
    let before = context(before_context, before_full);
    let after = context(after_context, after_full);
    let grams = [&before, &after]
        .into_iter()
        .flat_map(|text| text.chars().zip(text.chars().skip(1)))
        .collect::<HashSet<_>>();
    let mut scored: Vec<(usize, String)> = Vec::new();
    for entry in entries {
        let term_f = fold(&entry.term);
        if term_f.is_empty() {
            continue;
        }
        let mut score = 0usize;
        if after.contains(&term_f) || before.contains(&term_f) {
            score += 10;
        }
        if entry
            .aliases
            .iter()
            .any(|alias| !alias.is_empty() && before.contains(&fold(alias)))
        {
            score += 8;
        }
        if score == 0 {
            score = term_f
                .chars()
                .zip(term_f.chars().skip(1))
                .filter(|gram| grams.contains(gram))
                .take(5)
                .count();
        }
        if score > 0 {
            scored.push((score, entry.term.clone()));
        }
    }
    scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    scored
        .into_iter()
        .take(limit)
        .map(|(_, term)| term)
        .collect()
}

pub fn related_dictionary_terms_with_embeddings(
    evidence: &Value,
    entries: &[Entry],
    embeddings: Option<&crate::embedding::EmbeddingIndex>,
    limit: usize,
) -> Vec<String> {
    if entries.is_empty() || limit == 0 {
        return vec![];
    }
    let before = if string(evidence, "candidate_before_text").is_empty() {
        string(evidence, "baseline_text")
    } else {
        string(evidence, "candidate_before_text")
    };
    let after = if string(evidence, "candidate_after_text").is_empty() {
        string(evidence, "edited_text")
    } else {
        string(evidence, "candidate_after_text")
    };
    let query = format!("{before} {after}");
    if let Some(idx) = embeddings
        && let Some(order) =
            crate::dictionary::rank_entry_indices_by_embedding(entries, &query, idx)
    {
        return order
            .into_iter()
            .take(limit)
            .map(|i| entries[i].term.clone())
            .collect();
    }
    related_dictionary_terms(evidence, entries, limit)
}

pub fn classification_payload(evidence: &Value, entries: &[Entry]) -> Value {
    classification_payload_with_embeddings(evidence, entries, None)
}

pub fn classification_payload_with_embeddings(
    evidence: &Value,
    entries: &[Entry],
    embeddings: Option<&crate::embedding::EmbeddingIndex>,
) -> Value {
    let before = if string(evidence, "candidate_before_text").is_empty() {
        string(evidence, "baseline_text")
    } else {
        string(evidence, "candidate_before_text")
    };
    let after = if string(evidence, "candidate_after_text").is_empty() {
        string(evidence, "edited_text")
    } else {
        string(evidence, "candidate_after_text")
    };
    let (changed_before, changed_after) = if let (Some(bs), Some(be), Some(as_), Some(ae)) = (
        evidence["candidate_before_change_start"].as_u64(),
        evidence["candidate_before_change_end"].as_u64(),
        evidence["candidate_after_change_start"].as_u64(),
        evidence["candidate_after_change_end"].as_u64(),
    ) {
        (
            slice(before, bs as usize, be as usize),
            slice(after, as_ as usize, ae as usize),
        )
    } else {
        (before.to_owned(), after.to_owned())
    };
    let related = related_dictionary_terms_with_embeddings(evidence, entries, embeddings, 8);
    json!({
        "changed_before": changed_before,
        "changed_after": changed_after,
        "candidate_before_text": before,
        "candidate_after_text": after,
        "baseline_text": string(evidence, "baseline_text"),
        "edited_text": string(evidence, "edited_text"),
        "raw_asr_text": string(evidence, "raw_text"),
        "app_name": string(evidence, "app_name"),
        "related_dictionary_terms": related,
    })
}

impl Provider {
    pub async fn classify_correction(
        &self,
        evidence: &Value,
        cancel: &CancellationToken,
    ) -> Result<Decision> {
        let user_payload = classification_payload(evidence, &self.entries);
        let request = json!({
            "model": LEARNING_MODEL,
            "messages": [
                {"role": "system", "content": CONTRACT["learning_prompt"]},
                {"role": "user", "content": serde_json::to_string(&user_payload)?}
            ],
            "temperature": 0,
            "max_tokens": 256,
            "stream": false,
            "response_format": {"type": "json_object"},
            "enable_thinking": false
        });
        let response = tokio::time::timeout(
            Duration::from_secs(30),
            self.request_json(
                "/compatible-mode/v1/chat/completions",
                request,
                false,
                true,
                cancel,
                None,
            ),
        )
        .await
        .context("dictionary learning request timed out")??;
        parse_model_response(&response.text)
    }
}
