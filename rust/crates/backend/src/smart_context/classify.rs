// SPDX-License-Identifier: GPL-3.0-only
use super::types::*;

pub fn classify(s: &CursorSnapshot) -> Domain {
    use Domain::*;
    if [
        &s.field_role,
        &s.field_subrole,
        &s.field_kind,
        &s.placeholder_kind,
    ]
    .iter()
    .any(|v| v.to_ascii_lowercase().contains("search") || v.contains("搜索"))
    {
        return Search;
    }
    let app = format!("{} {}", s.cursor.app_bundle_id, s.cursor.app_name).to_ascii_lowercase();
    let has = |names: &[&str]| names.iter().any(|n| app.contains(n));
    if has(&["terminal", "iterm", "warp", "alacritty", "ghostty", "终端"]) {
        return Terminal;
    }
    let line = s.line_prefix.trim_start();
    if [
        "fn ",
        "pub fn ",
        "let ",
        "const ",
        "function ",
        "async fn ",
        "impl ",
        "interface ",
        "import ",
        "export ",
        "struct ",
        "def ",
    ]
    .iter()
    .any(|prefix| line.starts_with(prefix))
        || line.contains("=>")
        || line.contains("::") && line.contains('(')
        || line.starts_with("///")
        || line.starts_with("// ")
    {
        return Code;
    }
    if s.cursor.window_title.to_ascii_lowercase().contains(".md")
        || line.starts_with("# ")
        || line.starts_with("## ")
        || s.boundary.list_marker.is_some()
    {
        return Document;
    }
    if has(&[
        "vscode",
        "visual studio code",
        "cursor",
        "todesktop.230313mzl4w4u92",
        "xcode",
        "jetbrains",
        "zed.dev",
        "dev.zed",
        "sublime",
        "t3code",
        "t3 code",
        "t3tools",
        "antigravity",
        "claude",
        "codex",
    ]) {
        Code
    } else if has(&[
        "wechat", "weixin", "微信", "slack", "discord", "messages", "ichat", "telegram", "teams",
        "feishu", "lark",
    ]) {
        Chat
    } else if has(&["mail", "outlook", "sparkdesktop", "邮件"]) {
        Email
    } else if has(&["notes", "obsidian", "bear.app", "备忘录"]) {
        Notes
    } else if has(&["pages", "word", "textedit", "typora", "notion", "文稿"]) {
        Document
    } else if has(&[
        "safari",
        "firefox",
        "chrome",
        "chromium",
        "edge",
        "browser",
        "thebrowser",
        "arc.app",
    ]) {
        Browser
    } else {
        General
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::smart_context::snapshot::parse_snapshot;
    use serde_json::json;

    #[test]
    fn local_signals_override_app_priors() {
        for (v, d) in [
            (
                json!({"app_name":"Cursor","window_title":"README.md — 项目","before_cursor":"中文说明"}),
                Domain::Document,
            ),
            (
                json!({"app_name":"Safari","before_cursor":"fn main() {"}),
                Domain::Code,
            ),
            (
                json!({"app_name":"Chrome","before_cursor":"const f = () =>"}),
                Domain::Code,
            ),
            (
                json!({"field_subrole":"AXSearchField","app_name":"VSCode"}),
                Domain::Search,
            ),
            (
                json!({"placeholder_kind":"search","app_name":"Mail"}),
                Domain::Search,
            ),
            (json!({"bundle_id":"com.apple.Terminal"}), Domain::Terminal),
            (
                json!({"bundle_id":"com.apple.MobileSMS","app_name":"Messages"}),
                Domain::Chat,
            ),
            (json!({"app_name":"Mail"}), Domain::Email),
            (json!({"app_name":"Notes"}), Domain::Notes),
            (json!({"app_name":"Safari"}), Domain::Browser),
            (json!({"app_name":"Finder"}), Domain::General),
            (
                json!({"bundle_id":"dev.t3tools.t3code","app_name":"T3 Code"}),
                Domain::Code,
            ),
            (json!({"app_name":"Antigravity"}), Domain::Code),
            (json!({"app_name":"Claude"}), Domain::Code),
            (json!({"app_name":"Codex"}), Domain::Code),
        ] {
            assert_eq!(classify(&parse_snapshot(&v, &[]).unwrap()), d);
        }
    }
}
