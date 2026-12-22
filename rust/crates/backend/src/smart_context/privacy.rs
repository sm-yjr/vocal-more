// SPDX-License-Identifier: GPL-3.0-only
use crate::context::CursorContext;
use regex::Regex;
use serde_json::Value;
use std::sync::LazyLock;

pub fn bundle_id_is_excluded(bundle: &str, excluded: &[String]) -> bool {
    !bundle.trim().is_empty()
        && excluded
            .iter()
            .any(|id| id.trim().eq_ignore_ascii_case(bundle.trim()))
}

pub fn snapshot_is_excluded(snapshot: &Value, excluded: &[String]) -> bool {
    snapshot["is_secure"] == true
        || snapshot["excluded"] == true
        || ["app_bundle_id", "bundle_id"].iter().any(|key| {
            snapshot[*key]
                .as_str()
                .is_some_and(|id| bundle_id_is_excluded(id, excluded))
        })
        || [
            "field_role",
            "field_subrole",
            "role",
            "subrole",
            "field_kind",
        ]
        .iter()
        .any(|key| {
            matches!(
                snapshot[*key].as_str(),
                Some("AXSecureTextField" | "AXPasswordField" | "password" | "secure")
            )
        })
}

// No letters or digits in a mask: tokenization cannot turn it into a hotword.
pub const MASK: &str = "•••";
static SENSITIVE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
    r"(?-u:\b)(?i-u:sk-|gh[po]_|AKIA)[a-zA-Z0-9_+/-]{4,}={0,2}",
    r"|(?i-u:bearer)[ \t]+[a-zA-Z0-9._~+/-]+=*",
    r"|eyJ[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+\.[A-Za-z0-9_-]*",
    r"|-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----[\s\S]*?(?:-----END [A-Z0-9 ]*PRIVATE KEY-----|\z)",
    r#"|(?i-u:(?:password|passwd|secret|token|api[_-]?key|access_token|refresh_token|client_secret|[?&](?:key|auth|code|signature|sig|pwd)))["']?[ \t]*[=:][ \t]*(?:"[^"\r\n]*"|'[^'\r\n]*'|[^\s&#,;，。；]+)"#,
    r"|[A-Za-z0-9._%+-]+@[A-Za-z0-9.-]+\.[A-Za-z]{2,}",
    r"|[0-9]{10,}|/Users/[^/\r\n]+/",
)).unwrap()
});

pub(super) fn warm_up() {
    LazyLock::force(&SENSITIVE);
}

pub fn redact(text: &str) -> (String, usize) {
    let mut count = 0;
    let result = SENSITIVE.replace_all(text, |m: &regex::Captures<'_>| {
        count += 1;
        if m[0].starts_with("/Users/") {
            "/Users/•••/"
        } else {
            MASK
        }
    });
    (result.into_owned(), count)
}

pub(super) fn redact_cursor(c: &CursorContext) -> CursorContext {
    let ([before_cursor, selected_text, after_cursor], _) =
        redact_parts([&c.before_cursor, &c.selected_text, &c.after_cursor]);
    CursorContext {
        app_name: redact(&c.app_name).0,
        app_bundle_id: c.app_bundle_id.clone(),
        window_title: redact(&c.window_title).0,
        document_path: redact(&c.document_path).0,
        page_url: redact(&c.page_url).0,
        before_cursor,
        selected_text,
        after_cursor,
        visible_text: redact(&c.visible_text).0,
    }
}

pub(crate) fn safe_term(text: &str) -> bool {
    !text.contains(MASK) && !text.contains("[REDACTED]") && !SENSITIVE.is_match(text)
}

// Match across the caret and both selection edges before clipping individual parts.
// A credential split across fields must never leave a visible suffix.
pub(super) fn redact_parts(parts: [&str; 3]) -> ([String; 3], usize) {
    let joined = parts.concat();
    let mut result = [String::new(), String::new(), String::new()];
    let mut matches = SENSITIVE.find_iter(&joined).peekable();
    let mut start = 0;
    let mut count = 0;
    for (part, out) in parts.into_iter().zip(&mut result) {
        let end = start + part.len();
        while let Some(m) = matches.peek().filter(|m| m.start() < end) {
            if m.start() >= start {
                out.push_str(&joined[start..m.start()]);
                count += 1;
            }
            if start < end {
                out.push_str(
                    if m.as_str().starts_with("/Users/") && m.start() >= start && m.end() <= end {
                        "/Users/•••/"
                    } else {
                        MASK
                    },
                );
            }
            start = m.end().min(end);
            if m.end() > end {
                break;
            }
            matches.next();
        }
        out.push_str(&joined[start..end]);
        start = end;
    }
    (result, count)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn blocks_secure_and_excluded_aliases() {
        for s in [
            json!({"field_subrole":"AXPasswordField"}),
            json!({"is_secure":true}),
            json!({"excluded":true}),
            json!({"bundle_id":"com.private"}),
        ] {
            assert!(snapshot_is_excluded(&s, &[" COM.Private ".into()]));
        }
        assert!(!snapshot_is_excluded(
            &json!({"field_role":"AXTextArea"}),
            &[]
        ));
    }

    #[test]
    fn redacts_credentials_and_pii_locally() {
        for secret in [
            "sk-test1234",
            "ghp_abc123",
            "gho_abc123",
            "AKIA123456789EXAMPLE",
            "Bearer ab.cd.X-y",
            "eyJabc.abc.xyz",
            "password=\"a b\"",
            "secret='xyz'",
            "api_key=hello",
            "token=123",
            "user+id@example.com",
            "1234567890",
            "-----BEGIN RSA PRIVATE KEY-----\nabc\n-----END RSA PRIVATE KEY-----",
        ] {
            assert_eq!(
                redact(&format!("a {secret} b")),
                (format!("a {MASK} b"), 1),
                "{secret}"
            );
        }
        assert_eq!(
            redact("https://host/?access_token=x&ok=yes /Users/amy/project"),
            ("https://host/?•••&ok=yes /Users/•••/project".into(), 2)
        );
        assert_eq!(redact("123456789"), ("123456789".into(), 0));
        assert!(!safe_term("foo•••"));
    }

    #[test]
    fn split_credentials_count_once() {
        let (parts, n) = redact_parts(["x sk-123", "abc", "zzz y"]);
        assert_eq!(n, 1);
        assert_eq!(parts, ["x •••", "•••", "••• y"]);
        assert_eq!(redact_parts(["token=", "", "secret"]).0, ["•••", "", "•••"]);
    }
}
