// SPDX-License-Identifier: GPL-3.0-only
//! Reusable Apple System Settings × Raycast primitives built on GPUI Kit 0.9.1
//! and Vocal More's Geist theme tokens.
use gpui_kit::assets::IconName;
use gpui_kit::component::{
    ActiveTheme, Icon, Sizable,
    button::{Button, ButtonVariants},
    h_flex, v_flex,
};
use gpui_kit::prelude::FluentBuilder;
use gpui_kit::*;

use serde_json::Value;

/// Elevated Apple System Settings inset grouped card floating on the gray canvas.
pub fn card(cx: &App) -> Div {
    let dark = cx.theme().mode.is_dark();
    v_flex()
        .gap_3()
        .p_4()
        .w_full()
        .min_w_0()
        .bg(cx.theme().group_box)
        .border_1()
        .border_color(cx.theme().border.opacity(if dark { 0.75 } else { 0.65 }))
        .rounded(px(12.))
        .when(!dark, |el| el.shadow_xs())
}

/// Heading above a grouped settings card.
pub fn section_heading(title: impl Into<SharedString>, cx: &App) -> Div {
    div()
        .ml_1p5()
        .text_size(px(13.))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(cx.theme().muted_foreground)
        .child(title.into())
}

pub fn row_divider(cx: &App) -> Div {
    div()
        .w_full()
        .h(px(1.))
        .flex_shrink_0()
        .bg(cx.theme().border.opacity(0.65))
}

/// A clean tabular summary inset into a settings card without harsh box-in-box borders.
pub fn summary_strip<const N: usize>(items: [(&str, String); N], large: bool, cx: &App) -> Div {
    h_flex()
        .w_full()
        .items_stretch()
        .px_2()
        .py_3()
        .rounded(px(9.))
        .bg(cx.theme().muted.opacity(0.55))
        .children(
            items
                .into_iter()
                .enumerate()
                .map(|(index, (label, value))| {
                    v_flex()
                        .flex_1()
                        .min_w_0()
                        .px_3()
                        .gap_1()
                        .when(index > 0, |cell| {
                            cell.border_l_1()
                                .border_color(cx.theme().border.opacity(0.75))
                        })
                        .child(
                            div()
                                .text_size(px(11.5))
                                .whitespace_normal()
                                .text_color(cx.theme().muted_foreground)
                                .child(SharedString::from(label.to_owned())),
                        )
                        .child(
                            div()
                                .text_size(px(if large { 22. } else { 13.5 }))
                                .whitespace_normal()
                                .font_weight(FontWeight::SEMIBOLD)
                                .child(value),
                        )
                }),
        )
}

/// Elevated card with a header title and optional muted subtitle.
pub fn titled_card(
    title: impl Into<SharedString>,
    subtitle: Option<impl Into<SharedString>>,
    cx: &App,
) -> Div {
    let mut header = v_flex().gap_0p5().child(
        div()
            .text_sm()
            .font_weight(FontWeight::SEMIBOLD)
            .child(title.into()),
    );
    if let Some(subtitle) = subtitle {
        header = header.child(
            div()
                .text_xs()
                .whitespace_normal()
                .text_color(cx.theme().muted_foreground)
                .child(subtitle.into()),
        );
    }
    card(cx).child(header)
}

/// Subtle badge pill for semantic status, model capabilities, or counts.
#[derive(Clone, Copy)]
pub enum Tone {
    Neutral,
    Primary,
    Success,
    Warning,
    Danger,
}

pub fn badge(label: impl Into<SharedString>, tone: Tone, cx: &App) -> Div {
    let (bg, fg, border) = match tone {
        Tone::Neutral => (
            cx.theme().secondary,
            cx.theme().muted_foreground,
            cx.theme().border,
        ),
        Tone::Primary => (
            cx.theme().primary.opacity(0.12),
            cx.theme().primary,
            cx.theme().primary.opacity(0.28),
        ),
        Tone::Success => (
            cx.theme().green_light,
            cx.theme().green,
            cx.theme().green.opacity(0.32),
        ),
        Tone::Warning => (
            cx.theme().yellow_light,
            cx.theme().yellow,
            cx.theme().yellow.opacity(0.35),
        ),
        Tone::Danger => (
            cx.theme().red_light,
            cx.theme().red,
            cx.theme().red.opacity(0.35),
        ),
    };
    div()
        .px_2()
        .py_0p5()
        .rounded_full()
        .border_1()
        .border_color(border)
        .bg(bg)
        .text_xs()
        .font_weight(FontWeight::MEDIUM)
        .text_color(fg)
        .child(label.into())
}

/// Compact macOS keyboard keycap visual (`Fn`, `Esc`, `Right ⌘`, `F13`).
pub fn keycap(label: impl Into<SharedString>, cx: &App) -> Div {
    div()
        .px_2()
        .py_0p5()
        .rounded_md()
        .bg(cx.theme().secondary)
        .border_1()
        .border_color(cx.theme().border)
        .text_xs()
        .font_family(cx.theme().mono_font_family.clone())
        .font_weight(FontWeight::MEDIUM)
        .text_color(cx.theme().foreground)
        .child(label.into())
}

/// Small semantic status indicator circle.
pub fn status_dot(tone: Tone, cx: &App) -> Div {
    let color = match tone {
        Tone::Neutral => cx.theme().muted_foreground,
        Tone::Primary => cx.theme().primary,
        Tone::Success => cx.theme().success,
        Tone::Warning => cx.theme().warning,
        Tone::Danger => cx.theme().danger,
    };
    div().w(px(8.)).h(px(8.)).rounded_full().bg(color)
}

/// Calm Apple-native inline notice strip without harsh thick outlines.
pub fn banner(text: impl Into<SharedString>, tone: Tone, cx: &App) -> Div {
    let (bg, icon_color, icon_name) = match tone {
        Tone::Success => (
            cx.theme().green_light.opacity(0.85),
            cx.theme().green,
            IconName::CircleCheck,
        ),
        Tone::Warning => (
            cx.theme().yellow_light.opacity(0.85),
            cx.theme().yellow,
            IconName::TriangleAlert,
        ),
        Tone::Danger => (
            cx.theme().red_light.opacity(0.85),
            cx.theme().red,
            IconName::CircleAlert,
        ),
        _ => (
            cx.theme().primary.opacity(0.08),
            cx.theme().primary,
            IconName::CircleAlert,
        ),
    };
    h_flex()
        .w_full()
        .min_w_0()
        .items_start()
        .gap_2()
        .px_3()
        .py_2()
        .rounded(px(9.))
        .bg(bg)
        .child(
            div()
                .pt_0p5()
                .text_color(icon_color)
                .child(Icon::new(icon_name).small()),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .text_xs()
                .whitespace_normal()
                .text_color(cx.theme().foreground)
                .child(text.into()),
        )
}

/// Key/value metadata row with monospace value.
pub fn readout(label: impl Into<SharedString>, value: impl Into<SharedString>, cx: &App) -> Div {
    h_flex()
        .w_full()
        .min_w_0()
        .justify_between()
        .items_center()
        .gap_4()
        .py_1()
        .child(
            div()
                .text_xs()
                .text_color(cx.theme().muted_foreground)
                .child(label.into()),
        )
        .child(
            div()
                .text_xs()
                .font_family(cx.theme().mono_font_family.clone())
                .font_weight(FontWeight::MEDIUM)
                .text_color(cx.theme().foreground)
                .child(value.into()),
        )
}

/// Brand mini-capsule icon matching the Dynamic Island dark pill identity.
pub fn brand_mark() -> Div {
    h_flex()
        .w(px(24.))
        .h(px(24.))
        .rounded_md()
        .bg(rgb(0x09090b))
        .border_1()
        .border_color(rgba(0xffffff38))
        .items_center()
        .justify_center()
        .gap(px(2.))
        .child(
            div()
                .w(px(2.))
                .h(px(6.))
                .rounded_full()
                .bg(rgba(0xffffffb8)),
        )
        .child(div().w(px(2.)).h(px(12.)).rounded_full().bg(rgb(0xffffff)))
        .child(
            div()
                .w(px(2.))
                .h(px(8.))
                .rounded_full()
                .bg(rgba(0xffffffd8)),
        )
}

/// Calm 26×26 Apple System Settings icon anchor tile for primary setting rows.
pub fn row_icon_anchor(icon: IconName, featured: bool, cx: &App) -> Div {
    let (bg, fg) = if featured {
        (cx.theme().primary.opacity(0.12), cx.theme().primary)
    } else {
        (cx.theme().muted.opacity(0.9), cx.theme().muted_foreground)
    };
    h_flex()
        .size(px(26.))
        .flex_shrink_0()
        .rounded(px(7.))
        .items_center()
        .justify_center()
        .bg(bg)
        .text_color(fg)
        .child(Icon::new(icon).small())
}

/// Subtle visual separator dividing primary everyday settings from secondary advanced drawers.
pub fn advanced_section_divider(label: impl Into<SharedString>, cx: &App) -> Div {
    h_flex()
        .w_full()
        .min_w_0()
        .items_center()
        .gap_3()
        .pt_2()
        .child(div().flex_1().h(px(1.)).bg(cx.theme().border.opacity(0.55)))
        .child(
            div()
                .flex_shrink_0()
                .text_size(px(11.5))
                .font_weight(FontWeight::MEDIUM)
                .text_color(cx.theme().muted_foreground)
                .child(label.into()),
        )
        .child(div().flex_1().h(px(1.)).bg(cx.theme().border.opacity(0.55)))
}

/// Visually recessed secondary container for collapsible advanced settings drawers.
pub fn recessed_disclosure_card(cx: &App) -> Div {
    v_flex()
        .w_full()
        .min_w_0()
        .px_3p5()
        .py_2()
        .bg(cx.theme().group_box.opacity(0.72))
        .border_1()
        .border_color(cx.theme().border.opacity(0.6))
        .rounded(px(11.))
}

/// Lightweight subheading inside an expanded advanced disclosure drawer.
pub fn disclosure_subheading(title: impl Into<SharedString>, cx: &App) -> Div {
    div()
        .text_size(px(11.5))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(cx.theme().muted_foreground)
        .child(title.into())
}

/// Compact collapsible disclosure header button with chevron, title, and live summary.
pub fn disclosure_header(
    id: impl Into<ElementId>,
    title: impl Into<SharedString>,
    summary: impl Into<SharedString>,
    expanded: bool,
    narrow: bool,
    on_toggle: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    cx: &App,
) -> Div {
    let title = title.into();
    let summary = summary.into();
    let chevron = if expanded {
        IconName::ChevronDown
    } else {
        IconName::ChevronRight
    };
    div().w_full().min_w_0().child(
        Button::new(id)
            .small()
            .ghost()
            .w_full()
            .h_auto()
            .px_1()
            .py_1()
            .accessibility_label(title.clone())
            .on_click(on_toggle)
            .child(
                h_flex()
                    .w_full()
                    .min_w_0()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .when(narrow, |row| row.flex_col().items_start().gap_1())
                    .child(
                        h_flex()
                            .flex_shrink_0()
                            .min_w_0()
                            .items_center()
                            .gap_1p5()
                            .child(
                                Icon::new(chevron)
                                    .small()
                                    .text_color(cx.theme().muted_foreground),
                            )
                            .child(
                                div()
                                    .text_size(px(13.))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(cx.theme().foreground)
                                    .child(title),
                            ),
                    )
                    .when(!summary.is_empty(), |row| {
                        row.child(
                            div()
                                .min_w_0()
                                .when(narrow, |note| note.w_full().pl(px(20.)))
                                .when(!narrow, |note| note.flex_1().text_right())
                                .text_size(px(11.5))
                                .whitespace_normal()
                                .text_color(cx.theme().muted_foreground)
                                .child(summary),
                        )
                    }),
            ),
    )
}

pub fn number(value: &Value) -> f64 {
    value.as_f64().unwrap_or_default()
}

pub fn bytes(value: &Value) -> String {
    let bytes = number(value);
    if bytes < 1024. {
        format!("{bytes:.0} B")
    } else if bytes < 1048576. {
        format!("{:.1} KB", bytes / 1024.)
    } else {
        format!("{:.1} MB", bytes / 1048576.)
    }
}

pub fn money(amount: f64) -> String {
    format!("¥{amount:.4}")
}

/// Escape markdown punctuation so recording content remains literal selectable text.
pub fn literal_markdown(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for c in text.chars() {
        if "\\`*_{}[]<>()#+-.!|".contains(c) {
            escaped.push('\\');
        }
        escaped.push(c);
    }
    escaped
}

/// Format an ISO-8601 timestamp (`2026-10-06T16:31:06...`) into readable `2026-10-06 16:31`.
pub fn readable_timestamp(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return "—".into();
    }
    if let Some((date, time)) = trimmed.split_once('T') {
        let short_time = time.get(..5).unwrap_or(time);
        format!("{date} {short_time}")
    } else {
        trimmed.to_owned()
    }
}

pub fn format_db_from_linear(gain: f64) -> String {
    let db = (20.0 * gain.max(0.001).log10()).round();
    if db >= 0.0 {
        format!("+{db:.0} dB")
    } else {
        format!("{db:.0} dB")
    }
}

pub fn localized_mode(mode: &str, english: bool) -> &'static str {
    match (mode, english) {
        ("walkie_talkie" | "pushToTalk", false) => "按住说话",
        ("realtime_long" | "handsFree", false) => "免提",
        ("meeting", false) => "会议",
        ("prompt" | "promptPushToTalk", false) => "提示词",
        ("walkie_talkie" | "pushToTalk", true) => "Push to talk",
        ("realtime_long" | "handsFree", true) => "Hands-free",
        ("meeting", true) => "Meeting",
        ("prompt" | "promptPushToTalk", true) => "Prompt",
        (_, false) => "听写",
        (_, true) => "Dictation",
    }
}

pub fn localized_status(status: &str, english: bool) -> (&'static str, Tone) {
    match (status, english) {
        ("success" | "completed", false) => ("已完成", Tone::Success),
        ("success" | "completed", true) => ("Completed", Tone::Success),
        ("failed" | "error", false) => ("识别失败", Tone::Danger),
        ("failed" | "error", true) => ("Failed", Tone::Danger),
        ("retrying", false) => ("重新识别中…", Tone::Warning),
        ("retrying", true) => ("Retrying…", Tone::Warning),
        (_, false) => ("处理中", Tone::Neutral),
        (_, true) => ("Pending", Tone::Neutral),
    }
}

pub fn localized_learning_status(status: &str, english: bool) -> (&'static str, Tone) {
    match (status, english) {
        ("review", false) => ("待审核", Tone::Primary),
        ("review", true) => ("Needs review", Tone::Primary),
        ("pending" | "processing" | "retry" | "applying", false) => ("分析中", Tone::Neutral),
        ("pending" | "processing" | "retry" | "applying", true) => ("Analyzing", Tone::Neutral),
        ("applied" | "approved", false) => ("已加入词典", Tone::Success),
        ("applied" | "approved", true) => ("Added to dictionary", Tone::Success),
        ("ignored" | "rejected" | "dismissed", false) => ("已忽略", Tone::Neutral),
        ("ignored" | "rejected" | "dismissed", true) => ("Ignored", Tone::Neutral),
        ("reverted" | "reverting" | "undone", false) => ("已撤销", Tone::Warning),
        ("reverted" | "reverting" | "undone", true) => ("Undone", Tone::Warning),
        ("failed", false) => ("处理失败", Tone::Danger),
        ("failed", true) => ("Failed", Tone::Danger),
        (_, false) => ("处理中", Tone::Neutral),
        (_, true) => ("Processing", Tone::Neutral),
    }
}

pub fn localized_learning_term_type(term_type: &str, english: bool) -> Option<&'static str> {
    match (term_type, english) {
        ("proper_name", false) => Some("专有名词"),
        ("proper_name", true) => Some("Proper name"),
        ("technical_term", false) => Some("技术术语"),
        ("technical_term", true) => Some("Technical term"),
        ("abbreviation", false) => Some("固定缩写"),
        ("abbreviation", true) => Some("Abbreviation"),
        _ => None,
    }
}

pub fn localized_learning_reason(code: &str, english: bool) -> Option<&'static str> {
    match (code, english) {
        ("awaiting_independent_correction", false) => {
            Some("首次发现此修改，可立即加入，或在下次同类修改后自动加入")
        }
        ("awaiting_independent_correction", true) => {
            Some("First occurrence. Approve now or wait for a second matching edit.")
        }
        ("common_word_guard", false) => Some("常见同音词已阻止自动替换，仅可手动加入"),
        ("common_word_guard", true) => {
            Some("Common homophone pair. Blocked from auto-apply; approve manually.")
        }
        ("previously_rejected", false) => Some("此前忽略或撤销过，需手动确认后加入"),
        ("previously_rejected", true) => {
            Some("Previously ignored or undone. Manual approval required.")
        }
        ("conflicting_corrections", false) => Some("该别名曾对应其他词条，需人工确认"),
        ("conflicting_corrections", true) => {
            Some("Conflicts with an earlier mapping. Review needed.")
        }
        ("same_term_correction", false) => Some("同音或格式匹配，已自动加入"),
        ("same_term_correction", true) => {
            Some("Phonetic or formatting match. Applied automatically.")
        }
        ("repeated_correction", false) => Some("多次独立修改一致，已自动加入"),
        ("repeated_correction", true) => {
            Some("Confirmed across separate edits. Applied automatically.")
        }
        ("proper_noun_correction", false) => Some("识别为专有名词修正"),
        ("proper_noun_correction", true) => Some("Classified as a proper-noun correction"),
        ("dictionary_conflict", false) => Some("与现有词典规则冲突，已跳过"),
        ("dictionary_conflict", true) => Some("Conflicts with an existing dictionary rule"),
        ("already_in_dictionary", false) => Some("词典中已包含相同映射，已跳过"),
        ("already_in_dictionary", true) => Some("Already present in your dictionary"),
        ("filler_removal", false) => Some("口头填充词删除，已本地跳过"),
        ("filler_removal", true) => Some("Spoken filler deletion skipped locally"),
        ("superseded_by_newer_review", false) => Some("已合并到更新的同类待审核建议"),
        ("superseded_by_newer_review", true) => Some("Merged into a newer matching review"),
        ("superseded_by_applied", false) => Some("同类映射已加入词典，此旧建议已自动关闭"),
        ("superseded_by_applied", true) => Some("Automatically resolved after mapping was applied"),
        ("superseded_by_rejected", false) => Some("同类映射已被忽略，此旧建议已自动关闭"),
        ("superseded_by_rejected", true) => {
            Some("Automatically closed after matching suggestion was ignored")
        }
        ("not_a_reusable_term" | "non_lexical_mapping" | "non_lexical_phrase", false) => {
            Some("判定为普通语句改写，非可复用词条")
        }
        ("not_a_reusable_term" | "non_lexical_mapping" | "non_lexical_phrase", true) => {
            Some("Treated as an ordinary rewrite rather than a reusable term")
        }
        ("numeric_or_date_change" | "numeric_identifier_change", false) => {
            Some("涉及数字、日期或版本号修改，已跳过")
        }
        ("numeric_or_date_change" | "numeric_identifier_change", true) => {
            Some("Skipped numeric, date, or version change")
        }
        ("sentence_sized_term" | "term_too_long", false) => Some("片段过长，不适合作为词条"),
        ("sentence_sized_term" | "term_too_long", true) => Some("Too long to store as a term"),
        ("alias_too_broad" | "mapping_does_not_explain_edit", false) => {
            Some("替换范围过宽或无法解释本次修改，已跳过")
        }
        ("alias_too_broad" | "mapping_does_not_explain_edit", true) => {
            Some("Mapping is too broad or does not explain the edit")
        }
        ("learning_disabled_or_excluded", false) => Some("自动学习已关闭或该应用处于隐私排除列表"),
        ("learning_disabled_or_excluded", true) => {
            Some("Auto-learning disabled or app is in excluded list")
        }
        ("", _) => None,
        (_, false) => Some("已按本地规则过滤"),
        (_, true) => Some("Filtered by local validation rules"),
    }
}

/// Format a Unix epoch timestamp (seconds) into a concise human-readable relative label.
pub fn readable_unix_timestamp(seconds: f64, now: std::time::SystemTime, english: bool) -> String {
    if !seconds.is_finite() || seconds <= 0.0 {
        return "—".into();
    }
    let now = now
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs_f64())
        .unwrap_or(seconds);
    let diff = (now - seconds).max(0.0);
    if diff < 60.0 {
        return if english { "Just now" } else { "刚刚" }.into();
    }
    if diff < 3600.0 {
        let mins = (diff / 60.0).floor() as u64;
        return if english {
            format!("{mins}m ago")
        } else {
            format!("{mins} 分钟前")
        };
    }
    if diff < 86400.0 {
        let hours = (diff / 3600.0).floor() as u64;
        return if english {
            format!("{hours}h ago")
        } else {
            format!("{hours} 小时前")
        };
    }
    let days = (diff / 86400.0).floor() as u64;
    if days < 30 {
        return if english {
            format!("{days}d ago")
        } else {
            format!("{days} 天前")
        };
    }
    // Fall back to UTC YYYY-MM-DD using civil-from-days formula.
    let z = (seconds / 86400.0).floor() as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = y + i64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02}")
}

pub(super) const PAGE_SIZE: usize = 30;

#[derive(Clone, Copy, Default)]
pub(super) struct ListPage(usize);

impl ListPage {
    pub fn range(self, total: usize) -> std::ops::Range<usize> {
        let last_page = total.saturating_sub(1) / PAGE_SIZE;
        let start = self.0.min(last_page) * PAGE_SIZE;
        start..(start + PAGE_SIZE).min(total)
    }

    pub fn reset(&mut self) {
        self.0 = 0;
    }

    pub fn step(&mut self, start: usize, forward: bool) {
        let current = start / PAGE_SIZE;
        self.0 = if forward {
            current + 1
        } else {
            current.saturating_sub(1)
        };
    }
}

#[cfg(test)]
mod list_page_tests {
    use super::{ListPage, PAGE_SIZE};

    #[test]
    fn list_page_keeps_mounts_bounded_and_clamps_after_removal() {
        let mut page = ListPage::default();
        let mut count = 0;
        for i in 0..10_000_usize.div_ceil(PAGE_SIZE) {
            let range = page.range(10_000);
            assert_eq!(range.start, i * PAGE_SIZE);
            assert!(range.len() <= PAGE_SIZE);
            count += range.len();
            page.step(range.start, true);
        }
        assert_eq!(count, 10_000);
        assert_eq!(page.range(31), 30..31);
        page.step(30, false);
        assert_eq!(page.range(31), 0..30);
        assert_eq!(page.range(0), 0..0);
    }
}

#[cfg(test)]
mod tests {
    use super::literal_markdown;

    #[test]
    fn literal_markdown_escapes_only_markdown_punctuation() {
        let input = "中文 😀 \n\\`*_{}[]<>()#+-.!| Café";
        let expected = concat!("中文 😀 \n", r"\\\`\*\_\{\}\[\]\<\>\(\)\#\+\-\.\!\| Café");
        assert_eq!(literal_markdown(input), expected);
        assert_eq!(literal_markdown(""), "");
    }
}
