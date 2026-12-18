// SPDX-License-Identifier: GPL-3.0-only
//! Dedicated Smart Context settings page: context sources, speech input prediction,
//! dictation scenes, per-app semantic memory, privacy permissions, and sanitized
//! latest-session diagnostics.
use super::{
    Settings,
    components::{
        Tone, badge, card, money, readable_unix_timestamp, readout, row_divider, status_dot,
    },
    dictionary::PRIVACY_PRESETS,
    pages::{note, titled},
    schema::get,
};
use gpui_kit::assets::IconName;
use gpui_kit::component::{
    ActiveTheme, Disableable, Selectable, Sizable,
    button::{Button, ButtonVariants},
    h_flex,
    input::Input,
    v_flex,
};
use gpui_kit::prelude::FluentBuilder;
use gpui_kit::*;
use serde_json::{Value, json};

fn domain_label(value: &str, english: bool) -> &'static str {
    let t = |zh, en| if english { en } else { zh };
    match value {
        "code" => t("代码开发", "Code"),
        "terminal" => t("终端命令", "Terminal"),
        "chat" => t("即时聊天", "Chat"),
        "email" => t("邮件写作", "Email"),
        "document" => t("文档编辑", "Document"),
        "browser" => t("网页浏览", "Browser"),
        "search" => t("搜索查询", "Search"),
        "notes" => t("笔记记录", "Notes"),
        _ => t("通用场景", "General"),
    }
}

fn position_label(value: &str, english: bool) -> &'static str {
    let t = |zh, en| if english { en } else { zh };
    match value {
        "empty_input" => t("空白输入", "Empty field"),
        "append" => t("文末追加", "Append"),
        "insert_middle" => t("句中插入", "Mid-sentence"),
        "replace_selection" => t("替换选区", "Replace selection"),
        "new_line" => t("新行开头", "New line"),
        _ => t("位置未知", "Unknown"),
    }
}

fn intent_label(value: &str, english: bool) -> &'static str {
    let t = |zh, en| if english { en } else { zh };
    match value {
        "search" => t("搜索", "Search"),
        "reply" => t("回复", "Reply"),
        "continue_list" => t("列表续写", "List item"),
        "code_comment" => t("代码注释", "Code comment"),
        "technical_dictation" => t("技术口述", "Technical"),
        "term_replacement" => t("术语替换", "Term replace"),
        "rewrite_selection" => t("选区改写", "Rewrite"),
        "prose_continuation" => t("正文续写", "Continuation"),
        _ => t("常规输入", "General"),
    }
}

fn language_label(value: &str, english: bool) -> &'static str {
    let t = |zh, en| if english { en } else { zh };
    match value {
        "chinese" => t("中文", "Chinese"),
        "english" => t("英语", "English"),
        "bilingual_zh_en" => t("中英混合", "Chinese + English"),
        _ => t("自动", "Auto"),
    }
}

fn format_label(value: &str, english: bool) -> &'static str {
    let t = |zh, en| if english { en } else { zh };
    match value {
        "single_line" => t("单行", "Single line"),
        "markdown_list" => t("Markdown 列表", "Markdown list"),
        "code_or_identifier" => t("代码 / 标识符", "Code / identifier"),
        "terminal_command" => t("终端命令", "Command"),
        _ => t("自然文本", "Prose"),
    }
}

fn injection_label(value: &str, english: bool) -> (&'static str, Tone) {
    let t = |zh, en| if english { en } else { zh };
    match value {
        "included_in_start" => (t("随首包注入", "Queued at start"), Tone::Success),
        "context_update_sent" => (t("已提交实时更新", "Live update queued"), Tone::Success),
        "inline_prompt_sent" => (t("注入实时提示词", "Realtime prompt"), Tone::Success),
        "polish_only" => (t("用于二阶段润色", "Polish stage only"), Tone::Primary),
        "local_only" => (t("仅本地衔接生效", "Local boundary only"), Tone::Neutral),
        "skipped" => (t("已跳过", "Skipped"), Tone::Warning),
        _ => (t("等待注入", "Pending"), Tone::Neutral),
    }
}

impl Settings {
    pub(super) fn smart_context_page(&self, cx: &mut Context<Self>) -> Div {
        let english = self.english();

        let sources_card = self.smart_context_sources_card(cx);
        let privacy_card = self.smart_context_privacy_card(cx);

        let enabled_prediction_count = [
            "smart_context.prediction_enabled",
            "smart_context.dynamic_hotwords_enabled",
            "smart_context.boundary_adjustment_enabled",
        ]
        .into_iter()
        .filter(|key| get(self.config(), key) == true)
        .count();
        let detail_summary = match get(self.config(), "smart_context.context_detail")
            .as_str()
            .unwrap_or("balanced")
        {
            "minimal" => self.text("精简", "Minimal"),
            "extended" => self.text("丰富", "Extended"),
            _ => self.text("平衡", "Balanced"),
        };
        let prediction_summary = if english {
            format!("{enabled_prediction_count}/3 enabled · {detail_summary}")
        } else {
            format!("已启用 {enabled_prediction_count}/3 · {detail_summary}")
        };
        let prediction_disclosure = self.disclosure(
            "smart-context-prediction",
            self.text("语音输入预测", "Speech input prediction"),
            prediction_summary,
            |this, cx| {
                v_flex()
                    .w_full()
                    .min_w_0()
                    .gap_1()
                    .child(this.field_row("smart_context.prediction_enabled", true, cx))
                    .child(this.field_row("smart_context.dynamic_hotwords_enabled", true, cx))
                    .child(this.field_row("smart_context.boundary_adjustment_enabled", true, cx))
                    .child(this.field_row("smart_context.context_detail", false, cx))
            },
            cx,
        );

        let diag = &self.snapshot["smart_context"];
        let diag_empty = !diag.is_object() || diag["empty"] == true || diag["generation"].is_null();
        let diagnostics_summary = if diag_empty {
            self.text("尚无记录", "No record yet").to_owned()
        } else if diag["access"].as_str() == Some("revoked") {
            self.text("已跳过（隐私保护）", "Skipped (privacy guard)")
                .to_owned()
        } else {
            let domain = domain_label(diag["domain"].as_str().unwrap_or("general"), english);
            let intent = intent_label(diag["intent"].as_str().unwrap_or("general"), english);
            let app_name = diag["app_name"].as_str().unwrap_or("").trim();
            if app_name.is_empty() {
                format!("{domain} · {intent}")
            } else {
                format!("{app_name} · {domain} · {intent}")
            }
        };
        let diagnostics_disclosure = self.disclosure(
            "smart-context-diagnostics",
            self.text("最近一次上下文与预测", "Latest context and prediction"),
            diagnostics_summary,
            |this, cx| this.smart_context_diagnostics_card(cx),
            cx,
        );

        v_flex()
            .w_full()
            .min_w_0()
            .gap_4()
            .child(titled(
                self.text("上下文来源", "Context sources"),
                sources_card,
                cx,
            ))
            .child(self.dictation_scenes(cx))
            .child(titled(
                self.text("权限与隐私边界", "Permissions and privacy"),
                privacy_card,
                cx,
            ))
            .child(self.advanced_divider(cx))
            .child(
                v_flex()
                    .w_full()
                    .min_w_0()
                    .gap_2p5()
                    .child(prediction_disclosure)
                    .child(diagnostics_disclosure),
            )
    }

    fn smart_context_sources_card(&self, cx: &mut Context<Self>) -> Div {
        let english = self.english();
        let screen_enabled = get(self.config(), "screen_context_enabled") == true;
        let cursor_enabled = get(self.config(), "cursor_context_enabled") == true;

        let mut smart_card =
            card(cx)
                .gap_2()
                .child(self.field_row("screen_context_enabled", false, cx));

        if screen_enabled && !self.readiness("screen_recording") {
            smart_card = smart_card.child(
                h_flex()
                    .w_full()
                    .justify_between()
                    .items_center()
                    .gap_2()
                    .flex_wrap()
                    .pl(px(36.))
                    .pb_1()
                    .child(
                        h_flex()
                            .items_center()
                            .gap_1p5()
                            .flex_1()
                            .min_w_0()
                            .child(status_dot(Tone::Warning, cx))
                            .child(
                                div()
                                    .text_xs()
                                    .whitespace_normal()
                                    .text_color(cx.theme().muted_foreground)
                                    .child(self.text(
                                        "尚未授予屏幕录制权限，仅读取当前窗口、不保存截图。",
                                        "Screen Recording permission needed. Reads active window only; no screenshots saved.",
                                    )),
                            ),
                    )
                    .child(
                        Button::new("ai-fix-screen-recording")
                            .xsmall()
                            .rounded(px(6.))
                            .label(self.text("前往授权", "Grant"))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.action("openScreenRecordingSettings", json!({}), cx);
                            })),
                    ),
            );
        }

        smart_card = smart_card.child(row_divider(cx)).child(self.field_row(
            "cursor_context_enabled",
            false,
            cx,
        ));

        if cursor_enabled && !self.accessibility_ready() {
            smart_card = smart_card.child(
                h_flex()
                    .w_full()
                    .justify_between()
                    .items_center()
                    .gap_2()
                    .flex_wrap()
                    .pl(px(36.))
                    .pb_1()
                    .child(
                        h_flex()
                            .items_center()
                            .gap_1p5()
                            .flex_1()
                            .min_w_0()
                            .child(status_dot(Tone::Warning, cx))
                            .child(
                                div()
                                    .text_xs()
                                    .whitespace_normal()
                                    .text_color(cx.theme().muted_foreground)
                                    .child(self.text(
                                        "尚未授予辅助功能权限，无法读取光标附近文本。",
                                        "Accessibility permission needed to read text near the cursor.",
                                    )),
                            ),
                    )
                    .child(
                        Button::new("ai-fix-ax")
                            .xsmall()
                            .rounded(px(6.))
                            .label(self.text("前往授权", "Grant"))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.action("openAccessibilitySettings", json!({}), cx);
                            })),
                    ),
            );
        }

        let memory = &self.snapshot["semantic_memory"];
        let apps = memory["apps"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default();
        let long_term = memory["long_term"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default();
        let memory_summary = if !apps.is_empty() || !long_term.is_empty() {
            if english {
                format!(
                    "{} app(s) · {} general preference(s)",
                    apps.len(),
                    long_term.len()
                )
            } else {
                format!(
                    "已记录 {} 个应用 · {} 条通用偏好",
                    apps.len(),
                    long_term.len()
                )
            }
        } else {
            self.text("尚在积累中", "Still learning").to_owned()
        };

        smart_card = smart_card
            .child(row_divider(cx))
            .child(self.field_row("semantic_memory.enabled", false, cx))
            .child(
                h_flex()
                    .w_full()
                    .min_w_0()
                    .justify_between()
                    .items_center()
                    .gap_2()
                    .flex_wrap()
                    .pb_1()
                    .child(
                        div()
                            .id("semantic-memory-summary")
                            .test_support()
                            .text_xs()
                            .text_color(cx.theme().muted_foreground)
                            .child(memory_summary),
                    )
                    .child(
                        Button::new("toggle-semantic-memory-panel")
                            .xsmall()
                            .label(if self.memory_panel_open {
                                self.text("收起记忆", "Hide memory")
                            } else {
                                self.text("查看记忆", "View memory")
                            })
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.memory_panel_open = !this.memory_panel_open;
                                cx.notify();
                            })),
                    ),
            );

        if self.memory_panel_open {
            smart_card = smart_card.child(self.semantic_memory_panel(memory, apps, long_term, cx));
        }

        smart_card
    }

    fn smart_context_diagnostics_card(&self, cx: &mut Context<Self>) -> Div {
        let english = self.english();
        let diag = &self.snapshot["smart_context"];
        let is_empty = !diag.is_object() || diag["empty"] == true || diag["generation"].is_null();
        let anchor = self.scroll_anchor("smart-context-diagnostics-card", cx);

        if is_empty {
            return div()
                .relative()
                .w_full()
                .min_w_0()
                .when_some(anchor, |el, anchor| el.child(anchor))
                .child(
                    card(cx)
                        .id("smart-context-diagnostics-card")
                        .test_support()
                        .gap_1p5()
                        .child(note(
                            self.text(
                                "尚未记录听写上下文。下次开始听写后，这里会显示脱敏后的领域、输入位置、预测术语与注入方式，不保存原始文本。",
                                "No context captured yet. On your next dictation, a sanitized summary of domain, cursor position, predicted terms, and injection status appears here without storing raw text.",
                            ),
                            cx,
                        )),
                );
        }

        let access = diag["access"].as_str().unwrap_or("empty");
        let app_name = diag["app_name"].as_str().unwrap_or("").trim();
        let domain = domain_label(diag["domain"].as_str().unwrap_or("general"), english);
        let position = position_label(diag["position"].as_str().unwrap_or("unknown"), english);
        let intent = intent_label(diag["intent"].as_str().unwrap_or("general"), english);
        let language = language_label(diag["language"].as_str().unwrap_or("unknown"), english);
        let format = format_label(diag["format"].as_str().unwrap_or("natural_prose"), english);
        let (inj_label, inj_tone) =
            injection_label(diag["injection"].as_str().unwrap_or("pending"), english);
        let hotword_count = diag["hotword_count"].as_u64().unwrap_or(0);
        let super_hotword_count = diag["super_hotword_count"].as_u64().unwrap_or(0);
        let recent_turn_count = diag["recent_turn_count"].as_u64().unwrap_or(0);
        let redacted_count = diag["redacted_count"].as_u64().unwrap_or(0);
        let ax_ms = diag["ax_elapsed_ms"].as_u64().unwrap_or(0);
        let infer_us = diag["inference_elapsed_us"].as_u64().unwrap_or(0);
        let boundary_adjusted = diag["boundary_adjusted"] == true;
        let predicted_terms: Vec<&str> = diag["predicted_terms"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .filter(|term| !term.is_empty())
            .collect();

        let headline = if access == "revoked" {
            self.text(
                "已触发隐私保护（密码框或排除应用），本次未读取上下文",
                "Privacy guard active (password field or excluded app); context skipped",
            )
            .to_owned()
        } else if !app_name.is_empty() {
            format!("{app_name} · {domain} · {position} · {intent}")
        } else {
            format!("{domain} · {position} · {intent}")
        };

        let mut summary_box = v_flex()
            .gap_1()
            .p_3()
            .rounded_md()
            .bg(cx.theme().group_box.opacity(0.65))
            .border_1()
            .border_color(cx.theme().border.opacity(0.65))
            .child(readout(
                self.text("语言与格式预测", "Language & format"),
                format!("{language} · {format}"),
                cx,
            ))
            .child(readout(
                self.text("热词与近期轮次", "Hotwords & recent turns"),
                if english {
                    format!(
                        "{hotword_count} hotwords ({super_hotword_count} boosted) · {recent_turn_count} recent"
                    )
                } else {
                    format!(
                        "热词 {hotword_count} 个（超级 {super_hotword_count} 个）· 近期 {recent_turn_count} 轮"
                    )
                },
                cx,
            ))
            .child(readout(
                self.text("本地耗时", "Local latency"),
                if english {
                    format!("AX {ax_ms} ms · Predict {infer_us} µs")
                } else {
                    format!("读取 {ax_ms} ms · 推理 {infer_us} µs")
                },
                cx,
            ))
            .child(readout(
                self.text("光标衔接", "Boundary alignment"),
                if boundary_adjusted {
                    self.text("已自动衔接", "Adjusted").to_owned()
                } else {
                    self.text("无需调整", "Unchanged").to_owned()
                },
                cx,
            ));

        if redacted_count > 0 {
            summary_box = summary_box.child(readout(
                self.text("隐私脱敏", "Redacted"),
                if english {
                    format!("{redacted_count} sensitive item(s) scrubbed")
                } else {
                    format!("已自动脱敏 {redacted_count} 处敏感片段")
                },
                cx,
            ));
        }

        let mut container = card(cx)
            .id("smart-context-diagnostics-card")
            .test_support()
            .gap_2p5()
            .child(
                h_flex()
                    .w_full()
                    .min_w_0()
                    .justify_between()
                    .items_center()
                    .gap_2()
                    .flex_wrap()
                    .child(
                        h_flex()
                            .flex_1()
                            .min_w_0()
                            .items_center()
                            .gap_2()
                            .flex_wrap()
                            .child(
                                div()
                                    .text_sm()
                                    .font_weight(FontWeight::MEDIUM)
                                    .whitespace_normal()
                                    .child(headline),
                            )
                            .child(badge(inj_label, inj_tone, cx)),
                    )
                    .child(
                        Button::new("clear-smart-context-diagnostics")
                            .xsmall()
                            .ghost()
                            .label(self.text("清除记录", "Clear"))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.action("clearSmartContextDiagnostics", json!({}), cx);
                            })),
                    ),
            );

        if !predicted_terms.is_empty() && access != "revoked" {
            let mut pills = h_flex().gap_1p5().flex_wrap().items_center().child(
                div()
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .child(self.text("预测候选词：", "Predicted terms:")),
            );
            for term in predicted_terms {
                pills = pills.child(badge(term.to_owned(), Tone::Neutral, cx));
            }
            container = container.child(pills);
        }

        div()
            .relative()
            .w_full()
            .min_w_0()
            .when_some(anchor, |el, anchor| el.child(anchor))
            .child(container.child(summary_box))
    }

    fn smart_context_privacy_card(&self, cx: &mut Context<Self>) -> Div {
        let english = self.english();
        let ax_ok = self.accessibility_ready();
        let screen_ok = self.readiness("screen_recording");
        let excluded = self.current_excluded_ids(cx);
        let excluded_count = excluded.len();
        let excluded_label = if english {
            format!("{excluded_count} excluded app(s)")
        } else {
            format!("已排除 {excluded_count} 个应用")
        };
        let anchor = self.scroll_anchor("smart-context-privacy-card", cx);
        let presets_row =
            h_flex()
                .w_full()
                .min_w_0()
                .gap_1p5()
                .flex_wrap()
                .children(PRIVACY_PRESETS.iter().map(|(bundle_id, zh, en)| {
                    let selected = excluded.iter().any(|item| item == bundle_id);
                    let target = *bundle_id;
                    Button::new(SharedString::from(format!(
                        "smart-context-privacy-preset-{bundle_id}"
                    )))
                    .xsmall()
                    .selected(selected)
                    .when(selected, |button| button.icon(IconName::Check))
                    .label(self.text(zh, en))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.toggle_excluded_bundle_id(target, window, cx);
                    }))
                }));

        div()
            .relative()
            .w_full()
            .min_w_0()
            .when_some(anchor, |el, anchor| el.child(anchor))
            .child(
                card(cx)
                    .id("smart-context-privacy-card")
                    .test_support()
                    .gap_2p5()
                    .child(
                        v_flex()
                            .w_full()
                            .min_w_0()
                            .gap_2()
                            .child(
                                h_flex()
                                    .w_full()
                                    .min_w_0()
                                    .justify_between()
                                    .items_center()
                                    .gap_2()
                                    .flex_wrap()
                                    .child(
                                        v_flex()
                                            .flex_1()
                                            .min_w_0()
                                            .gap_0p5()
                                            .child(
                                                div()
                                                    .text_sm()
                                                    .font_weight(FontWeight::MEDIUM)
                                                    .child(excluded_label),
                                            )
                                            .child(note(
                                                self.text(
                                                    "名单中的应用与系统密码框会自动跳过窗口截屏、光标读取、输入预测、语义记忆与自动学词。",
                                                    "Excluded apps and system password fields automatically skip screenshots, cursor reads, prediction, semantic memory, and auto-learning.",
                                                ),
                                                cx,
                                            )),
                                    )
                                    .child(
                                        Button::new("smart-context-privacy-link")
                                            .xsmall()
                                            .rounded(px(6.))
                                            .label(self.text("管理自定义应用", "Manage custom apps"))
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.open_privacy_excluded_apps(window, cx);
                                            })),
                                    ),
                            )
                            .child(presets_row),
                    )
                    .child(row_divider(cx))
                    .child(
                        h_flex()
                            .w_full()
                            .min_w_0()
                            .items_center()
                            .justify_between()
                            .gap_3()
                            .flex_wrap()
                            .child(
                                h_flex()
                                    .items_center()
                                    .gap_4()
                                    .flex_wrap()
                                    .child(
                                        h_flex()
                                            .items_center()
                                            .gap_1p5()
                                            .child(status_dot(
                                                if ax_ok { Tone::Success } else { Tone::Warning },
                                                cx,
                                            ))
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .text_color(cx.theme().muted_foreground)
                                                    .child(if ax_ok {
                                                        self.text("辅助功能 · 已授权", "Accessibility · Granted")
                                                    } else {
                                                        self.text("辅助功能 · 未授权", "Accessibility · Missing")
                                                    }),
                                            ),
                                    )
                                    .child(
                                        h_flex()
                                            .items_center()
                                            .gap_1p5()
                                            .child(status_dot(
                                                if screen_ok {
                                                    Tone::Success
                                                } else {
                                                    Tone::Neutral
                                                },
                                                cx,
                                            ))
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .text_color(cx.theme().muted_foreground)
                                                    .child(if screen_ok {
                                                        self.text("屏幕录制 · 已授权", "Screen Recording · Granted")
                                                    } else {
                                                        self.text("屏幕录制 · 未授权", "Screen Recording · Missing")
                                                    }),
                                            ),
                                    ),
                            )
                            .when(!ax_ok || !screen_ok, |row| {
                                row.child(
                                    h_flex()
                                        .items_center()
                                        .gap_1p5()
                                        .when(!ax_ok, |actions| {
                                            actions.child(
                                                Button::new("smart-context-fix-ax")
                                                    .xsmall()
                                                    .ghost()
                                                    .label(self.text("授权辅助功能", "Grant Accessibility"))
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.action(
                                                            "openAccessibilitySettings",
                                                            json!({}),
                                                            cx,
                                                        );
                                                    })),
                                            )
                                        })
                                        .when(!screen_ok, |actions| {
                                            actions.child(
                                                Button::new("smart-context-fix-screen")
                                                    .xsmall()
                                                    .ghost()
                                                    .label(self.text("授权屏幕录制", "Grant Screen Recording"))
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.action(
                                                            "openScreenRecordingSettings",
                                                            json!({}),
                                                            cx,
                                                        );
                                                    })),
                                            )
                                        }),
                                )
                            }),
                    ),
            )
    }

    pub(super) fn semantic_memory_panel(
        &self,
        memory: &Value,
        apps: &[Value],
        long_term: &[Value],
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let english = self.english();
        let digesting = memory["digesting"] == true;
        let pending_count = memory["pending_count"].as_u64().unwrap_or(0);
        let total_cost = memory["total_digest_cost_cny"].as_f64().unwrap_or(0.0);
        let last_updated = memory["last_compacted_at"]
            .as_f64()
            .unwrap_or(0.0)
            .max(memory["last_dream_at"].as_f64().unwrap_or(0.0));
        let last_error = memory["last_error"]
            .as_str()
            .map(str::trim)
            .filter(|msg| !msg.is_empty());

        let mut apps_section = v_flex().w_full().min_w_0().gap_2().child(
            h_flex()
                .w_full()
                .min_w_0()
                .justify_between()
                .items_center()
                .gap_2()
                .flex_wrap()
                .child(
                    div()
                        .text_xs()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(cx.theme().foreground)
                        .child(self.text("应用记忆", "Per-app memory")),
                )
                .child(
                    Button::new("clear-app-ledgers")
                        .xsmall()
                        .ghost()
                        .disabled(apps.is_empty())
                        .label(self.text("清空应用记忆", "Clear app memory"))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.action("clearSemanticMemory", json!({"scope": "apps"}), cx);
                        })),
                ),
        );

        if apps.is_empty() {
            apps_section = apps_section.child(note(
                self.text(
                    "听写几轮后，会在后台按应用整理常用术语和当前上下文。",
                    "After a few dictations, per-app terms and context are organized here in the background.",
                ),
                cx,
            ));
        } else {
            let mut app_list = v_flex().w_full().min_w_0().gap_2();
            let mut focus_item_counter = 0usize;
            let mut durable_item_counter = 0usize;

            for (app_idx, app) in apps.iter().enumerate() {
                let bundle_id = app["app_bundle_id"].as_str().unwrap_or_default().to_owned();
                let app_name = app["app_name"]
                    .as_str()
                    .map(str::trim)
                    .filter(|name| !name.is_empty())
                    .unwrap_or(if bundle_id.is_empty() {
                        self.text("未命名应用", "Unknown app")
                    } else {
                        bundle_id.as_str()
                    })
                    .to_owned();
                let focus = app["focus"]
                    .as_array()
                    .map(Vec::as_slice)
                    .unwrap_or_default();
                let durable = app["durable"]
                    .as_array()
                    .map(Vec::as_slice)
                    .unwrap_or_default();
                let recent_count = app["recent_count"].as_u64().unwrap_or(0);
                let total_items = focus.len() + durable.len();
                let count_meta = if total_items > 0 {
                    if english {
                        format!("{total_items} item(s)")
                    } else {
                        format!("{total_items} 条记忆")
                    }
                } else if recent_count > 0 {
                    if english {
                        format!("{recent_count} cached")
                    } else {
                        format!("缓存 {recent_count} 句")
                    }
                } else {
                    self.text("整理中", "Organizing").to_owned()
                };

                let clear_bundle_id = bundle_id.clone();
                let mut app_card = v_flex()
                    .id(("app-ledger-card", app_idx))
                    .test_support()
                    .w_full()
                    .min_w_0()
                    .gap_1p5()
                    .p_2p5()
                    .rounded(cx.theme().radius)
                    .bg(cx.theme().group_box.opacity(0.85))
                    .border_1()
                    .border_color(cx.theme().border.opacity(0.65))
                    .child(
                        h_flex()
                            .w_full()
                            .min_w_0()
                            .justify_between()
                            .items_center()
                            .gap_2()
                            .child(
                                h_flex()
                                    .flex_1()
                                    .min_w_0()
                                    .items_center()
                                    .gap_2()
                                    .flex_wrap()
                                    .child(
                                        div()
                                            .min_w_0()
                                            .text_xs()
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .whitespace_normal()
                                            .text_color(cx.theme().foreground)
                                            .child(app_name),
                                    )
                                    .child(
                                        div()
                                            .flex_shrink_0()
                                            .text_size(px(11.))
                                            .text_color(cx.theme().muted_foreground)
                                            .child(count_meta),
                                    ),
                            )
                            .child(
                                Button::new(("clear-app-ledger", app_idx))
                                    .xsmall()
                                    .ghost()
                                    .label(self.text("清空", "Clear"))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.action(
                                            "clearSemanticMemory",
                                            json!({
                                                "scope": "app",
                                                "app_bundle_id": clear_bundle_id
                                            }),
                                            cx,
                                        );
                                    })),
                            ),
                    );

                if focus.is_empty() && durable.is_empty() {
                    let pending_text = if recent_count > 0 {
                        if english {
                            format!(
                                "{recent_count} recent turn(s) cached, organizing in background"
                            )
                        } else {
                            format!("已缓存最近 {recent_count} 句上下文，后台整理中")
                        }
                    } else {
                        self.text(
                            "已记录待整理上下文，后台整理中",
                            "Pending context recorded, organizing in background",
                        )
                        .to_owned()
                    };
                    app_card = app_card.child(note(pending_text, cx).w_full().min_w_0());
                } else {
                    for item in focus {
                        let item_idx = focus_item_counter;
                        focus_item_counter += 1;
                        let id = item["id"].as_str().unwrap_or_default().to_owned();
                        let text = item["text"].as_str().unwrap_or_default().to_owned();
                        let observing = item["confidence"] == "medium";
                        let item_bundle_id = bundle_id.clone();
                        app_card = app_card.child(
                            h_flex()
                                .id(("app-focus-item", item_idx))
                                .test_support()
                                .w_full()
                                .min_w_0()
                                .items_center()
                                .gap_2()
                                .pt_1p5()
                                .border_t_1()
                                .border_color(cx.theme().border.opacity(0.45))
                                .child(
                                    badge(self.text("焦点", "Focus"), Tone::Primary, cx)
                                        .flex_shrink_0(),
                                )
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .text_xs()
                                        .whitespace_normal()
                                        .child(text),
                                )
                                .when(observing, |row| {
                                    row.child(
                                        div()
                                            .flex_shrink_0()
                                            .text_size(px(11.))
                                            .text_color(cx.theme().muted_foreground)
                                            .child(self.text("观察中", "Observing")),
                                    )
                                })
                                .child(
                                    Button::new(("delete-app-focus", item_idx))
                                        .xsmall()
                                        .ghost()
                                        .icon(IconName::X)
                                        .accessibility_label(
                                            self.text("删除焦点记忆", "Delete focus item"),
                                        )
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.action(
                                                "deleteSemanticMemoryItem",
                                                json!({
                                                    "layer": "focus",
                                                    "id": id,
                                                    "app_bundle_id": item_bundle_id
                                                }),
                                                cx,
                                            );
                                        })),
                                ),
                        );
                    }

                    for item in durable {
                        let item_idx = durable_item_counter;
                        durable_item_counter += 1;
                        let id = item["id"].as_str().unwrap_or_default().to_owned();
                        let text = item["text"].as_str().unwrap_or_default().to_owned();
                        let observing = item["confidence"] == "medium";
                        let item_bundle_id = bundle_id.clone();
                        let (kind_label, kind_tone) = match item["kind"].as_str() {
                            Some("term") => (self.text("术语", "Term"), Tone::Neutral),
                            Some("entity") => (self.text("对象", "Entity"), Tone::Neutral),
                            Some("correction_hint") => {
                                (self.text("纠偏", "Correction"), Tone::Warning)
                            }
                            Some("style_preference") => (self.text("风格", "Style"), Tone::Success),
                            _ => (self.text("记忆", "Memory"), Tone::Neutral),
                        };
                        app_card = app_card.child(
                            h_flex()
                                .id(("app-durable-item", item_idx))
                                .test_support()
                                .w_full()
                                .min_w_0()
                                .items_center()
                                .gap_2()
                                .pt_1p5()
                                .border_t_1()
                                .border_color(cx.theme().border.opacity(0.45))
                                .child(badge(kind_label, kind_tone, cx).flex_shrink_0())
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .text_xs()
                                        .whitespace_normal()
                                        .child(text),
                                )
                                .when(observing, |row| {
                                    row.child(
                                        div()
                                            .flex_shrink_0()
                                            .text_size(px(11.))
                                            .text_color(cx.theme().muted_foreground)
                                            .child(self.text("观察中", "Observing")),
                                    )
                                })
                                .child(
                                    Button::new(("delete-app-durable", item_idx))
                                        .xsmall()
                                        .ghost()
                                        .icon(IconName::X)
                                        .accessibility_label(
                                            self.text("删除应用记忆", "Delete app memory item"),
                                        )
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.action(
                                                "deleteSemanticMemoryItem",
                                                json!({
                                                    "layer": "durable",
                                                    "id": id,
                                                    "app_bundle_id": item_bundle_id
                                                }),
                                                cx,
                                            );
                                        })),
                                ),
                        );
                    }
                }

                app_list = app_list.child(app_card);
            }

            apps_section = apps_section.child(app_list);
        }

        let mut long_section = v_flex().w_full().min_w_0().gap_2().child(
            h_flex()
                .w_full()
                .min_w_0()
                .justify_between()
                .items_center()
                .gap_2()
                .flex_wrap()
                .child(
                    div()
                        .text_xs()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(cx.theme().foreground)
                        .child(self.text("通用偏好", "General preferences")),
                )
                .child(
                    Button::new("clear-all-memory")
                        .xsmall()
                        .ghost()
                        .disabled(apps.is_empty() && long_term.is_empty())
                        .label(self.text("清空全部", "Clear all"))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.action("clearSemanticMemory", json!({"scope": "all"}), cx);
                        })),
                ),
        );

        if long_term.is_empty() {
            long_section = long_section.child(note(
                self.text(
                    "跨应用的常用领域和表达习惯会整理到这里，也可以手动添加。",
                    "Cross-app domains and style habits appear here, or you can add notes manually.",
                ),
                cx,
            ));
        } else {
            let mut list = v_flex()
                .w_full()
                .min_w_0()
                .px_2p5()
                .py_1()
                .rounded(cx.theme().radius)
                .bg(cx.theme().group_box.opacity(0.85))
                .border_1()
                .border_color(cx.theme().border.opacity(0.65));
            for (idx, item) in long_term.iter().enumerate() {
                let id = item["id"].as_str().unwrap_or_default().to_owned();
                let text = item["text"].as_str().unwrap_or_default().to_owned();
                let manual = item["manual"] == true;
                let (tag_label, tag_tone) = if manual {
                    (self.text("手动", "Manual"), Tone::Primary)
                } else {
                    match item["kind"].as_str() {
                        Some("identity") => (self.text("身份", "Identity"), Tone::Neutral),
                        Some("domain") => (self.text("领域", "Domain"), Tone::Neutral),
                        Some("term") => (self.text("术语", "Term"), Tone::Neutral),
                        Some("style_preference") => (self.text("风格", "Style"), Tone::Success),
                        Some("user_note") => (self.text("笔记", "Note"), Tone::Primary),
                        _ => (self.text("偏好", "Preference"), Tone::Neutral),
                    }
                };
                list = list.child(
                    h_flex()
                        .id(("long-memory-item", idx))
                        .test_support()
                        .w_full()
                        .min_w_0()
                        .items_center()
                        .gap_2()
                        .py_1p5()
                        .when(idx > 0, |row| {
                            row.border_t_1()
                                .border_color(cx.theme().border.opacity(0.45))
                        })
                        .child(badge(tag_label, tag_tone, cx).flex_shrink_0())
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .text_xs()
                                .whitespace_normal()
                                .child(text),
                        )
                        .child(
                            Button::new(("delete-long-memory", idx))
                                .xsmall()
                                .ghost()
                                .icon(IconName::X)
                                .accessibility_label(
                                    self.text("删除通用偏好", "Delete general preference"),
                                )
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.action(
                                        "deleteSemanticMemoryItem",
                                        json!({"layer": "long_term", "id": id}),
                                        cx,
                                    );
                                })),
                        ),
                );
            }
            long_section = long_section.child(list);
        }

        if let Some(note_input) = &self.memory_note_input {
            let empty = note_input.read(cx).value().trim().is_empty();
            long_section = long_section.child(
                h_flex()
                    .w_full()
                    .min_w_0()
                    .gap_2()
                    .items_center()
                    .when(self.narrow, |row| row.flex_col().items_stretch())
                    .child(
                        Input::new(note_input)
                            .id("semantic-memory-note-input")
                            .aria_label(self.text("添加长期偏好", "Add long-term preference"))
                            .accessibility_id("semantic-memory-note-input")
                            .flex_1()
                            .min_w_0(),
                    )
                    .child(
                        Button::new("add-semantic-memory-note")
                            .small()
                            .disabled(empty)
                            .label(self.text("添加偏好", "Add preference"))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.submit_memory_note(window, cx);
                            })),
                    ),
            );
        }

        let mut meta_parts = Vec::new();
        if last_updated > 0.0 {
            let when = readable_unix_timestamp(last_updated, std::time::SystemTime::now(), english);
            meta_parts.push(if english {
                format!("Updated {when}")
            } else {
                format!("最近整理：{when}")
            });
        } else {
            meta_parts.push(self.text("尚未整理", "Not organized yet").to_owned());
        }
        if pending_count > 0 {
            meta_parts.push(if english {
                format!("{pending_count} pending")
            } else {
                format!("待整理 {pending_count} 条")
            });
        }
        if total_cost > 0.0 {
            let cost_str = money(total_cost);
            meta_parts.push(if english {
                format!("Cost {cost_str}")
            } else {
                format!("累计整理 {cost_str}")
            });
        }

        let controls_section = v_flex()
            .w_full()
            .min_w_0()
            .gap_2()
            .child(
                h_flex()
                    .w_full()
                    .min_w_0()
                    .justify_between()
                    .items_center()
                    .gap_2()
                    .flex_wrap()
                    .child(
                        div()
                            .id("semantic-memory-meta")
                            .test_support()
                            .text_xs()
                            .whitespace_normal()
                            .text_color(cx.theme().muted_foreground)
                            .child(meta_parts.join(" · ")),
                    )
                    .child(
                        Button::new("refresh-semantic-memory")
                            .xsmall()
                            .disabled(digesting)
                            .label(if digesting {
                                self.text("整理中…", "Refreshing…")
                            } else {
                                self.text("立即整理一次", "Refresh now")
                            })
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.action("refreshSemanticMemory", json!({}), cx);
                            })),
                    ),
            )
            .when_some(last_error, |col, err| {
                col.child(
                    div()
                        .id("semantic-memory-error")
                        .test_support()
                        .text_xs()
                        .whitespace_normal()
                        .text_color(cx.theme().red)
                        .child(err.to_owned()),
                )
            });

        v_flex()
            .id("semantic-memory-panel")
            .test_support()
            .w_full()
            .min_w_0()
            .gap_3()
            .p_3()
            .rounded(px(10.))
            .bg(cx.theme().popover.opacity(0.65))
            .border_1()
            .border_color(cx.theme().border.opacity(0.75))
            .child(apps_section)
            .child(row_divider(cx))
            .child(long_section)
            .child(row_divider(cx))
            .child(controls_section)
    }
}
