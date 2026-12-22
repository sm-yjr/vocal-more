// SPDX-License-Identifier: GPL-3.0-only
use super::{privacy, types::*};
use crate::context::{
    CursorContext, MAX_AFTER_CURSOR_CHARS, MAX_BEFORE_CURSOR_CHARS, MAX_SELECTED_CHARS,
    MAX_VISIBLE_TEXT_CHARS, MAX_WINDOW_TITLE_CHARS,
};
use serde_json::Value;

pub(super) fn head(s: &str, limit: usize) -> &str {
    &s[..s.char_indices().nth(limit).map_or(s.len(), |(i, _)| i)]
}
pub(super) fn tail(s: &str, limit: usize) -> &str {
    &s[s.char_indices()
        .rev()
        .nth(limit)
        .map_or(0, |(i, c)| i + c.len_utf8())..]
}

pub(super) fn list_marker(line: &str) -> Option<&str> {
    let line = line.trim_start_matches([' ', '\t']);
    let (marker, _) = line.split_once(' ')?;
    let numbered = marker
        .strip_suffix(['.', ')'])
        .is_some_and(|n| (1..=9).contains(&n.len()) && n.bytes().all(|b| b.is_ascii_digit()));
    (matches!(marker, "-" | "*" | "+") || numbered).then(|| &line[..marker.len() + 1])
}

pub fn parse_snapshot(s: &Value, excluded: &[String]) -> Option<CursorSnapshot> {
    if !s.is_object() || privacy::snapshot_is_excluded(s, excluded) {
        return None;
    }
    let field = |key: &str| s[key].as_str().unwrap_or_default();
    let length = s["selection_length"].as_u64().unwrap_or(0) as usize;
    let split = ["before_cursor", "after_cursor", "selected_text"]
        .iter()
        .any(|k| s[*k].is_string());
    let parts = if split {
        [
            field("before_cursor"),
            field("selected_text"),
            field("after_cursor"),
        ]
    } else {
        let full = field("value");
        let before = head(
            full,
            s["selection_start"].as_u64().unwrap_or(u64::MAX) as usize,
        );
        let selected = head(&full[before.len()..], length);
        [before, selected, &full[before.len() + selected.len()..]]
    };
    let has_text = split || s["value"].is_string();
    let selection_length = length.max(parts[1].chars().count());
    let at_document_start = s["at_document_start"]
        .as_bool()
        .unwrap_or(has_text && parts[0].is_empty());
    let at_document_end = s["at_document_end"]
        .as_bool()
        .unwrap_or(has_text && parts[2].is_empty());
    let ([before, selected, after], mut redacted_count) = privacy::redact_parts(parts);
    let mut clean = |raw: &str, limit| {
        let (text, n) = privacy::redact(raw);
        redacted_count += n;
        head(&text, limit).to_owned()
    };
    let cursor = CursorContext {
        app_name: clean(field("app_name").trim(), 80),
        app_bundle_id: s["app_bundle_id"]
            .as_str()
            .unwrap_or(field("bundle_id"))
            .trim()
            .into(),
        window_title: clean(field("window_title"), MAX_WINDOW_TITLE_CHARS),
        document_path: crate::context::sanitize_document_path(field("document_path")),
        page_url: crate::context::sanitize_page_url(field("page_url")),
        before_cursor: tail(&before, MAX_BEFORE_CURSOR_CHARS).into(),
        selected_text: head(&selected, MAX_SELECTED_CHARS).into(),
        after_cursor: head(&after, MAX_AFTER_CURSOR_CHARS).into(),
        visible_text: clean(field("visible_text").trim(), MAX_VISIBLE_TEXT_CHARS),
    };
    let mut lines = cursor.before_cursor.rsplit('\n');
    let prefix = lines.next().unwrap_or_default();
    let previous = lines.next().unwrap_or_default().trim_end_matches('\r');
    let suffix = cursor
        .after_cursor
        .split(['\r', '\n'])
        .next()
        .unwrap_or_default();
    let left = cursor.before_cursor.chars().next_back();
    let right = cursor.after_cursor.chars().next();
    let boundary = BoundaryFeatures {
        left,
        right,
        left_whitespace: left.is_some_and(char::is_whitespace),
        right_whitespace: right.is_some_and(char::is_whitespace),
        start_of_line: at_document_start || matches!(left, Some('\r' | '\n')),
        end_of_line: at_document_end || matches!(right, Some('\r' | '\n')),
        in_code_span: prefix.matches('`').count() % 2 == 1,
        list_marker: list_marker(prefix).map(str::to_owned),
    };
    Some(CursorSnapshot {
        field_role: s["field_role"].as_str().unwrap_or(field("role")).into(),
        field_subrole: s["field_subrole"]
            .as_str()
            .unwrap_or(field("subrole"))
            .into(),
        field_kind: field("field_kind").into(),
        placeholder_kind: field("placeholder_kind").into(),
        has_selection: selection_length > 0 || s["has_selection"] == true,
        selection_length,
        at_document_start,
        at_document_end,
        single_line: s["single_line"] == true,
        range_quality: match field("range_quality") {
            "exact" => RangeQuality::Exact,
            "non_text" => RangeQuality::NonText,
            _ => RangeQuality::Inferred,
        },
        capture_elapsed_ms: s["capture_elapsed_ms"].as_f64().unwrap_or_default() as u64,
        line_prefix: prefix.into(),
        line_suffix: suffix.into(),
        previous_line: previous.into(),
        indentation: prefix
            .chars()
            .take_while(|c| matches!(c, ' ' | '\t'))
            .collect(),
        boundary,
        cursor,
        redacted_count,
    })
}

/// Project an already-redacted `CursorSnapshot` into a bounded JSON payload suitable for
/// internal session updates without re-exposing raw platform snapshots.
pub fn sanitized_snapshot_json(snapshot: &CursorSnapshot) -> Value {
    let c = &snapshot.cursor;
    serde_json::json!({
        "is_secure": false,
        "excluded": false,
        "app_bundle_id": c.app_bundle_id,
        "app_name": c.app_name,
        "window_title": c.window_title,
        "document_path": c.document_path,
        "page_url": c.page_url,
        "before_cursor": c.before_cursor,
        "after_cursor": c.after_cursor,
        "selected_text": c.selected_text,
        "visible_text": c.visible_text,
        "field_role": snapshot.field_role,
        "field_subrole": snapshot.field_subrole,
        "field_kind": snapshot.field_kind,
        "placeholder_kind": snapshot.placeholder_kind,
        "has_selection": snapshot.has_selection,
        "selection_length": snapshot.selection_length,
        "at_document_start": snapshot.at_document_start,
        "at_document_end": snapshot.at_document_end,
        "single_line": snapshot.single_line,
        "range_quality": snapshot.range_quality,
        "capture_elapsed_ms": snapshot.capture_elapsed_ms,
    })
}

pub fn parse_cursor_context(s: &Value, excluded: &[String]) -> Option<CursorContext> {
    let mut cursor = parse_snapshot(s, excluded)?.cursor;
    for field in [
        &mut cursor.window_title,
        &mut cursor.before_cursor,
        &mut cursor.after_cursor,
        &mut cursor.selected_text,
        &mut cursor.visible_text,
    ] {
        *field = field.split_whitespace().collect::<Vec<_>>().join(" ");
    }
    (!cursor.is_empty()).then_some(cursor)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn keeps_indent_lines_and_edges() {
        let s = json!({"before_cursor":"前一行\r\n \t1. `foo ","after_cursor":" bar`\nend","field_role":"AXTextArea","range_quality":"exact","capture_elapsed_ms":8,"has_selection":true,"selection_length":10,"at_document_end":false});
        let v = parse_snapshot(&s, &[]).unwrap();
        assert_eq!(v.indentation, " \t");
        assert_eq!(v.previous_line, "前一行");
        assert_eq!(v.line_prefix, " \t1. `foo ");
        assert_eq!(v.line_suffix, " bar`");
        assert_eq!(v.boundary.list_marker.as_deref(), Some("1. "));
        assert!(
            v.boundary.in_code_span
                && v.boundary.left_whitespace
                && v.boundary.right_whitespace
                && v.has_selection
        );
        assert_eq!(v.range_quality, RangeQuality::Exact);
        assert_eq!(v.capture_elapsed_ms, 8);
        assert_eq!(
            parse_cursor_context(&s, &[]).unwrap().before_cursor,
            "前一行 1. `foo"
        );
    }

    #[test]
    fn legacy_unicode_range_and_limits() {
        let v = parse_snapshot(
            &json!({"value":"你🦀好","selection_start":1,"selection_length":1}),
            &[],
        )
        .unwrap();
        assert_eq!(v.cursor.selected_text, "🦀");
        assert_eq!(v.boundary.left, Some('你'));
        assert_eq!(v.boundary.right, Some('好'));
        assert_eq!(v.range_quality, RangeQuality::Inferred);
        let v=parse_snapshot(&json!({"before_cursor":"字".repeat(500),"after_cursor":"🦀".repeat(300),"selected_text":"中".repeat(500)}),&[]).unwrap();
        assert_eq!(v.cursor.before_cursor.chars().count(), 200);
        assert_eq!(v.cursor.after_cursor.chars().count(), 100);
        assert_eq!(v.cursor.selected_text.chars().count(), 200);
    }

    #[test]
    fn visible_text_is_redacted_bounded_and_included_in_semantic_query() {
        let raw = json!({
            "app_name": "T3 Code",
            "visible_text": format!(
                "第一行 ScreenContextCache\n第二行 ghp_SecretToken999\n{}",
                "字".repeat(3000)
            )
        });
        let snap = parse_snapshot(&raw, &[]).unwrap();
        assert_eq!(snap.redacted_count, 1);
        assert_eq!(
            snap.cursor.visible_text.chars().count(),
            MAX_VISIBLE_TEXT_CHARS
        );
        assert!(snap.cursor.visible_text.contains('\n'));
        assert!(snap.cursor.visible_text.contains("ScreenContextCache"));
        assert!(!snap.cursor.visible_text.contains("SecretToken999"));
        assert!(!snap.cursor.is_empty());

        let sanitized = sanitized_snapshot_json(&snap);
        assert_eq!(sanitized["visible_text"], snap.cursor.visible_text);

        let parsed = parse_cursor_context(&raw, &[]).unwrap();
        assert!(!parsed.visible_text.contains('\n'));
        let query = parsed.semantic_query();
        assert!(query.contains("T3 Code"));
        assert!(query.contains("ScreenContextCache"));
        assert!(!query.contains("SecretToken999"));
        // Bounded snippet (app_name + up to 240 chars of visible_text)
        assert!(query.chars().count() < 300);
    }
}
