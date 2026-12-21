// SPDX-License-Identifier: GPL-3.0-only
//! Native Tahoe settings views, backed by the existing desktop settings contracts.
use super::{
    Control, MicState, SearchTarget, Settings, calibration,
    components::{
        Tone, advanced_section_divider, badge, banner, bytes, card, disclosure_header,
        disclosure_subheading, format_db_from_linear, keycap, literal_markdown, localized_mode,
        localized_status, money, number, readable_timestamp, readable_unix_timestamp, readout,
        recessed_disclosure_card, row_divider, row_icon_anchor, section_heading, status_dot,
        summary_strip, titled_card,
    },
    schema::{self, Kind, Tab, get},
    shortcut,
};
use gpui_kit::assets::IconName;
use gpui_kit::component::{
    ActiveTheme, Disableable, Icon, Selectable, Sizable,
    button::{Button, ButtonVariants},
    h_flex,
    input::{Input, Textarea},
    progress::Progress,
    select::Select,
    slider::Slider,
    switch::Switch,
    text::TextView,
    v_flex,
};
use gpui_kit::prelude::FluentBuilder;
use gpui_kit::*;
use serde_json::{Value, json};

fn gradient(top: u32, bottom: u32) -> Background {
    linear_gradient(
        145.,
        linear_color_stop(rgb(top), 0.),
        linear_color_stop(rgb(bottom), 1.),
    )
}

fn app_icon(id: &str, edge: f32) -> Img {
    img(SharedString::from(format!("icons/{id}.png")))
        .size(px(edge))
        .rounded(px(edge / 3.5))
        .flex_shrink_0()
}

fn tile(id: impl Into<ElementId>, label: &'static str, selected: bool, cx: &App) -> Button {
    let dark = cx.theme().mode.is_dark();
    Button::new(id)
        .ghost()
        .w_full()
        .rounded(px(10.))
        .selected(selected)
        .border_2()
        .border_color(if selected {
            cx.theme().primary
        } else {
            cx.theme().border.opacity(if dark { 0.85 } else { 0.7 })
        })
        .accessibility_label(label)
}

fn tile_caption(label: &'static str, selected: bool, cx: &App) -> Div {
    div()
        .text_size(px(12.))
        .text_center()
        .text_color(if selected {
            cx.theme().primary
        } else {
            cx.theme().muted_foreground
        })
        .font_weight(if selected {
            FontWeight::SEMIBOLD
        } else {
            FontWeight::NORMAL
        })
        .child(label)
}

fn waveform(heights: &[u8], width: f32) -> Div {
    waveform_with_color(heights, width, rgb(0xffffff).into())
}

fn waveform_with_color(heights: &[u8], width: f32, color: Hsla) -> Div {
    h_flex()
        .h(px(22.))
        .items_center()
        .gap(px(width + 1.))
        .children(heights.iter().map(|&height| {
            div()
                .w(px(width))
                .h(px(f32::from(height)))
                .rounded_full()
                .bg(color)
        }))
}

fn mini_window(scheme: &str) -> Div {
    let dot_bar = h_flex().gap(px(2.)).p_1().children(
        [0xff5f57, 0xfebc2e, 0x28c840]
            .map(|color| div().size(px(3.5)).rounded_full().bg(rgb(color))),
    );
    div()
        .w(px(54.))
        .h(px(38.))
        .rounded(px(6.))
        .shadow_xs()
        .border_1()
        .border_color(rgba(0x00000022))
        .bg(match scheme {
            "light" => rgb(0xffffff).into(),
            "dark" => rgb(0x2c2c2e).into(),
            _ => linear_gradient(
                115.,
                linear_color_stop(rgb(0xffffff), 0.49),
                linear_color_stop(rgb(0x2c2c2e), 0.51),
            ),
        })
        .child(dot_bar)
        .child(
            v_flex()
                .ml(px(16.))
                .mr_1p5()
                .mt(px(1.))
                .gap(px(3.))
                .children([0.65_f32, 0.45].map(|w| {
                    div()
                        .w(relative(w))
                        .h(px(5.))
                        .rounded(px(2.))
                        .bg(rgba(0x8e8e9366))
                })),
        )
}

fn mini_material_preview(glass: bool, dark: bool) -> Div {
    let card_bg = if glass {
        if dark {
            rgba(0x3c3c44b8)
        } else {
            rgba(0xffffffa8)
        }
    } else if dark {
        rgb(0x2c2c2e)
    } else {
        rgb(0xffffff)
    };
    let card_border = if glass {
        if dark {
            rgba(0xffffff38)
        } else {
            rgba(0xffffffd8)
        }
    } else if dark {
        rgba(0xffffff1a)
    } else {
        rgba(0x0000001a)
    };
    div()
        .relative()
        .w(px(66.))
        .h(px(38.))
        .rounded(px(7.))
        .overflow_hidden()
        .border_1()
        .border_color(rgba(0x00000018))
        .bg(if glass {
            if dark {
                linear_gradient(
                    135.,
                    linear_color_stop(rgb(0x2d4a6f), 0.0),
                    linear_color_stop(rgb(0x454f5e), 1.0),
                )
            } else {
                linear_gradient(
                    135.,
                    linear_color_stop(rgb(0xc8dff8), 0.0),
                    linear_color_stop(rgb(0xe8eef5), 1.0),
                )
            }
        } else if dark {
            rgb(0x1e1e1f).into()
        } else {
            rgb(0xf2f2f7).into()
        })
        .when(glass, |bg| {
            bg.child(
                div()
                    .absolute()
                    .left(px(-6.))
                    .top(px(-8.))
                    .size(px(34.))
                    .rounded_full()
                    .bg(rgba(0x007aff52)),
            )
            .child(
                div()
                    .absolute()
                    .right(px(-4.))
                    .bottom(px(-8.))
                    .size(px(30.))
                    .rounded_full()
                    .bg(rgba(0x5ac8fa4d)),
            )
        })
        .child(
            div()
                .absolute()
                .left(px(10.))
                .top(px(8.))
                .right(px(10.))
                .bottom(px(8.))
                .rounded(px(5.))
                .border_1()
                .border_color(card_border)
                .bg(card_bg)
                .shadow_xs()
                .flex()
                .items_center()
                .px_2()
                .gap_1()
                .child(
                    div()
                        .w(px(12.))
                        .h(px(3.))
                        .rounded_full()
                        .bg(rgba(0x8e8e9399)),
                )
                .child(div().flex_1().h(px(3.)).rounded_full().bg(rgba(0x8e8e9344))),
        )
}

/// Shared card surface used by sibling submodules such as `scenes.rs`.
pub(super) fn panel(cx: &App) -> Div {
    card(cx)
}

/// Shared titled section wrapper used by sibling submodules such as `scenes.rs`.
pub(super) fn titled(title: impl Into<SharedString>, content: Div, cx: &App) -> Div {
    v_flex()
        .w_full()
        .min_w_0()
        .gap_2()
        .child(section_heading(title, cx))
        .child(content)
}

/// Wrapping horizontal action row used by sibling submodules such as `scenes.rs`.
pub(super) fn actions() -> Div {
    h_flex().gap_2().flex_wrap().items_center()
}

/// Muted helper note used by sibling submodules such as `scenes.rs`.
pub(super) fn note(text: impl Into<SharedString>, cx: &App) -> Div {
    div()
        .text_size(px(11.5))
        .whitespace_normal()
        .text_color(cx.theme().muted_foreground)
        .child(text.into())
}

#[derive(Default)]
pub(super) struct HistoryCache {
    pub query: String,
    indices: Vec<usize>,
    rows: Vec<HistorySearchRow>,
    billing: [f64; 3],
    estimated: bool,
}

struct HistorySearchRow {
    id: String,
    failed: bool,
    partial: bool,
    meeting: bool,
    text: Vec<String>,
}

impl HistorySearchRow {
    fn new(record: &Value) -> Self {
        fn collect(value: &Value, text: &mut Vec<String>) {
            match value {
                Value::String(value) => text.push(value.to_lowercase()),
                Value::Array(items) => items.iter().for_each(|item| collect(item, text)),
                Value::Object(fields) => fields.values().for_each(|value| collect(value, text)),
                _ => {}
            }
        }
        let mut text = Vec::new();
        for key in [
            "final_text",
            "transcript",
            "raw_text",
            "error",
            "timestamp",
            "created_at",
            "asr_model",
            "mode",
            "status",
            "id",
            "meeting",
        ] {
            collect(&record[key], &mut text);
        }
        Self {
            id: record["id"].as_str().unwrap_or_default().to_owned(),
            failed: record["status"] == "failed",
            partial: record["status"] == "partial",
            meeting: record["mode"] == "meeting" || record["meeting"].is_object(),
            text,
        }
    }

    fn matches(&self, query: &str) -> bool {
        query.is_empty() || self.text.iter().any(|text| text.contains(query))
    }
}

impl HistoryCache {
    pub fn rebuild(&mut self, recordings: &[Value]) {
        self.rows = recordings.iter().map(HistorySearchRow::new).collect();
        self.billing = [0.; 3];
        self.estimated = false;
        for record in recordings {
            let billing = &record["billing"];
            for (total, key) in
                self.billing
                    .iter_mut()
                    .zip(["total_cost_cny", "asr_cost_cny", "polish_cost_cny"])
            {
                *total += number(&billing[key]);
            }
            self.estimated |= billing["estimated"] == true;
        }
    }

    pub fn update_indices(&mut self, filter: &str, focus: Option<&str>) {
        self.indices.clear();
        self.indices
            .extend(self.rows.iter().enumerate().filter_map(|(index, row)| {
                let matches_filter = match filter {
                    "failed" => row.failed,
                    "partial" => row.partial,
                    "meeting" => row.meeting,
                    _ => true,
                };
                (matches_filter && row.matches(&self.query)).then_some(index)
            }));
        if let Some(focus) = focus
            && let Some(position) = self
                .indices
                .iter()
                .position(|&index| self.rows[index].id == focus)
        {
            self.indices[..=position].rotate_right(1);
        }
    }
}
pub(super) struct MicMeterView {
    rms: f64,
    ceiling: f64,
    english: bool,
    id: &'static str,
    phase: Option<calibration::Phase>,
}

impl MicMeterView {
    pub fn new(id: &'static str) -> Self {
        Self {
            rms: 0.,
            ceiling: -6.,
            english: false,
            id,
            phase: None,
        }
    }

    pub fn set_rms(&mut self, rms: f64, cx: &mut Context<Self>) {
        if self.rms != rms {
            self.rms = rms;
            cx.notify();
        }
    }

    pub fn configure(
        &mut self,
        ceiling: f64,
        english: bool,
        phase: Option<calibration::Phase>,
        cx: &mut Context<Self>,
    ) {
        if (self.ceiling, self.english, self.phase) != (ceiling, english, phase) {
            self.ceiling = ceiling;
            self.english = english;
            self.phase = phase;
            cx.notify();
        }
    }
}

impl Render for MicMeterView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (zh, en) = match self.phase {
            Some(calibration::Phase::Quiet) => (
                "步骤 1/2：请保持房间安静（3 秒）",
                "Step 1/2: Stay quiet (3 seconds)",
            ),
            Some(calibration::Phase::Whisper) => (
                "步骤 2/2：请轻声朗读参考句（4.5 秒）",
                "Step 2/2: Whisper the phrase (4.5 seconds)",
            ),
            None => ("正在试音，请轻声说一句话…", "Listening, whisper a phrase…"),
        };
        let heading = if self.phase.is_some() {
            div().text_sm().font_weight(FontWeight::SEMIBOLD)
        } else {
            div().text_xs().font_weight(FontWeight::MEDIUM)
        };
        v_flex()
            .w_full()
            .gap_2p5()
            .child(
                h_flex()
                    .justify_between()
                    .items_center()
                    .child(heading.child(if self.english { en } else { zh }))
                    .child(
                        div()
                            .text_xs()
                            .font_family(cx.theme().mono_font_family.clone())
                            .text_color(cx.theme().muted_foreground)
                            .child(format!("{:.1} dBFS", calibration::dbfs(self.rms))),
                    ),
            )
            .child(
                Progress::new(self.id)
                    .accessibility_label(if self.english {
                        "Microphone level"
                    } else {
                        "麦克风电平"
                    })
                    .value(calibration::waveform(self.rms, self.ceiling) * 100.),
            )
    }
}

impl Settings {
    pub(super) fn field_row(
        &self,
        key: &'static str,
        bottom_border: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let field = *schema::FIELDS
            .iter()
            .find(|field| field.key == key)
            .expect("settings field exists");
        let title = field.title(self.english());
        let disabled = self.disabled(key);
        let full_width = matches!(field.kind, Kind::Text | Kind::List);
        let control_width = if self.narrow { 260. } else { 290. };
        let element = match &self.controls[key] {
            Control::Toggle => Switch::new(key)
                .accessibility_label(title)
                .checked(get(self.config(), key) == true)
                .disabled(disabled)
                .on_change(cx.listener(move |this, checked, window, cx| {
                    this.set_config(key, json!(checked), window, cx)
                }))
                .into_any_element(),
            Control::Input(input) => {
                let input_w = if matches!(field.kind, Kind::Secret) {
                    if self.narrow { 196. } else { 230. }
                } else {
                    control_width
                };
                let mut element = Input::new(input)
                    .id(key)
                    .aria_label(title)
                    .accessibility_id(key)
                    .w(px(input_w))
                    .when(full_width, |input| input.w_full())
                    .disabled(disabled);
                if matches!(field.kind, Kind::Secret) {
                    element = element
                        .content_type(gpui_kit::component::input::InputContentType::Password);
                    h_flex()
                        .gap_2()
                        .flex_wrap()
                        .items_center()
                        .child(element)
                        .child(
                            Button::new("show-api-key")
                                .small()
                                .label(self.text(
                                    if self.show_key { "隐藏" } else { "显示" },
                                    if self.show_key { "Hide" } else { "Show" },
                                ))
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.show_key = !this.show_key;
                                    if let Some(Control::Input(input)) =
                                        this.controls.get("api_key")
                                    {
                                        input.update(cx, |input, cx| {
                                            input.set_masked(!this.show_key, window, cx)
                                        });
                                    }
                                    if this.show_key
                                        && get(this.config(), "_api_key_set") == true
                                        && get(this.config(), "api_key")
                                            .as_str()
                                            .unwrap_or_default()
                                            .is_empty()
                                    {
                                        this.action("revealApiKey", json!({}), cx);
                                    }
                                    if !this.show_key {
                                        this.snapshot["config"]["api_key"] = json!("");
                                        this.clear_key_input(window, cx);
                                    }
                                    cx.notify();
                                })),
                        )
                        .child(
                            Button::new("clear-api-key")
                                .small()
                                .label(self.text("清除", "Clear"))
                                .disabled(get(self.config(), "_api_key_set") != true)
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.set_config("api_key", json!(""), window, cx);
                                })),
                        )
                        .into_any_element()
                } else {
                    element.into_any_element()
                }
            }
            Control::Select(select) => Select::new(select)
                .id(key)
                .accessibility_label(title)
                .w(px(control_width))
                .disabled(disabled)
                .into_any_element(),
            Control::Slider(slider) => {
                let Kind::Slider { unit, .. } = field.kind else {
                    unreachable!()
                };
                let value = slider.read(cx).value().start();
                let track_w = if self.narrow { 153. } else { 177. };
                h_flex()
                    .gap_3()
                    .items_center()
                    .w(px(control_width))
                    .child(Slider::new(slider).w(px(track_w)).disabled(disabled))
                    .child(
                        div()
                            .text_xs()
                            .font_family(cx.theme().mono_font_family.clone())
                            .font_weight(FontWeight::MEDIUM)
                            .min_w(px(64.))
                            .child(if key == "audio.gain" {
                                format!("{value:+.0} dB · {:.1}×", 10_f32.powf(value / 20.))
                            } else if value.fract().abs() < 0.001 {
                                format!("{value:.0} {unit}")
                            } else {
                                format!("{value:.2} {unit}")
                            }),
                    )
                    .into_any_element()
            }
        };
        let hint = self.field_hint(key, field);
        let row_icon = (!field.advanced).then(|| schema::field_icon(key)).flatten();
        let featured = !field.advanced && schema::field_featured(key);
        let stack = (self.narrow && !matches!(field.kind, Kind::Toggle))
            || matches!(field.kind, Kind::Secret | Kind::Text | Kind::List);
        let row_id = SharedString::from(format!("setting-row-{key}"));
        let icon_id = SharedString::from(format!("setting-row-icon-{key}"));
        let anchor = self.scroll_anchor(row_id.as_ref(), cx);
        h_flex()
            .id(row_id)
            .relative()
            .test_support()
            .w_full()
            .min_w_0()
            .items_center()
            .justify_between()
            .gap_5()
            .when(stack, |row| row.flex_col().items_start().gap_2())
            .py_2p5()
            .when(bottom_border, |row| {
                row.border_b_1()
                    .border_color(cx.theme().border.opacity(0.7))
            })
            .when_some(anchor, |row, anchor| row.child(anchor))
            .child(
                h_flex()
                    .when(!stack, |label| label.flex_1())
                    .min_w_0()
                    .w_full()
                    .gap_2p5()
                    .when(hint.is_empty(), |label| label.items_center())
                    .when(!hint.is_empty(), |label| label.items_start())
                    .when_some(row_icon, |label, icon| {
                        label.child(
                            div()
                                .id(icon_id)
                                .test_support()
                                .flex_shrink_0()
                                .when(!hint.is_empty(), |tile| tile.pt_0p5())
                                .child(row_icon_anchor(icon, featured, cx)),
                        )
                    })
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_0p5()
                            .child(
                                div()
                                    .text_size(px(13.5))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child(title),
                            )
                            .when(!hint.is_empty(), |col| {
                                col.child(
                                    div()
                                        .text_size(px(11.5))
                                        .whitespace_normal()
                                        .text_color(if disabled {
                                            cx.theme().yellow
                                        } else {
                                            cx.theme().muted_foreground
                                        })
                                        .child(hint),
                                )
                            }),
                    ),
            )
            .child(
                div()
                    .flex_shrink_0()
                    .when(full_width, |container| container.w_full())
                    .child(element),
            )
            .into_any_element()
    }

    fn field_hint(&self, key: &'static str, field: schema::Field) -> &'static str {
        if key == "api_key" && get(self.config(), "_api_key_set") == true {
            return self.text(
                "密钥已保存。点击“显示”查看，或点击“清除”移除。",
                "API key saved locally. Click Show to view or Clear to remove.",
            );
        }
        if matches!(
            key,
            "audio.gain"
                | "audio.soft_limiter"
                | "audio.noise_gate"
                | "audio.noise_gate_threshold_db"
        ) && get(self.config(), "audio.gain_mode") == "automatic"
            && self.snapshot["audio_input_status"]["gain_control"] == "apple_agc"
        {
            return self.text(
                "当前由 Apple 自动增益接管，切换为“手动软件增益”后可调整。",
                "Managed by Apple AGC. Switch Gain control to Manual to adjust.",
            );
        }
        if key == "audio.noise_gate_threshold_db" && get(self.config(), "audio.noise_gate") == false
        {
            return self.text(
                "开启“降噪门”后可调整阈值。",
                "Enable Noise gate above to adjust the threshold.",
            );
        }
        if key == "audio.highpass_freq" && get(self.config(), "audio.highpass_filter") == false {
            return self.text(
                "开启“高通滤波”后可调整截止频率。",
                "Enable High-pass filter above to adjust cutoff frequency.",
            );
        }
        if key == "restore_clipboard" && get(self.config(), "auto_paste") == false {
            return self.text(
                "需先在“音频与快捷键”中开启“自动粘贴”才会生效。",
                "Requires Automatically paste results to be enabled in Input.",
            );
        }
        if key == "smart_context.boundary_adjustment_enabled"
            && get(self.config(), "cursor_context_enabled") == false
        {
            return self.text(
                "需先开启“读光标上下文”才会生效。",
                "Requires Read cursor context to be enabled.",
            );
        }
        if key.starts_with("audio.") && self.disabled(key) && self.audio_busy() {
            return self.text(
                "麦克风测试或录音进行中，设备与引擎参数暂时锁定。",
                "Device and engine controls are locked while recording is active.",
            );
        }
        field.hint(self.english())
    }

    fn field_group(&self, keys: &[&'static str], cx: &mut Context<Self>) -> Div {
        let len = keys.len();
        v_flex().w_full().min_w_0().children(
            keys.iter()
                .enumerate()
                .map(|(index, key)| self.field_row(key, index + 1 < len, cx)),
        )
    }

    pub(super) fn scroll_anchor(&self, target_id: &str, cx: &Context<Self>) -> Option<AnyElement> {
        if self.pending_scroll_target.as_deref() != Some(target_id) {
            return None;
        }
        let page_scroll = self.page_scroll.clone();
        let entity = cx.entity().downgrade();
        Some(
            canvas(
                move |bounds, window, cx| {
                    let viewport = page_scroll.bounds();
                    if viewport.size.height > px(0.) {
                        let current = page_scroll.offset();
                        let max_y = page_scroll.max_offset().y;
                        let desired_y = (current.y - (bounds.top() - viewport.top() - px(24.)))
                            .clamp(-max_y, px(0.));
                        if (desired_y - current.y).abs() > px(1.) {
                            page_scroll.set_offset(point(px(0.), desired_y));
                            window.refresh();
                        }
                    }
                    let entity = entity.clone();
                    cx.defer(move |cx| {
                        let _ = entity.update(cx, |this, _| {
                            this.pending_scroll_target = None;
                        });
                    });
                },
                |_, _, _, _| {},
            )
            .absolute()
            .top_0()
            .left_0()
            .w_0()
            .h_0()
            .into_any_element(),
        )
    }

    pub(super) fn advanced_divider(&self, cx: &App) -> impl IntoElement {
        advanced_section_divider(self.text("高级选项", "Advanced"), cx)
            .id("advanced-section-divider")
            .test_support()
    }

    pub(super) fn disclosure(
        &self,
        section: &'static str,
        title: &'static str,
        summary: String,
        body: impl FnOnce(&Self, &mut Context<Self>) -> Div,
        cx: &mut Context<Self>,
    ) -> Div {
        let expanded = self.section_expanded(section);
        let id = SharedString::from(format!("disclosure-{section}"));
        let anchor = self.scroll_anchor(id.as_ref(), cx);
        let mut container = recessed_disclosure_card(cx)
            .relative()
            .gap_2()
            .when_some(anchor, |card, anchor| card.child(anchor))
            .child(disclosure_header(
                id,
                title,
                summary,
                expanded,
                self.narrow,
                cx.listener(move |this, _, _, cx| this.toggle_section(section, cx)),
                cx,
            ));
        if expanded {
            container = container.child(
                v_flex()
                    .w_full()
                    .min_w_0()
                    .gap_2p5()
                    .pt_2()
                    .border_t_1()
                    .border_color(cx.theme().border.opacity(0.6))
                    .child(body(self, cx)),
            );
        }
        container
    }

    // -------------------------------------------------------------------------
    // Voice engine and runtime readiness
    // -------------------------------------------------------------------------
    fn engine_page(&self, attention: usize, cx: &mut Context<Self>) -> Div {
        let input = &self.snapshot["audio_input_status"];
        let preset_label = self.active_audio_preset_short_label();
        let hero = card(cx)
            .child(
                h_flex()
                    .items_center()
                    .gap_2p5()
                    .flex_wrap()
                    .child(self.active_icon(40.))
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_0p5()
                            .child(
                                div()
                                    .text_sm()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child(self.text("Vocal More", "Vocal More")),
                            )
                            .child(
                                div()
                                    .id("readiness-summary")
                                    .child(note(self.engine_state(attention), cx)),
                            ),
                    )
                    .child(
                        Button::new("home-refresh-env")
                            .small()
                            .rounded(px(7.))
                            .label(self.text("刷新状态", "Refresh status"))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.action("refreshEnvironment", json!({}), cx);
                                this.action("refreshDevices", json!({}), cx);
                            })),
                    ),
            )
            .child(
                div()
                    .id("home-summary-strip")
                    .test_support()
                    .w_full()
                    .min_w_0()
                    .child(summary_strip(
                        [
                            (
                                self.text("触发方式", "Trigger"),
                                self.home_trigger_summary(),
                            ),
                            (
                                self.text("声音预设", "Voice preset"),
                                preset_label.to_owned(),
                            ),
                            (
                                self.text("润色风格", "Polish style"),
                                self.home_polish_summary().to_owned(),
                            ),
                        ],
                        false,
                        cx,
                    )),
            );
        let detected_device = input["device_name"]
            .as_str()
            .filter(|name| !name.is_empty());
        let input_summary = match detected_device {
            Some(name) => format!("{name} · {preset_label}"),
            None => self.text("未检测到设备", "No input detected").to_owned(),
        };
        let recording = matches!(self.mic, MicState::Starting | MicState::Recording);
        let quick_input = card(cx)
            .child(
                h_flex()
                    .items_center()
                    .gap_2p5()
                    .flex_wrap()
                    .child(
                        h_flex()
                            .flex_1()
                            .min_w_0()
                            .items_center()
                            .gap_2p5()
                            .child(row_icon_anchor(IconName::Mic, false, cx))
                            .child(
                                v_flex()
                                    .flex_1()
                                    .min_w_0()
                                    .gap_0p5()
                                    .child(
                                        div().text_sm().font_weight(FontWeight::SEMIBOLD).child(
                                            self.text("当前输入设备", "Current input device"),
                                        ),
                                    )
                                    .child(note(input_summary, cx)),
                            ),
                    )
                    .child(
                        Button::new("home-goto-audio")
                            .small()
                            .rounded(px(7.))
                            .icon(IconName::Info)
                            .accessibility_label(self.text("音频设置", "Audio settings"))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.switch_tab(Tab::Audio, window, cx)
                            })),
                    )
                    .when(
                        !recording && !self.mic_playable && self.mic_error.is_none(),
                        |row| row.child(self.mic_start_button(cx)),
                    ),
            )
            .when(
                recording || self.mic_playable || self.mic_error.is_some(),
                |card| card.child(self.mic_card_body(true, cx)),
            );

        let mut status = card(cx).gap_0().py_1();
        let checks = [
            (
                "microphone_permission",
                "麦克风权限",
                "Microphone permission",
            ),
            ("accessibility", "辅助功能权限", "Accessibility permission"),
            (
                "screen_recording",
                "屏幕录制权限",
                "Screen Recording permission",
            ),
            (
                "hotkey_listener",
                "全局快捷键监听",
                "Global hotkey listener",
            ),
            ("input_device", "输入设备可用性", "Input availability"),
        ];
        for (index, (key, zh, en)) in checks.into_iter().enumerate() {
            let state = self
                .array("environment_checks")
                .iter()
                .find(|check| check["key"] == key);
            let ok = state.is_some_and(|check| check["status"] == "ok");
            let message = if ok
                && matches!(
                    key,
                    "microphone_permission" | "accessibility" | "screen_recording"
                ) {
                self.text("已授权", "Authorized")
            } else if ok {
                self.text("就绪", "Ready")
            } else if key == "screen_recording"
                && get(self.config(), "screen_context_enabled") != true
            {
                self.text("按需授权", "Optional")
            } else if state.is_some_and(|check| check["status"] == "error") {
                self.text("需要处理", "Needs attention")
            } else {
                self.text("尚未确认", "Unverified")
            };
            let value = h_flex()
                .gap_1p5()
                .items_center()
                .child(status_dot(
                    if ok {
                        Tone::Success
                    } else if key == "screen_recording"
                        && get(self.config(), "screen_context_enabled") != true
                    {
                        Tone::Neutral
                    } else {
                        Tone::Warning
                    },
                    cx,
                ))
                .child(div().text_sm().child(message))
                .when(!ok && key == "microphone_permission", |row| {
                    row.child(
                        Button::new("home-fix-mic")
                            .xsmall()
                            .label(self.text("授权麦克风", "Grant Microphone"))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.action("openMicrophoneSettings", json!({}), cx);
                            })),
                    )
                })
                .when(!ok && key == "accessibility", |row| {
                    row.child(
                        Button::new("home-fix-ax-accessibility")
                            .xsmall()
                            .label(self.text("授权辅助功能", "Grant Accessibility"))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.action("openAccessibilitySettings", json!({}), cx);
                            })),
                    )
                })
                .when(!ok && key == "screen_recording", |row| {
                    row.child(
                        Button::new("home-fix-screen-recording")
                            .xsmall()
                            .label(self.text("授权屏幕录制", "Grant Screen Recording"))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.action("openScreenRecordingSettings", json!({}), cx);
                            })),
                    )
                });
            status = status.child(
                h_flex()
                    .py_2p5()
                    .gap_2()
                    .justify_between()
                    .items_center()
                    .flex_wrap()
                    .child(
                        div()
                            .text_sm()
                            .font_weight(FontWeight::MEDIUM)
                            .child(self.text(zh, en)),
                    )
                    .child(value),
            );
            if index + 1 < checks.len() {
                status = status.child(row_divider(cx));
            }
        }
        status = status.child(row_divider(cx)).child(
            h_flex()
                .w_full()
                .min_w_0()
                .py_2()
                .justify_between()
                .items_center()
                .flex_wrap()
                .gap_2()
                .child(div().flex_1().min_w_0().child(note(
                    self.text(
                        "排查丢块、回声消除或采样率",
                        "Inspect drops, echo cancellation, or sample rates",
                    ),
                    cx,
                )))
                .child(
                    Button::new("home-goto-audio-diagnostics")
                        .xsmall()
                        .ghost()
                        .label(self.text("查看采集诊断", "Audio diagnostics"))
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.navigate_to_target(
                                SearchTarget {
                                    tab: Tab::Audio,
                                    dict_sub_tab: None,
                                    disclosure: Some("audio-diagnostics"),
                                    scroll_target: Some(SharedString::from(
                                        "disclosure-audio-diagnostics",
                                    )),
                                },
                                window,
                                cx,
                            );
                        })),
                ),
        );
        let active_scene = self.active_dictation_scene_name();
        // Quick Controls 3-card grid
        let active_preset = self.active_audio_preset();
        let active_device = self.snapshot["audio_input_status"]["device_name"]
            .as_str()
            .filter(|s| !s.is_empty())
            .or_else(|| get(self.config(), "audio.input_device").as_str())
            .unwrap_or_else(|| self.text("系统默认麦克风", "System default mic"))
            .to_owned();

        let scene_card = card(cx)
            .flex_1()
            .gap_2p5()
            .child(
                h_flex()
                    .justify_between()
                    .items_center()
                    .child(
                        div()
                            .text_xs()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(cx.theme().muted_foreground)
                            .child(self.text("声音场景", "Voice scene")),
                    )
                    .child(
                        Button::new("home-open-audio")
                            .xsmall()
                            .ghost()
                            .label(self.text("详情", "Details"))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.switch_tab(Tab::Audio, window, cx)
                            })),
                    ),
            )
            .child(
                Button::new("home-calibrate")
                    .xsmall()
                    .label(self.text("低声校准", "Whisper calibration"))
                    .disabled(self.audio_busy())
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.calibration.open = true;
                        cx.notify();
                    })),
            )
            .child(
                h_flex().gap_1().flex_wrap().children(
                    [
                        ("whisper", "低声", "Whisper"),
                        ("normal", "正常", "Normal"),
                        ("noisy", "嘈杂", "Noisy"),
                        ("cardioid", "心形麦", "Cardioid"),
                    ]
                    .into_iter()
                    .map(|(id, zh, en)| {
                        Button::new(SharedString::from(format!("home-preset-{id}")))
                            .xsmall()
                            .label(self.text(zh, en))
                            .selected(active_preset == Some(id))
                            .disabled(self.audio_busy())
                            .on_click(
                                cx.listener(move |this, _, window, cx| this.preset(id, window, cx)),
                            )
                    }),
                ),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .child(active_device),
            );

        let polish_on = get(self.config(), "enable_polish") == true;
        let polish_summary = if polish_on {
            match self.active_polish_style() {
                Some("structured") => self.text("清晰结构化", "Structured"),
                Some("technical") => self.text("技术文档", "Technical"),
                Some("chat") => self.text("轻松聊天", "Casual chat"),
                Some("prompt") => self.text("AI 提示词", "AI prompt"),
                Some("minimal") => self.text("原话轻修", "Light clean"),
                _ => self.text("自定义风格", "Custom style"),
            }
        } else {
            self.text("已关闭", "Off")
        };
        let polish_card = card(cx)
            .flex_1()
            .gap_2p5()
            .child(
                h_flex()
                    .justify_between()
                    .items_center()
                    .child(
                        div()
                            .text_xs()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(cx.theme().muted_foreground)
                            .child(self.text("文本润色", "Polish")),
                    )
                    .child(
                        Switch::new("home-enable-polish")
                            .accessibility_label(self.text("文本润色", "Polish"))
                            .checked(polish_on)
                            .on_change(cx.listener(|this, checked, window, cx| {
                                this.set_config("enable_polish", json!(checked), window, cx)
                            })),
                    ),
            )
            .child(
                div()
                    .text_sm()
                    .font_weight(FontWeight::MEDIUM)
                    .child(polish_summary),
            )
            .child(
                Button::new("home-goto-ai")
                    .xsmall()
                    .ghost()
                    .justify_start()
                    .label(self.text("润色风格与提示词", "Polish style and prompts"))
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.switch_tab(Tab::Recognition, window, cx)
                    })),
            );

        let screen_on = get(self.config(), "screen_context_enabled") == true;
        let cursor_on = get(self.config(), "cursor_context_enabled") == true;
        let prediction_on = get(self.config(), "smart_context.prediction_enabled") != false;
        let memory_on = get(self.config(), "semantic_memory.enabled") == true;
        let mut active_sources = Vec::new();
        if cursor_on {
            active_sources.push(self.text("光标", "Cursor"));
        }
        if screen_on {
            active_sources.push(self.text("窗口", "Window"));
        }
        if memory_on {
            active_sources.push(self.text("记忆", "Memory"));
        }
        if prediction_on && (cursor_on || memory_on || active_scene.is_some()) {
            active_sources.push(self.text("预测", "Prediction"));
        }
        let context_summary = if active_sources.is_empty() {
            self.text("仅使用语音", "Voice only").to_owned()
        } else {
            active_sources.join(" · ")
        };
        let screen_card = card(cx)
            .flex_1()
            .gap_2p5()
            .child(
                h_flex()
                    .justify_between()
                    .items_center()
                    .child(
                        div()
                            .text_xs()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(cx.theme().muted_foreground)
                            .child(self.text("智能上下文", "Smart context")),
                    )
                    .child(
                        Switch::new("home-screen-context")
                            .accessibility_label(self.text("看当前窗口", "Window context"))
                            .checked(screen_on)
                            .on_change(cx.listener(|this, checked, window, cx| {
                                this.set_config(
                                    "screen_context_enabled",
                                    json!(checked),
                                    window,
                                    cx,
                                )
                            })),
                    ),
            )
            .child(
                div()
                    .text_sm()
                    .font_weight(FontWeight::MEDIUM)
                    .child(context_summary),
            )
            .child(
                Button::new("home-goto-smart-context")
                    .xsmall()
                    .ghost()
                    .justify_start()
                    .label(if let Some(scene) = &active_scene {
                        SharedString::from(format!("{}: {scene}", self.text("听写场景", "Scene")))
                    } else {
                        SharedString::from(
                            self.text("上下文、预测与记忆", "Context, prediction & memory"),
                        )
                    })
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.switch_tab(Tab::SmartContext, window, cx)
                    })),
            );

        let quick_grid = if self.narrow {
            v_flex()
                .gap_3()
                .child(scene_card)
                .child(polish_card)
                .child(screen_card)
        } else {
            h_flex()
                .gap_3()
                .items_stretch()
                .child(scene_card)
                .child(polish_card)
                .child(screen_card)
        };

        // Recent 3 recordings card
        let mut recent = card(cx).gap_2().child(
            h_flex()
                .justify_between()
                .items_center()
                .child(
                    div()
                        .text_sm()
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(self.text("最近转写", "Recent transcripts")),
                )
                .child(
                    Button::new("home-view-history")
                        .xsmall()
                        .ghost()
                        .label(self.text("查看全部", "View all"))
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.switch_tab(Tab::History, window, cx)
                        })),
                ),
        );

        let recordings = self.array("recordings");
        if recordings.is_empty() {
            recent = recent.child(
                div()
                    .py_3()
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .child(self.text(
                        "还没有录音记录。按住 Fn 轻声说一句话，结果会出现在这里。",
                        "No recordings yet. Hold Fn and whisper something to see it here.",
                    )),
            );
        } else {
            for (index, record) in recordings.iter().take(3).enumerate() {
                let id = record["id"].as_str().unwrap_or_default().to_owned();
                let timestamp = readable_timestamp(
                    record["created_at"]
                        .as_str()
                        .or(record["timestamp"].as_str())
                        .unwrap_or(""),
                );
                let duration = record
                    .get("duration_seconds")
                    .or(record.get("duration"))
                    .map(number)
                    .unwrap_or_default();
                let status = record["status"].as_str().unwrap_or("pending");
                let (_, status_tone) = localized_status(status, self.english());
                let transcript = super::history_text(record).unwrap_or_default();
                let error = record["error"].as_str().unwrap_or_default();
                let preview = if !transcript.is_empty() {
                    transcript.chars().take(120).collect::<String>()
                } else if !error.is_empty() {
                    error.to_owned()
                } else {
                    self.text("（无文本）", "(No text)").to_owned()
                };
                let copy_id = id.clone();
                let retry_id = id.clone();
                recent = recent.child(
                    h_flex()
                        .w_full()
                        .min_w_0()
                        .justify_between()
                        .items_start()
                        .gap_3()
                        .py_2()
                        .when(index > 0, |row| {
                            row.border_t_1()
                                .border_color(cx.theme().border.opacity(0.65))
                        })
                        .child(
                            v_flex()
                                .flex_1()
                                .min_w_0()
                                .gap_1()
                                .child(
                                    h_flex()
                                        .items_center()
                                        .gap_2()
                                        .child(status_dot(status_tone, cx))
                                        .child(
                                            div()
                                                .text_xs()
                                                .font_family(cx.theme().mono_font_family.clone())
                                                .text_color(cx.theme().muted_foreground)
                                                .child(format!("{timestamp} · {duration:.0}s")),
                                        ),
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .whitespace_normal()
                                        .text_color(if status == "failed" {
                                            cx.theme().red
                                        } else {
                                            cx.theme().foreground
                                        })
                                        .child(preview),
                                ),
                        )
                        .child(if status == "failed" {
                            Button::new(("home-retry", index))
                                .xsmall()
                                .primary()
                                .label(self.text("重试", "Retry"))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.action("retryTranscription", json!({"id": retry_id}), cx);
                                }))
                                .into_any_element()
                        } else {
                            Button::new(("home-copy", index))
                                .xsmall()
                                .label(self.text(
                                    if self.copied.as_deref() == Some(&id) {
                                        "已复制"
                                    } else {
                                        "复制"
                                    },
                                    if self.copied.as_deref() == Some(&id) {
                                        "Copied"
                                    } else {
                                        "Copy"
                                    },
                                ))
                                .disabled(transcript.is_empty())
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.action("copyTranscript", json!({"id": copy_id}), cx);
                                }))
                                .into_any_element()
                        }),
                );
            }
        }

        v_flex()
            .w_full()
            .min_w_0()
            .gap_4()
            .child(v_flex().gap_2p5().child(hero).child(quick_input))
            .child(titled(
                self.text("系统权限", "System permissions"),
                status,
                cx,
            ))
            .child(self.connection_card(cx))
            .child(quick_grid)
            .child(recent)
    }

    // -------------------------------------------------------------------------
    // 2. History (录音历史 — Content-First)
    // -------------------------------------------------------------------------
    fn history_page(&self, cx: &mut Context<Self>) -> Div {
        let storage = &self.snapshot["recording_storage"];
        let recordings = self.array("recordings");
        let [total, asr, polish] = self.history.billing;
        let total_label = if self.history.estimated {
            self.text("累计费用（含估算）", "Total cost incl. estimates")
        } else {
            self.text("累计费用", "Total cost")
        };

        // Compact search + filter toolbar
        let toolbar = h_flex()
            .w_full()
            .min_w_0()
            .gap_2()
            .when(self.narrow, |row| row.flex_col().items_stretch())
            .child(div().flex_1().min_w_0().child(self.filter_input(
                "history-filter",
                self.filter.as_ref().expect("history controls"),
                self.text("搜索录音文本", "Search recording text"),
                cx,
            )))
            .child(
                h_flex().gap_1().flex_shrink_0().children(
                    [
                        ("all", "全部", "All"),
                        ("failed", "失败", "Failed"),
                        ("partial", "部分", "Partial"),
                        ("meeting", "会议", "Meetings"),
                    ]
                    .into_iter()
                    .map(|(filter_id, zh, en)| {
                        Button::new(SharedString::from(format!(
                            "history-filter-btn-{filter_id}"
                        )))
                        .small()
                        .rounded(px(14.))
                        .ghost()
                        .label(self.text(zh, en))
                        .selected(self.history_filter == filter_id)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if this.history_filter != filter_id {
                                this.history_filter = filter_id;
                                this.history_page.reset();
                                this.refresh_history(false);
                                cx.notify();
                            }
                        }))
                    }),
                ),
            );

        // Lightweight single-line summary & storage bar
        let summary_bar = titled(
            self.text("费用与存储", "Billing and storage"),
            card(cx)
                .gap_2()
                .child(summary_strip(
                    [
                        (total_label, money(total)),
                        (self.text("识别费用", "Recognition"), money(asr)),
                        (self.text("润色费用", "Polish"), money(polish)),
                    ],
                    true,
                    cx,
                ))
                .child(row_divider(cx))
                .child(
                    h_flex()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .flex_wrap()
                        .child(
                            v_flex()
                                .flex_1()
                                .min_w_0()
                                .gap_0p5()
                                .child(
                                    div().text_sm().font_weight(FontWeight::SEMIBOLD).child(
                                        self.text("无损音频压缩", "Lossless audio compression"),
                                    ),
                                )
                                .child(note(
                                    format!(
                                        "{} {}/{} · {} {} · {} {}",
                                        self.text("已归档", "Archived"),
                                        number(&storage["compressed_count"]),
                                        number(&storage["recording_count"]),
                                        self.text("节省", "Saved"),
                                        bytes(&storage["bytes_saved"]),
                                        self.text("占用", "Stored"),
                                        bytes(&storage["stored_bytes"])
                                    ),
                                    cx,
                                )),
                        )
                        .child(
                            Button::new("compact-history")
                                .small()
                                .rounded(px(7.))
                                .label(if self.compacting {
                                    self.text("正在压缩…", "Compressing…")
                                } else {
                                    self.text("立即压缩", "Compress now")
                                })
                                .disabled(
                                    self.compacting || number(&storage["recording_count"]) <= 3.,
                                )
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.action("compactRecordingHistory", json!({}), cx);
                                })),
                        ),
                ),
            cx,
        );

        let mut page = v_flex()
            .w_full()
            .min_w_0()
            .gap_2p5()
            .child(summary_bar)
            .child(toolbar)
            .child(section_heading(
                self.text("最近录音", "Recent recordings"),
                cx,
            ));

        if self.pending_deletion.is_some() {
            page = page.child(
                h_flex()
                    .w_full()
                    .justify_between()
                    .items_center()
                    .px_3()
                    .py_2p5()
                    .rounded(cx.theme().radius)
                    .bg(cx.theme().yellow_light)
                    .border_1()
                    .border_color(cx.theme().yellow.opacity(0.4))
                    .child(div().text_xs().child(self.text(
                        "录音将于 5 秒后永久删除。",
                        "Recording will be deleted in 5 seconds.",
                    )))
                    .child(
                        Button::new("undo-deletion")
                            .xsmall()
                            .primary()
                            .label(self.text("撤销删除", "Undo delete"))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.pending_deletion = None;
                                cx.notify();
                            })),
                    ),
            );
        }

        let mut shown = 0;
        let range = self.history_page.range(self.history.indices.len());
        for &index in &self.history.indices[range.clone()] {
            let record = &recordings[index];
            let id = record["id"].as_str().unwrap_or_default().to_owned();
            if self
                .pending_deletion
                .as_ref()
                .is_some_and(|(pending, _)| pending == &id)
            {
                continue;
            }
            shown += 1;
            let status = record["status"].as_str().unwrap_or("pending");
            let mode = record["mode"].as_str().unwrap_or_default();
            let duration = record
                .get("duration_seconds")
                .or(record.get("duration"))
                .map(number)
                .unwrap_or_default();
            let timestamp = readable_timestamp(
                record["created_at"]
                    .as_str()
                    .or(record["timestamp"].as_str())
                    .unwrap_or(""),
            );
            let model = self
                .array("asr_models")
                .iter()
                .find(|model| model["id"] == record["asr_model"])
                .and_then(|model| model["display_name"].as_str())
                .or(record["asr_model"].as_str())
                .unwrap_or("—");
            let (status_label, status_tone) = if status == "partial" {
                (
                    if self.english() { "Partial" } else { "部分" },
                    Tone::Warning,
                )
            } else {
                localized_status(status, self.english())
            };
            let record_cost = number(&record["billing"]["total_cost_cny"]);

            let mut item = card(cx).id(("recording", index)).gap_2p5();
            if self.focus_recording.as_deref() == Some(&id) {
                item = item.border_color(cx.theme().primary);
            } else if status == "failed" {
                item = item.border_color(cx.theme().red.opacity(0.45));
            }

            // Recording actions
            let retrying = status == "retrying";
            let no_text = super::history_text(record).is_none();
            let play_id = id.clone();
            let retry_id = id.clone();
            let copy_id = id.clone();
            let delete_id = id.clone();
            let is_playing = self.playing.as_deref() == Some(&id);
            let is_copied = self.copied.as_deref() == Some(&id);

            let recording_actions = h_flex()
                .items_center()
                .gap_1()
                .child(
                    Button::new((
                        if is_playing {
                            "stopRecording"
                        } else {
                            "playRecording"
                        },
                        index,
                    ))
                    .xsmall()
                    .rounded(px(12.))
                    .size(px(24.))
                    .icon(if is_playing {
                        IconName::Square
                    } else {
                        IconName::Play
                    })
                    .accessibility_label(self.text(
                        if is_playing { "停止回放" } else { "回放" },
                        if is_playing { "Stop" } else { "Play" },
                    ))
                    .disabled(retrying)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        let act = if is_playing {
                            "stopRecording"
                        } else {
                            "playRecording"
                        };
                        this.action(act, json!({"id": play_id}), cx);
                    })),
                )
                .child(
                    Button::new(("copyTranscript", index))
                        .xsmall()
                        .rounded(px(12.))
                        .size(px(24.))
                        .icon(if is_copied {
                            IconName::Check
                        } else {
                            IconName::Copy
                        })
                        .accessibility_label(self.text(
                            if is_copied {
                                "已复制"
                            } else {
                                "复制文本"
                            },
                            if is_copied { "Copied" } else { "Copy" },
                        ))
                        .disabled(no_text)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.action("copyTranscript", json!({"id": copy_id}), cx);
                        })),
                )
                .child({
                    let btn = Button::new(("retryTranscription", index))
                        .xsmall()
                        .rounded(px(12.))
                        .size(px(24.))
                        .icon(IconName::RefreshCw)
                        .accessibility_label(self.text("重新识别", "Retry"))
                        .disabled(retrying)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.action("retryTranscription", json!({"id": retry_id}), cx);
                        }));
                    if status == "failed" {
                        btn.primary()
                    } else {
                        btn
                    }
                })
                .child(
                    Button::new(("delete-recording", index))
                        .xsmall()
                        .rounded(px(12.))
                        .size(px(24.))
                        .ghost()
                        .icon(IconName::Trash)
                        .accessibility_label(self.text("删除", "Delete"))
                        .disabled(retrying)
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.stage_delete(delete_id.clone(), window, cx);
                        })),
                );

            let duration = duration.max(0.) as u64;
            item = item.child(
                h_flex()
                    .w_full()
                    .justify_between()
                    .items_center()
                    .gap_2()
                    .flex_wrap()
                    .child(
                        h_flex()
                            .items_center()
                            .gap_1p5()
                            .flex_wrap()
                            .child(
                                div()
                                    .text_sm()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child(timestamp),
                            )
                            .child(note(
                                format!(
                                    "{} · {} · {}:{:02}",
                                    localized_mode(mode, self.english()),
                                    model,
                                    duration / 60,
                                    duration % 60
                                ),
                                cx,
                            ))
                            .child(badge(status_label, status_tone, cx)),
                    )
                    .child(recording_actions),
            );

            // Prominent transcript or error body
            if let Some(transcript) = super::history_text(record) {
                item = item.child(gpui_kit::base::SelectableText::new(
                    ("transcript", index),
                    transcript.to_owned(),
                ));
            }
            if let Some(error) = record["error"].as_str().filter(|text| !text.is_empty()) {
                item = item.child(banner(error.to_owned(), Tone::Danger, cx));
            }

            // Optional meeting structured summary
            if record["meeting"].is_object() {
                let meeting_id = id.clone();
                let expanded = self.expanded_meetings.contains(&id);
                item = item.child(
                    Button::new(("toggle-meeting", index))
                        .xsmall()
                        .ghost()
                        .justify_start()
                        .icon(if expanded {
                            IconName::ChevronDown
                        } else {
                            IconName::ChevronRight
                        })
                        .label(self.text("会议纪要与发言人时间线", "Meeting notes & speakers"))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if !this.expanded_meetings.remove(&meeting_id) {
                                this.expanded_meetings.insert(meeting_id.clone());
                            }
                            cx.notify();
                        })),
                );
                if expanded {
                    item = item.child(self.meeting(&record["meeting"], index, cx));
                }
            }

            if record_cost > 0. {
                let qualifier = if record["billing"]["estimated"] == true {
                    self.text(" · 估算", " · Estimated")
                } else {
                    ""
                };
                item = item.child(note(
                    format!(
                        "{} {}{qualifier}",
                        self.text("费用", "Cost"),
                        money(record_cost)
                    ),
                    cx,
                ));
            }
            page = page.child(item);
        }

        page = page.child(self.list_navigation(
            range,
            self.history.indices.len(),
            "history-load-more",
            "history-previous-page",
            |this, start, forward| this.history_page.step(start, forward),
            cx,
        ));
        if shown == 0 {
            page = page.child(
                card(cx).items_center().py_8().child(
                    div()
                        .text_xs()
                        .text_color(cx.theme().muted_foreground)
                        .child(self.text("没有匹配的录音记录。", "No matching recordings found.")),
                ),
            );
        }

        page
    }

    fn meeting(&self, meeting: &Value, index: usize, cx: &App) -> Div {
        let mut view = v_flex()
            .gap_2()
            .p_3()
            .rounded_md()
            .bg(cx.theme().secondary.opacity(0.6))
            .border_1()
            .border_color(cx.theme().border);
        let minutes = if meeting["minutes"].is_object() {
            &meeting["minutes"]
        } else {
            meeting
        };
        if let Some(summary) = minutes["summary"].as_str().filter(|s| !s.is_empty()) {
            view = view.child(
                v_flex()
                    .gap_1()
                    .child(
                        div()
                            .text_xs()
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(self.text("会议摘要", "Meeting summary")),
                    )
                    .child(
                        TextView::markdown(("meeting-summary", index), literal_markdown(summary))
                            .selectable(true),
                    ),
            );
        }
        for (field, zh, en) in [
            ("key_points", "要点", "Key points"),
            ("action_items", "待办事项", "Action items"),
        ] {
            if let Some(items) = minutes[field].as_array().filter(|a| !a.is_empty()) {
                let mut list = v_flex().gap_1().child(
                    div()
                        .text_xs()
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(self.text(zh, en)),
                );
                for item in items.iter().filter_map(Value::as_str) {
                    list = list.child(div().text_xs().child(format!("• {item}")));
                }
                view = view.child(list);
            }
        }
        if let Some(segments) = meeting["segments"].as_array().filter(|a| !a.is_empty()) {
            let mut seg_list = v_flex().gap_1().child(
                div()
                    .text_xs()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(self.text("发言人时间线", "Speaker timeline")),
            );
            for segment in segments {
                let speaker = segment["speaker_label"]
                    .as_str()
                    .or(segment["speaker"].as_str())
                    .unwrap_or_else(|| self.text("发言人", "Speaker"));
                let start = segment["timestamp"]
                    .as_str()
                    .or(segment["start"].as_str())
                    .map(str::to_owned)
                    .unwrap_or_else(|| format!("{:.1}s", number(&segment["start_seconds"])));
                let text = segment["text"].as_str().unwrap_or_default();
                seg_list = seg_list.child(
                    div()
                        .text_xs()
                        .whitespace_normal()
                        .child(format!("[{start}] {speaker}: {text}")),
                );
            }
            view = view.child(seg_list);
        }
        for value in [meeting, minutes] {
            if let Some(error) = value["error"].as_str().filter(|s| !s.is_empty()) {
                view = view.child(banner(error.to_owned(), Tone::Danger, cx));
            }
        }
        view
    }

    // -------------------------------------------------------------------------
    // 3. Dictionary (个人词典) — implemented in `dictionary.rs`
    // -------------------------------------------------------------------------

    // -------------------------------------------------------------------------
    // 4. Audio & Low-Voice (声音与低声)
    // -------------------------------------------------------------------------
    fn audio_page(&self, cx: &mut Context<Self>) -> Div {
        let active_preset = self.active_audio_preset();
        let dark = cx.theme().mode.is_dark();
        let presets = [
            (
                "whisper",
                "轻声办公",
                "Office Whisper",
                "+18 dB",
                220,
                [3, 5, 7, 11, 17, 21, 15, 10, 6, 4, 3],
            ),
            (
                "normal",
                "普通说话",
                "Normal Voice",
                "+12 dB",
                200,
                [4, 9, 14, 18, 11, 21, 15, 18, 13, 10, 6],
            ),
            (
                "noisy",
                "嘈杂环境",
                "Noisy Room",
                "+16 dB",
                280,
                [7, 14, 21, 13, 17, 11, 18, 20, 12, 18, 12],
            ),
            (
                "cardioid",
                "心形麦降噪",
                "Cardioid Mic",
                "+3 dB",
                120,
                [2, 3, 5, 14, 19, 16, 12, 4, 2, 3, 2],
            ),
        ];
        let preset_cards = presets.into_iter().map(|(id, zh, en, gain, freq, bars)| {
            let selected = active_preset == Some(id);
            let title = self.text(zh, en);
            let tile_bg = if selected {
                cx.theme().primary.opacity(if dark { 0.16 } else { 0.08 })
            } else {
                cx.theme().muted.opacity(if dark { 0.45 } else { 0.6 })
            };
            let wave_color: Hsla = if selected {
                cx.theme().primary
            } else {
                cx.theme().muted_foreground.opacity(0.68)
            };
            v_flex()
                .flex_1()
                .min_w_0()
                .gap_1p5()
                .items_center()
                .child(
                    tile(id, title, selected, cx)
                        .h(px(if self.narrow { 68. } else { 84. }))
                        .bg(tile_bg)
                        .disabled(
                            self.audio_busy()
                                && !(self.mic == MicState::Recording
                                    && self.calibration.phase.is_none()),
                        )
                        .on_click(
                            cx.listener(move |this, _, window, cx| this.preset(id, window, cx)),
                        )
                        .child(
                            v_flex()
                                .items_center()
                                .justify_center()
                                .gap_1p5()
                                .child(waveform_with_color(&bars, 2.2, wave_color))
                                .child(
                                    div()
                                        .text_size(px(if self.narrow { 10. } else { 11. }))
                                        .text_center()
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(if selected {
                                            cx.theme().primary
                                        } else {
                                            cx.theme().muted_foreground
                                        })
                                        .child(format!("{gain} · {freq} Hz")),
                                ),
                        ),
                )
                .child(tile_caption(title, selected, cx))
        });
        let custom_preset_note = active_preset.is_none().then(|| {
            badge(
                self.text("当前为自定义参数", "Custom parameters active"),
                Tone::Neutral,
                cx,
            )
        });
        let scene_section = titled(
            self.text("低声预设", "Low-voice presets"),
            card(cx)
                .when_some(custom_preset_note, |c, b| {
                    c.child(
                        h_flex()
                            .w_full()
                            .justify_between()
                            .items_center()
                            .gap_2()
                            .flex_wrap()
                            .child(note(
                                self.text(
                                    "选择场景会自动配置增益与高通滤波；手动微调后会切换为自定义。",
                                    "Choosing a preset sets gain and high-pass filter. Manual edits switch to Custom.",
                                ),
                                cx,
                            ))
                            .child(b),
                    )
                })
                .child(h_flex().gap_2p5().items_stretch().children(preset_cards))
                .child(row_divider(cx))
                .child(
                    h_flex()
                        .justify_between()
                        .items_center()
                        .flex_wrap()
                        .gap_2()
                        .child(
                            v_flex()
                                .flex_1()
                                .min_w_0()
                                .gap_1()
                                .child(
                                    div()
                                        .text_sm()
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .child(self.text("低声校准", "Whisper calibration")),
                                )
                                .child(note(
                                    self.text(
                                        "通过 8 秒静默和轻声朗读，测算增益与波形刻度。",
                                        "Measure 8 seconds of silence and soft speech to set gain and waveform scale.",
                                    ),
                                    cx,
                                )),
                        )
                        .child(
                            Button::new("calibrate-whisper")
                                .small()
                                .primary()
                                .rounded(px(7.))
                                .label(self.text("开始校准", "Start calibration"))
                                .disabled(self.audio_busy())
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.calibration.open = true;
                                    cx.notify();
                                })),
                        ),
                )
                .child(row_divider(cx))
                .child(self.field_row("asr.whisper_omni_route", false, cx)),
            cx,
        );

        // Microphone selection + Live Test integrated card
        let input_status = &self.snapshot["audio_input_status"];
        let mic_perm_denied = matches!(
            input_status["microphone_permission"].as_str(),
            Some("denied" | "restricted")
        );
        let mut mic_section = card(cx)
            .gap_2()
            .child(self.field_row("audio.input_device", false, cx))
            .child(
                h_flex()
                    .gap_2()
                    .flex_wrap()
                    .child(
                        Button::new("refresh-devices")
                            .small()
                            .icon(IconName::RefreshCw)
                            .label(self.text("刷新设备", "Refresh devices"))
                            .disabled(self.audio_busy())
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.action("refreshDevices", json!({}), cx);
                            })),
                    )
                    .child(
                        Button::new("microphone-permissions")
                            .small()
                            .label(self.text("麦克风权限设置", "Microphone permissions"))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.action("openMicrophoneSettings", json!({}), cx);
                            })),
                    ),
            );
        if mic_perm_denied {
            mic_section = mic_section.child(banner(
                self.text(
                    "macOS 麦克风权限尚未开启，请点击上方“麦克风权限设置”授权后重新检查。",
                    "Microphone access is denied. Open Microphone permissions above to grant access.",
                ),
                Tone::Danger,
                cx,
            ));
        }
        if let Some(reason) = input_status["fallback_reason"]
            .as_str()
            .filter(|s| !s.is_empty())
        {
            mic_section = mic_section.child(banner(reason.to_owned(), Tone::Warning, cx));
        }
        match input_status["profile_advisory"].as_str() {
            Some("input_muted") => {
                mic_section = mic_section.child(banner(
                    self.text(
                        "当前麦克风已静音，请检查机身静音键或系统设置 > 声音 > 输入。",
                        "Microphone input is muted. Check the hardware mute button or System Settings > Sound > Input.",
                    ),
                    Tone::Danger,
                    cx,
                ));
            }
            Some("voice_isolation_active") => {
                mic_section = mic_section.child(banner(
                    self.text(
                        "当前系统开启了「语音突显」麦克风模式，可能会将轻声气声当作环境噪音过滤。建议在菜单栏控制中心（橙色麦克风图标）中切换为「标准」模式。",
                        "macOS Voice Isolation is active and may suppress unvoiced whispers as background noise. Switch Mic Mode to Standard in Control Center (orange mic icon in the menu bar).",
                    ),
                    Tone::Warning,
                    cx,
                ));
            }
            Some(
                advisory @ ("cardioid_voice_processing_active"
                | "cardioid_gain_too_high"
                | "cardioid_noise_gate_off"),
            ) => {
                let device_label = input_status["device_name"]
                    .as_str()
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or(self.text("心形 USB 麦克风", "your cardioid USB microphone"));
                let message = match advisory {
                    "cardioid_voice_processing_active" => {
                        if self.english() {
                            format!(
                                "Detected cardioid mic ({device_label}). Apple Voice Processing may interfere with directional pickup. Apply the Cardioid preset to switch to low-latency capture."
                            )
                        } else {
                            format!(
                                "检测到心形麦克风（{device_label}）。Apple 语音处理可能干扰指向收音，建议使用心形麦预设并切回低延迟采集。"
                            )
                        }
                    }
                    "cardioid_gain_too_high" => {
                        if self.english() {
                            format!(
                                "Detected cardioid mic ({device_label}). Software gain is high and may amplify room and keyboard noise. Apply the Cardioid preset for +3 dB, 120 Hz high-pass, and noise gate."
                            )
                        } else {
                            format!(
                                "检测到心形麦克风（{device_label}）。当前软件增益偏高，容易放大环境与键盘声，建议使用心形麦预设。"
                            )
                        }
                    }
                    _ => {
                        if self.english() {
                            format!(
                                "Detected cardioid mic ({device_label}). Apply the Cardioid preset to turn on the noise gate and cut keyboard and fan noise between phrases."
                            )
                        } else {
                            format!(
                                "检测到心形麦克风（{device_label}）。建议使用心形麦预设开启降噪门，减少停顿时的键盘和风扇声。"
                            )
                        }
                    }
                };
                mic_section = mic_section.child(
                    h_flex()
                        .w_full()
                        .min_w_0()
                        .items_center()
                        .justify_between()
                        .flex_wrap()
                        .gap_2p5()
                        .px_3()
                        .py_2p5()
                        .rounded(cx.theme().radius)
                        .bg(cx.theme().yellow_light)
                        .border_1()
                        .border_color(cx.theme().yellow.opacity(0.36))
                        .child(
                            h_flex()
                                .flex_1()
                                .min_w_0()
                                .items_start()
                                .gap_2()
                                .child(
                                    div()
                                        .pt_0p5()
                                        .text_color(cx.theme().yellow)
                                        .child(Icon::new(IconName::TriangleAlert).small()),
                                )
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .text_xs()
                                        .whitespace_normal()
                                        .text_color(cx.theme().foreground)
                                        .child(message),
                                ),
                        )
                        .child(
                            Button::new("apply-cardioid-adaptation")
                                .small()
                                .primary()
                                .rounded(px(7.))
                                .label(self.text("应用心形麦预设", "Apply cardioid preset"))
                                .disabled(self.audio_busy())
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.preset("cardioid", window, cx)
                                })),
                        ),
                );
            }
            Some("cardioid_input_volume_high") => {
                mic_section = mic_section.child(banner(
                    self.text(
                        "系统输入音量高于 92%。建议在系统设置 > 声音 > 输入调至 60% 至 80%，避免指向性麦克风削波。",
                        "System input volume is above 92%. Lower it to 60% to 80% in System Settings > Sound > Input to avoid clipping on cardioid mics.",
                    ),
                    Tone::Warning,
                    cx,
                ));
            }
            _ => {}
        }

        // Collapsible Advanced Audio Engine, DSP & Diagnostics
        let gain_linear = get(self.config(), "audio.gain").as_f64().unwrap_or(2.0);
        let hp_freq = get(self.config(), "audio.highpass_freq")
            .as_f64()
            .unwrap_or(200.0);
        let hp_on = get(self.config(), "audio.highpass_filter") == true;
        let gate_on = get(self.config(), "audio.noise_gate") == true;
        let gate_db = get(self.config(), "audio.noise_gate_threshold_db")
            .as_f64()
            .unwrap_or(-38.0);
        let tail_ms = get(self.config(), "audio.tail_padding_ms")
            .as_u64()
            .unwrap_or(200);
        let backend_label = schema::choice_label(
            "audio.capture_backend",
            get(self.config(), "audio.capture_backend")
                .as_str()
                .unwrap_or("low_latency"),
            self.english(),
        )
        .unwrap_or(self.text("低延迟", "Low latency"));
        let gate_summary = if gate_on {
            format!(" · {} {gate_db:.0} dBFS", self.text("降噪门", "Gate"))
        } else {
            String::new()
        };
        let summary = format!(
            "{backend_label} · {} · {}{gate_summary} · {} {} ms",
            if get(self.config(), "audio.gain_mode") == "automatic" {
                self.text("自动增益", "Auto gain").to_owned()
            } else {
                format!(
                    "{} {}",
                    self.text("手动", "Manual"),
                    format_db_from_linear(gain_linear)
                )
            },
            if hp_on {
                format!("{} {hp_freq:.0} Hz", self.text("高通", "High-pass"))
            } else {
                self.text("高通关", "High-pass off").to_owned()
            },
            self.text("尾音", "Tail"),
            tail_ms
        );

        let advanced_audio = self.disclosure(
            "audio",
            self.text("采集引擎与信号处理", "Capture engine and signal processing"),
            summary,
            |this, cx| {
                v_flex()
                    .w_full()
                    .min_w_0()
                    .gap_2()
                    .child(disclosure_subheading(
                        this.text("采集引擎与增益", "Capture engine and gain"),
                        cx,
                    ))
                    .child(this.field_group(
                        &[
                            "audio.capture_backend",
                            "audio.instant_capture",
                            "audio.gain_mode",
                        ],
                        cx,
                    ))
                    .child(row_divider(cx))
                    .child(disclosure_subheading(
                        this.text("信号处理参数", "Signal processing"),
                        cx,
                    ))
                    .child(this.field_group(
                        &[
                            "audio.gain",
                            "audio.highpass_filter",
                            "audio.highpass_freq",
                            "audio.soft_limiter",
                            "audio.noise_gate",
                            "audio.noise_gate_threshold_db",
                            "audio.tail_padding_ms",
                            "audio.waveform_ceiling_dbfs",
                        ],
                        cx,
                    ))
            },
            cx,
        );
        let diag_summary = format!(
            "{} · {}",
            schema::format_diagnostic_value("phase", &input_status["phase"], self.english()),
            schema::format_diagnostic_value(
                "native_backend",
                &input_status["native_backend"],
                self.english(),
            )
        );
        let diagnostics = self.disclosure(
            "audio-diagnostics",
            self.text("音频采集诊断", "Capture diagnostics"),
            diag_summary,
            |this, cx| {
                let rows = this.audio_diagnostic_rows();
                let mut list = v_flex()
                    .gap_1()
                    .p_3()
                    .rounded_md()
                    .bg(cx.theme().group_box.opacity(0.65))
                    .border_1()
                    .border_color(cx.theme().border.opacity(0.65));
                for (label, value) in rows {
                    list = list.child(readout(label, value, cx));
                }
                v_flex().w_full().min_w_0().gap_2p5().child(list).child(
                    h_flex()
                        .gap_2()
                        .flex_wrap()
                        .items_center()
                        .child(
                            Button::new("copy-audio-diagnostics")
                                .xsmall()
                                .icon(if this.diagnostics_copied {
                                    IconName::Check
                                } else {
                                    IconName::Copy
                                })
                                .label(if this.diagnostics_copied {
                                    this.text("已复制诊断信息", "Copied diagnostics")
                                } else {
                                    this.text("复制诊断信息", "Copy diagnostics")
                                })
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.copy_audio_diagnostics(cx);
                                })),
                        )
                        .child(
                            Button::new("export-diagnostics")
                                .xsmall()
                                .label(this.text("导出完整诊断包…", "Export diagnostics…"))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.export_diagnostics(cx);
                                })),
                        ),
                )
            },
            cx,
        );

        v_flex()
            .w_full()
            .min_w_0()
            .gap_4()
            .child(self.shortcuts_section(cx))
            .child(titled(
                self.text("输入设备", "Input device"),
                mic_section,
                cx,
            ))
            .child(scene_section)
            .child(titled(
                self.text("测试录音", "Test recording"),
                card(cx).child(self.mic_card_body(false, cx)),
                cx,
            ))
            .child(self.advanced_divider(cx))
            .child(
                v_flex()
                    .w_full()
                    .min_w_0()
                    .gap_2p5()
                    .child(advanced_audio)
                    .child(diagnostics),
            )
    }

    fn labs_page(&self, cx: &mut Context<Self>) -> Div {
        v_flex()
            .w_full()
            .min_w_0()
            .gap_4()
            .child(banner(
                self.text(
                    "实验室功能默认关闭，适合尝鲜验证。开启后可随时在下方或菜单栏一键暂停与关闭，不会影响原有手动听写模式。",
                    "Labs features are experimental and off by default. You can pause or disable them anytime here or from the menu bar without affecting standard manual dictation.",
                ),
                Tone::Neutral,
                cx,
            ))
            .child(self.always_on_section(cx))
    }

    fn always_on_section(&self, cx: &mut Context<Self>) -> Div {
        let ao = &self.snapshot["always_on"];
        let enabled = get(self.config(), "always_on.enabled") == true;
        let state = ao["state"].as_str().unwrap_or(if enabled {
            "starting"
        } else {
            "disabled"
        });
        let paused = ao["paused"] == true;
        let bluetooth_advisory = ao["bluetooth_advisory"] == true;
        let last_error = ao["last_error"].as_str().filter(|s| !s.is_empty());
        let total_bytes = ao["storage"]["total_bytes"].as_u64().unwrap_or(0);
        let max_mb = get(self.config(), "always_on.max_storage_mb")
            .as_u64()
            .unwrap_or(1024);
        let retention_h = get(self.config(), "always_on.retention_hours")
            .as_u64()
            .unwrap_or(24);
        let segment_count = ao["storage"]["segment_count"].as_u64().unwrap_or(0);
        let span_count = ao["storage"]["span_count"].as_u64().unwrap_or(0);

        let (state_label, tone) = match state {
            "listening" => (self.text("持续录音中", "Listening"), Tone::Success),
            "marking" => (self.text("正在标记转写", "Marking"), Tone::Success),
            "starting" => (self.text("正在启动", "Starting"), Tone::Neutral),
            "paused" => (self.text("已暂停", "Paused"), Tone::Warning),
            "suspended" => (self.text("锁屏已暂停", "Suspended"), Tone::Neutral),
            "recovering" => (self.text("设备重连中", "Reconnecting"), Tone::Warning),
            "error" => (self.text("异常", "Error"), Tone::Danger),
            _ => (self.text("已关闭（手动模式）", "Off (Manual mode)"), Tone::Neutral),
        };

        let used_mb = total_bytes as f64 / (1024.0 * 1024.0);
        let storage_summary = if self.english() {
            format!(
                "{used_mb:.1} / {max_mb} MB · {segment_count} segments · {span_count} marks · {retention_h}h retention"
            )
        } else {
            format!(
                "已用 {used_mb:.1} / {max_mb} MB · {segment_count} 段 · {span_count} 次标记 · 保留 {retention_h} 小时"
            )
        };

        let mut content = card(cx)
            .gap_2p5()
            .child(self.field_row("always_on.enabled", false, cx))
            .child(
                h_flex()
                    .w_full()
                    .items_center()
                    .justify_between()
                    .flex_wrap()
                    .gap_2()
                    .child(
                        h_flex()
                            .items_center()
                            .flex_wrap()
                            .gap_2()
                            .child(badge(
                                self.text("实验性", "Experimental"),
                                Tone::Warning,
                                cx,
                            ))
                            .child(badge(state_label, tone, cx))
                            .child(note(storage_summary, cx)),
                    )
                    .child(
                        h_flex()
                            .items_center()
                            .gap_2()
                            .when(enabled, |row| {
                                row.child(
                                    Button::new("always-on-pause-resume")
                                        .xsmall()
                                        .rounded(px(7.))
                                        .label(if paused {
                                            self.text("恢复录音", "Resume")
                                        } else {
                                            self.text("暂停录音", "Pause")
                                        })
                                        .on_click(cx.listener(move |this, _, _, _| {
                                            let method = if paused {
                                                "always_on_resume"
                                            } else {
                                                "always_on_pause"
                                            };
                                            this.commands.request(method, json!({}));
                                        })),
                                )
                            })
                            .when(segment_count > 0 || span_count > 0, |row| {
                                row.child(
                                    Button::new("always-on-clear-storage")
                                        .xsmall()
                                        .rounded(px(7.))
                                        .label(self.text("清空本地缓存", "Clear cache"))
                                        .on_click(cx.listener(|this, _, _, _| {
                                            this.commands
                                                .request("always_on_clear_storage", json!({}));
                                        })),
                                )
                            }),
                    ),
            );

        if enabled && bluetooth_advisory {
            content = content.child(banner(
                self.text(
                    "当前为蓝牙麦克风：全天常开录音会保持蓝牙 HFP 通话模式并降低耳机播放音质，建议改用内置或有线麦克风。",
                    "Bluetooth mic active: always-on capture holds HFP/SCO mode and reduces headset playback quality. Built-in or wired mics are recommended.",
                ),
                Tone::Warning,
                cx,
            ));
        }
        if let Some(error) = last_error {
            content = content.child(banner(error, Tone::Danger, cx));
        }

        let policy_summary = if self.english() {
            format!(
                "{retention_h}h · {max_mb} MB · {} ms pre-roll",
                get(self.config(), "always_on.preroll_ms")
                    .as_u64()
                    .unwrap_or(150)
            )
        } else {
            format!(
                "保留 {retention_h} 小时 · 上限 {max_mb} MB · 前缓冲 {} ms",
                get(self.config(), "always_on.preroll_ms")
                    .as_u64()
                    .unwrap_or(150)
            )
        };
        let storage_disclosure = self.disclosure(
            "always-on",
            self.text("存储保留与标记缓冲", "Retention, storage cap and pre-roll"),
            policy_summary,
            |this, cx| {
                this.field_group(
                    &[
                        "always_on.retention_hours",
                        "always_on.max_storage_mb",
                        "always_on.preroll_ms",
                    ],
                    cx,
                )
            },
            cx,
        );

        titled(
            self.text("常开录音模式", "Always-On recording"),
            v_flex().w_full().min_w_0().gap_2p5().child(content).child(storage_disclosure),
            cx,
        )
    }

    fn mic_start_button(&self, cx: &mut Context<Self>) -> Button {
        Button::new("start-mic-test")
            .small()
            .primary()
            .rounded(px(7.))
            .label(if self.mic == MicState::Done {
                self.text("重新试音", "Test again")
            } else {
                self.text("测试录音", "Test recording")
            })
            .disabled(self.audio_busy())
            .on_click(cx.listener(|this, _, _, cx| this.start_mic(cx)))
    }

    fn mic_card_body(&self, inset: bool, cx: &mut Context<Self>) -> Div {
        let mut test = v_flex().gap_2p5().when(inset, |box_div| {
            box_div
                .p_3()
                .rounded(cx.theme().radius)
                .bg(cx.theme().secondary.opacity(0.45))
                .border_1()
                .border_color(cx.theme().border)
        });

        if matches!(self.mic, MicState::Starting | MicState::Recording) {
            test = test.child(self.mic_meter.clone()).child(
                Button::new("stop-mic-test")
                    .small()
                    .danger()
                    .label(self.text("停止试音", "Stop"))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.stop_mic();
                        cx.notify();
                    })),
            );
        } else {
            if let Some(error) = &self.mic_error {
                test = test.child(banner(error.clone(), Tone::Danger, cx));
            }
            let mut row_actions = h_flex()
                .gap_2()
                .flex_wrap()
                .child(self.mic_start_button(cx));
            if self.mic_playable {
                row_actions = row_actions.child(
                    Button::new("replay-mic-test")
                        .small()
                        .icon(if self.mic_playing {
                            IconName::Square
                        } else {
                            IconName::Play
                        })
                        .label(self.text(
                            if self.mic_playing {
                                "停止回放"
                            } else {
                                "回放试音"
                            },
                            if self.mic_playing {
                                "Stop playback"
                            } else {
                                "Play recording"
                            },
                        ))
                        .on_click(cx.listener(|this, _, _, cx| {
                            if this.mic_playing {
                                this.commands.request("stop_mic_test_playback", json!({}));
                                this.mic_playing = false;
                            } else {
                                this.action("playMicTest", json!({}), cx);
                            }
                            cx.notify();
                        })),
                );
            }
            test = test.child(row_actions);
        }
        test
    }

    // -------------------------------------------------------------------------
    // Recognition and polish
    // -------------------------------------------------------------------------
    fn recognition_page(&self, cx: &mut Context<Self>) -> Div {
        let smart_context_link = card(cx).child(
            h_flex()
                .w_full()
                .min_w_0()
                .justify_between()
                .items_center()
                .gap_3()
                .flex_wrap()
                .child(
                    v_flex()
                        .flex_1()
                        .min_w_0()
                        .gap_0p5()
                        .child(
                            div()
                                .text_size(px(13.5))
                                .font_weight(FontWeight::SEMIBOLD)
                                .child(self.text("智能上下文与输入预测", "Smart context & prediction")),
                        )
                        .child(note(
                            self.text(
                                "窗口画面、光标上下文、语音输入预测、听写场景与个人语义记忆已集中至独立页面管理。",
                                "Active window vision, cursor context, speech input prediction, scenes, and semantic memory now live on their own dedicated page.",
                            ),
                            cx,
                        )),
                )
                .child(
                    Button::new("recognition-goto-smart-context")
                        .small()
                        .label(self.text("前往智能上下文", "Open Smart Context"))
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.switch_tab(Tab::SmartContext, window, cx)
                        })),
                ),
        );

        let endpoint_summary = if get(self.config(), "asr.realtime_url")
            .as_str()
            .unwrap_or_default()
            .is_empty()
        {
            self.text("公共端点", "Public endpoint")
        } else {
            self.text("自定义空间端点", "Custom workspace endpoint")
        };
        let advanced_recognition =
            self.disclosure(
                "recognition",
                self.text("空间实时端点", "Workspace realtime endpoint"),
                endpoint_summary.to_owned(),
                |this, cx| {
                    v_flex()
                        .w_full()
                        .min_w_0()
                        .gap_2p5()
                        .child(disclosure_subheading(
                            this.text("Model Studio 实时端点", "Model Studio realtime endpoint"),
                            cx,
                        ))
                        .child(readout(
                            this.text("当前端点", "Active endpoint"),
                            endpoint_summary,
                            cx,
                        ))
                        .child(this.field_row("asr.realtime_url", false, cx))
                        .child(
                            h_flex().child(
                                Button::new("public-endpoint")
                                    .xsmall()
                                    .label(this.text(
                                        "恢复公共实时端点",
                                        "Restore public realtime endpoint",
                                    ))
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.set_config("asr.realtime_url", json!(""), window, cx);
                                    })),
                            ),
                        )
                },
                cx,
            );
        let (polish_primary, style_details, advanced_polish) = self.polish_sections(cx);
        v_flex()
            .gap_4()
            .w_full()
            .min_w_0()
            .child(polish_primary)
            .child(smart_context_link)
            .child(self.advanced_divider(cx))
            .child(
                v_flex()
                    .w_full()
                    .min_w_0()
                    .gap_2p5()
                    .child(style_details)
                    .child(advanced_polish)
                    .child(advanced_recognition),
            )
    }

    fn polish_sections(&self, cx: &mut Context<Self>) -> (Div, Div, Div) {
        let active_style = self.active_polish_style();
        let style_bar = h_flex().gap_1p5().flex_wrap().children(
            [
                ("minimal", "原话轻修", "Light clean"),
                ("structured", "清晰结构化", "Structured"),
                ("technical", "技术文档", "Technical"),
                ("chat", "轻松聊天", "Casual chat"),
                ("prompt", "AI 提示词", "AI prompt"),
            ]
            .into_iter()
            .map(|(style_id, zh, en)| {
                let is_selected = active_style == Some(style_id);
                Button::new(SharedString::from(format!("polish-style-{style_id}")))
                    .xsmall()
                    .rounded(px(7.))
                    .label(self.text(zh, en))
                    .selected(is_selected)
                    .when(is_selected, |btn| btn.primary())
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.apply_polish_style(style_id, window, cx)
                    }))
            }),
        );

        let polish_card = card(cx)
            .py_1()
            .child(self.field_row("enable_polish", false, cx));

        let style_card = card(cx)
            .gap_2p5()
            .child(
                v_flex()
                    .gap_1p5()
                    .child(
                        h_flex()
                            .w_full()
                            .justify_between()
                            .items_center()
                            .gap_2()
                            .flex_wrap()
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(cx.theme().foreground)
                                    .child(self.text("风格预设", "Style presets")),
                            )
                            .when(active_style.is_none(), |row| {
                                row.child(badge(
                                    self.text("自定义", "Custom"),
                                    Tone::Neutral,
                                    cx,
                                ))
                            }),
                    )
                    .child(style_bar)
                    .child(note(
                        self.text(
                            "点击预设将一键填充下方润色强度与高级风格微调，手动修改后自动切换为自定义。",
                            "Picking a preset fills strength and advanced style options below; manual edits switch to Custom.",
                        ),
                        cx,
                    )),
            )
            .child(row_divider(cx))
            .child(self.field_group(&["llm.output_language", "llm.level"], cx));

        let mode_label = schema::choice_label(
            "llm.polish_mode",
            get(self.config(), "llm.polish_mode")
                .as_str()
                .unwrap_or("dictation"),
            self.english(),
        )
        .unwrap_or(self.text("口述文本", "Dictation"));
        let tone_label = schema::choice_label(
            "llm.tone",
            get(self.config(), "llm.tone").as_str().unwrap_or("neutral"),
            self.english(),
        )
        .unwrap_or(self.text("自然", "Neutral"));
        let persona_label = schema::choice_label(
            "llm.persona",
            get(self.config(), "llm.persona")
                .as_str()
                .unwrap_or("default"),
            self.english(),
        )
        .unwrap_or(self.text("默认", "Default"));
        let structured_label = if get(self.config(), "llm.structured") == true {
            self.text("结构化开", "Structured")
        } else {
            self.text("结构化关", "Plain")
        };
        let style_details = self.disclosure(
            "polish-style",
            self.text("风格微调", "Style details"),
            format!("{mode_label} · {structured_label} · {tone_label} · {persona_label}"),
            |this, cx| {
                this.field_group(
                    &[
                        "llm.polish_mode",
                        "llm.structured",
                        "llm.tone",
                        "llm.persona",
                    ],
                    cx,
                )
            },
            cx,
        );

        let custom_prompt_count = schema::PROMPT_CATEGORIES
            .iter()
            .filter(|&&(cat, _, _)| self.prompt_enabled(cat))
            .count();
        let advanced_summary = if custom_prompt_count > 0 {
            if self.english() {
                format!("{custom_prompt_count} custom prompt(s)")
            } else {
                format!("已启用 {custom_prompt_count} 项")
            }
        } else {
            self.text("使用系统预设", "System presets").to_owned()
        };

        let advanced = self.disclosure(
            "polish",
            self.text("自定义提示词", "Custom prompts"),
            advanced_summary,
            |this, cx| {
                // 5-category Custom Prompt Override Editor
                let category = this.prompt_category;
                let enabled = this.prompt_enabled(category);
                let disabled = this.disabled("llm.prompt_overrides");
                let categories =
                    h_flex()
                        .gap_1()
                        .flex_wrap()
                        .children(schema::PROMPT_CATEGORIES.iter().map(|&(category, zh, en)| {
                            Button::new(category)
                                .xsmall()
                                .label(this.text(zh, en))
                                .selected(this.prompt_category == category)
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.prompt_category = category;
                                    this.sync_controls(window, cx);
                                    cx.notify();
                                }))
                                .into_any_element()
                        }));
                let custom_switch = Switch::new("custom-prompt-enabled")
                    .label(this.text("使用自定义提示词", "Use custom prompt"))
                    .checked(enabled)
                    .disabled(disabled)
                    .on_change(cx.listener(move |this, enabled, window, cx| {
                        let text = if *enabled {
                            this.config()["llm"]["prompt_overrides"][category]["prompt"]
                                .as_str()
                                .filter(|prompt| !prompt.is_empty())
                                .map(str::to_owned)
                                .unwrap_or_else(|| this.prompt_preset(category))
                        } else {
                            this.prompt_text(category)
                        };
                        this.set_prompt(category, *enabled, text, window, cx);
                    }));

                v_flex()
                    .w_full()
                    .min_w_0()
                    .gap_2p5()
                    .p_3()
                    .rounded_md()
                    .bg(cx.theme().group_box.opacity(0.65))
                    .border_1()
                    .border_color(cx.theme().border.opacity(0.65))
                    .child(categories)
                    .child(custom_switch)
                    .child(
                        Textarea::new(&this.prompts[category])
                            .aria_label(this.text("提示词内容", "Prompt text"))
                            .h(px(180.))
                            .readonly(!enabled)
                            .disabled(disabled),
                    )
                    .child(
                        h_flex()
                            .justify_between()
                            .items_center()
                            .gap_2()
                            .flex_wrap()
                            .child(
                                Button::new("reload-prompt-preset")
                                    .xsmall()
                                    .label(this.text("重新载入系统预设", "Reload system preset"))
                                    .disabled(disabled || !enabled)
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        let preset = this.prompt_preset(category);
                                        this.set_prompt(category, true, preset, window, cx);
                                    })),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(cx.theme().muted_foreground)
                                    .child(this.text(
                                        "失焦时自动保存。",
                                        "Saves when focus leaves the editor.",
                                    )),
                            ),
                    )
            },
            cx,
        );

        let primary = v_flex()
            .gap_4()
            .w_full()
            .min_w_0()
            .child(titled(
                self.text("文本润色", "Text polish"),
                polish_card,
                cx,
            ))
            .child(titled(
                self.text("润色风格", "Polish style"),
                style_card,
                cx,
            ));

        (primary, style_details, advanced)
    }

    fn shortcuts_section(&self, cx: &mut Context<Self>) -> Div {
        let active = get(self.config(), "hotkey.active_hotkeys")
            .as_array()
            .cloned()
            .unwrap_or_else(|| vec![json!("fn")]);
        let fn_enabled = active.iter().any(|key| key == "fn");
        let keys = shortcut::custom_keys(self.config());
        let walkie_only = get(self.config(), "default_mode") == "walkie_talkie";
        let trigger_hint = if walkie_only {
            self.text(
                "仅按住说话模式：按住快捷键说话，松开结束。按 Esc 取消。",
                "Push-to-talk only: hold a trigger key to speak and release to finish. Press Esc to cancel.",
            )
        } else {
            self.text(
                "按住说话，松开结束。轻按一次进入免提，再按一次结束。按 Esc 取消。",
                "Hold to speak and release to finish. Tap once for hands-free, then tap again to finish. Press Esc to cancel.",
            )
        };

        let mut shortcut_card = card(cx).gap_0().py_1().child(
            h_flex()
                .w_full()
                .justify_between()
                .items_center()
                .gap_3()
                .py_2p5()
                .child(
                    h_flex().items_center().gap_2().child(
                        div()
                            .text_sm()
                            .font_weight(FontWeight::MEDIUM)
                            .child(self.text("Fn 键", "Fn key")),
                    ),
                )
                .child(
                    h_flex()
                        .gap_2()
                        .items_center()
                        .child(
                            Switch::new("fn-hotkey")
                                .accessibility_label("Fn / Globe")
                                .checked(fn_enabled)
                                .on_change(cx.listener(move |this, enabled, _, cx| {
                                    let mut active = get(this.config(), "hotkey.active_hotkeys")
                                        .as_array()
                                        .cloned()
                                        .unwrap_or_default();
                                    active.retain(|key| key != "fn");
                                    if *enabled {
                                        active.push(json!("fn"));
                                    }
                                    this.action("setActiveHotkeys", json!({"hotkeys": active}), cx);
                                })),
                        )
                        .child(keycap("Fn", cx)),
                ),
        );

        for key in &keys {
            let code = key["key_code"].clone();
            let name = key["display_name"].as_str().unwrap_or("Key").to_owned();
            shortcut_card = shortcut_card.child(row_divider(cx)).child(
                h_flex()
                    .w_full()
                    .justify_between()
                    .items_center()
                    .gap_2()
                    .py_2p5()
                    .child(
                        div()
                            .text_sm()
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(name.clone()),
                    )
                    .child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .child(
                                div()
                                    .min_w(px(104.))
                                    .flex()
                                    .justify_center()
                                    .child(keycap(name, cx)),
                            )
                            .child(
                                Button::new((
                                    "remove-key",
                                    code.as_u64().unwrap_or_default() as usize,
                                ))
                                .xsmall()
                                .ghost()
                                .icon(IconName::X)
                                .accessibility_label(self.text("移除", "Remove"))
                                .on_click(cx.listener(
                                    move |this, _, window, cx| {
                                        let keys = shortcut::custom_keys(this.config())
                                            .into_iter()
                                            .filter(|key| key["key_code"] != code)
                                            .collect::<Vec<_>>();
                                        this.set_config(
                                            "hotkey.custom_keys",
                                            json!(keys),
                                            window,
                                            cx,
                                        );
                                    },
                                )),
                            ),
                    ),
            );
        }

        let capturing = self.capture.active || self.capture_begin_request.is_some();
        if self.capture.active {
            let capture_msg = if self.capture.pending.is_some() {
                self.text(
                    "再按一次同一修饰键确认，按 Esc 取消。",
                    "Press the same modifier again to confirm, or Esc to cancel.",
                )
            } else {
                self.text(
                    "正在监听按键… 按下要绑定的键。单独修饰键需连按两次，按 Esc 取消。",
                    "Listening… Press a trigger key. Press a bare modifier twice, or Esc to cancel.",
                )
            };
            shortcut_card = shortcut_card
                .child(row_divider(cx))
                .child(div().py_2().child(banner(capture_msg, Tone::Primary, cx)));
        }

        shortcut_card = shortcut_card
            .child(row_divider(cx))
            .child(
                h_flex()
                    .justify_between()
                    .items_center()
                    .gap_2()
                    .flex_wrap()
                    .py_2p5()
                    .child(
                        div()
                            .text_xs()
                            .text_color(cx.theme().muted_foreground)
                            .child(self.text(
                                "上方开关仅控制 Fn 键；还可额外录制最多 8 个触发键（区分左右修饰键）。",
                                "Toggle above controls Fn; you can also record up to 8 trigger keys (left/right modifiers distinguished).",
                            )),
                    )
                    .child(
                        Button::new("capture-key")
                            .small()
                            .primary()
                            .label(self.text(
                                if capturing {
                                    "取消录入"
                                } else {
                                    "录制快捷键"
                                },
                                if capturing {
                                    "Cancel capture"
                                } else {
                                    "Record shortcut"
                                },
                            ))
                            .disabled(!capturing && keys.len() >= 8)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.toggle_shortcut_capture();
                                cx.notify();
                            })),
                    ),
            )
            .child(row_divider(cx))
            .child(self.field_group(&["default_mode", "auto_paste"], cx))
            .child(row_divider(cx))
            .child(
                div()
                    .id("shortcut-trigger-hint")
                    .test_support()
                    .py_2()
                    .child(note(trigger_hint, cx)),
            );

        titled(
            self.text("快捷键与触发", "Shortcuts and trigger"),
            shortcut_card,
            cx,
        )
    }

    // -------------------------------------------------------------------------
    // DashScope credentials and general preferences
    // -------------------------------------------------------------------------
    fn connection_card(&self, cx: &mut Context<Self>) -> Div {
        let mut connection_card = card(cx)
            .gap_2()
            .child(self.field_row("api_key", true, cx))
            .child(
                h_flex().gap_2().flex_wrap().child(
                    Button::new("check-models")
                        .small()
                        .rounded(px(7.))
                        .label(self.text(
                            if self.model_checking {
                                "验证中…"
                            } else {
                                "验证连接"
                            },
                            if self.model_checking {
                                "Checking…"
                            } else {
                                "Verify connection"
                            },
                        ))
                        .disabled(self.model_checking || get(self.config(), "_api_key_set") != true)
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.model_checking = true;
                            this.action("checkDashScopeModels", json!({}), cx);
                        })),
                ),
            );

        if let Some(results) = self.model_results.as_array().filter(|r| !r.is_empty()) {
            let mut list = h_flex()
                .flex_wrap()
                .gap_1()
                .p_3()
                .rounded_md()
                .bg(cx.theme().secondary.opacity(0.45))
                .border_1()
                .border_color(cx.theme().border);
            for result in results {
                let name = result["display_name"]
                    .as_str()
                    .or(result["model"].as_str())
                    .unwrap_or("Model");
                let status = result["status"].as_str().unwrap_or("error");
                let message = schema::format_model_check_status(
                    status,
                    result["latency_ms"].as_u64(),
                    result["error"].as_str(),
                    self.english(),
                );
                list = list.child(
                    badge(
                        format!("{name} · {message}"),
                        if status == "ok" {
                            Tone::Success
                        } else {
                            Tone::Warning
                        },
                        cx,
                    )
                    .max_w_full()
                    .whitespace_normal(),
                );
            }
            connection_card = connection_card.child(list);
        }

        connection_card = connection_card.child(row_divider(cx)).child(
            h_flex().justify_start().items_center().child(
                Button::new("obtain-api-key")
                    .small()
                    .ghost()
                    .icon(IconName::ExternalLink)
                    .label(self.text("获取 API Key", "Get API key"))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.action(
                            "openExternal",
                            json!({"url": "https://dashscope.console.aliyun.com/apiKey"}),
                            cx,
                        );
                    })),
            ),
        );
        titled(
            self.text("DashScope 连接", "DashScope connection"),
            connection_card,
            cx,
        )
    }

    fn general_page(&self, cx: &mut Context<Self>) -> Div {
        let (appearance, capsule) = self.appearance_sections(cx);
        let updates = titled(
            self.text("更新", "Updates"),
            card(cx).gap_1().child(
                h_flex()
                    .items_center()
                    .gap_2p5()
                    .flex_wrap()
                    .child(self.active_icon(40.))
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_0p5()
                            .child(
                                div()
                                    .text_sm()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child("Vocal More"),
                            )
                            .child(note(
                                format!("v{}", self.snapshot["version"].as_str().unwrap_or("—")),
                                cx,
                            )),
                    )
                    .child(
                        Button::new("check-updates")
                            .small()
                            .rounded(px(7.))
                            .label(self.text("立即检查", "Check now"))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.action("checkForUpdates", json!({}), cx);
                            })),
                    ),
            ),
            cx,
        );
        let interface = titled(
            self.text("界面与图标", "Interface and icon"),
            card(cx)
                .gap_2()
                .child(self.field_row("ui.language", true, cx))
                .child(note(self.text("图标样式", "Icon style"), cx))
                .child(self.visual_picker("ui.app_icon", cx))
                .child(row_divider(cx))
                .child(self.field_row("ui.icon_visibility", false, cx)),
            cx,
        );

        let proxy_summary = if get(self.config(), "network.proxy_url")
            .as_str()
            .unwrap_or_default()
            .trim()
            .is_empty()
        {
            self.text("网络直连", "Direct network")
        } else {
            self.text("已配置代理", "Proxy set")
        };
        let advanced_general = self.disclosure(
            "general",
            self.text("粘贴、网络与维护", "Paste, network, and maintenance"),
            proxy_summary.to_owned(),
            |this, cx| {
                let inner = v_flex()
                    .w_full()
                    .min_w_0()
                    .gap_2p5()
                    .child(disclosure_subheading(
                        this.text("粘贴与网络", "Paste and network"),
                        cx,
                    ))
                    .child(this.field_group(&["restore_clipboard", "network.proxy_url"], cx))
                    .child(row_divider(cx))
                    .child(disclosure_subheading(
                        this.text("引导与配置文件", "Setup and config file"),
                        cx,
                    ));

                let mut maint_actions = h_flex().gap_2().flex_wrap();
                if this.rerun_confirm {
                    maint_actions = maint_actions
                        .child(
                            Button::new("rerun-confirm")
                                .small()
                                .primary()
                                .label(this.text("确认重新设置", "Confirm setup"))
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.rerun_confirm = false;
                                    this.onboarding_step = 0;
                                    this.apply_form_patch(
                                        json!({"ui":{"onboarding_completed":false,"onboarding_skipped":false}}),
                                        window,
                                        cx,
                                    );
                                })),
                        )
                        .child(
                            Button::new("rerun-cancel")
                                .small()
                                .label(this.text("取消", "Cancel"))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.rerun_confirm = false;
                                    cx.notify();
                                })),
                        );
                } else {
                    maint_actions = maint_actions.child(
                        Button::new("rerun-setup")
                            .small()
                            .label(this.text("重新运行首次设置", "Run setup again"))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.rerun_confirm = true;
                                cx.notify();
                            })),
                    );
                }
                maint_actions = maint_actions.child(
                    Button::new("open-config")
                        .small()
                        .ghost()
                        .icon(IconName::FolderOpen)
                        .label(this.text("在编辑器中打开配置文件", "Open config file in editor"))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.action("openConfigFile", json!({}), cx);
                        })),
                );

                inner
                    .child(maint_actions)
                    .child(note(
                        this.text(
                            "通常不需要手动编辑配置文件，排查问题或迁移配置时再打开。",
                            "Open the config file directly only for troubleshooting or migration.",
                        ),
                        cx,
                    ))
            },
            cx,
        );

        let advanced_default_toggle = recessed_disclosure_card(cx).py_0().child(self.field_row(
            "ui.advanced_settings",
            false,
            cx,
        ));

        let icloud_sync = self.icloud_sync_section(cx);

        v_flex()
            .w_full()
            .min_w_0()
            .gap_4()
            .child(appearance)
            .child(capsule)
            .child(interface)
            .child(icloud_sync)
            .child(updates)
            .child(self.advanced_divider(cx))
            .child(
                v_flex()
                    .w_full()
                    .min_w_0()
                    .gap_2p5()
                    .child(advanced_general)
                    .child(advanced_default_toggle),
            )
    }

    fn icloud_sync_section(&self, cx: &mut Context<Self>) -> Div {
        let icloud = &self.snapshot["icloud_sync"];
        let enabled = get(self.config(), "icloud_sync.enabled") == true;
        let raw_status = icloud["status"].as_str().unwrap_or("disabled");
        let status = if enabled && raw_status == "disabled" {
            "syncing"
        } else {
            raw_status
        };
        let show_status =
            enabled || matches!(status, "unavailable" | "permission_denied" | "error");

        let mut content = card(cx)
            .gap_2()
            .child(self.field_row("icloud_sync.enabled", false, cx));

        if show_status {
            let (tone, status_text) = match status {
                "syncing" => (Tone::Primary, self.text("正在同步…", "Syncing…").to_owned()),
                "downloading" => (
                    Tone::Primary,
                    self.text("正在从 iCloud 下载更新…", "Downloading updates from iCloud…")
                        .to_owned(),
                ),
                "synced" => {
                    let mut parts = vec![self.text("已同步", "Synced").to_owned()];
                    if let Some(secs) = icloud["last_synced_at"]
                        .as_f64()
                        .filter(|v| v.is_finite() && *v > 0.0)
                    {
                        parts.push(readable_unix_timestamp(
                            secs,
                            std::time::SystemTime::now(),
                            self.english(),
                        ));
                    } else if let Some(raw) = icloud["last_synced_at"]
                        .as_str()
                        .filter(|s| !s.trim().is_empty())
                    {
                        parts.push(readable_timestamp(raw));
                    }
                    let device_count = icloud["device_count"].as_u64().unwrap_or(0);
                    if device_count > 0 {
                        parts.push(if self.english() {
                            if device_count == 1 {
                                "1 Mac".to_owned()
                            } else {
                                format!("{device_count} Macs")
                            }
                        } else {
                            format!("{device_count} 台设备")
                        });
                    }
                    (Tone::Success, parts.join(" · "))
                }
                "unavailable" => (
                    Tone::Warning,
                    self.text(
                        "未检测到 iCloud 云盘，请在系统设置中登录并开启 iCloud 云盘。",
                        "iCloud Drive not found. Sign in and enable iCloud Drive in System Settings.",
                    )
                    .to_owned(),
                ),
                "permission_denied" => (
                    Tone::Warning,
                    self.text(
                        "需要“文件与文件夹”权限才能读写 iCloud 云盘。",
                        "Files & Folders permission is required to access iCloud Drive.",
                    )
                    .to_owned(),
                ),
                "error" => (
                    Tone::Danger,
                    icloud["last_error"]
                        .as_str()
                        .map(str::trim)
                        .filter(|msg| !msg.is_empty())
                        .map(str::to_owned)
                        .unwrap_or_else(|| {
                            self.text("同步遇到错误，请稍后重试。", "Sync failed. Please try again.")
                                .to_owned()
                        }),
                ),
                _ => (Tone::Neutral, self.text("未启用", "Disabled").to_owned()),
            };

            let action_buttons = h_flex()
                .flex_shrink_0()
                .items_center()
                .gap_2()
                .flex_wrap()
                .when(status == "permission_denied", |row| {
                    row.child(
                        Button::new("icloud-open-files-settings")
                            .small()
                            .rounded(px(7.))
                            .label(self.text("打开隐私设置", "Open Privacy Settings"))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.action("openFilesAndFoldersSettings", json!({}), cx);
                            })),
                    )
                })
                .child(
                    Button::new("icloud-sync-now")
                        .small()
                        .rounded(px(7.))
                        .label(self.text("立即同步", "Sync now"))
                        .disabled(!enabled || status == "syncing")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.action("syncIcloudNow", json!({}), cx);
                        })),
                );

            let status_strip = h_flex()
                .id("icloud-sync-status")
                .test_support()
                .w_full()
                .min_w_0()
                .items_center()
                .justify_between()
                .gap_2p5()
                .when(self.narrow, |row| row.flex_col().items_start())
                .when(!self.narrow, |row| row.flex_wrap())
                .child(
                    h_flex()
                        .when(!self.narrow, |row| row.flex_1())
                        .min_w_0()
                        .w_full()
                        .items_start()
                        .gap_2()
                        .child(div().pt_1().flex_shrink_0().child(status_dot(tone, cx)))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .text_xs()
                                .whitespace_normal()
                                .text_color(cx.theme().muted_foreground)
                                .child(status_text),
                        ),
                )
                .child(action_buttons);

            content = content.child(row_divider(cx)).child(status_strip);
        }

        titled(self.text("iCloud 同步", "iCloud Sync"), content, cx)
    }

    fn visual_picker(&self, key: &'static str, cx: &mut Context<Self>) -> Div {
        let field = schema::FIELDS
            .iter()
            .find(|field| field.key == key)
            .unwrap();
        let Kind::Choice(options) = field.kind else {
            unreachable!()
        };
        let selected = get(self.config(), key);
        let dark = cx.theme().mode.is_dark();
        let studio_bg = if dark { rgb(0x232326) } else { rgb(0xf2f2f7) };
        h_flex()
            .gap_2p5()
            .w_full()
            .items_stretch()
            .children(options.iter().map(|&(value, zh, en)| {
                let preview = match key {
                    "ui.app_icon" => app_icon(value, 38.).into_any_element(),
                    "ui.color_scheme" => mini_window(value).into_any_element(),
                    "ui.interface_material" => {
                        mini_material_preview(value == "glass", dark).into_any_element()
                    }
                    _ => unreachable!(),
                };
                let label = self.text(zh, en);
                let is_selected = *selected == value;
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .items_center()
                    .gap_1p5()
                    .child(
                        tile(
                            SharedString::from(format!("{key}--{value}")),
                            label,
                            is_selected,
                            cx,
                        )
                        .h(px(64.))
                        .bg(studio_bg)
                        .child(preview)
                        .on_click(cx.listener(
                            move |this, _, window, cx| {
                                this.set_config(key, json!(value), window, cx);
                            },
                        )),
                    )
                    .child(tile_caption(label, is_selected, cx))
            }))
    }

    fn appearance_sections(&self, cx: &mut Context<Self>) -> (Div, Div) {
        let appearance = titled(
            self.text("外观", "Appearance"),
            card(cx)
                .gap_2p5()
                .child(
                    h_flex()
                        .gap_3()
                        .items_stretch()
                        .when(self.narrow, |row| row.flex_col())
                        .child(
                            v_flex()
                                .gap_2()
                                .flex_1()
                                .min_w_0()
                                .child(note(self.text("配色方案", "Color scheme"), cx))
                                .child(self.visual_picker("ui.color_scheme", cx)),
                        )
                        .when(!self.narrow, |row| {
                            row.child(div().w(px(1.)).bg(cx.theme().border))
                        })
                        .child(
                            v_flex()
                                .gap_2()
                                .flex_1()
                                .min_w_0()
                                .child(note(self.text("界面材质", "Interface material"), cx))
                                .child(self.visual_picker("ui.interface_material", cx)),
                        ),
                )
                .child(row_divider(cx))
                .child(self.field_row("ui.reduce_motion", false, cx)),
            cx,
        );

        let position = self.preferences.capsule_position;
        let preview = h_flex()
            .w_full()
            .h(px(108.))
            .p_4()
            .rounded(px(10.))
            .bg(if cx.theme().mode.is_dark() {
                gradient(0x28292e, 0x1c1d21)
            } else {
                gradient(0xe9edf3, 0xd8dfe9)
            })
            .border_1()
            .border_color(cx.theme().border.opacity(0.65))
            .justify_center()
            .when(position == "top", |row| row.items_start())
            .when(position == "bottom", |row| row.items_end())
            .when(position == "custom", |row| row.items_center().justify_end())
            .child(
                h_flex()
                    .h(px(36.))
                    .px_4()
                    .gap_2p5()
                    .items_center()
                    .rounded_full()
                    .bg(rgb(0x000000))
                    .border_1()
                    .border_color(rgba(0xffffff4a))
                    .shadow_lg()
                    .text_color(rgb(0xf2f2f7))
                    .child(waveform(&[3, 4, 6, 9, 12, 15, 12, 9, 6, 4, 3], 1.7))
                    .child(
                        div()
                            .text_size(px(11.5))
                            .child(self.text("轻声听写中 · 0:12", "Dictating softly · 0:12")),
                    ),
            );

        let anchor_btn =
            |value: &'static str, zh: &'static str, en: &'static str, cx: &mut Context<Self>| {
                let label = self.text(zh, en);
                Button::new(SharedString::from(format!("ui.capsule_position--{value}")))
                    .xsmall()
                    .h(px(21.))
                    .px_2p5()
                    .rounded(px(6.))
                    .label(label)
                    .selected(position == value)
                    .when(position == value, |button| button.primary())
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.set_config("ui.capsule_position", json!(value), window, cx);
                    }))
            };
        let anchors = v_flex()
            .w(px(148.))
            .h(px(88.))
            .flex_shrink_0()
            .p_1p5()
            .justify_between()
            .items_center()
            .rounded(px(10.))
            .border_1()
            .border_color(cx.theme().border)
            .bg(cx.theme().popover)
            .child(anchor_btn("top", "顶部", "Top", cx))
            .child(anchor_btn("custom", "自定义", "Custom", cx))
            .child(anchor_btn("bottom", "底部", "Bottom", cx));
        let capsule = titled(self.text("悬浮胶囊", "Floating capsule"), card(cx).gap_2p5()
            .child(preview)
            .child(row_divider(cx))
            .child(h_flex().items_center().gap_3()
                .child(v_flex().flex_1().min_w_0().gap_1()
                    .child(div().text_sm().font_weight(FontWeight::SEMIBOLD).child(self.text("胶囊位置", "Capsule position")))
                    .child(note(self.text("选择屏幕上的停靠位置；免提录音时也可直接拖动胶囊。", "Pick a screen anchor, or drag the capsule directly while dictating."), cx)))
                .child(anchors))
            .child(row_divider(cx))
            .child(h_flex().justify_between().gap_2().items_center().flex_wrap()
                .child(div().text_sm().font_weight(FontWeight::MEDIUM).child(self.text("重置自定义位置", "Reset custom position")))
                .child(Button::new("reset-capsule-position").small().rounded(px(7.))
                    .label(self.text("恢复底部默认", "Reset to bottom"))
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.apply_form_patch(json!({"ui": {
                            "capsule_position": "bottom", "capsule_custom_x": null, "capsule_custom_y": null
                        }}), window, cx);
                    })))), cx);
        let capsule_section = v_flex().gap_2().child(capsule).child(note(
            self.text(
                "悬浮胶囊始终保持深色外观。",
                "The floating capsule always uses its dark appearance.",
            ),
            cx,
        ));
        (appearance, capsule_section)
    }

    // -------------------------------------------------------------------------
    // Onboarding: 3-Step Focused Wizard (首次引导)
    // -------------------------------------------------------------------------
    pub(super) fn readiness(&self, key: &str) -> bool {
        self.array("environment_checks")
            .iter()
            .any(|check| check["key"] == key && check["status"] == "ok")
    }

    fn readiness_status(&self, key: &str) -> Option<&str> {
        self.array("environment_checks")
            .iter()
            .find(|check| check["key"] == key)
            .and_then(|check| check["status"].as_str())
    }

    fn onboarding_active_preset_label(&self) -> &'static str {
        match self.active_audio_preset() {
            Some("whisper") => self.text("已启用 · 轻声办公预设", "Active · Office Whisper"),
            Some("normal") => self.text("已启用 · 普通说话预设", "Active · Normal Voice"),
            Some("noisy") => self.text("已启用 · 嘈杂环境预设", "Active · Noisy Room"),
            Some("cardioid") => self.text("已启用 · 心形麦降噪预设", "Active · Cardioid Mic"),
            _ => self.text("已启用 · 自定义音频参数", "Active · Custom Audio"),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn onboarding_permission_row(
        &self,
        row_id: &'static str,
        button_id: &'static str,
        key: &str,
        title: &'static str,
        subtitle: &'static str,
        grant_label: &'static str,
        optional: bool,
        action_name: &'static str,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let ok = self.readiness(key);
        let tone = if ok {
            Tone::Success
        } else if optional {
            Tone::Neutral
        } else {
            Tone::Warning
        };
        let mut title_row = h_flex()
            .items_center()
            .gap_1p5()
            .flex_wrap()
            .child(div().text_sm().font_weight(FontWeight::MEDIUM).child(title));
        if optional {
            title_row = title_row.child(badge(self.text("可选", "Optional"), Tone::Neutral, cx));
        }

        let trailing = if ok {
            badge(self.text("已授权", "Granted"), Tone::Success, cx).into_any_element()
        } else {
            let mut button =
                Button::new(button_id)
                    .small()
                    .label(grant_label)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.action(action_name, json!({}), cx);
                    }));
            if !optional {
                button = button.primary();
            }
            button.into_any_element()
        };

        h_flex()
            .id(row_id)
            .test_support()
            .w_full()
            .justify_between()
            .items_center()
            .gap_3()
            .py_2()
            .border_b_1()
            .border_color(cx.theme().border.opacity(0.6))
            .child(
                h_flex()
                    .flex_1()
                    .min_w_0()
                    .items_start()
                    .gap_2()
                    .child(div().pt_1p5().child(status_dot(tone, cx)))
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_0p5()
                            .child(title_row)
                            .child(
                                div()
                                    .text_xs()
                                    .whitespace_normal()
                                    .text_color(cx.theme().muted_foreground)
                                    .child(subtitle),
                            ),
                    ),
            )
            .child(trailing)
            .into_any_element()
    }

    fn onboarding_step_three(&self, cx: &mut Context<Self>) -> Div {
        let api_key_ready = get(self.config(), "_api_key_set") == true;
        let accessibility_ready = self.readiness("accessibility");
        let hotkey_ready = self.readiness("hotkey_listener");
        let auto_paste_on = get(self.config(), "auto_paste") != false;
        let needs_guard = !api_key_ready || !accessibility_ready || !hotkey_ready || !auto_paste_on;

        let mut card = titled_card(
            self.text("现场按 Fn 试说一句", "Press Fn to try your first dictation"),
            Some(self.text(
                "光标已自动就绪。按住 Fn 轻声说一句，松开即可看到文字自动上屏。",
                "Cursor is ready. Hold Fn, whisper a sentence, and release to see it paste right here.",
            )),
            cx,
        )
        .child(self.field_row("audio.input_device", false, cx))
        .child(
            h_flex()
                .w_full()
                .justify_between()
                .items_center()
                .gap_2()
                .flex_wrap()
                .child(
                    badge(self.onboarding_active_preset_label(), Tone::Primary, cx)
                        .id("onboarding-active-preset")
                        .test_support(),
                )
                .child(
                    h_flex()
                        .gap_2()
                        .flex_wrap()
                        .child(
                            Button::new("onboarding-whisper-preset")
                                .small()
                                .label(self.text("轻声预设", "Whisper preset"))
                                .selected(self.active_audio_preset() == Some("whisper"))
                                .disabled(
                                    self.audio_busy()
                                        && !(self.mic == MicState::Recording
                                            && self.calibration.phase.is_none()),
                                )
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.preset("whisper", window, cx);
                                    this.focus_onboarding_sandbox(window, cx);
                                })),
                        )
                        .child(
                            Button::new("onboarding-calibrate")
                                .small()
                                .label(self.text("8 秒低声校准", "8-second calibration"))
                                .disabled(self.audio_busy())
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.calibration.open = true;
                                    this.sync_sandbox_focus(window, cx);
                                    cx.notify();
                                })),
                        ),
                ),
        );

        if needs_guard {
            let mut reasons = Vec::new();
            if !api_key_ready {
                reasons.push(self.text("尚未配置 API Key", "API key is not configured"));
            }
            if !accessibility_ready {
                reasons.push(self.text(
                    "尚未授予辅助功能权限",
                    "Accessibility permission is missing",
                ));
            } else if !hotkey_ready {
                reasons.push(self.text("快捷键监听尚未就绪", "Hotkey listener is not running"));
            }
            if !auto_paste_on {
                reasons.push(self.text("自动粘贴已关闭", "Auto-paste is turned off"));
            }
            let message = if self.english() {
                format!(
                    "Live Fn dictation cannot auto-paste yet ({}). Fix it below to test right here:",
                    reasons.join(", ")
                )
            } else {
                format!(
                    "暂时还不能直接按 Fn 上屏（{}），请先完成以下快捷处理：",
                    reasons.join("、")
                )
            };
            let mut guard_actions = h_flex().gap_2().flex_wrap();
            if !api_key_ready {
                guard_actions = guard_actions.child(
                    Button::new("onboarding-guard-step1")
                        .small()
                        .label(self.text("前往第 1 步填写 API Key", "Go to Step 1: API key"))
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.set_onboarding_step(0, window, cx);
                        })),
                );
            }
            if !accessibility_ready || !hotkey_ready {
                guard_actions = guard_actions.child(
                    Button::new("onboarding-guard-step2")
                        .small()
                        .label(self.text("前往第 2 步检查权限", "Go to Step 2: Permissions"))
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.set_onboarding_step(1, window, cx);
                        })),
                );
            }
            if !auto_paste_on {
                guard_actions = guard_actions.child(
                    Button::new("onboarding-guard-enable-autopaste")
                        .small()
                        .primary()
                        .label(self.text("开启自动粘贴", "Enable auto-paste"))
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.set_config("auto_paste", json!(true), window, cx);
                            this.focus_onboarding_sandbox(window, cx);
                        })),
                );
            }
            card = card.child(
                v_flex()
                    .id("onboarding-sandbox-guard")
                    .test_support()
                    .w_full()
                    .gap_2()
                    .p_3()
                    .rounded(cx.theme().radius)
                    .bg(cx.theme().yellow_light)
                    .border_1()
                    .border_color(cx.theme().yellow.opacity(0.36))
                    .child(
                        h_flex()
                            .items_start()
                            .gap_2()
                            .child(
                                div()
                                    .pt_0p5()
                                    .text_color(cx.theme().yellow)
                                    .child(Icon::new(IconName::TriangleAlert).small()),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_xs()
                                    .whitespace_normal()
                                    .text_color(cx.theme().foreground)
                                    .child(message),
                            ),
                    )
                    .child(guard_actions),
            );
        }

        if let Some(sandbox) = &self.onboarding_sandbox {
            card = card.child(
                div()
                    .id("onboarding-sandbox")
                    .test_support()
                    .w_full()
                    .child(
                        Textarea::new(sandbox)
                            .aria_label(self.text("首次听写试说框", "First dictation sandbox"))
                            .accessibility_id("onboarding-sandbox")
                            .h(px(104.)),
                    ),
            );
        }

        if self.onboarding_first_dictation_ok {
            card = card.child(
                banner(
                    self.text(
                        "首次听写成功！你已经可以随时按 Fn 开始语音输入。",
                        "First dictation succeeded! Press Fn anywhere to dictate.",
                    ),
                    Tone::Success,
                    cx,
                )
                .id("onboarding-dictation-success")
                .test_support(),
            );
        }

        let mut troubleshoot = recessed_disclosure_card(cx)
            .gap_2()
            .child(disclosure_header(
                SharedString::from("onboarding-mic-troubleshoot"),
                self.text("麦克风排障试音", "Microphone troubleshooting"),
                self.text(
                    "仅在试说无声时用于录制并回放原始麦克风声音",
                    "Optional raw mic loopback if dictation does not pick up your voice",
                ),
                self.onboarding_mic_troubleshoot_open,
                self.narrow,
                cx.listener(|this, _, _, cx| {
                    this.onboarding_mic_troubleshoot_open = !this.onboarding_mic_troubleshoot_open;
                    cx.notify();
                }),
                cx,
            ));
        if self.onboarding_mic_troubleshoot_open {
            troubleshoot = troubleshoot.child(
                v_flex()
                    .w_full()
                    .min_w_0()
                    .gap_2p5()
                    .pt_2()
                    .border_t_1()
                    .border_color(cx.theme().border.opacity(0.6))
                    .child(self.mic_card_body(true, cx)),
            );
        }

        card.child(troubleshoot)
    }

    fn onboarding(&self, cx: &mut Context<Self>) -> Div {
        let step = self.onboarding_step.min(2);
        let step_defs = [
            (0usize, "1. 连接服务", "1. Connect service"),
            (1usize, "2. 系统权限", "2. Permissions"),
            (2usize, "3. 按 Fn 试说", "3. Try dictating"),
        ];

        let stepper = h_flex()
            .w_full()
            .p_1()
            .gap_1()
            .rounded(px(10.))
            .bg(cx.theme().muted.opacity(0.75))
            .children(step_defs.into_iter().map(|(idx, zh, en)| {
                let active = step == idx;
                let done = idx < step;
                Button::new(("onboarding-step", idx))
                    .small()
                    .ghost()
                    .flex_1()
                    .rounded(px(7.))
                    .selected(active)
                    .when(active, |b| b.bg(cx.theme().group_box).shadow_xs())
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.set_onboarding_step(idx, window, cx);
                    }))
                    .child(
                        h_flex()
                            .items_center()
                            .justify_center()
                            .gap_1p5()
                            .when(done, |r| {
                                r.child(
                                    Icon::new(IconName::CircleCheck)
                                        .small()
                                        .text_color(cx.theme().success),
                                )
                            })
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(if active {
                                        FontWeight::SEMIBOLD
                                    } else {
                                        FontWeight::MEDIUM
                                    })
                                    .text_color(if active {
                                        cx.theme().foreground
                                    } else {
                                        cx.theme().muted_foreground
                                    })
                                    .child(self.text(zh, en)),
                            ),
                    )
            }));

        let step_card = match step {
            0 => {
                let mut step_one = titled_card(
                    self.text("连接语音服务", "Connect speech service"),
                    Some(self.text(
                        "输入 DashScope API Key 以启用识别与润色，密钥仅保存在本机。",
                        "Enter your DashScope API key for recognition and polishing. Saved locally.",
                    )),
                    cx,
                )
                .child(self.field_row("api_key", false, cx))
                .child(
                    h_flex()
                        .gap_2()
                        .flex_wrap()
                        .child(
                            Button::new("onboarding-check-models")
                                .small()
                                .primary()
                                .label(self.text(
                                    if self.model_checking {
                                        "验证中…"
                                    } else {
                                        "验证连接"
                                    },
                                    if self.model_checking {
                                        "Checking…"
                                    } else {
                                        "Verify connection"
                                    },
                                ))
                                .disabled(self.model_checking || !self.api_key_ready_or_draft(cx))
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.flush_api_key_and_check(window, cx);
                                })),
                        )
                        .child(
                            Button::new("onboarding-api-console")
                                .small()
                                .label(self.text("获取 API Key", "Get API key"))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.action(
                                        "openExternal",
                                        json!({"url": "https://dashscope.console.aliyun.com/apiKey"}),
                                        cx,
                                    );
                                })),
                        ),
                );
                if let Some(results) = self.model_results.as_array().filter(|r| !r.is_empty()) {
                    let mut list = h_flex()
                        .flex_wrap()
                        .gap_1()
                        .p_3()
                        .rounded_md()
                        .bg(cx.theme().secondary.opacity(0.45))
                        .border_1()
                        .border_color(cx.theme().border);
                    for result in results {
                        let name = result["display_name"]
                            .as_str()
                            .or(result["model"].as_str())
                            .unwrap_or("Model");
                        let status = result["status"].as_str().unwrap_or("error");
                        let message = schema::format_model_check_status(
                            status,
                            result["latency_ms"].as_u64(),
                            result["error"].as_str(),
                            self.english(),
                        );
                        list = list.child(
                            badge(
                                format!("{name} · {message}"),
                                if status == "ok" {
                                    Tone::Success
                                } else {
                                    Tone::Warning
                                },
                                cx,
                            )
                            .max_w_full()
                            .whitespace_normal(),
                        );
                    }
                    step_one = step_one.child(list);
                }
                step_one
            }
            1 => {
                let mut permissions = titled_card(
                    self.text("授予系统权限", "Grant macOS permissions"),
                    Some(self.text(
                        "只需授予麦克风和辅助功能两项权限即可开始使用；屏幕录制按需开启。",
                        "Grant Microphone and Accessibility to start dictating; Screen Recording is optional.",
                    )),
                    cx,
                )
                .child(self.onboarding_permission_row(
                    "onboarding-perm-microphone",
                    "onboarding-microphone",
                    "microphone_permission",
                    self.text("麦克风权限", "Microphone"),
                    self.text(
                        "用于采集语音与低声耳语输入。",
                        "Required to capture speech and whisper input.",
                    ),
                    self.text("授权麦克风", "Grant"),
                    false,
                    "openMicrophoneSettings",
                    cx,
                ))
                .child(self.onboarding_permission_row(
                    "onboarding-perm-accessibility",
                    "onboarding-accessibility",
                    "accessibility",
                    self.text("辅助功能权限", "Accessibility"),
                    self.text(
                        "用于全局快捷键监听与自动粘贴上屏。",
                        "Required for global hotkeys and auto-paste.",
                    ),
                    self.text("授权辅助功能", "Grant"),
                    false,
                    "openAccessibilitySettings",
                    cx,
                ))
                .child(self.onboarding_permission_row(
                    "onboarding-perm-screen-recording",
                    "onboarding-screen-recording",
                    "screen_recording",
                    self.text("屏幕录制权限", "Screen Recording"),
                    self.text(
                        "仅读取当前窗口、不保存截图，自动跳过密码框与排除应用。",
                        "Reads the active window only, saves no screenshots, and skips password fields and excluded apps.",
                    ),
                    self.text("按需授权", "Grant"),
                    true,
                    "openScreenRecordingSettings",
                    cx,
                ));

                let input_device_missing = self.readiness_status("input_device") == Some("error")
                    || (self.readiness("microphone_permission") && !self.readiness("input_device"));
                let hotkey_down =
                    self.readiness("accessibility") && !self.readiness("hotkey_listener");
                if input_device_missing || hotkey_down {
                    let warning = match (input_device_missing, hotkey_down) {
                        (true, true) => self.text(
                            "未检测到可用输入设备，且快捷键监听尚未就绪，请检查系统音频输入后点击「重新检查」。",
                            "No input device detected and the hotkey listener is not running. Check system audio input and click Check again.",
                        ),
                        (true, false) => self.text(
                            "未检测到可用麦克风输入设备，请连接麦克风后点击「重新检查」。",
                            "No microphone input device detected. Connect a microphone and click Check again.",
                        ),
                        (false, true) => self.text(
                            "辅助功能已授权，但快捷键监听尚未就绪，请点击「重新检查」或重启应用。",
                            "Accessibility is granted, but the hotkey listener is not running yet. Click Check again or relaunch the app.",
                        ),
                        (false, false) => "",
                    };
                    permissions = permissions.child(
                        banner(warning, Tone::Warning, cx)
                            .id("onboarding-step2-warning")
                            .test_support(),
                    );
                }

                permissions.child(
                    h_flex().gap_2().flex_wrap().pt_1().child(
                        Button::new("onboarding-refresh")
                            .small()
                            .icon(IconName::RefreshCw)
                            .label(self.text("重新检查", "Check again"))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.action("refreshEnvironment", json!({}), cx);
                                this.action("refreshDevices", json!({}), cx);
                            })),
                    ),
                )
            }
            _ => self.onboarding_step_three(cx),
        };

        let missing = [
            get(self.config(), "_api_key_set") == true,
            !self.array("devices").is_empty() && self.readiness("input_device"),
            self.readiness("accessibility"),
            self.readiness("hotkey_listener"),
        ]
        .into_iter()
        .filter(|ready| !ready)
        .count();
        let can_finish = missing == 0;

        let mut nav_buttons = h_flex().gap_2().flex_wrap().items_center();
        if !can_finish {
            nav_buttons = nav_buttons.child(
                note(
                    if self.english() {
                        format!("{missing} item(s) left")
                    } else {
                        format!("还差 {missing} 项")
                    },
                    cx,
                )
                .id("onboarding-missing"),
            );
        }
        if step > 0 {
            nav_buttons = nav_buttons.child(
                Button::new("onboarding-prev")
                    .small()
                    .label(self.text("上一步", "Back"))
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.set_onboarding_step(
                            this.onboarding_step.saturating_sub(1),
                            window,
                            cx,
                        );
                    })),
            );
        }
        if step < 2 {
            nav_buttons = nav_buttons.child(
                Button::new("onboarding-next")
                    .small()
                    .primary()
                    .label(self.text("下一步", "Continue"))
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.set_onboarding_step((this.onboarding_step + 1).min(2), window, cx);
                    })),
            );
        }
        nav_buttons = nav_buttons.child(
            Button::new("finish-onboarding")
                .small()
                .when(self.onboarding_first_dictation_ok, |btn| btn.primary())
                .label(self.text("完成设置", "Finish setup"))
                .disabled(!can_finish)
                .on_click(cx.listener(|this, _, window, cx| {
                    this.apply_form_patch(
                        json!({"ui":{"onboarding_completed":true,"onboarding_skipped":false}}),
                        window,
                        cx,
                    );
                })),
        );

        v_flex()
            .w_full()
            .max_w(px(620.))
            .mx_auto()
            .pt_6()
            .gap_5()
            .child(
                v_flex()
                    .w_full()
                    .items_center()
                    .gap_2p5()
                    .child(self.active_icon(52.))
                    .child(
                        v_flex()
                            .items_center()
                            .gap_1()
                            .child(
                                div()
                                    .text_xl()
                                    .font_weight(FontWeight::BOLD)
                                    .child(self.text("欢迎使用 Vocal More", "Welcome to Vocal More")),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(cx.theme().muted_foreground)
                                    .child(self.text(
                                        "三步完成设置，即可按 Fn 开始轻声听写。",
                                        "Three quick steps, then press Fn to whisper and dictate.",
                                    )),
                            ),
                    ),
            )
            .child(stepper)
            .child(step_card)
            .child(
                h_flex()
                    .w_full()
                    .justify_between()
                    .items_center()
                    .gap_2()
                    .flex_wrap()
                    .pt_2()
                    .child(
                        Button::new("skip-onboarding")
                            .small()
                            .ghost()
                            .label(self.text("稍后设置", "Set up later"))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.stop_mic();
                                this.apply_form_patch(json!({"ui":{"onboarding_completed":true,"onboarding_skipped":true}}), window, cx);
                            })),
                    )
                    .child(nav_buttons),
            )
    }

    // -------------------------------------------------------------------------
    // Calibration Sheet (低声输入校准)
    // -------------------------------------------------------------------------
    fn calibration_sheet(&self, cx: &mut Context<Self>) -> Div {
        let mut contents = titled_card(
            self.text("8 秒低声校准", "8-second whisper calibration"),
            Some(self.text(
                "先保持房间安静 3 秒，再轻声朗读：“今天的工作安排已经准备好了。”",
                "Stay quiet for 3 seconds, then whisper: \"My work plan for today is ready.\"",
            )),
            cx,
        )
        .id("calibration-sheet-card")
        .w(px(if self.narrow { 520. } else { 540. }))
        .max_w_full()
        .max_h(px(440.))
        .overflow_y_scroll()
        .shadow_lg();

        if self.calibration.phase.is_some() {
            contents = contents.child(self.calibration_meter.clone());
        } else if let Some(result) = &self.calibration.result {
            match result {
                Ok(result) => {
                    let mut diff = v_flex()
                        .gap_1()
                        .p_3()
                        .rounded_md()
                        .bg(cx.theme().secondary.opacity(0.45))
                        .border_1()
                        .border_color(cx.theme().border)
                        .child(readout(
                            self.text("环境底噪", "Noise floor"),
                            format!("{:.1} dBFS", result.noise),
                            cx,
                        ))
                        .child(readout(
                            self.text("低声电平", "Whisper level"),
                            format!("{:.1} dBFS", result.whisper),
                            cx,
                        ));
                    for (key, value) in calibration::changes(result, self.config()) {
                        diff = diff.child(readout(
                            schema::FIELDS
                                .iter()
                                .find(|field| field.key == key)
                                .map(|field| field.title(self.english()))
                                .unwrap_or(key),
                            schema::format_calibration_value(key, &value, self.english()),
                            cx,
                        ));
                    }
                    contents = contents
                        .child(banner(
                            self.text(
                                "测量完成，建议应用以下低声参数组合：",
                                "Measurement complete. Recommended low-voice settings:",
                            ),
                            Tone::Success,
                            cx,
                        ))
                        .child(diff);
                    if result.clamped {
                        contents = contents.child(banner(
                            self.text(
                                "建议增益已限制在 1 至 50 的安全范围内。",
                                "Recommended gain was clamped to the safe range of 1 to 50.",
                            ),
                            Tone::Warning,
                            cx,
                        ));
                    }
                    contents = contents.child(
                        Button::new("apply-calibration")
                            .small()
                            .primary()
                            .label(self.text("应用上述建议", "Apply recommendation"))
                            .on_click(cx.listener(|this, _, window, cx| {
                                if let Some(Ok(result)) = &this.calibration.result {
                                    let changes = calibration::changes(result, this.config());
                                    let mut patch = json!({});
                                    for (key, value) in changes {
                                        super::schema::put(&mut patch, key, value);
                                    }
                                    this.apply_form_patch(patch, window, cx);
                                }
                                this.close_calibration();
                                cx.notify();
                            })),
                    );
                }
                Err(reason) => {
                    contents = contents.child(banner(
                        if *reason == "low-snr" {
                            self.text(
                                "低声与背景噪声差异不足，请靠近麦克风或降低环境噪声后重测。",
                                "Whisper level is too close to room noise. Move closer or reduce noise.",
                            )
                        } else {
                            self.text(
                                "有效样本不足，请重新测量。",
                                "Not enough valid samples. Measure again.",
                            )
                        },
                        Tone::Warning,
                        cx,
                    ));
                }
            }
        }
        if let Some(error) = &self.mic_error {
            contents = contents.child(banner(error.clone(), Tone::Danger, cx));
        }

        let mut footer = h_flex().justify_end().gap_2().pt_2().child(
            Button::new("close-calibration")
                .small()
                .label(self.text("关闭", "Close"))
                .on_click(cx.listener(|this, _, _, cx| {
                    this.close_calibration();
                    cx.notify();
                })),
        );
        if self.calibration.phase.is_none() {
            let measured = matches!(self.calibration.result, Some(Ok(_)));
            footer = footer.child(
                Button::new("start-calibration")
                    .small()
                    .when(!measured, |button| button.primary())
                    .label(if measured {
                        self.text("重新测量", "Measure again")
                    } else {
                        self.text("开始测量", "Start measurement")
                    })
                    .disabled(self.audio_busy())
                    .on_click(cx.listener(|this, _, _, cx| this.start_calibration(cx))),
            );
        }

        div()
            .absolute()
            .inset_0()
            .occlude()
            .p_4()
            .bg(cx.theme().background.opacity(0.88))
            .flex()
            .items_center()
            .justify_center()
            .child(contents.child(footer))
    }

    pub(super) fn matches_settings(&self, tab: Tab, query: &str) -> bool {
        if query.trim().is_empty() {
            return true;
        }
        let en = self.english();
        let keywords = match tab {
            Tab::Engine => "权限 麦克风 试音 API Key 屏幕录制 permissions microphone screen test",
            Tab::General => {
                "iCloud 同步 cloud sync 配置文件 维护 首次设置 代理 外观 胶囊 主题 材质 proxy config file maintenance setup appearance capsule theme material"
            }
            Tab::Audio => {
                "低声场景预设 低语校准 诊断 丢块 dsp 信号处理 高通 增益 触发键 触发方式 模式 免提 按住说话 粘贴 自动粘贴 Fn 快捷键 心形 降噪门 指向 雷蛇 whisper presets calibration diagnostics trigger mode hands-free push to talk paste auto paste hotkeys cardioid noise gate seiren"
            }
            Tab::Recognition => {
                "识别 端点 实时 自定义提示词 微调 细节 语气 风格 润色 model studio endpoint realtime custom prompts fine-tune tone persona polish"
            }
            Tab::SmartContext => {
                "智能上下文 语义记忆 看当前窗口 光标上下文 自定义听写场景 输入预测 动态热词 光标衔接 诊断 隐私 排除 权限 smart context semantic memory window cursor dictation scenes prediction hotwords boundary alignment diagnostics privacy excluded permissions"
            }
            Tab::Dictionary => {
                "自定义词条 隐私 学习审查 bundle id yaml 词典文件 custom terms privacy learning review file"
            }
            Tab::History => "录音 费用 存储 压缩 recordings billing storage compression",
            Tab::Labs => {
                "实验室 实验 常开录音 滚动录音 持续录音 标记 时间段 保留时长 缓存 前缓冲 labs experimental always-on rolling recording mark retention cache preroll"
            }
        };
        query.to_lowercase().split_whitespace().all(|word| {
            tab.title(en).to_lowercase().contains(word)
                || tab.title(!en).to_lowercase().contains(word)
                || keywords.to_lowercase().contains(word)
                || schema::SECTIONS.iter().any(|(owner, zh, title, _)| {
                    *owner == tab
                        && (zh.to_lowercase().contains(word) || title.to_lowercase().contains(word))
                })
                || schema::FIELDS
                    .iter()
                    .filter(|field| field.tab == tab)
                    .any(|field| {
                        field.key.contains(word)
                            || field.zh.to_lowercase().contains(word)
                            || field.en.to_lowercase().contains(word)
                    })
        })
    }

    fn active_icon(&self, size: f32) -> impl IntoElement {
        app_icon(self.preferences.app_icon, size)
    }

    fn engine_state(&self, attention: usize) -> &'static str {
        if attention > 0 {
            self.text("需要处理", "Needs attention")
        } else {
            self.text("随时可以听写", "Ready to dictate")
        }
    }

    fn active_audio_preset_short_label(&self) -> &'static str {
        match self.active_audio_preset() {
            Some("whisper") => self.text("轻声办公", "Office Whisper"),
            Some("normal") => self.text("普通说话", "Normal Voice"),
            Some("noisy") => self.text("嘈杂环境", "Noisy Room"),
            Some("cardioid") => self.text("心形麦降噪", "Cardioid Mic"),
            _ => self.text("自定义", "Custom"),
        }
    }

    fn home_trigger_summary(&self) -> String {
        let fn_enabled = get(self.config(), "hotkey.active_hotkeys")
            .as_array()
            .map(|keys| keys.iter().any(|key| key == "fn"))
            .unwrap_or(true);
        let custom_keys = shortcut::custom_keys(self.config());
        let trigger_key = if fn_enabled {
            Some("Fn".to_owned())
        } else {
            custom_keys
                .first()
                .and_then(|key| key["display_name"].as_str())
                .filter(|name| !name.is_empty())
                .map(str::to_owned)
        };
        let Some(trigger_key) = trigger_key else {
            return self.text("快捷键已关闭", "Shortcuts off").to_owned();
        };
        let mode = if get(self.config(), "default_mode") == "walkie_talkie" {
            self.text("按住说话", "Push to talk")
        } else {
            self.text("轻按免提", "Hands-free")
        };
        format!("{trigger_key} · {mode}")
    }

    fn home_polish_summary(&self) -> &'static str {
        if get(self.config(), "enable_polish") == true {
            match self.active_polish_style() {
                Some("structured") => self.text("清晰结构化", "Structured"),
                Some("technical") => self.text("技术文档", "Technical"),
                Some("chat") => self.text("轻松聊天", "Casual chat"),
                Some("prompt") => self.text("AI 提示词", "AI prompt"),
                Some("minimal") => self.text("原话轻修", "Light clean"),
                _ => self.text("自定义", "Custom"),
            }
        } else {
            self.text("已关闭", "Off")
        }
    }

    fn sidebar_item(&self, tab: Tab, attention: usize, cx: &mut Context<Self>) -> Button {
        let title = tab.title(self.english());
        let active = self.tab == tab;
        let featured = tab == Tab::Engine;
        let pending = if tab == Tab::Dictionary {
            self.pending_learning_count()
        } else {
            0
        };
        let icon = if featured {
            self.active_icon(34.).into_any_element()
        } else {
            let (name, top, bottom, ink) = match tab {
                Tab::General => (IconName::Settings, 0x98989d, 0x6e6e73, 0xffffff),
                Tab::Labs => (IconName::WandSparkles, 0xf59e0b, 0xd97706, 0xffffff),
                Tab::Audio => (IconName::AudioLines, 0x2b95ff, 0x007aff, 0xffffff),
                Tab::Recognition => (IconName::Languages, 0x667eea, 0x4c5fd5, 0xffffff),
                Tab::SmartContext => (IconName::Sparkles, 0x8e72e8, 0x654bc4, 0xffffff),
                Tab::Dictionary => (IconName::BookOpen, 0xea8b56, 0xd4603a, 0xffffff),
                Tab::History => (IconName::Clock, 0x3eb8a0, 0x249186, 0xffffff),
                Tab::Engine => unreachable!(),
            };
            h_flex()
                .size(px(22.))
                .flex_shrink_0()
                .rounded(px(6.))
                .items_center()
                .justify_center()
                .bg(gradient(top, bottom))
                .text_color(rgb(ink))
                .child(Icon::new(name).xsmall())
                .into_any_element()
        };
        Button::new(tab.id())
            .ghost()
            .w_full()
            .h(px(if featured { 46. } else { 34. }))
            .rounded(px(9.))
            .px_2()
            .accessibility_label(title)
            .selected(active)
            .text_color(cx.theme().sidebar_foreground)
            .when(active, |button| {
                button
                    .bg(cx.theme().sidebar_accent)
                    .text_color(cx.theme().sidebar_accent_foreground)
            })
            .on_click(cx.listener(move |this, _, window, cx| {
                let query = this.sidebar_search.read(cx).value().to_string();
                let target = this.resolve_search_target(tab, &query);
                this.sidebar_search
                    .update(cx, |input, cx| input.set_value("", window, cx));
                this.navigate_to_target(target, window, cx);
            }))
            .child(
                h_flex()
                    .w_full()
                    .min_w_0()
                    .gap_2p5()
                    .items_center()
                    .child(icon)
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .child(
                                div()
                                    .text_size(px(13.5))
                                    .font_weight(if active || featured {
                                        FontWeight::SEMIBOLD
                                    } else {
                                        FontWeight::NORMAL
                                    })
                                    .child(title),
                            )
                            .when(featured, |copy| {
                                copy.child(note(self.engine_state(attention), cx))
                            }),
                    )
                    .when(featured && attention > 0, |row| {
                        row.child(status_dot(Tone::Warning, cx))
                    })
                    .when(pending > 0, |row| {
                        row.child(badge(format!("{pending}"), Tone::Primary, cx))
                    }),
            )
    }

    fn settings_sidebar(&self, attention: usize, cx: &mut Context<Self>) -> Div {
        let query = self.sidebar_search.read(cx).value().to_string();
        let mut sidebar = v_flex()
            .id("settings-sidebar")
            .overflow_y_scroll()
            .w(px(if self.narrow { 184. } else { 259. }))
            .h_full()
            .flex_shrink_0()
            .bg(if self.preferences.interface_material == "glass" {
                cx.theme().sidebar.opacity(0.84)
            } else {
                cx.theme().sidebar
            })
            .border_r_1()
            .border_color(cx.theme().sidebar_border)
            .pt(px(44.))
            .px(px(13.))
            .pb_3()
            .gap_3()
            .child(self.filter_input(
                "settings-sidebar-search",
                &self.sidebar_search,
                self.text("搜索设置", "Search settings"),
                cx,
            ));
        let mut found = false;
        for group in [
            &[Tab::Engine][..],
            &[Tab::Audio, Tab::Recognition, Tab::SmartContext],
            &[Tab::Dictionary, Tab::History, Tab::General, Tab::Labs],
        ] {
            let mut items = v_flex().gap_0p5();
            let mut has_items = false;
            for &tab in group
                .iter()
                .filter(|&&tab| self.matches_settings(tab, &query))
            {
                items = items.child(self.sidebar_item(tab, attention, cx));
                has_items = true;
            }
            if has_items {
                sidebar = sidebar.child(items);
                found = true;
            }
        }
        div()
            .h_full()
            .flex_shrink_0()
            .child(sidebar.when(!found, |sidebar| {
                sidebar.child(
                    div()
                        .id("settings-search-empty")
                        .test_support()
                        .px_2()
                        .child(note(
                            self.text("没有匹配的设置", "No matching settings"),
                            cx,
                        )),
                )
            }))
    }

    fn filter_input(
        &self,
        id: &'static str,
        input: &Entity<gpui_kit::component::input::InputState>,
        label: &'static str,
        cx: &App,
    ) -> Div {
        div()
            .w_full()
            .min_w_0()
            .rounded_full()
            .bg(cx.theme().secondary)
            .child(
                Input::new(input)
                    .id(id)
                    .accessibility_id(id)
                    .aria_label(label)
                    .appearance(false)
                    .w_full()
                    .prefix(
                        Icon::new(IconName::Search)
                            .small()
                            .text_color(cx.theme().muted_foreground),
                    ),
            )
    }

    fn settings_header(&self, cx: &mut Context<Self>) -> Div {
        h_flex()
            .h(px(52.))
            .flex_shrink_0()
            .px(px(24.))
            .gap(px(10.))
            .items_center()
            .child(
                h_flex()
                    .items_center()
                    .gap_0p5()
                    .child(
                        Button::new("nav-back")
                            .ghost()
                            .small()
                            .rounded(px(7.))
                            .w(px(28.))
                            .h(px(28.))
                            .icon(IconName::ChevronLeft)
                            .accessibility_label(self.text("后退", "Back"))
                            .disabled(self.nav_index == 0)
                            .on_click(cx.listener(|this, _, window, cx| this.go_back(window, cx))),
                    )
                    .child(
                        Button::new("nav-forward")
                            .ghost()
                            .small()
                            .rounded(px(7.))
                            .w(px(28.))
                            .h(px(28.))
                            .icon(IconName::ChevronRight)
                            .accessibility_label(self.text("前进", "Forward"))
                            .disabled(self.nav_index + 1 == self.nav_history.len())
                            .on_click(
                                cx.listener(|this, _, window, cx| this.go_forward(window, cx)),
                            ),
                    ),
            )
            .child(
                div()
                    .flex_1()
                    .h_full()
                    .flex()
                    .items_center()
                    .window_control_area(WindowControlArea::Drag)
                    .text_size(px(16.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(self.tab.title(self.english())),
            )
            .when(self.tab == Tab::History, |header| {
                header.child(
                    Button::new("page-actions")
                        .ghost()
                        .small()
                        .rounded(px(7.))
                        .size(px(28.))
                        .icon(IconName::Ellipsis)
                        .accessibility_label(self.text("刷新录音", "Refresh recordings"))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.action("getRecordings", json!({}), cx);
                        })),
                )
            })
    }
}

impl Render for Settings {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.recover_rejected_action(window, cx);
        self.ensure_visible_controls(window, cx);
        self.narrow = window.viewport_size().width < px(780.);
        let glass = self.preferences.interface_material == "glass";
        let mut root = h_flex()
            .relative()
            .size_full()
            .whitespace_normal()
            .font_family(cx.theme().font_family.clone())
            .text_color(cx.theme().foreground)
            .when(!glass, |root| root.bg(cx.theme().background));

        if get(self.config(), "ui.onboarding_completed") != true {
            root = root.child(
                div()
                    .id("onboarding-page")
                    .test_support()
                    .size_full()
                    .bg(cx.theme().background)
                    .overflow_y_scroll()
                    .p_6()
                    .pt(px(44.))
                    .child(self.onboarding(cx)),
            );
        } else {
            let attention = self.attention_count();
            let page = match self.tab {
                Tab::Engine => self.engine_page(attention, cx),
                Tab::Audio => self.audio_page(cx),
                Tab::Recognition => self.recognition_page(cx),
                Tab::SmartContext => self.smart_context_page(cx),
                Tab::Dictionary => self.dictionary_page(cx),
                Tab::History => self.history_page(cx),
                Tab::General => self.general_page(cx),
                Tab::Labs => self.labs_page(cx),
            };
            root = root.child(self.settings_sidebar(attention, cx)).child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .bg(if glass {
                        cx.theme().background.opacity(0.95)
                    } else {
                        cx.theme().background
                    })
                    .child(self.settings_header(cx))
                    .child(
                        v_flex()
                            .id("settings-page")
                            .test_support()
                            .track_scroll(&self.page_scroll)
                            .overflow_y_scroll()
                            .flex_1()
                            .min_h_0()
                            .w_full()
                            .px(px(24.))
                            .pt_1()
                            .pb_6()
                            .gap_5()
                            .child(page.flex_shrink_0()),
                    ),
            );
        }

        if let Some(error) = &self.error {
            root = root.child(
                h_flex()
                    .absolute()
                    .bottom_3()
                    .left_3()
                    .right_3()
                    .occlude()
                    .p_3()
                    .gap_3()
                    .rounded(cx.theme().radius_lg)
                    .bg(cx.theme().danger)
                    .text_color(cx.theme().danger_foreground)
                    .child(div().flex_1().text_sm().child(error.clone()))
                    .child(
                        Button::new("dismiss-settings-error")
                            .small()
                            .label(self.text("关闭", "Dismiss"))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.error = None;
                                cx.notify();
                            })),
                    ),
            );
        }
        if self.calibration.open {
            root = root.child(self.calibration_sheet(cx));
        }
        root
    }
}

#[cfg(test)]
mod tests {
    use super::{HistoryCache, HistorySearchRow};
    use serde_json::json;

    #[test]
    fn history_search_matches_text_metadata_and_nested_meeting_fields() {
        let record = json!({
            "transcript": "Café #notes",
            "raw_text": "Original phrase",
            "error": "TIMEOUT",
            "timestamp": "2026-11-30",
            "asr_model": "Fun-ASR",
            "mode": "meeting",
            "meeting": {"minutes": {"summary": "Roadmap"}, "segments": [{"text": "Next steps"}]},
        });
        let row = HistorySearchRow::new(&record);
        for query in [
            "café #notes",
            "original",
            "timeout",
            "2026-11-30",
            "fun-asr",
            "meeting",
            "roadmap",
            "next steps",
            "",
        ] {
            assert!(row.matches(query), "missing match for {query}");
        }
        assert!(!row.matches("raw_text"));
        assert!(!row.matches("unknown phrase"));
    }

    #[test]
    fn history_filters_partial_recordings_separately_from_failed() {
        let mut cache = HistoryCache::default();
        cache.rebuild(&[
            json!({"id":"complete", "status":"success"}),
            json!({"id":"incomplete", "status":"partial", "mode":"meeting"}),
            json!({"id":"error", "status":"failed"}),
        ]);
        cache.update_indices("all", None);
        assert_eq!(cache.indices, [0, 1, 2]);
        cache.update_indices("failed", None);
        assert_eq!(cache.indices, [2]);
        cache.update_indices("partial", None);
        assert_eq!(cache.indices, [1]);
        cache.update_indices("meeting", None);
        assert_eq!(cache.indices, [1]);
    }

    #[test]
    fn history_billing_covers_all_recordings_independent_of_filters() {
        let recordings = [
            json!({"id":"one", "billing":{"total_cost_cny": 0.5, "asr_cost_cny":0.125, "polish_cost_cny":0.375}}),
            json!({"id":"two", "status":"failed", "billing":{"total_cost_cny":0.25, "asr_cost_cny":0.25, "estimated":true}}),
            json!({"id":"three"}),
        ];
        let mut cache = HistoryCache::default();
        cache.rebuild(&recordings);
        let index = cache.rows.as_ptr();
        cache.update_indices("failed", None);
        assert_eq!(cache.indices, [1]);
        assert_eq!(cache.billing, [0.75, 0.375, 0.375]);
        assert!(cache.estimated);
        cache.update_indices("all", Some("three"));
        assert_eq!(cache.rows.as_ptr(), index);
        assert_eq!(cache.indices, [2, 0, 1]);
        cache.rebuild(&recordings[..1]);
        assert_eq!(cache.billing, [0.5, 0.125, 0.375]);
        assert!(!cache.estimated);
    }
}
