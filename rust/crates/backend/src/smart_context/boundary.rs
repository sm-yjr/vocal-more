// SPDX-License-Identifier: GPL-3.0-only
use super::types::{BoundaryPlan, RangeQuality};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeliveryAdjustment {
    pub text: String,
    pub adjusted: bool,
    pub reason: Option<&'static str>,
}

fn echo_free<'a>(text: &'a str, before: &str) -> &'a str {
    for (i, _) in before.char_indices() {
        let suffix = &before[i..];
        if suffix.chars().take(4).count() < 4 {
            break;
        }
        let left_char = before[..i].chars().next_back();
        if suffix.starts_with(|c: char| c.is_ascii_alphanumeric())
            && left_char.is_some_and(|c| c.is_ascii_alphanumeric())
        {
            continue;
        }
        if let Some(rest) = text.strip_prefix(suffix)
            && suffix.trim().chars().count() >= 4
            && rest.chars().any(char::is_alphanumeric)
            && !(suffix.ends_with(|c: char| c.is_ascii_alphanumeric())
                && rest.starts_with(|c: char| c.is_ascii_alphanumeric()))
        {
            return rest;
        }
    }
    text
}

fn needs_space(left: &str, right: &str) -> bool {
    let plain = |word: &str| {
        word.chars()
            .all(|c| c.is_ascii_alphabetic() || matches!(c, ',' | '!' | '?' | ';' | '"' | '\''))
    };
    left.ends_with(|c: char| c.is_ascii_alphabetic())
        && right.starts_with(|c: char| c.is_ascii_alphabetic())
        && left.split_whitespace().next_back().is_some_and(plain)
        && right.split_whitespace().next().is_some_and(plain)
}

pub fn adapt_delivery(text: &str, plan: &BoundaryPlan) -> DeliveryAdjustment {
    let unchanged = || DeliveryAdjustment {
        text: text.into(),
        adjusted: false,
        reason: None,
    };
    if !plan.enabled || plan.range_quality != RangeQuality::Exact || text.trim().is_empty() {
        return unchanged();
    }
    let before = &plan.before_cursor;
    let after = &plan.after_cursor;
    let mut result = text;
    let mut reason = "spacing";
    if !plan.code {
        result = echo_free(result, before);
        if result != text {
            reason = "echo";
        }
        if let Some(marker) = &plan.list_marker
            && !marker.is_empty()
            && let Some(rest) = result.trim_start_matches([' ', '\t']).strip_prefix(marker)
        {
            result = rest;
            reason = "list_marker";
        }
    }
    if before.ends_with(char::is_whitespace) {
        result = result.trim_start_matches(' ');
    }
    if after.starts_with(char::is_whitespace) {
        result = result.trim_end_matches(' ');
    }
    if let Some(mark @ ('。' | '.' | '，' | ',' | '！' | '!' | '？' | '?')) = after.chars().next()
        && let Some(rest) = result.trim_end_matches(' ').strip_suffix(mark)
    {
        result = rest;
        reason = "punctuation";
    }
    if result.trim().is_empty() {
        return unchanged();
    }
    let mut output = if plan.single_line_search && result.contains(['\r', '\n']) {
        reason = "single_line";
        result
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .collect::<Vec<_>>()
            .join(" ")
            .replace('\r', " ")
    } else {
        result.to_owned()
    };
    if !plan.code {
        if needs_space(before, &output) {
            output.insert(0, ' ');
        }
        if needs_space(&output, after) {
            output.push(' ');
        }
    }
    let adjusted = output != text;
    DeliveryAdjustment {
        text: output,
        adjusted,
        reason: adjusted.then_some(reason),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::smart_context::snapshot::list_marker;
    fn plan(left: &str, right: &str) -> BoundaryPlan {
        BoundaryPlan {
            enabled: true,
            range_quality: RangeQuality::Exact,
            before_cursor: left.into(),
            after_cursor: right.into(),
            list_marker: list_marker(left).map(str::to_owned),
            ..Default::default()
        }
    }
    #[test]
    fn exact_only() {
        let mut p = plan("foo", "bar");
        for quality in [RangeQuality::Inferred, RangeQuality::NonText] {
            p.range_quality = quality;
            assert!(!adapt_delivery("hello", &p).adjusted);
        }
        p.range_quality = RangeQuality::Exact;
        p.enabled = false;
        assert!(!adapt_delivery("hello", &p).adjusted);
    }
    #[test]
    fn conservative_spacing_and_deduplication() {
        for (l, r, input, expected) in [
            ("hello", "world", "new", " new "),
            ("a ", " b", " new ", "new"),
            ("https://example.com/path", "", "name", "name"),
            ("/Users/me", "", "name", "name"),
            ("foo_bar", "", "x", "x"),
            ("", "。", "结束。", "结束"),
            ("1. ", "", "1. 新条目", "新条目"),
            ("  - ", "", "- 新项", "新项"),
            ("* ", "", "- 内容", "- 内容"),
            ("第一句。已经完成", "", "已经完成，下一步", "，下一步"),
            ("已经完成", "", "已经完成", "已经完成"),
            ("pineapple ", "", "apple pie", "apple pie"),
            ("pineapple", "", "apple pie", " apple pie"),
            ("你好呀", "", "你好呀继续", "你好呀继续"),
            ("", "！", "！", "！"),
            ("", "?", "what?", "what"),
        ] {
            assert_eq!(
                adapt_delivery(input, &plan(l, r)).text,
                expected,
                "{l}|{input}|{r}"
            );
        }
        let mut p = plan("", "");
        p.single_line_search = true;
        assert_eq!(
            adapt_delivery("one\r\n  two\nthree", &p).text,
            "one two three"
        );
    }
}
