// SPDX-License-Identifier: GPL-3.0-only
//! Native settings window. It holds view state and sends nonblocking intents;
//! the application backend owns all durable configuration and recordings.
mod calibration;
pub mod components;
mod dictionary;
mod pages;
mod scenes;
pub mod schema;
mod shortcut;
mod smart_context;
#[cfg(feature = "ui-test")]
pub mod testing;

use crate::bridge::{CommandSink, ControlIntent, config_revision, preserve_snapshot_config};
use crate::theme::{self, UiPreferences};
use gpui_kit::component::{
    IndexPath,
    button::Button,
    input::{InputEvent, InputState, TextareaState},
    select::{SelectEvent, SelectItem, SelectState},
    slider::{SliderEvent, SliderState},
};
use gpui_kit::prelude::FluentBuilder;
use gpui_kit::*;
use schema::{Field, Kind, Tab, get, put};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

const SANDBOX_CORRELATION_WINDOW: Duration = Duration::from_secs(5);

struct PendingSandboxDictation {
    text: String,
    baseline_occurrences: usize,
    received_at: Instant,
}

fn matches_sandbox_dictation(
    pending: &PendingSandboxDictation,
    new_text: &str,
    now: Instant,
) -> bool {
    if now.saturating_duration_since(pending.received_at) > SANDBOX_CORRELATION_WINDOW {
        return false;
    }
    new_text.matches(&pending.text).count() > pending.baseline_occurrences
}

#[derive(Clone, PartialEq)]
pub(super) struct OptionItem {
    pub value: SharedString,
    pub label: SharedString,
    pub disabled: bool,
}
impl SelectItem for OptionItem {
    type Value = SharedString;
    fn title(&self) -> SharedString {
        self.label.clone()
    }
    fn value(&self) -> &SharedString {
        &self.value
    }
    fn disabled(&self) -> bool {
        self.disabled
    }
}
pub(super) enum Control {
    Input(Entity<InputState>),
    Select(Entity<SelectState<Vec<OptionItem>>>),
    Slider(Entity<SliderState>),
    Toggle,
}

#[derive(Clone, Copy, Eq, Hash, PartialEq)]
enum ConfigDraft {
    Input(&'static str),
    Prompt(&'static str),
}
#[derive(Clone, Debug)]
struct SearchTarget {
    tab: Tab,
    dict_sub_tab: Option<dictionary::DictionaryTab>,
    disclosure: Option<&'static str>,
    scroll_target: Option<SharedString>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum MicState {
    Idle,
    Starting,
    Recording,
    Done,
    Error,
}

pub struct Settings {
    pub(super) snapshot: Value,
    committed_config: Value,
    preferences: UiPreferences,
    english_placeholders: bool,
    select_options: HashMap<&'static str, Vec<OptionItem>>,
    scenes: vocal_more_backend::scenes::Scenes,
    pub(super) commands: CommandSink,
    pub(super) tab: Tab,
    pub(super) narrow: bool,
    nav_history: Vec<Tab>,
    nav_index: usize,
    page_scroll: ScrollHandle,
    sidebar_search: Entity<InputState>,
    pub(super) controls: HashMap<&'static str, Control>,
    pub(super) prompts: HashMap<&'static str, Entity<TextareaState>>,
    edit_rev: u64,
    dirty_fields: HashMap<&'static str, u64>,
    dirty_prompts: HashMap<&'static str, u64>,
    dirty_api_key: Option<u64>,
    scene_editor: Option<scenes::Editor>,
    pub(super) prompt_category: &'static str,
    pub(super) memory_panel_open: bool,
    pub(super) memory_note_input: Option<Entity<InputState>>,
    pending_memory_note_draft: Option<(u64, String)>,
    pub(super) term: Option<Entity<InputState>>,
    pub(super) aliases: Option<Entity<InputState>>,
    dict: dictionary::State,
    pub(super) filter: Option<Entity<InputState>>,
    pub(super) capture: shortcut::Capture,
    capture_begin_request: Option<u64>,
    capture_lease_id: Option<u64>,
    _close_shortcut: Subscription,
    pub(super) show_key: bool,
    pub(super) model_checking: bool,
    pub(super) model_results: Value,
    pub(super) mic: MicState,
    mic_take_id: u64,
    mic_start_request: Option<u64>,
    mic_generation: Option<u64>,
    mic_stop_request: Option<u64>,
    mic_meter: Entity<pages::MicMeterView>,
    calibration_meter: Entity<pages::MicMeterView>,
    pub(super) diagnostics_copied: bool,
    diagnostics_copied_epoch: u64,
    pub(super) pending_scroll_target: Option<SharedString>,
    pub(super) mic_error: Option<String>,
    pub(super) mic_playable: bool,
    pub(super) mic_playing: bool,
    mic_playback_requested: bool,
    mic_auto_play: bool,
    pub(super) calibration: calibration::Calibration,
    pub(super) pending_deletion: Option<(String, u64)>,
    pub(super) deletion_epoch: u64,
    pub(super) playing: Option<String>,
    pub(super) copied: Option<String>,
    copied_epoch: u64,
    pub(super) focus_recording: Option<String>,
    pub(super) compacting: bool,
    pub(super) error: Option<String>,
    pub(super) rerun_confirm: bool,
    pub(super) advanced_sections: HashMap<&'static str, bool>,
    pub(super) onboarding_step: usize,
    pub(super) onboarding_sandbox: Option<Entity<TextareaState>>,
    pub(super) onboarding_first_dictation_ok: bool,
    pub(super) onboarding_mic_troubleshoot_open: bool,
    pending_sandbox_dictation: Option<PendingSandboxDictation>,
    sandbox_focused: Arc<AtomicBool>,
    pub(super) history_filter: &'static str,
    history: pages::HistoryCache,
    history_page: components::ListPage,
    pub(super) expanded_meetings: HashSet<String>,
    pending: HashMap<u64, String>,
    config_draft_submissions: HashMap<ConfigDraft, u64>,
    pending_config_drafts: HashMap<u64, (u64, Vec<ConfigDraft>)>,
    rejected_action: Option<String>,
    closed: bool,
}

pub fn open(
    snapshot: Value,
    commands: CommandSink,
    cx: &mut App,
) -> anyhow::Result<(AnyWindowHandle, Entity<Settings>)> {
    open_with_sandbox_focus(snapshot, commands, Arc::new(AtomicBool::new(false)), cx)
}

pub fn open_with_sandbox_focus(
    snapshot: Value,
    commands: CommandSink,
    sandbox_focused: Arc<AtomicBool>,
    cx: &mut App,
) -> anyhow::Result<(AnyWindowHandle, Entity<Settings>)> {
    let options = WindowOptions {
        window_bounds: Some(WindowBounds::centered(size(px(890.), px(687.)), cx)),
        window_min_size: Some(size(px(640.), px(480.))),
        titlebar: Some(TitlebarOptions {
            title: None,
            appears_transparent: true,
            traffic_light_position: Some(point(px(18.), px(18.))),
        }),
        window_background: theme::window_background(&UiPreferences::from_config(
            &snapshot["config"],
        )),
        ..Default::default()
    };
    gpui_kit::open_window(options, cx, move |window, cx| {
        cx.new(|cx| Settings::new(snapshot, commands, sandbox_focused, window, cx))
    })
    .map_err(|error| anyhow::anyhow!(error.to_string()))
}

fn history_text(record: &Value) -> Option<&str> {
    ["final_text", "transcript"]
        .into_iter()
        .filter_map(|key| record[key].as_str())
        .find(|text| !text.is_empty())
}

fn history_copy_payload(snapshot: &Value, id: &Value) -> Option<Value> {
    let id = id.as_str()?;
    let row = snapshot["recordings"]
        .as_array()?
        .iter()
        .find(|row| row["id"] == id)?;
    Some(json!({"id": id, "text": history_text(row)?}))
}

impl Settings {
    fn new(
        mut snapshot: Value,
        commands: CommandSink,
        sandbox_focused: Arc<AtomicBool>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let preferences = normalize_snapshot(&mut snapshot);
        let initial_tab = Tab::from_id(snapshot["initial_tab"].as_str().unwrap_or_default());
        let window_id = window.window_handle().window_id();
        let close_shortcut = cx.intercept_keystrokes(move |event, window, cx| {
            let key = &event.keystroke;
            if window.window_handle().window_id() == window_id
                && key.key == "w"
                && key.modifiers.platform
                && key.modifiers.number_of_modifiers() == 1
            {
                cx.stop_propagation();
                window.remove_window();
            }
        });
        let mut this = Self {
            committed_config: snapshot["config"].clone(),
            preferences,
            english_placeholders: snapshot["config"]["ui"]["language"] == "en",
            select_options: HashMap::new(),
            scenes: parse_scenes(&snapshot["config"]),
            diagnostics_copied: false,
            diagnostics_copied_epoch: 0,
            pending_scroll_target: None,
            tab: initial_tab,
            nav_history: vec![initial_tab],
            nav_index: 0,
            page_scroll: ScrollHandle::new(),
            sidebar_search: cx.new(|cx| InputState::new(window, cx)),
            narrow: false,
            focus_recording: snapshot["focus_recording_id"].as_str().map(str::to_owned),
            snapshot,
            commands,
            controls: HashMap::new(),
            prompts: HashMap::new(),
            edit_rev: 0,
            dirty_fields: HashMap::new(),
            dirty_prompts: HashMap::new(),
            dirty_api_key: None,
            scene_editor: None,
            prompt_category: "output_type",
            memory_panel_open: false,
            memory_note_input: None,
            pending_memory_note_draft: None,
            term: None,
            aliases: None,
            dict: dictionary::State::default(),
            filter: None,
            capture: Default::default(),
            capture_begin_request: None,
            capture_lease_id: None,
            _close_shortcut: close_shortcut,
            show_key: false,
            model_checking: false,
            model_results: json!([]),
            mic: MicState::Idle,
            mic_take_id: 0,
            mic_start_request: None,
            mic_generation: None,
            mic_stop_request: None,
            mic_meter: cx.new(|_| pages::MicMeterView::new("mic-level")),
            calibration_meter: cx.new(|_| pages::MicMeterView::new("calibration-level")),
            mic_error: None,
            mic_playable: false,
            mic_playing: false,
            mic_playback_requested: false,
            mic_auto_play: true,
            calibration: Default::default(),
            pending_deletion: None,
            deletion_epoch: 0,
            playing: None,
            copied: None,
            copied_epoch: 0,
            compacting: false,
            error: None,
            rerun_confirm: false,
            advanced_sections: HashMap::new(),
            onboarding_step: 0,
            onboarding_sandbox: None,
            onboarding_first_dictation_ok: false,
            onboarding_mic_troubleshoot_open: false,
            pending_sandbox_dictation: None,
            sandbox_focused,
            history_filter: "all",
            history: Default::default(),
            history_page: Default::default(),
            expanded_meetings: HashSet::new(),
            pending: HashMap::new(),
            config_draft_submissions: HashMap::new(),
            pending_config_drafts: HashMap::new(),
            rejected_action: None,
            closed: false,
        };
        cx.subscribe_in(
            &this.sidebar_search,
            window,
            |this, input, event: &InputEvent, window, cx| match event {
                InputEvent::Change => cx.notify(),
                InputEvent::PressEnter { .. } => {
                    let query = input.read(cx).value().to_string();
                    if !query.trim().is_empty()
                        && let Some(tab) = Tab::ALL
                            .into_iter()
                            .find(|tab| this.matches_settings(*tab, &query))
                    {
                        let target = this.resolve_search_target(tab, &query);
                        input.update(cx, |input, cx| input.set_value("", window, cx));
                        this.navigate_to_target(target, window, cx);
                    }
                }
                _ => {}
            },
        )
        .detach();
        this.ensure_visible_controls(window, cx);
        this.sync_placeholders(window, cx);
        this.configure_meters(cx);
        this.refresh_history(true);
        this.rebuild_dictionary_index();
        this.refresh_dictionary_suggestions();
        if initial_tab == Tab::History {
            this.action_request("getRecordings", json!({}));
        }
        if this.snapshot["open_calibration"] == true && !this.audio_busy() {
            this.calibration.open = true;
        }
        theme::apply_appearance(&this.preferences, Some(window), cx);
        cx.observe_window_appearance(window, |this, window, cx| {
            if this.preferences.color_scheme == "auto" {
                gpui_kit::component::Theme::sync_system_appearance(Some(window), cx);
            }
        })
        .detach();
        cx.observe_window_activation(window, |this, window, cx| {
            this.sync_sandbox_focus(window, cx);
            if window.is_window_active() && get(this.config(), "icloud_sync.enabled") == true {
                this.commands
                    .request("sync_icloud_now", json!({"reason": "activate"}));
            }
        })
        .detach();
        this
    }
    pub fn sandbox_focused(&self) -> bool {
        self.sandbox_focused.load(Ordering::Acquire)
    }
    fn onboarding_sandbox_placeholder(&self) -> &'static str {
        self.text(
            "点击这里，按住 Fn 轻声说一句，松开看文字自动上屏…",
            "Click here, hold Fn and whisper a sentence, then release to see it paste…",
        )
    }
    fn ensure_onboarding_sandbox(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.onboarding_sandbox.is_some() {
            return;
        }
        let placeholder = self.onboarding_sandbox_placeholder();
        let sandbox = cx.new(|cx| TextareaState::new(window, cx).placeholder(placeholder));
        cx.subscribe_in(
            &sandbox,
            window,
            |this, input, event: &InputEvent, window, cx| match event {
                InputEvent::Focus => {
                    this.stop_mic_preview_for_sandbox();
                    this.sync_sandbox_focus(window, cx);
                }
                InputEvent::Blur => {
                    this.sync_sandbox_focus(window, cx);
                }
                InputEvent::Change => {
                    this.on_sandbox_text_changed(input, cx);
                }
                _ => {}
            },
        )
        .detach();
        self.onboarding_sandbox = Some(sandbox);
    }
    fn stop_mic_preview_for_sandbox(&mut self) {
        self.mic_auto_play = false;
        if self.mic_playing || self.mic_playback_requested {
            self.commands.request("stop_mic_test_playback", json!({}));
            self.mic_playing = false;
            self.mic_playback_requested = false;
        }
        if self.calibration.phase.is_none() {
            self.stop_mic();
        }
    }
    pub(super) fn sync_sandbox_focus(&self, window: &Window, cx: &App) {
        let focused = !self.closed
            && get(self.config(), "ui.onboarding_completed") != true
            && self.onboarding_step == 2
            && !self.calibration.open
            && window.is_window_active()
            && self
                .onboarding_sandbox
                .as_ref()
                .is_some_and(|sandbox| sandbox.focus_handle(cx).is_focused(window));
        self.sandbox_focused.store(focused, Ordering::Release);
    }
    pub(super) fn focus_onboarding_sandbox(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.stop_mic_preview_for_sandbox();
        self.ensure_onboarding_sandbox(window, cx);
        if let Some(sandbox) = &self.onboarding_sandbox {
            let handle = sandbox.focus_handle(cx);
            window.focus(&handle, cx);
        }
        self.sync_sandbox_focus(window, cx);
    }
    pub(super) fn set_onboarding_step(
        &mut self,
        step: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let step = step.min(2);
        let entering_step3 = step == 2 && self.onboarding_step != 2;
        self.onboarding_step = step;
        if step == 2 {
            self.stop_mic_preview_for_sandbox();
            self.ensure_onboarding_sandbox(window, cx);
            if entering_step3 {
                self.focus_onboarding_sandbox(window, cx);
            } else {
                self.sync_sandbox_focus(window, cx);
            }
        } else {
            self.pending_sandbox_dictation = None;
            self.sync_sandbox_focus(window, cx);
        }
        cx.notify();
    }
    fn reset_onboarding_sandbox_state(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.onboarding_first_dictation_ok = false;
        self.pending_sandbox_dictation = None;
        self.onboarding_mic_troubleshoot_open = false;
        if let Some(sandbox) = &self.onboarding_sandbox {
            sandbox.update(cx, |input, cx| input.set_value("", window, cx));
        }
        self.sync_sandbox_focus(window, cx);
    }
    fn handle_onboarding_completed_transition(
        &mut self,
        was_completed: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let now_completed = get(self.config(), "ui.onboarding_completed") == true;
        if was_completed && !now_completed {
            self.reset_onboarding_sandbox_state(window, cx);
        } else if !was_completed && now_completed {
            self.pending_sandbox_dictation = None;
            self.sync_sandbox_focus(window, cx);
        }
    }
    fn on_final_result(&mut self, params: &Value, cx: &mut Context<Self>) {
        if get(self.config(), "ui.onboarding_completed") == true
            || self.onboarding_step != 2
            || self.onboarding_first_dictation_ok
        {
            return;
        }
        let Some(trimmed) = params["text"]
            .as_str()
            .map(str::trim)
            .filter(|text| !text.is_empty())
        else {
            return;
        };
        let baseline_occurrences = self
            .onboarding_sandbox
            .as_ref()
            .map(|sandbox| sandbox.read(cx).value().as_ref().matches(trimmed).count())
            .unwrap_or(0);
        self.pending_sandbox_dictation = Some(PendingSandboxDictation {
            text: trimmed.to_owned(),
            baseline_occurrences,
            received_at: Instant::now(),
        });
    }
    fn on_sandbox_text_changed(&mut self, input: &Entity<TextareaState>, cx: &mut Context<Self>) {
        if self.onboarding_first_dictation_ok
            || self.onboarding_step != 2
            || get(self.config(), "ui.onboarding_completed") == true
        {
            return;
        }
        let now = Instant::now();
        let Some(pending) = &self.pending_sandbox_dictation else {
            return;
        };
        if now.saturating_duration_since(pending.received_at) > SANDBOX_CORRELATION_WINDOW {
            self.pending_sandbox_dictation = None;
            return;
        }
        let new_text = input.read(cx).value();
        if matches_sandbox_dictation(pending, new_text.as_ref(), now) {
            self.onboarding_first_dictation_ok = true;
            self.pending_sandbox_dictation = None;
            cx.notify();
        }
    }
    fn ensure_visible_controls(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if get(self.config(), "ui.onboarding_completed") == &json!(true) {
            self.ensure_tab_controls(self.tab, window, cx);
        } else {
            self.ensure_fields(
                |field| matches!(field.key, "api_key" | "audio.input_device"),
                window,
                cx,
            );
            self.ensure_onboarding_sandbox(window, cx);
        }
        self.sync_sandbox_focus(window, cx);
    }

    fn ensure_tab_controls(&mut self, tab: Tab, window: &mut Window, cx: &mut Context<Self>) {
        self.ensure_fields(|field| field.tab == tab, window, cx);
        if tab == Tab::Recognition && self.prompts.is_empty() {
            self.ensure_prompt_controls(window, cx);
        }
        if tab == Tab::SmartContext && self.memory_note_input.is_none() {
            let placeholder = self.text(
                "例如：常写 Rust 与 GPUI，偏好简洁表达…",
                "e.g. Writes Rust and GPUI, prefers concise phrasing…",
            );
            let input = cx.new(|cx| InputState::new(window, cx).placeholder(placeholder));
            cx.subscribe_in(
                &input,
                window,
                |this, _, event: &InputEvent, window, cx| match event {
                    InputEvent::Change => cx.notify(),
                    InputEvent::PressEnter { .. } => this.submit_memory_note(window, cx),
                    _ => {}
                },
            )
            .detach();
            self.memory_note_input = Some(input);
        }
        match tab {
            Tab::History if self.filter.is_none() => {
                let filter = cx.new(|cx| InputState::new(window, cx));
                cx.subscribe(&filter, |this, input, event: &InputEvent, cx| {
                    if matches!(event, InputEvent::Change) {
                        let query = input.read(cx).value().to_lowercase();
                        if this.history.query != query {
                            this.history.query = query;
                            this.history_page.reset();
                            this.refresh_history(false);
                            cx.notify();
                        }
                    }
                })
                .detach();
                self.filter = Some(filter);
            }
            Tab::Dictionary if self.term.is_none() => {
                let mut create = || {
                    let input = cx.new(|cx| InputState::new(window, cx));
                    cx.subscribe_in(&input, window, |this, _, event: &InputEvent, window, cx| {
                        match event {
                            InputEvent::Change => cx.notify(),
                            InputEvent::PressEnter { .. } => this.submit_quick_add_term(window, cx),
                            _ => {}
                        }
                    })
                    .detach();
                    input
                };
                self.term = Some(create());
                self.aliases = Some(create());
                self.dict.ensure_search(window, cx);
                self.refresh_dictionary_terms();
            }
            _ => {}
        }
    }

    fn ensure_fields(
        &mut self,
        keys: impl Fn(&schema::Field) -> bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        for field in schema::FIELDS.iter().filter(|field| keys(field)) {
            if self.controls.contains_key(field.key) {
                continue;
            }
            let value = get(self.config(), field.key);
            let control = match field.kind {
                Kind::Toggle => Control::Toggle,
                Kind::Text | Kind::Secret | Kind::List => {
                    let initial = schema::display_value(value);
                    let key = field.key;
                    let input = cx.new(|cx| {
                        InputState::new(window, cx)
                            .default_value(initial)
                            .masked(matches!(field.kind, Kind::Secret))
                            .placeholder(if matches!(field.kind, Kind::Secret) {
                                if get(self.config(), "_api_key_set") == true {
                                    "••••••••"
                                } else {
                                    "sk-…"
                                }
                            } else if field.key == "dictionary_learning.excluded_bundle_ids" {
                                "com.1password.1password, com.apple.Terminal"
                            } else {
                                ""
                            })
                    });
                    cx.subscribe_in(
                        &input,
                        window,
                        move |this, input, event: &InputEvent, window, cx| match event {
                            InputEvent::Change => {
                                this.mark_draft_dirty(ConfigDraft::Input(key));
                                if key == "api_key" {
                                    cx.notify();
                                }
                            }
                            InputEvent::Blur | InputEvent::PressEnter { .. }
                                if this.input_is_dirty(key) =>
                            {
                                let draft = input.read(cx).value().to_string();
                                let value = if matches!(field.kind, Kind::List) {
                                    schema::list_from_text(&draft)
                                } else {
                                    json!(draft.trim())
                                };
                                if this.is_blank_masked_key(key, &value)
                                    || get(this.config(), key) == &value
                                {
                                    this.clear_input_dirty(key);
                                } else {
                                    this.set_config(key, value, window, cx);
                                }
                            }
                            _ => {}
                        },
                    )
                    .detach();
                    Control::Input(input)
                }
                Kind::Choice(_) | Kind::Device => {
                    let items = self.options(*field);
                    let selected = items
                        .iter()
                        .position(|item| item.value.as_ref() == schema::display_value(value));
                    self.select_options.insert(field.key, items.clone());
                    let select = cx.new(|cx| {
                        SelectState::new(
                            items,
                            selected.map(|row| IndexPath::default().row(row)),
                            window,
                            cx,
                        )
                        .searchable(matches!(field.kind, Kind::Device))
                    });
                    let key = field.key;
                    cx.subscribe_in(&select,window,move |this,_,event:&SelectEvent<Vec<OptionItem>>,window,cx| {
                        let SelectEvent::Confirm(Some(value))=event else {return;};
                        match key {
                            "audio.input_device"=>{this.action("setDevice",json!({"device":if value.is_empty(){Value::Null}else{json!(value.as_ref())}}), cx);},
                            _=>this.set_config(key,json!(value.as_ref()),window,cx),
                        }
                    }).detach();
                    Control::Select(select)
                }
                Kind::Slider {
                    min,
                    max,
                    step,
                    gain_db,
                    ..
                } => {
                    let value = value.as_f64().unwrap_or(min as f64);
                    let display = if gain_db {
                        (20. * value.max(0.001).log10()).round() as f32
                    } else {
                        value as f32
                    };
                    let slider = cx.new(|_| {
                        SliderState::new()
                            .min(min)
                            .max(max)
                            .step(step)
                            .default_value(display)
                    });
                    let key = field.key;
                    cx.subscribe_in(
                        &slider,
                        window,
                        move |this, _, event: &SliderEvent, window, cx| {
                            let (value, release) = match event {
                                SliderEvent::Change(value) => (value.start(), false),
                                SliderEvent::Release(value) => (value.start(), true),
                            };
                            let value = if gain_db {
                                10_f64.powf(value as f64 / 20.)
                            } else {
                                value as f64
                            };
                            if release {
                                this.set_config(key, json!(value), window, cx);
                            } else {
                                put(this.config_mut(), key, json!(value));
                                this.commands
                                    .request("preview_config", json!({"key":key,"value":value}));
                                if key == "audio.waveform_ceiling_dbfs" {
                                    this.configure_meters(cx);
                                }
                                cx.notify();
                            }
                        },
                    )
                    .detach();
                    Control::Slider(slider)
                }
            };
            self.controls.insert(field.key, control);
        }
    }

    fn ensure_prompt_controls(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        for &(category, _, _) in schema::PROMPT_CATEGORIES {
            let text = self.prompt_text(category);
            let input = cx.new(|cx| TextareaState::new(window, cx).default_value(text));
            cx.subscribe_in(
                &input,
                window,
                move |this, input, event: &InputEvent, window, cx| match event {
                    InputEvent::Change => this.mark_draft_dirty(ConfigDraft::Prompt(category)),
                    InputEvent::Blur if this.dirty_prompts.contains_key(category) => {
                        this.set_prompt(
                            category,
                            this.prompt_enabled(category),
                            input.read(cx).value().to_string(),
                            window,
                            cx,
                        );
                    }
                    _ => {}
                },
            )
            .detach();
            self.prompts.insert(category, input);
        }
    }

    pub(super) fn config(&self) -> &Value {
        &self.snapshot["config"]
    }
    fn config_mut(&mut self) -> &mut Value {
        &mut self.snapshot["config"]
    }
    pub(super) fn english(&self) -> bool {
        get(self.config(), "ui.language") == "en"
    }
    pub(super) fn text(&self, zh: &'static str, en: &'static str) -> &'static str {
        if self.english() { en } else { zh }
    }
    pub(super) fn array(&self, key: &str) -> &[Value] {
        self.snapshot[key]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default()
    }
    pub(super) fn accessibility_ready(&self) -> bool {
        !self
            .array("environment_checks")
            .iter()
            .any(|check| check["key"] == "accessibility" && check["status"] != "ok")
    }
    pub(super) fn audio_busy(&self) -> bool {
        matches!(self.mic, MicState::Starting | MicState::Recording)
            || self.snapshot["audio_input_status"]["phase"]
                .as_str()
                .is_some_and(|phase| ["starting", "active", "stopping"].contains(&phase))
            || self.calibration.phase.is_some()
    }
    pub(super) fn disabled(&self, key: &str) -> bool {
        // Allow live DSP slider/toggle tuning while the mic test is actively recording.
        let live_dsp_key = matches!(
            key,
            "audio.gain"
                | "audio.highpass_filter"
                | "audio.highpass_freq"
                | "audio.soft_limiter"
                | "audio.noise_gate"
                | "audio.noise_gate_threshold_db"
                | "audio.waveform_ceiling_dbfs"
        );
        if key.starts_with("audio.")
            && self.audio_busy()
            && !(live_dsp_key
                && self.mic == MicState::Recording
                && self.calibration.phase.is_none())
        {
            return true;
        }
        match key {
            "restore_clipboard" => get(self.config(), "auto_paste") == false,
            "smart_context.boundary_adjustment_enabled" => {
                get(self.config(), "cursor_context_enabled") == false
            }
            "audio.gain" | "audio.soft_limiter" | "audio.noise_gate" => {
                get(self.config(), "audio.gain_mode") == "automatic"
                    && self.snapshot["audio_input_status"]["gain_control"] == "apple_agc"
            }
            "audio.noise_gate_threshold_db" => {
                get(self.config(), "audio.noise_gate") == false
                    || (get(self.config(), "audio.gain_mode") == "automatic"
                        && self.snapshot["audio_input_status"]["gain_control"] == "apple_agc")
            }
            "audio.highpass_freq" => get(self.config(), "audio.highpass_filter") == false,
            _ if key.starts_with("llm.") => get(self.config(), "enable_polish") == false,
            _ => false,
        }
    }
    fn options(&self, field: Field) -> Vec<OptionItem> {
        let english = self.english();
        let item = |value: String, label: String, disabled| OptionItem {
            value: value.into(),
            label: label.into(),
            disabled,
        };
        let mut options = match field.kind {
            Kind::Choice(options) => options
                .iter()
                .map(|(value, zh, en)| {
                    item(
                        value.to_string(),
                        if english { en } else { zh }.to_string(),
                        false,
                    )
                })
                .collect(),
            Kind::Device => {
                let mut options = vec![item(
                    String::new(),
                    self.text("系统默认", "System default").to_owned(),
                    false,
                )];
                options.extend(self.array("devices").iter().map(|device| {
                    item(
                        device["name"].as_str().unwrap_or_default().to_owned(),
                        device["name"].as_str().unwrap_or_default().to_owned(),
                        false,
                    )
                }));
                options
            }
            _ => vec![],
        };
        let current = schema::display_value(get(self.config(), field.key));
        if !current.is_empty()
            && !options
                .iter()
                .any(|option| option.value.as_ref() == current)
        {
            let fallback_label = if matches!(field.kind, Kind::Choice(_)) {
                self.text("已保存配置（旧版）", "Saved setting (legacy)")
                    .to_owned()
            } else {
                format!(
                    "{} · {}",
                    current,
                    self.text("已保存 / 未列出", "Saved / unavailable")
                )
            };
            options.insert(0, item(current, fallback_label, true));
        }
        options
    }
    fn mark_draft_dirty(&mut self, draft: ConfigDraft) {
        self.edit_rev += 1;
        match draft {
            ConfigDraft::Input("api_key") => self.dirty_api_key = Some(self.edit_rev),
            ConfigDraft::Input(key) => {
                self.dirty_fields.insert(key, self.edit_rev);
            }
            ConfigDraft::Prompt(category) => {
                self.dirty_prompts.insert(category, self.edit_rev);
            }
        }
    }
    fn input_draft_revision(&self, key: &str) -> Option<u64> {
        if key == "api_key" {
            self.dirty_api_key
        } else {
            self.dirty_fields.get(key).copied()
        }
    }
    fn input_is_dirty(&self, key: &str) -> bool {
        self.input_draft_revision(key).is_some()
    }
    fn track_config_drafts(&mut self, request: u64, drafts: Vec<ConfigDraft>) {
        if !drafts.is_empty() {
            self.edit_rev += 1;
            for &draft in &drafts {
                self.config_draft_submissions.insert(draft, self.edit_rev);
            }
            self.pending_config_drafts
                .insert(request, (self.edit_rev, drafts));
        }
    }
    fn config_draft_revision(&self, draft: ConfigDraft) -> Option<u64> {
        let dirty_revision = match draft {
            ConfigDraft::Input(key) => self.input_draft_revision(key),
            ConfigDraft::Prompt(category) => self.dirty_prompts.get(category).copied(),
        };
        dirty_revision.max(self.config_draft_submissions.get(&draft).copied())
    }
    fn clear_input_dirty(&mut self, key: &str) {
        if key == "api_key" {
            self.dirty_api_key = None;
        } else {
            self.dirty_fields.remove(key);
        }
    }
    fn is_blank_masked_key(&self, key: &str, value: &Value) -> bool {
        key == "api_key"
            && value == ""
            && !self.show_key
            && get(self.config(), "_api_key_set") == true
    }
    fn clear_key_input(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.dirty_api_key = None;
        if let Some(Control::Input(input)) = self.controls.get("api_key") {
            input.update(cx, |input, cx| input.set_value("", window, cx));
        }
    }
    pub(super) fn set_config(
        &mut self,
        key: &str,
        value: Value,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Err((zh, en)) = schema::validate(key, &value) {
            self.error = Some(self.text(zh, en).into());
            cx.notify();
            return;
        }
        self.clear_input_dirty(key);
        let clear_key = key == "api_key" && (!self.show_key || value == "");
        let request = match self
            .commands
            .request_checked("set_config", json!({"key":key,"value":value}))
        {
            Ok(request) => request,
            Err(error) => {
                self.error = Some(error.to_string());
                let committed = get(&self.committed_config, key).clone();
                put(self.config_mut(), key, committed);
                self.refresh_config(window, cx);
                if key == "api_key" {
                    self.show_key = false;
                    if let Some(Control::Input(input)) = self.controls.get("api_key") {
                        input.update(cx, |input, cx| input.set_masked(true, window, cx));
                    }
                    self.clear_key_input(window, cx);
                }
                self.sync_controls(window, cx);
                cx.notify();
                return;
            }
        };
        self.pending.insert(request, key.to_owned());
        if key == "llm.prompt_overrides" {
            let previous = get(self.config(), key);
            let prompts = self
                .prompts
                .keys()
                .copied()
                .filter(|&category| previous[category] != value[category])
                .map(ConfigDraft::Prompt)
                .collect();
            self.track_config_drafts(request, prompts);
        } else if let Some(category) = key.strip_prefix("llm.prompt_overrides.")
            && let Some((&category, _)) = self.prompts.get_key_value(category)
        {
            self.track_config_drafts(request, vec![ConfigDraft::Prompt(category)]);
        } else if let Some((&key, Control::Input(_))) = self.controls.get_key_value(key) {
            self.track_config_drafts(request, vec![ConfigDraft::Input(key)]);
        }
        let was_onboarding_completed = get(self.config(), "ui.onboarding_completed") == true;
        put(self.config_mut(), key, value);
        self.handle_onboarding_completed_transition(was_onboarding_completed, window, cx);
        if clear_key {
            self.clear_key_input(window, cx);
        }
        self.refresh_config(window, cx);
        if key == "ui.advanced_settings" {
            self.advanced_sections.clear();
        }
        if key.starts_with("ui.") || key.starts_with("asr.") {
            self.sync_controls(window, cx);
        }
        self.error = None;
        cx.notify();
    }
    pub(super) fn section_expanded(&self, section: &str) -> bool {
        self.advanced_sections
            .get(section)
            .copied()
            .unwrap_or_else(|| get(self.config(), "ui.advanced_settings") == true)
    }
    pub(super) fn toggle_section(&mut self, section: &'static str, cx: &mut Context<Self>) {
        let next = !self.section_expanded(section);
        self.advanced_sections.insert(section, next);
        cx.notify();
    }
    pub(super) fn active_audio_preset(&self) -> Option<&'static str> {
        schema::active_audio_preset(self.config())
    }
    pub(super) fn active_dictation_scene_name(&self) -> Option<String> {
        let active_id = self.scenes.active_id?;
        self.scenes
            .entries
            .iter()
            .find(|scene| scene.id == active_id)
            .map(|scene| scene.name.clone())
    }
    pub(super) fn active_polish_style(&self) -> Option<&'static str> {
        let mode = get(self.config(), "llm.polish_mode")
            .as_str()
            .unwrap_or("dictation");
        let level = get(self.config(), "llm.level")
            .as_str()
            .unwrap_or("minimal");
        let structured = get(self.config(), "llm.structured") == true;
        let tone = get(self.config(), "llm.tone").as_str().unwrap_or("neutral");
        let persona = get(self.config(), "llm.persona")
            .as_str()
            .unwrap_or("default");
        match (mode, level, structured, tone, persona) {
            ("prompt", _, _, _, _) => Some("prompt"),
            ("dictation", "minimal", false, "neutral", "default") => Some("minimal"),
            ("dictation", "balanced", true, "neutral", "default") => Some("structured"),
            ("dictation", "balanced", true, "direct", "technical") => Some("technical"),
            ("dictation", "minimal", false, "gentle", "chat") => Some("chat"),
            _ => None,
        }
    }
    pub(super) fn apply_form_patch(
        &mut self,
        patch: Value,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let request = match self
            .commands
            .request_checked("sync_form_state", json!({"state": patch}))
        {
            Ok(request) => request,
            Err(error) => {
                self.error = Some(error.to_string());
                self.sync_controls(window, cx);
                cx.notify();
                return;
            }
        };
        self.pending.insert(request, "sync_form_state".to_owned());
        let prompts = patch.pointer("/llm/prompt_overrides");
        let previous_prompts = &self.config()["llm"]["prompt_overrides"];
        let drafts: Vec<_> = self
            .controls
            .iter()
            .filter_map(|(&key, control)| {
                (matches!(control, Control::Input(_))
                    && (key != "api_key" || patch["api_key"] != "")
                    && key.split('.').try_fold(&patch, Value::get).is_some())
                .then_some(ConfigDraft::Input(key))
            })
            .chain(self.prompts.keys().filter_map(|&category| {
                prompts
                    .is_some_and(|prompts| previous_prompts[category] != prompts[category])
                    .then_some(ConfigDraft::Prompt(category))
            }))
            .collect();
        self.track_config_drafts(request, drafts);
        let was_onboarding_completed = get(self.config(), "ui.onboarding_completed") == true;
        merge_config_patch(self.config_mut(), &patch);
        self.handle_onboarding_completed_transition(was_onboarding_completed, window, cx);
        if patch.pointer("/asr/scenes").is_some() {
            self.scenes = parse_scenes(self.config());
        }
        self.refresh_config(window, cx);
        self.sync_controls(window, cx);
        self.error = None;
        cx.notify();
    }
    pub(super) fn apply_polish_style(
        &mut self,
        style: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (mode, level, structured, tone, persona) = match style {
            "prompt" => ("prompt", "balanced", true, "direct", "default"),
            "structured" => ("dictation", "balanced", true, "neutral", "default"),
            "technical" => ("dictation", "balanced", true, "direct", "technical"),
            "chat" => ("dictation", "minimal", false, "gentle", "chat"),
            _ => ("dictation", "minimal", false, "neutral", "default"),
        };
        self.apply_form_patch(
            json!({
                "enable_polish": true,
                "llm": {
                    "polish_mode": mode,
                    "level": level,
                    "structured": structured,
                    "tone": tone,
                    "persona": persona,
                }
            }),
            window,
            cx,
        );
    }
    pub(super) fn api_key_ready_or_draft(&self, cx: &App) -> bool {
        if get(self.config(), "_api_key_set") == true {
            return true;
        }
        self.controls.get("api_key").is_some_and(|control| {
            matches!(control, Control::Input(input) if !input.read(cx).value().trim().is_empty())
        })
    }
    pub(super) fn flush_api_key_and_check(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let trimmed = self
            .controls
            .get("api_key")
            .and_then(|control| match control {
                Control::Input(input) => Some(input.read(cx).value().trim().to_owned()),
                _ => None,
            });
        if let Some(trimmed) = trimmed
            && !trimmed.is_empty()
            && get(self.config(), "api_key").as_str().unwrap_or("") != trimmed
        {
            self.set_config("api_key", json!(trimmed), window, cx);
        }
        self.model_checking = true;
        self.action("checkDashScopeModels", json!({}), cx);
    }
    pub(super) fn attention_count(&self) -> usize {
        let checks = self.array("environment_checks");
        let screen_needed = get(self.config(), "screen_context_enabled") == true;
        let mut issues = checks
            .iter()
            .filter(|check| {
                check["status"] != "ok" && (screen_needed || check["key"] != "screen_recording")
            })
            .count();
        if checks.is_empty() && get(self.config(), "_api_key_set") != true {
            issues += 1;
        }
        issues
    }
    pub(super) fn export_diagnostics(&mut self, cx: &mut Context<Self>) {
        match self
            .commands
            .request_checked("platform_export_diagnostics", json!({}))
        {
            Ok(request) => {
                self.pending.insert(request, "exportDiagnostics".to_owned());
                self.error = None;
            }
            Err(error) => {
                self.error = Some(error.to_string());
            }
        }
        cx.notify();
    }

    pub(super) fn audio_diagnostic_rows(&self) -> Vec<(&'static str, String)> {
        let input = &self.snapshot["audio_input_status"];
        let english = self.english();
        let mut rows = Vec::new();
        for (key, zh, en, show_when_null) in [
            ("device_name", "当前输入设备", "Active input", false),
            ("device_profile", "设备类型", "Device profile", false),
            ("device_transport", "连接方式", "Transport", false),
            ("input_volume", "系统输入音量", "System input volume", false),
            ("phase", "采集状态", "Capture state", false),
            ("capture_channels", "采集声道", "Capture channels", false),
            ("processing_mode", "输入处理", "Input processing", false),
            ("echo_cancellation", "回声消除", "Echo cancellation", false),
            (
                "gain_control",
                "实际增益控制",
                "Effective gain control",
                false,
            ),
            ("noise_gate_effective", "降噪门", "Noise gate", false),
            (
                "microphone_permission",
                "麦克风权限",
                "Microphone permission",
                false,
            ),
            ("native_backend", "原生后端", "Native backend", false),
            ("standby_state", "热待机状态", "Standby state", false),
            ("standby_reason", "热待机说明", "Standby detail", false),
            (
                "active_microphone_mode",
                "系统麦克风模式",
                "System microphone mode",
                false,
            ),
            (
                "source_sample_rate_hz",
                "源采样率",
                "Source sample rate",
                false,
            ),
            (
                "output_sample_rate_hz",
                "输出采样率",
                "Output sample rate",
                false,
            ),
            (
                "queue_dropped_blocks",
                "当前丢弃音频块",
                "Current dropped blocks",
                true,
            ),
            ("runtime_fault_count", "运行故障", "Runtime faults", true),
        ] {
            if show_when_null || !input[key].is_null() {
                rows.push((
                    self.text(zh, en),
                    schema::format_diagnostic_value(key, &input[key], english),
                ));
            }
        }
        rows.push((
            self.text("最近一次录音", "Latest recording"),
            schema::format_last_session(&input["last_session"], &input["native_backend"], english),
        ));
        rows
    }

    pub(super) fn copy_audio_diagnostics(&mut self, cx: &mut Context<Self>) {
        let rows = self.audio_diagnostic_rows();
        let text = rows
            .into_iter()
            .map(|(label, value)| format!("{label}: {value}"))
            .collect::<Vec<_>>()
            .join("\n");
        cx.write_to_clipboard(ClipboardItem::new_string(text));
        self.diagnostics_copied = true;
        self.diagnostics_copied_epoch += 1;
        let epoch = self.diagnostics_copied_epoch;
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(Duration::from_secs(2)).await;
            let _ = this.update(cx, |this, cx| {
                if this.diagnostics_copied_epoch == epoch {
                    this.diagnostics_copied = false;
                    cx.notify();
                }
            });
        })
        .detach();
        cx.notify();
    }

    fn resolve_search_target(&self, tab: Tab, query: &str) -> SearchTarget {
        let trimmed = query.trim().to_lowercase();
        if trimmed.is_empty() {
            return SearchTarget {
                tab,
                dict_sub_tab: None,
                disclosure: None,
                scroll_target: None,
            };
        }
        let words: Vec<&str> = trimmed.split_whitespace().collect();
        let en = self.english();
        let matches_any = |text: &str| {
            let lower = text.to_lowercase();
            words.iter().all(|w| lower.contains(w))
        };

        // 1. Check exact field match first so we can jump straight to its disclosure & row.
        if let Some(field) = schema::FIELDS.iter().find(|field| {
            field.tab == tab
                && words.iter().all(|w| {
                    field.key.contains(w)
                        || field.title(en).to_lowercase().contains(w)
                        || field.zh.to_lowercase().contains(w)
                        || field.en.to_lowercase().contains(w)
                })
        }) {
            let disclosure = Self::disclosure_for_field(field.key);
            let dict_sub_tab = if field.key == "dictionary_learning.excluded_bundle_ids" {
                Some(dictionary::DictionaryTab::Privacy)
            } else {
                None
            };
            let scroll_target = Some(SharedString::from(format!("setting-row-{}", field.key)));
            return SearchTarget {
                tab,
                dict_sub_tab,
                disclosure,
                scroll_target,
            };
        }

        // 2. Check section titles so section-level matches always open their drawer.
        if let Some((_, _, _, keys)) = schema::SECTIONS
            .iter()
            .find(|(owner, zh, title, _)| *owner == tab && (matches_any(zh) || matches_any(title)))
            && let Some(disclosure) = keys.iter().find_map(|key| Self::disclosure_for_field(key))
        {
            return SearchTarget {
                tab,
                dict_sub_tab: if disclosure == "dictionary-advanced" {
                    Some(dictionary::DictionaryTab::Privacy)
                } else {
                    None
                },
                disclosure: Some(disclosure),
                scroll_target: Some(SharedString::from(format!("disclosure-{disclosure}"))),
            };
        }

        // 3. Check non-field keywords per tab (aligned with matches_settings).
        let (dict_sub_tab, disclosure, custom_scroll) = match tab {
            Tab::General
                if matches_any(
                    "配置文件 维护 首次设置 config file maintenance proxy 代理 setup open 打开",
                ) =>
            {
                (None, Some("general"), None)
            }
            Tab::Audio if matches_any("诊断 运行状态 丢块 diagnostics status") => {
                (None, Some("audio-diagnostics"), None)
            }
            Tab::Audio
                if matches_any("dsp 信号处理 高通 增益 尾音 限幅 引擎 降噪门 noise gate") =>
            {
                (None, Some("audio"), None)
            }
            Tab::Recognition if matches_any("端点 实时 model studio endpoint realtime") => {
                (None, Some("recognition"), None)
            }
            Tab::Recognition if matches_any("提示词 prompt prompts custom 覆盖 自定义提示词") => {
                (None, Some("polish"), None)
            }
            Tab::Recognition
                if matches_any("微调 细节 语气 风格 结构化 fine-tune tone persona") =>
            {
                (None, Some("polish-style"), None)
            }
            Tab::SmartContext if matches_any("诊断 最近一次 diagnostics latest") => (
                None,
                Some("smart-context-diagnostics"),
                Some(SharedString::from("smart-context-diagnostics-card")),
            ),
            Tab::SmartContext
                if matches_any(
                    "预测 热词 衔接 详细 prediction hotwords boundary context detail",
                ) =>
            {
                (None, Some("smart-context-prediction"), None)
            }
            Tab::SmartContext if matches_any("隐私 排除 权限 privacy excluded permissions") => {
                (
                    None,
                    None,
                    Some(SharedString::from("smart-context-privacy-card")),
                )
            }
            Tab::SmartContext if matches_any("听写场景 场景 scene scenes") => {
                (None, None, Some(SharedString::from("smart-context-scenes")))
            }
            Tab::SmartContext if matches_any("记忆 语义 整理 长期偏好 memory semantic digest") => {
                (None, Some("semantic-memory"), None)
            }
            Tab::Dictionary if matches_any("bundle id yaml 词典文件 本地文件 file") => (
                Some(dictionary::DictionaryTab::Privacy),
                Some("dictionary-advanced"),
                Some(SharedString::from(
                    "setting-row-dictionary_learning.excluded_bundle_ids",
                )),
            ),
            Tab::Dictionary if matches_any("隐私 排除 privacy excluded") => {
                (Some(dictionary::DictionaryTab::Privacy), None, None)
            }
            Tab::Dictionary if matches_any("学习 审查 建议 learning review suggestions") => {
                (Some(dictionary::DictionaryTab::Suggestions), None, None)
            }
            Tab::Dictionary if matches_any("自定义词条 词条 custom terms term") => {
                (Some(dictionary::DictionaryTab::Terms), None, None)
            }
            Tab::Labs if matches_any("保留 缓存 缓冲 retention cache storage preroll") => {
                (None, Some("always-on"), None)
            }
            _ => (None, None, None),
        };
        let scroll_target = custom_scroll.or_else(|| {
            disclosure.map(|section| SharedString::from(format!("disclosure-{section}")))
        });
        SearchTarget {
            tab,
            dict_sub_tab,
            disclosure,
            scroll_target,
        }
    }

    fn disclosure_for_field(key: &str) -> Option<&'static str> {
        match key {
            "restore_clipboard" | "network.proxy_url" => Some("general"),
            "audio.capture_backend"
            | "audio.instant_capture"
            | "audio.gain_mode"
            | "audio.gain"
            | "audio.highpass_filter"
            | "audio.highpass_freq"
            | "audio.soft_limiter"
            | "audio.noise_gate"
            | "audio.noise_gate_threshold_db"
            | "audio.waveform_ceiling_dbfs"
            | "audio.tail_padding_ms" => Some("audio"),
            "always_on.retention_hours" | "always_on.max_storage_mb" | "always_on.preroll_ms" => {
                Some("always-on")
            }
            "asr.realtime_url" => Some("recognition"),
            "smart_context.prediction_enabled"
            | "smart_context.dynamic_hotwords_enabled"
            | "smart_context.boundary_adjustment_enabled"
            | "smart_context.context_detail" => Some("smart-context-prediction"),
            "llm.polish_mode" | "llm.structured" | "llm.tone" | "llm.persona" => {
                Some("polish-style")
            }
            "dictionary_learning.excluded_bundle_ids" => Some("dictionary-advanced"),
            _ => None,
        }
    }

    fn navigate_to_target(
        &mut self,
        target: SearchTarget,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.switch_tab(target.tab, window, cx);
        if let Some(sub_tab) = target.dict_sub_tab {
            self.dict.sub_tab = sub_tab;
        }
        if let Some(section) = target.disclosure {
            if section == "semantic-memory" {
                self.memory_panel_open = true;
            }
            self.advanced_sections.insert(section, true);
        }
        if target.scroll_target.is_some() {
            self.pending_scroll_target = target.scroll_target;
        }
        cx.notify();
    }

    pub(super) fn submit_memory_note(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        let Some(input) = self.memory_note_input.clone() else {
            return;
        };
        let raw = input.read(cx).value().to_string();
        let text = raw.trim().to_owned();
        if text.is_empty() {
            return;
        }
        let request = self.action("addSemanticMemoryNote", json!({"text": text}), cx);
        if request == 0 {
            return;
        }
        self.pending_memory_note_draft = Some((request, raw));
    }

    pub(super) fn open_privacy_excluded_apps(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.navigate_to_target(
            SearchTarget {
                tab: Tab::Dictionary,
                dict_sub_tab: Some(dictionary::DictionaryTab::Privacy),
                disclosure: None,
                scroll_target: None,
            },
            window,
            cx,
        );
    }

    pub(super) fn action(&mut self, action: &str, params: Value, cx: &mut Context<Self>) -> u64 {
        let request = self.action_request(action, params);
        cx.notify();
        request
    }
    fn action_request(&mut self, action: &str, mut params: Value) -> u64 {
        let result = match action {
            "openMicrophoneSettings" => self
                .commands
                .request_checked("open_microphone_settings", json!({})),
            "openScreenRecordingSettings" => self
                .commands
                .request_checked("open_screen_recording_settings", json!({})),
            "copyTranscript" => {
                let Some(payload) = history_copy_payload(&self.snapshot, &params["id"]) else {
                    return 0;
                };
                self.commands
                    .request_checked("platform_copy_history", payload)
            }
            "checkForUpdates" => self
                .commands
                .request_checked("platform_check_updates", json!({})),
            "getSemanticMemory" => self.commands.request_checked("get_semantic_memory", params),
            "deleteSemanticMemoryItem" => self
                .commands
                .request_checked("delete_semantic_memory_item", params),
            "addSemanticMemoryNote" => self
                .commands
                .request_checked("add_semantic_memory_note", params),
            "clearSemanticMemory" => self
                .commands
                .request_checked("clear_semantic_memory", params),
            "refreshSemanticMemory" => self
                .commands
                .request_checked("refresh_semantic_memory", params),
            "syncIcloudNow" => self.commands.request_checked("sync_icloud_now", params),
            "openFilesAndFoldersSettings" => self
                .commands
                .request_checked("open_files_and_folders_settings", params),
            _ => {
                params["action"] = json!(action);
                self.commands.request_checked("ui_action", params)
            }
        };
        let request = match result {
            Ok(request) => request,
            Err(error) => {
                self.error = Some(error.to_string());
                self.rejected_action = Some(action.into());
                return 0;
            }
        };
        self.pending.insert(request, action.to_owned());
        if action == "playMicTest" {
            self.mic_playback_requested = true;
        }
        request
    }
    fn is_current_mic_event(&self, params: &Value) -> bool {
        self.mic_generation
            .is_some_and(|generation| params["generation"].as_u64() == Some(generation))
    }
    pub fn allows_mic_playback(&self, params: &Value) -> bool {
        !self.closed
            && matches!(self.tab, Tab::Audio | Tab::Engine)
            && self.mic == MicState::Done
            && self.mic_playable
            && self.mic_playback_requested
            && self.is_current_mic_event(params)
    }
    pub(super) fn recover_rejected_action(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(action) = self.rejected_action.take() else {
            return;
        };
        if action == "startMicTest" {
            self.mic = MicState::Error;
            self.mic_error = self.error.clone();
            self.calibration.phase = None;
        }
        if action == "checkDashScopeModels" {
            self.model_checking = false;
        }
        if action == "revealApiKey" {
            self.show_key = false;
            if let Some(Control::Input(input)) = self.controls.get("api_key") {
                input.update(cx, |input, cx| input.set_masked(true, window, cx));
            }
        }
        self.sync_controls(window, cx);
    }
    /// Placeholders follow the interface language; examples read as examples
    /// so they are not mistaken for saved entries.
    fn sync_placeholders(&self, window: &mut Window, cx: &mut Context<Self>) {
        for (input, zh, en) in [
            (
                self.term.as_ref(),
                "标准词条（如 Vocal More）",
                "Standard term (e.g. Vocal More)",
            ),
            (
                self.aliases.as_ref(),
                "误识别别名，逗号分隔（选填）",
                "Aliases, comma-separated (optional)",
            ),
            (
                self.filter.as_ref(),
                "搜索录音文本",
                "Search recording text",
            ),
            (Some(&self.sidebar_search), "搜索设置", "Search settings"),
            (
                self.memory_note_input.as_ref(),
                "例如：常写 Rust 与 GPUI，偏好简洁表达…",
                "e.g. Writes Rust and GPUI, prefers concise phrasing…",
            ),
        ] {
            if let Some(input) = input {
                let placeholder = self.text(zh, en);
                input.update(cx, |input, cx| {
                    input.set_placeholder(placeholder, window, cx)
                });
            }
        }
        if let Some(sandbox) = &self.onboarding_sandbox {
            let placeholder = self.onboarding_sandbox_placeholder();
            sandbox.update(cx, |input, cx| {
                input.set_placeholder(placeholder, window, cx)
            });
        }
        self.dict.sync_placeholders(self.english(), window, cx);
    }
    fn sync_controls(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // GPUI's set_value suppresses InputEvent::Change for programmatic edits.
        for field in schema::FIELDS {
            let value = get(self.config(), field.key);
            let Some(control) = self.controls.get(field.key) else {
                continue;
            };
            match control {
                Control::Input(input) => {
                    if self.input_is_dirty(field.key) || field.key == "api_key" && !self.show_key {
                        continue;
                    }
                    let text = schema::display_value(value);
                    if input.read(cx).value().as_ref() != text {
                        input.update(cx, |input, cx| input.set_value(text, window, cx));
                    }
                }
                Control::Select(select) => {
                    let options = self.options(*field);
                    let text: SharedString = schema::display_value(value).into();
                    let next = options
                        .iter()
                        .find(|item| item.value == text)
                        .map(|item| &item.value);
                    let update_selection = select.read(cx).selected_value() != next;
                    let update_options = self.select_options[field.key] != options;
                    if update_options || update_selection {
                        select.update(cx, |select, cx| {
                            if update_options {
                                select.set_items(options.clone(), window, cx);
                            }
                            if update_selection {
                                select.set_selected_value(&text, window, cx);
                            }
                        });
                        if update_options {
                            self.select_options.insert(field.key, options);
                        }
                    }
                }
                Control::Slider(slider) => {
                    if let Kind::Slider { gain_db, .. } = field.kind {
                        let value = value.as_f64().unwrap_or(0.);
                        let display = if gain_db {
                            (20. * value.max(0.001).log10()).round() as f32
                        } else {
                            value as f32
                        };
                        if slider.read(cx).value().start() != display {
                            slider.update(cx, |slider, cx| slider.set_value(display, window, cx));
                        }
                    }
                }
                Control::Toggle => {}
            }
        }
        if self.english_placeholders != self.english() {
            self.english_placeholders = self.english();
            self.sync_placeholders(window, cx);
        }
        for &(category, _, _) in schema::PROMPT_CATEGORIES {
            let Some(input) = self.prompts.get(category) else {
                continue;
            };
            if !self.dirty_prompts.contains_key(category) {
                let text = self.prompt_text(category);
                if input.read(cx).value().as_ref() != text {
                    input.update(cx, |input, cx| input.set_value(text, window, cx));
                }
            }
        }
    }
    pub(super) fn prompt_enabled(&self, category: &str) -> bool {
        self.config()["llm"]["prompt_overrides"][category]["enabled"] == true
    }
    pub(super) fn prompt_preset(&self, category: &str) -> String {
        let key = match category {
            "output_type" => get(self.config(), "llm.polish_mode")
                .as_str()
                .unwrap_or("dictation"),
            "level" => get(self.config(), "llm.level")
                .as_str()
                .unwrap_or("minimal"),
            "structured" => "enabled",
            "tone" => get(self.config(), "llm.tone").as_str().unwrap_or("neutral"),
            _ => get(self.config(), "llm.persona")
                .as_str()
                .unwrap_or("default"),
        };
        self.snapshot["polish_prompt_presets"][category][key]
            .as_str()
            .unwrap_or_default()
            .to_owned()
    }
    fn prompt_text(&self, category: &str) -> String {
        if self.prompt_enabled(category) {
            self.config()["llm"]["prompt_overrides"][category]["prompt"]
                .as_str()
                .unwrap_or_default()
                .to_owned()
        } else {
            self.prompt_preset(category)
        }
    }
    pub(super) fn set_prompt(
        &mut self,
        category: &str,
        enabled: bool,
        prompt: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let key = format!("llm.prompt_overrides.{category}");
        self.dirty_prompts.remove(category);
        let value = json!({"enabled":enabled,"prompt":prompt});
        if get(self.config(), &key) != &value {
            self.set_config(&key, value, window, cx);
        }
        self.sync_controls(window, cx);
    }
    pub(super) fn switch_tab(&mut self, tab: Tab, window: &mut Window, cx: &mut Context<Self>) {
        self.transition_to_tab(tab, true, window, cx);
    }

    fn transition_to_tab(
        &mut self,
        tab: Tab,
        record_history: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let changed = tab != self.tab;
        if changed {
            if matches!(self.tab, Tab::Audio | Tab::Engine) {
                self.mic_auto_play = false;
                if self.mic_playing || self.mic_playback_requested {
                    self.commands.request("stop_mic_test_playback", json!({}));
                    self.mic_playing = false;
                    self.mic_playback_requested = false;
                }
                if self.calibration.phase.is_none() {
                    self.stop_mic();
                }
                self.close_calibration();
            }
            if self.tab == Tab::Audio {
                self.end_shortcut_capture();
            }
            if record_history {
                self.nav_history.truncate(self.nav_index + 1);
                self.nav_history.push(tab);
                self.nav_index = self.nav_history.len() - 1;
            }
            self.tab = tab;
            self.ensure_visible_controls(window, cx);
            self.sync_placeholders(window, cx);
            self.pending_scroll_target = None;
            self.page_scroll.set_offset(point(px(0.), px(0.)));
        }
        if tab == Tab::History {
            self.action("getRecordings", json!({}), cx);
        }
        if changed {
            self.sync_controls(window, cx);
            cx.notify();
        }
    }

    fn go_back(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.nav_index > 0 {
            self.nav_index -= 1;
            self.transition_to_tab(self.nav_history[self.nav_index], false, window, cx);
        }
    }

    fn go_forward(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.nav_index + 1 < self.nav_history.len() {
            self.nav_index += 1;
            self.transition_to_tab(self.nav_history[self.nav_index], false, window, cx);
        }
    }

    fn refresh_config(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.update_preferences(UiPreferences::from_config(self.config()), window, cx);
    }

    fn update_preferences(
        &mut self,
        prefs: UiPreferences,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if prefs.appearance_changed(Some(&self.preferences)) {
            theme::apply_appearance(&prefs, Some(window), cx);
        }
        self.preferences = prefs;
        self.configure_meters(cx);
    }

    fn configure_meters(&self, cx: &mut Context<Self>) {
        let ceiling = get(self.config(), "audio.waveform_ceiling_dbfs")
            .as_f64()
            .unwrap_or(-6.);
        let english = self.english();
        for (meter, phase) in [
            (&self.mic_meter, None),
            (&self.calibration_meter, self.calibration.phase),
        ] {
            meter.update(cx, |meter, cx| meter.configure(ceiling, english, phase, cx));
        }
    }

    pub(super) fn list_navigation(
        &self,
        range: std::ops::Range<usize>,
        total: usize,
        next: &'static str,
        previous: &'static str,
        step: fn(&mut Self, usize, bool),
        cx: &mut Context<Self>,
    ) -> Div {
        let start = range.start;
        gpui_kit::component::h_flex()
            .gap_2()
            .when(start > 0, |nav| {
                nav.child(
                    Button::new(previous)
                        .label(self.text("上一页", "Previous page"))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            step(this, start, false);
                            this.page_scroll.set_offset(point(px(0.), px(0.)));
                            cx.notify();
                        })),
                )
            })
            .when(range.end < total, |nav| {
                nav.child(
                    Button::new(next)
                        .label(self.text("下一页", "Next page"))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            step(this, start, true);
                            this.page_scroll.set_offset(point(px(0.), px(0.)));
                            cx.notify();
                        })),
                )
            })
    }

    fn refresh_history(&mut self, recordings_changed: bool) {
        let recordings = self.snapshot["recordings"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default();
        if recordings_changed {
            self.history.rebuild(recordings);
        }
        self.history
            .update_indices(self.history_filter, self.focus_recording.as_deref());
    }

    fn update_audio_status(&mut self, status: &Value) -> bool {
        replace_value(&mut self.snapshot["audio_input_status"], status)
    }

    fn replace_snapshot(
        &mut self,
        mut snapshot: Value,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let prefs = if config_revision(&snapshot) < config_revision(&self.snapshot) {
            preserve_snapshot_config(&self.snapshot, &mut snapshot);
            UiPreferences::from_config(&snapshot["config"])
        } else {
            let prefs = normalize_snapshot(&mut snapshot);
            self.committed_config = snapshot["config"].clone();
            prefs
        };
        let mut merged_memory = self.snapshot["semantic_memory"].clone();
        replace_semantic_memory(&mut merged_memory, &snapshot["semantic_memory"]);
        if merged_memory.is_object() {
            snapshot["semantic_memory"] = merged_memory;
        }
        let mut merged_smart_context = self.snapshot["smart_context"].clone();
        replace_smart_context(&mut merged_smart_context, &snapshot["smart_context"]);
        if merged_smart_context.is_object() {
            snapshot["smart_context"] = merged_smart_context;
        }
        if !snapshot["icloud_sync"].is_object() {
            snapshot["icloud_sync"] = if self.snapshot["icloud_sync"].is_object() {
                self.snapshot["icloud_sync"].clone()
            } else {
                default_icloud_sync_status()
            };
        }
        if self.snapshot == snapshot {
            return false;
        }
        let was_onboarding_completed = get(self.config(), "ui.onboarding_completed") == true;
        let config_changed = self.config() != &snapshot["config"];
        let recordings_changed = self.snapshot["recordings"] != snapshot["recordings"];
        let dictionary_changed = self.snapshot["dictionary"] != snapshot["dictionary"];
        let suggestion_records_changed =
            self.snapshot["dictionary_learning_records"] != snapshot["dictionary_learning_records"];
        if self.config()["asr"]["scenes"] != snapshot["config"]["asr"]["scenes"] {
            self.scenes = parse_scenes(&snapshot["config"]);
        }
        self.snapshot = snapshot;
        self.handle_onboarding_completed_transition(was_onboarding_completed, window, cx);
        if config_changed {
            self.update_preferences(prefs, window, cx);
        }
        if recordings_changed {
            self.refresh_history(true);
        }
        if dictionary_changed {
            self.rebuild_dictionary_index();
        }
        if suggestion_records_changed {
            self.refresh_dictionary_suggestions();
        }
        self.sync_controls(window, cx);
        true
    }

    pub(super) fn start_mic(&mut self, cx: &mut Context<Self>) {
        self.mic_take_id += 1;
        self.mic_generation = None;
        self.mic_stop_request = None;
        if self.mic_playing || self.mic_playback_requested {
            self.commands.request("stop_mic_test_playback", json!({}));
            self.mic_playback_requested = false;
        }
        self.mic = MicState::Starting;
        self.mic_error = None;
        self.mic_playable = false;
        self.mic_playing = false;
        self.mic_auto_play = self.calibration.phase.is_none();
        self.configure_meters(cx);
        let request = self.action("startMicTest", json!({}), cx);
        self.mic_start_request = (request != 0).then_some(request);
    }
    pub(super) fn stop_mic(&mut self) {
        self.mic_take_id += 1;
        if self.mic_stop_request.is_none()
            && matches!(self.mic, MicState::Starting | MicState::Recording)
        {
            let request = self.action_request("stopMicTest", json!({}));
            self.mic_stop_request = (request != 0).then_some(request);
        }
    }
    pub(super) fn close_calibration(&mut self) {
        self.mic_take_id += 1;
        if self.calibration.open {
            self.mic_auto_play = false;
        }
        if self.calibration.phase.is_some() {
            self.stop_mic();
        }
        self.calibration.close();
        self.mic_playable = false;
    }
    pub(super) fn start_calibration(&mut self, cx: &mut Context<Self>) {
        self.calibration.begin(&self.snapshot["config"]);
        self.start_mic(cx);
    }
    fn mic_started(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.mic = MicState::Recording;
        self.calibration.starting = false;
        let take_id = self.mic_take_id;
        let epoch = self.calibration.epoch;
        let phase = self.calibration.phase;
        let duration = phase.map(calibration::Phase::duration_ms).unwrap_or(5500);
        cx.spawn_in(window, async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(duration))
                .await;
            _ = this.update_in(cx, |this, _, cx| {
                if this.mic_take_id == take_id
                    && this.mic == MicState::Recording
                    && this.calibration.epoch == epoch
                    && this.calibration.phase == phase
                {
                    this.calibration.stopping = true;
                    this.stop_mic();
                    cx.notify();
                }
            });
        })
        .detach();
    }
    pub(super) fn preset(&mut self, name: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.apply_form_patch(schema::audio_preset_form_patch(name), window, cx);
    }
    pub(super) fn stage_delete(&mut self, id: String, window: &mut Window, cx: &mut Context<Self>) {
        if let Some((previous, _)) = self.pending_deletion.take() {
            self.action("deleteRecording", json!({"id":previous}), cx);
        }
        self.action("stopRecording", json!({"id":id}), cx);
        self.playing = None;
        self.deletion_epoch += 1;
        let epoch = self.deletion_epoch;
        self.pending_deletion = Some((id, epoch));
        cx.notify();
        cx.spawn_in(window, async move |this, cx| {
            cx.background_executor().timer(Duration::from_secs(5)).await;
            _ = this.update_in(cx, |this, _, cx| {
                if this
                    .pending_deletion
                    .as_ref()
                    .is_some_and(|(_, pending)| *pending == epoch)
                {
                    if let Some((id, _)) = this.pending_deletion.take() {
                        this.action("deleteRecording", json!({"id":id}), cx);
                    }
                    cx.notify();
                }
            });
        })
        .detach();
    }
    fn toggle_shortcut_capture(&mut self) {
        if self.capture_begin_request.is_some() || self.capture_lease_id.is_some() {
            self.end_shortcut_capture();
        } else {
            match self
                .commands
                .request_checked("begin_hotkey_capture", json!({}))
            {
                Ok(request_id) => self.capture_begin_request = Some(request_id),
                Err(error) => self.error = Some(error.to_string()),
            }
        }
    }
    fn end_shortcut_capture(&mut self) {
        let lease_id = self.capture_lease_id.take();
        let pending = self.capture_begin_request.take().is_some();
        self.capture = Default::default();
        if lease_id.is_some() || pending {
            self.commands.send_control(ControlIntent::EndHotkeyCapture {
                lease_id: lease_id.unwrap_or_default(),
            });
        }
    }
    /// Host forwards every backend event and correlated RPC completion here.
    pub fn on_event(
        &mut self,
        method: &str,
        params: &Value,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.closed {
            return;
        }
        match method {
            "resync" | "snapshot" => {
                if !self.replace_snapshot(params.clone(), window, cx) {
                    return;
                }
            }
            "config_changed" => {
                if config_revision(params) < config_revision(&self.snapshot) {
                    return;
                }
                let mut config = params["config"].clone();
                let prefs = normalize_config(
                    &mut config,
                    &params["api_key_set"],
                    &self.snapshot["version"],
                );
                self.committed_config.clone_from(&config);
                if self.show_key {
                    config["api_key"] = self.config()["api_key"].clone();
                }
                self.snapshot["api_key_set"] = params["api_key_set"].clone();
                self.snapshot["config_revision"] = params["config_revision"].clone();
                if self.config() == &config {
                    return;
                }
                let was_onboarding_completed =
                    get(self.config(), "ui.onboarding_completed") == true;
                if self.config()["asr"]["scenes"] != config["asr"]["scenes"] {
                    self.scenes = parse_scenes(&config);
                }
                self.snapshot["config"] = config;
                self.handle_onboarding_completed_transition(was_onboarding_completed, window, cx);
                self.update_preferences(prefs, window, cx);
                self.sync_controls(window, cx);
            }
            "api_key_revealed" => {
                if !self.show_key
                    || !replace_value(&mut self.snapshot["config"]["api_key"], &params["value"])
                {
                    return;
                }
                self.sync_controls(window, cx);
            }
            "rpc_response" => {
                let id = params["request_id"].as_u64().unwrap_or_default();
                self.pending_config_drafts.remove(&id);
                let mut changed = false;
                // The driver publishes the start response before forwarding
                // notifications for the accepted backend generation.
                if self.mic_start_request == Some(id) {
                    self.mic_start_request = None;
                    self.mic_generation = params["result"]["generation"].as_u64();
                    if self.mic_generation.is_none() {
                        self.mic = MicState::Idle;
                        self.calibration.phase = None;
                        changed = true;
                    }
                }
                if self.capture_begin_request == Some(id) {
                    self.capture_begin_request = None;
                    self.capture_lease_id = params["result"]["lease_id"].as_u64();
                    self.capture.active = self.capture_lease_id.is_some();
                    changed = true;
                }
                if let Some(action) = self.pending.remove(&id) {
                    if matches!(
                        action.as_str(),
                        "save_dictation_scene" | "delete_dictation_scene"
                    ) {
                        self.scene_editor = None;
                    }
                    changed |= matches!(
                        action.as_str(),
                        "save_dictation_scene"
                            | "delete_dictation_scene"
                            | "select_dictation_scene"
                    );
                    self.on_dictionary_rpc_response(id, &action, &params["result"], window, cx);
                }
                if let Some((_, draft)) = self
                    .pending_memory_note_draft
                    .take_if(|(request, _)| *request == id)
                    && let Some(input) = self.memory_note_input.clone()
                    && input.read(cx).value().as_ref() == draft
                {
                    input.update(cx, |input, cx| input.set_value("", window, cx));
                    changed = true;
                }
                if params["method"] == "snapshot" {
                    changed |= self.replace_snapshot(params["result"].clone(), window, cx);
                }
                if let Some(memory) = semantic_memory_rpc_result(
                    params["method"].as_str().unwrap_or_default(),
                    &params["result"],
                ) {
                    changed |=
                        replace_semantic_memory(&mut self.snapshot["semantic_memory"], memory);
                }
                if let Some(diag) = smart_context_rpc_result(
                    params["method"].as_str().unwrap_or_default(),
                    &params["result"],
                ) {
                    changed |= replace_smart_context(&mut self.snapshot["smart_context"], diag);
                }
                if let Some(icloud) = icloud_sync_rpc_result(
                    params["method"].as_str().unwrap_or_default(),
                    &params["result"],
                ) {
                    changed |= replace_value(&mut self.snapshot["icloud_sync"], icloud);
                }
                if !changed {
                    return;
                }
            }
            "rpc_error" | "request_failed" => {
                let id = params["request_id"].as_u64().unwrap_or_default();
                self.pending_memory_note_draft
                    .take_if(|(request, _)| *request == id);
                let capture_failed = self.capture_begin_request == Some(id);
                if capture_failed {
                    self.capture_begin_request = None;
                }
                let key = self.pending.remove(&id);
                if key.as_deref() == Some("startMicTest") && self.mic_start_request != Some(id) {
                    return;
                }
                if key.as_deref() == Some("stopMicTest") {
                    if self.mic_stop_request != Some(id) {
                        return;
                    }
                    self.mic_stop_request = None;
                }
                self.on_dictionary_rpc_error(id, key.as_deref());
                let message = params["message"].as_str().unwrap_or("Request failed");
                if !capture_failed && key.is_none() && self.error.as_deref() == Some(message) {
                    return;
                }
                self.error = Some(message.to_owned());
                if let Some((edit_rev, drafts)) = self.pending_config_drafts.remove(&id) {
                    let mut restored = false;
                    for draft in drafts {
                        if self.config_draft_revision(draft) != Some(edit_rev) {
                            continue;
                        }
                        restored = true;
                        match draft {
                            ConfigDraft::Input("api_key") => {
                                self.show_key = false;
                                if let Some(Control::Input(input)) = self.controls.get("api_key") {
                                    input
                                        .update(cx, |input, cx| input.set_masked(true, window, cx));
                                }
                                self.clear_key_input(window, cx);
                            }
                            ConfigDraft::Input(key) => self.clear_input_dirty(key),
                            ConfigDraft::Prompt(category) => {
                                self.dirty_prompts.remove(category);
                            }
                        }
                    }
                    // A rollback event may already have updated the snapshot
                    // while these editors were still protected as dirty.
                    if restored {
                        self.sync_controls(window, cx);
                    }
                }
                if key.as_deref().is_some_and(|key| {
                    key == "sync_form_state"
                        || key.starts_with("llm.prompt_overrides.")
                        || schema::FIELDS.iter().any(|field| field.key == key)
                        || [
                            "setDevice",
                            "setActiveHotkeys",
                            "llm.prompt_overrides",
                            "ui.onboarding_completed",
                            "ui.onboarding_skipped",
                            "hotkey.custom_keys",
                        ]
                        .contains(&key)
                }) {
                    self.commands.request("snapshot", json!({}));
                }
                if key.as_deref() == Some("startMicTest") {
                    self.mic_start_request = None;
                    self.mic = MicState::Error;
                    self.mic_error = self.error.clone();
                    self.calibration.phase = None;
                }
                if key.as_deref() == Some("checkDashScopeModels") {
                    self.model_checking = false;
                }
            }
            "devices_changed" => {
                let devices_changed =
                    replace_value(&mut self.snapshot["devices"], &params["devices"]);
                let status_changed = self.update_audio_status(&params["audio_input_status"]);
                if !devices_changed && !status_changed {
                    return;
                }
                if devices_changed {
                    self.sync_controls(window, cx);
                }
            }
            "audio_input_status" => {
                if !self.update_audio_status(params) {
                    return;
                }
            }
            "state_changed" => {
                if let Some(state) = params.get("state") {
                    replace_value(&mut self.snapshot["state"], state);
                }
                return;
            }
            "environment_changed" => {
                if !replace_value(&mut self.snapshot["environment_checks"], params) {
                    return;
                }
            }
            "icloud_sync_changed" => {
                if !replace_value(&mut self.snapshot["icloud_sync"], params) {
                    return;
                }
                if self.tab != Tab::General {
                    return;
                }
            }
            "always_on_changed" => {
                if !replace_value(&mut self.snapshot["always_on"], params) {
                    return;
                }
                if self.tab != Tab::Labs {
                    return;
                }
            }
            "semantic_memory_changed" => {
                if !replace_semantic_memory(&mut self.snapshot["semantic_memory"], params) {
                    return;
                }
                if !matches!(self.tab, Tab::SmartContext | Tab::Engine) {
                    return;
                }
            }
            "smart_context_updated" | "smart_context_cleared" => {
                if !replace_smart_context(&mut self.snapshot["smart_context"], params) {
                    return;
                }
                if !matches!(self.tab, Tab::SmartContext | Tab::Engine) {
                    return;
                }
            }
            "dictionary_changed" | "dictionary_learning_changed" => {
                let (entries, records_changed) = if method == "dictionary_changed" {
                    (params, false)
                } else {
                    (
                        &params["dictionary"],
                        replace_value(
                            &mut self.snapshot["dictionary_learning_records"],
                            &params["records"],
                        ),
                    )
                };
                let entries_changed = replace_value(&mut self.snapshot["dictionary"], entries);
                if entries_changed {
                    self.rebuild_dictionary_index();
                }
                let previous_count = self.pending_learning_count();
                if records_changed {
                    self.refresh_dictionary_suggestions();
                }
                if !(self.tab == Tab::Dictionary && (records_changed || entries_changed)
                    || previous_count != self.pending_learning_count())
                {
                    return;
                }
            }
            "recordings_changed" => {
                let recordings_changed =
                    replace_value(&mut self.snapshot["recordings"], &params["recordings"]);
                let storage_changed =
                    replace_value(&mut self.snapshot["recording_storage"], &params["storage"]);
                if recordings_changed {
                    self.refresh_history(true);
                }
                if !(recordings_changed && matches!(self.tab, Tab::Engine | Tab::History)
                    || storage_changed && self.tab == Tab::History)
                {
                    return;
                }
            }
            "recording_deleted" => {
                let Some(recordings) = self.snapshot["recordings"].as_array_mut() else {
                    return;
                };
                let len = recordings.len();
                recordings.retain(|recording| recording["id"] != params["id"]);
                if len == recordings.len() {
                    return;
                }
                self.refresh_history(true);
                if !matches!(self.tab, Tab::Engine | Tab::History) {
                    return;
                }
            }
            "recording_compaction_started" => {
                let changed = !std::mem::replace(&mut self.compacting, true);
                if self.error.take().is_none() && (!changed || self.tab != Tab::History) {
                    return;
                }
            }
            "recording_compaction_complete" => {
                self.compacting = false;
                self.snapshot["recording_storage"] = params["storage"].clone();
                self.action_request("getRecordings", json!({}));
            }
            "recording_compaction_failed" => {
                self.compacting = false;
                self.error = Some(params["message"].as_str().unwrap_or_default().into());
            }
            "recordingPlaybackStarted" | "recording_playback_started" => {
                if self.playing.as_deref() == params["id"].as_str() {
                    return;
                }
                self.playing = params["id"].as_str().map(str::to_owned);
                if self.tab != Tab::History {
                    return;
                }
            }
            "stop_recording" | "recording_playback_ended" | "recordingPlaybackEnded" => {
                if !(params["id"].is_null() || self.playing.as_deref() == params["id"].as_str())
                    || self.playing.take().is_none()
                    || self.tab != Tab::History
                {
                    return;
                }
            }
            "recording_playback_error" => {
                self.playing = None;
                self.error = Some(params["message"].as_str().unwrap_or_default().into());
            }
            "copiedFeedback" | "copied_feedback" => {
                let Some(id) = params["id"].as_str() else {
                    return;
                };
                let changed = self.copied.as_deref() != Some(id);
                self.copied = Some(id.to_owned());
                self.copied_epoch = self.copied_epoch.wrapping_add(1);
                let epoch = self.copied_epoch;
                cx.spawn_in(window, async move |this, cx| {
                    cx.background_executor()
                        .timer(Duration::from_millis(1500))
                        .await;
                    _ = this.update_in(cx, |this, _, cx| {
                        if this.copied_epoch == epoch {
                            this.copied = None;
                            if matches!(this.tab, Tab::Engine | Tab::History) {
                                cx.notify();
                            }
                        }
                    });
                })
                .detach();
                if !changed || !matches!(self.tab, Tab::Engine | Tab::History) {
                    return;
                }
            }
            "retry_started" | "retry_completed" | "retry_failed" => {
                let Some(recording) =
                    self.snapshot["recordings"]
                        .as_array_mut()
                        .and_then(|records| {
                            records
                                .iter_mut()
                                .find(|record| record["id"] == params["id"])
                        })
                else {
                    return;
                };
                let mut changed = replace_value(
                    &mut recording["status"],
                    &json!(match method {
                        "retry_started" => "retrying",
                        "retry_completed" => "success",
                        _ => "failed",
                    }),
                );
                if method == "retry_completed" {
                    let transcript_changed =
                        replace_value(&mut recording["transcript"], &params["transcript"]);
                    changed |= transcript_changed;
                    if params.get("final_text").is_some() || transcript_changed {
                        changed |=
                            replace_value(&mut recording["final_text"], &params["final_text"]);
                    }
                    changed |= replace_value(&mut recording["error"], &Value::Null);
                } else if method == "retry_failed" {
                    changed |= replace_value(&mut recording["error"], &params["error"]);
                }
                if !changed {
                    return;
                }
                self.refresh_history(false);
                if !matches!(self.tab, Tab::Engine | Tab::History) {
                    return;
                }
            }
            "mic_test_started" => {
                if self.mic != MicState::Starting
                    || self.mic_stop_request.is_some()
                    || !self.is_current_mic_event(params)
                {
                    return;
                }
                self.mic_started(window, cx);
            }
            "mic_test_level" => {
                if self.mic != MicState::Recording
                    || self.mic_stop_request.is_some()
                    || !self.is_current_mic_event(params)
                {
                    return;
                }
                if let Some(rms) = params["rms"].as_f64() {
                    self.calibration.sample(rms);
                    for meter in [&self.mic_meter, &self.calibration_meter] {
                        meter.update(cx, |meter, cx| meter.set_rms(rms, cx));
                    }
                }
                return;
            }
            "mic_test_complete" => {
                if !matches!(self.mic, MicState::Starting | MicState::Recording)
                    || !self.is_current_mic_event(params)
                {
                    return;
                }
                self.mic = MicState::Done;
                self.mic_playable = true;
                if self.calibration.phase.is_some() {
                    if self.calibration.complete() {
                        self.start_mic(cx);
                        return;
                    }
                } else if self.mic_auto_play {
                    self.action_request("playMicTest", json!({}));
                }
            }
            "mic_test_error" => {
                if !matches!(self.mic, MicState::Starting | MicState::Recording)
                    || !self.is_current_mic_event(params)
                {
                    return;
                }
                let message = params["message"].as_str().unwrap_or_default();
                self.mic = MicState::Error;
                self.mic_error = Some(message.into());
                self.calibration.phase = None;
            }
            "mic_test_playback" => {
                if !self.allows_mic_playback(params) {
                    return;
                }
                self.mic_playback_requested = false;
                self.mic_playing = true;
            }
            "mic_test_playback_ended" | "micTestPlaybackEnded" => {
                if !self.is_current_mic_event(params) || !std::mem::take(&mut self.mic_playing) {
                    return;
                }
            }
            "mic_test_playback_error" => {
                if self.mic != MicState::Done || !self.is_current_mic_event(params) {
                    return;
                }
                self.mic_playing = false;
                self.mic_playback_requested = false;
                self.mic_error = Some(
                    params["message"]
                        .as_str()
                        .unwrap_or("Playback failed")
                        .into(),
                );
            }
            "model_check_started" => {
                if self.model_checking && self.model_results == json!([]) {
                    return;
                }
                self.model_checking = true;
                self.model_results = json!([]);
            }
            "model_check_complete" => {
                let results = if params["results"].is_array() {
                    &params["results"]
                } else {
                    params
                };
                let changed = replace_value(&mut self.model_results, results);
                if !std::mem::take(&mut self.model_checking) && !changed {
                    return;
                }
            }
            "hotkey_capture" => {
                if self.capture_lease_id.is_none()
                    || self.capture_lease_id != params["lease_id"].as_u64()
                {
                    return;
                }
                match self.capture.receive(params) {
                    shortcut::Outcome::Commit(key) => {
                        self.end_shortcut_capture();
                        if let Some(keys) =
                            shortcut::append(&shortcut::custom_keys(self.config()), key)
                        {
                            self.set_config("hotkey.custom_keys", keys, window, cx);
                            return;
                        }
                    }
                    shortcut::Outcome::Cancel => self.end_shortcut_capture(),
                    shortcut::Outcome::Waiting => {}
                    shortcut::Outcome::Ignored => return,
                }
            }
            "hotkey_capture_ended" => {
                if let Some(lease_id) = params["lease_id"].as_u64() {
                    if self.capture_lease_id != Some(lease_id) {
                        return;
                    }
                } else if self.capture_begin_request.is_some_and(|begin| {
                    params["request_id"].as_u64().is_some_and(|end| begin > end)
                }) {
                    return;
                }
                self.capture_begin_request = None;
                self.capture_lease_id = None;
                self.capture = Default::default();
            }
            "settings_focus" => {
                if let Some(tab) = params["tab"].as_str().map(Tab::from_id) {
                    self.switch_tab(tab, window, cx);
                }
                let mut changed = false;
                if params["open_calibration"] == true
                    && !self.audio_busy()
                    && !self.calibration.open
                {
                    self.calibration.open = true;
                    changed = true;
                }
                if self.focus_recording.as_deref() != params["recording_id"].as_str() {
                    self.focus_recording = params["recording_id"].as_str().map(str::to_owned);
                    self.history_page.reset();
                    self.refresh_history(false);
                    changed |= self.tab == Tab::History;
                }
                if !changed {
                    return;
                }
            }
            "select_tab" => {
                if let Some(tab) = params["tab"]
                    .as_str()
                    .map(Tab::from_id)
                    .filter(|tab| *tab != self.tab)
                {
                    self.switch_tab(tab, window, cx);
                }
                return;
            }
            "final_result" => {
                self.on_final_result(params, cx);
                return;
            }
            "backend_disconnected" => {
                self.stop_mic();
                let error = "Backend disconnected; restart Vocal More";
                if self.error.as_deref() == Some(error) {
                    return;
                }
                self.error = Some(error.into());
            }
            _ => return,
        }
        cx.notify();
    }

    /// Persist a still-focused native editor before the host releases the
    /// window. A window-close callback may run without an InputEvent::Blur.
    /// Masked blank key fields never erase the stored credential implicitly.
    pub fn flush(&mut self, cx: &mut Context<Self>) -> anyhow::Result<()> {
        let mut failed = Vec::new();
        for field in schema::FIELDS {
            if !self.input_is_dirty(field.key) {
                continue;
            }
            let Some(Control::Input(input)) = self.controls.get(field.key) else {
                continue;
            };
            let text = input.read(cx).value().to_string();
            let value = if matches!(field.kind, Kind::List) {
                schema::list_from_text(&text)
            } else {
                json!(text.trim())
            };
            if !self.is_blank_masked_key(field.key, &value)
                && get(self.config(), field.key) != &value
            {
                if let Err((zh, en)) = schema::validate(field.key, &value) {
                    failed.push(format!(
                        "{}: {}",
                        field.title(self.english()),
                        self.text(zh, en)
                    ));
                    continue;
                } else if let Err(error) = self
                    .commands
                    .request_checked("set_config", json!({"key":field.key,"value":value}))
                {
                    failed.push(format!("{}: {error}", field.title(self.english())));
                    continue;
                }
                put(self.config_mut(), field.key, value);
            }
            self.clear_input_dirty(field.key);
        }
        for category in self.dirty_prompts.keys().copied().collect::<Vec<_>>() {
            let key = format!("llm.prompt_overrides.{category}");
            let draft = self.prompts[category].read(cx).value().to_string();
            let value = json!({"enabled":self.prompt_enabled(category),"prompt":draft});
            if get(self.config(), &key) != &value
                && let Err(error) = self
                    .commands
                    .request_checked("set_config", json!({"key":key,"value":value}))
            {
                failed.push(format!(
                    "{}: {error}",
                    self.text("自定义提示词", "Custom prompts")
                ));
            } else {
                put(self.config_mut(), &key, value);
                self.dirty_prompts.remove(category);
            }
        }
        if !failed.is_empty() {
            let message = format!(
                "{}: {}",
                self.text("部分设置未保存", "Some settings edits were not saved"),
                failed.join("; ")
            );
            self.error = Some(message.clone());
            cx.notify();
            anyhow::bail!(message);
        }
        Ok(())
    }
    /// Call `flush` before closing or releasing the settings entity.
    pub fn close(&mut self) {
        self.stop_mic();
        self.close_calibration();
        if let Some(id) = self.playing.take() {
            self.action_request("stopRecording", json!({"id":id}));
        }
        self.commands.request("stop_mic_test_playback", json!({}));
        self.end_shortcut_capture();
        if let Some((id, _)) = self.pending_deletion.take() {
            self.action_request("deleteRecording", json!({"id":id}));
        }
        self.show_key = false;
        self.snapshot["config"]["api_key"] = json!("");
        self.pending_sandbox_dictation = None;
        self.sandbox_focused.store(false, Ordering::Release);
        self.closed = true;
    }
}
fn replace_value(target: &mut Value, value: &Value) -> bool {
    if target == value {
        return false;
    }
    target.clone_from(value);
    true
}

fn parse_scenes(config: &Value) -> vocal_more_backend::scenes::Scenes {
    serde_json::from_value(config["asr"]["scenes"].clone()).unwrap_or_default()
}

fn default_icloud_sync_status() -> Value {
    json!({
        "enabled": false,
        "available": true,
        "status": "disabled",
        "device_count": 0,
        "last_synced_at": null,
        "pending_downloads": 0,
        "last_error": null
    })
}

fn normalize_snapshot(snapshot: &mut Value) -> UiPreferences {
    if !snapshot["icloud_sync"].is_object() {
        snapshot["icloud_sync"] = default_icloud_sync_status();
    }
    let api_key_set = snapshot["api_key_set"].clone();
    let version = snapshot["version"].clone();
    normalize_config(&mut snapshot["config"], &api_key_set, &version)
}

fn normalize_config(config: &mut Value, api_key_set: &Value, version: &Value) -> UiPreferences {
    if !config.is_object() {
        *config = json!({});
    }
    config["_api_key_set"] = api_key_set.clone();
    config["_version"] = version.clone();
    if !config["ui"].is_object() {
        config["ui"] = json!({});
    }
    let prefs = UiPreferences::from_config(config);
    let ui = &mut config["ui"];
    for (key, default) in [
        ("capsule_position", json!(prefs.capsule_position)),
        ("color_scheme", json!(prefs.color_scheme)),
        ("interface_material", json!(prefs.interface_material)),
        ("reduce_motion", json!(prefs.reduce_motion)),
        ("app_icon", json!(prefs.app_icon)),
        ("icon_visibility", json!(prefs.icon_visibility)),
    ] {
        if ui[key].is_null() {
            ui[key] = default;
        }
    }
    prefs
}

fn merge_config_patch(target: &mut Value, patch: &Value) {
    let (Some(target), Some(patch)) = (target.as_object_mut(), patch.as_object()) else {
        return;
    };
    for (key, value) in patch {
        if value.is_object() {
            let entry = target.entry(key.clone()).or_insert_with(|| json!({}));
            if !entry.is_object() {
                *entry = json!({});
            }
            merge_config_patch(entry, value);
        } else {
            target.insert(key.clone(), value.clone());
        }
    }
}

fn semantic_memory_view_rev(value: &Value) -> Option<u64> {
    value.get("view_rev").and_then(Value::as_u64)
}

fn replace_semantic_memory(slot: &mut Value, incoming: &Value) -> bool {
    if !incoming.is_object() {
        return false;
    }
    if let (Some(current_rev), Some(incoming_rev)) = (
        semantic_memory_view_rev(slot),
        semantic_memory_view_rev(incoming),
    ) && incoming_rev < current_rev
    {
        return false;
    }
    replace_value(slot, incoming)
}

fn semantic_memory_rpc_result<'a>(method: &str, result: &'a Value) -> Option<&'a Value> {
    match method {
        "get_semantic_memory" | "refresh_semantic_memory" if result.is_object() => Some(result),
        "add_semantic_memory_note" | "delete_semantic_memory_item" | "clear_semantic_memory" => {
            result
                .get("semantic_memory")
                .filter(|value| value.is_object())
        }
        _ => None,
    }
}

fn replace_smart_context(slot: &mut Value, incoming: &Value) -> bool {
    replace_semantic_memory(slot, incoming)
}

fn smart_context_rpc_result<'a>(method: &str, result: &'a Value) -> Option<&'a Value> {
    match method {
        "get_smart_context_diagnostics" if result.is_object() => Some(result),
        "clear_smart_context_diagnostics" => result
            .get("smart_context")
            .filter(|value| value.is_object()),
        _ => None,
    }
}

fn icloud_sync_rpc_result<'a>(method: &str, result: &'a Value) -> Option<&'a Value> {
    if method != "sync_icloud_now" {
        return None;
    }
    if let Some(nested) = result
        .get("status")
        .or_else(|| result.get("icloud_sync"))
        .filter(|value| value.is_object())
    {
        Some(nested)
    } else if result.is_object()
        && result.get("status").and_then(Value::as_str).is_some()
        && result.get("enabled").is_some()
    {
        Some(result)
    } else {
        None
    }
}

#[cfg(test)]
mod semantic_memory_rpc_tests {
    use super::{replace_semantic_memory, semantic_memory_rpc_result};
    use serde_json::{Value, json};

    #[test]
    fn semantic_memory_rpc_result_extracts_direct_and_wrapped_views() {
        let view = json!({
            "schema_version": 2,
            "view_rev": 1,
            "enabled": true,
            "digesting": true,
            "long_term": [],
            "apps": []
        });
        assert_eq!(
            semantic_memory_rpc_result("get_semantic_memory", &view),
            Some(&view)
        );
        assert_eq!(
            semantic_memory_rpc_result("refresh_semantic_memory", &view),
            Some(&view)
        );
        assert_eq!(
            semantic_memory_rpc_result("refresh_semantic_memory", &json!(null)),
            None
        );

        let wrapped = json!({"ok": true, "semantic_memory": view});
        for method in [
            "add_semantic_memory_note",
            "delete_semantic_memory_item",
            "clear_semantic_memory",
        ] {
            assert_eq!(
                semantic_memory_rpc_result(method, &wrapped),
                Some(&wrapped["semantic_memory"])
            );
            assert_eq!(
                semantic_memory_rpc_result(method, &json!({"ok": true})),
                None
            );
        }
        assert_eq!(semantic_memory_rpc_result("other_method", &view), None);
    }

    #[test]
    fn replace_semantic_memory_enforces_monotonic_view_rev() {
        let mut slot = Value::Null;
        assert!(!replace_semantic_memory(&mut slot, &json!(null)));
        assert!(!replace_semantic_memory(&mut slot, &json!([])));

        let rev2 = json!({"schema_version": 2, "view_rev": 2, "apps": [], "long_term": []});
        assert!(replace_semantic_memory(&mut slot, &rev2));
        assert_eq!(slot, rev2);
        assert!(!replace_semantic_memory(&mut slot, &rev2));

        let stale_rev0 = json!({"schema_version": 2, "view_rev": 0, "apps": [{"app_bundle_id": "stale0"}], "long_term": []});
        assert!(!replace_semantic_memory(&mut slot, &stale_rev0));
        assert_eq!(slot, rev2);

        let stale_rev1 = json!({"schema_version": 2, "view_rev": 1, "apps": [{"app_bundle_id": "stale"}], "long_term": []});
        assert!(!replace_semantic_memory(&mut slot, &stale_rev1));
        assert_eq!(slot, rev2);

        let same_rev_changed = json!({"schema_version": 2, "view_rev": 2, "digesting": true, "apps": [], "long_term": []});
        assert!(replace_semantic_memory(&mut slot, &same_rev_changed));
        assert_eq!(slot, same_rev_changed);

        let rev3 = json!({"schema_version": 2, "view_rev": 3, "digesting": false, "apps": [], "long_term": []});
        assert!(replace_semantic_memory(&mut slot, &rev3));
        assert_eq!(slot, rev3);

        let unversioned = json!({"schema_version": 2, "apps": [], "long_term": []});
        assert!(replace_semantic_memory(&mut slot, &unversioned));
        assert_eq!(slot, unversioned);
    }

    #[test]
    fn sandbox_dictation_correlation_requires_fresh_new_occurrence() {
        use super::{
            PendingSandboxDictation, SANDBOX_CORRELATION_WINDOW, matches_sandbox_dictation,
        };
        use std::time::{Duration, Instant};

        let t0 = Instant::now();
        let pending = PendingSandboxDictation {
            text: "你好世界".into(),
            baseline_occurrences: 0,
            received_at: t0,
        };
        assert!(!matches_sandbox_dictation(
            &pending,
            "手动打字",
            t0 + Duration::from_millis(50)
        ));
        assert!(matches_sandbox_dictation(
            &pending,
            "你好世界",
            t0 + Duration::from_millis(120)
        ));
        assert!(matches_sandbox_dictation(
            &pending,
            "前缀 你好世界 后缀",
            t0 + Duration::from_millis(120)
        ));
        assert!(!matches_sandbox_dictation(
            &pending,
            "你好世界",
            t0 + SANDBOX_CORRELATION_WINDOW + Duration::from_millis(1)
        ));

        let repeated = PendingSandboxDictation {
            text: "你好世界".into(),
            baseline_occurrences: 1,
            received_at: t0,
        };
        assert!(!matches_sandbox_dictation(
            &repeated,
            "你好世界!",
            t0 + Duration::from_millis(50)
        ));
        assert!(matches_sandbox_dictation(
            &repeated,
            "你好世界 你好世界",
            t0 + Duration::from_millis(50)
        ));
    }
}

#[cfg(all(test, feature = "ui-test"))]
mod tests {
    #[test]
    fn history_display_and_copy_share_the_recovered_wording() {
        let snapshot = json!({"recordings":[
            {"id":"recovered","final_text":"Polished wording", "transcript":"raw"},
            {"id":"legacy","transcript":"legacy words"},
            {"id":"empty-final","final_text":"", "transcript":"legacy fallback"},
            {"id":"final-only","final_text":"Recovered after restart"},
            {"id":"blank"}
        ]});
        for (index, (id, expected)) in [
            ("recovered", "Polished wording"),
            ("legacy", "legacy words"),
            ("empty-final", "legacy fallback"),
            ("final-only", "Recovered after restart"),
        ]
        .into_iter()
        .enumerate()
        {
            assert_eq!(history_text(&snapshot["recordings"][index]), Some(expected));
            assert_eq!(
                history_copy_payload(&snapshot, &json!(id)),
                Some(json!({"id": id, "text": expected}))
            );
        }
        assert_eq!(history_copy_payload(&snapshot, &json!("blank")), None);
        assert_eq!(history_copy_payload(&snapshot, &json!("missing")), None);
    }

    use super::{
        Control, InputEvent, MicState, calibration, history_copy_payload, history_text,
        schema::{get, put},
    };
    use crate::{
        bridge::{BackendDriver, UiEvent},
        theme,
    };
    use gpui_kit::{HeadlessAppContext, NoopTextSystem};
    use serde_json::json;
    use std::{cell::Cell, rc::Rc, sync::Arc, time::Duration};
    use vocal_more_backend::{application::Options, config::ConfigRepository};

    fn visit_controls(
        app: &mut HeadlessAppContext,
        window: gpui_kit::AnyWindowHandle,
        settings: &gpui_kit::Entity<super::Settings>,
        tabs: &[super::Tab],
    ) -> anyhow::Result<()> {
        app.update_window(window, |_, window, cx| {
            settings.update(cx, |settings, cx| {
                for &tab in tabs {
                    settings.ensure_tab_controls(tab, window, cx);
                }
            });
        })?;
        Ok(())
    }

    fn bridge_event<T>(
        ui: &crate::bridge::UiReceivers,
        mut matching: impl FnMut(UiEvent) -> Option<T>,
    ) -> T {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            if let Ok(event) = ui.events.try_recv()
                && let Some(result) = matching(event)
            {
                return result;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "bridge event timed out"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn stale_snapshots_preserve_rollback_newer_edit_and_focused_quit_flush() -> anyhow::Result<()> {
        let data = tempfile::tempdir()?;
        let (driver, sink, ui) = BackendDriver::start(Options::new(data.path().into()))?;
        let mut app = HeadlessAppContext::new(Arc::new(NoopTextSystem::new()));
        app.update(gpui_kit::init);
        app.update(theme::install)?;
        let config = |revision, proxy, key_set| {
            json!({
                "config_revision":revision, "api_key_set":key_set,
                "config":{"api_key":"","network":{"proxy_url":proxy},"ui":{"onboarding_completed":true}}
            })
        };
        let stale = config(2, "http://localhost:8000", true);
        let rollback = config(3, "", false);
        let newer = config(4, "http://localhost:8001", false);
        let (window, settings) = app.update(|cx| super::open(stale.clone(), sink, cx))?;
        visit_controls(&mut app, window, &settings, &[super::Tab::General])?;
        let proxy = app.update(|cx| {
            let Control::Input(proxy) = &settings.read(cx).controls["network.proxy_url"] else {
                panic!("expected proxy editor");
            };
            proxy.clone()
        });
        app.update_window(window, |_, window, cx| {
            settings.update(cx, |settings, cx| {
                for current in [&rollback, &newer] {
                    settings.on_event("config_changed", current, window, cx);
                    settings.on_event("snapshot", &stale, window, cx);
                    assert_eq!(
                        settings.snapshot["config_revision"],
                        current["config_revision"]
                    );
                    assert_eq!(settings.snapshot["api_key_set"], false);
                    assert_eq!(settings.committed_config["_api_key_set"], false);
                    assert_eq!(
                        get(&settings.committed_config, "network.proxy_url"),
                        get(&current["config"], "network.proxy_url")
                    );
                }
            });
            proxy.update(cx, |input, cx| {
                input.focus(window, cx);
                input.set_value("http://localhost:8000", window, cx);
                cx.emit(InputEvent::Change);
            });
        })?;
        app.update_window(window, |_, window, cx| {
            settings.update(cx, |settings, cx| {
                settings.on_event(
                    "rpc_response",
                    &json!({"method":"snapshot","result":stale}),
                    window,
                    cx,
                );
                assert!(settings.input_is_dirty("network.proxy_url"));
                assert_eq!(
                    get(settings.config(), "network.proxy_url"),
                    "http://localhost:8001"
                );
            });
        })?;
        app.update(|cx| settings.update(cx, |settings, cx| settings.flush(cx)))?;
        let save = bridge_event(&ui, |event| match event {
            UiEvent::Request(request) if request.method == "set_config" => Some(request),
            _ => None,
        });
        assert_eq!(
            save.params,
            json!({"key":"network.proxy_url","value":"http://localhost:8000"})
        );
        driver.close_with_requests(vec![save])?;
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !driver.finished() {
            anyhow::ensure!(std::time::Instant::now() < deadline, "quit flush timed out");
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(
            ConfigRepository::open(&data.path().join("config.yaml"))?
                .config
                .get("network.proxy_url"),
            "http://localhost:8000"
        );
        app.update_window(window, |_, window, _| window.remove_window())?;
        Ok(())
    }

    #[test]
    fn prompt_save_and_quit_flush_are_category_scoped_after_a_rejected_write() -> anyhow::Result<()>
    {
        use std::sync::{Mutex, mpsc};

        for quit_flush in [false, true] {
            let data = tempfile::tempdir()?;
            let path = data.path().join("config.yaml");
            let mut options = Options::new(data.path().into());
            options.allow_test_sources = true;
            let (started, entered) = mpsc::channel();
            let (release, gate) = mpsc::channel();
            let gate = Mutex::new(gate);
            options.set_config_write_hook_for_test(move |revision| {
                let _ = started.send(revision);
                let _ = gate.lock().unwrap().recv();
            });
            let (driver, sink, ui) = BackendDriver::start(options)?;
            let initial = bridge_event(&ui, |event| match event {
                UiEvent::Backend { method, params, .. } if method == "initialized" => Some(params),
                _ => None,
            });
            let mut app = HeadlessAppContext::new(Arc::new(NoopTextSystem::new()));
            app.update(gpui_kit::init);
            app.update(theme::install)?;
            let (window, settings) = app.update(|cx| super::open(initial, sink, cx))?;
            visit_controls(&mut app, window, &settings, &[super::Tab::Recognition])?;
            let prompt_request = |key| {
                bridge_event(&ui, |event| match event {
                    UiEvent::Request(request) if request.method == "set_config" => {
                        assert_eq!(request.params["key"], key);
                        Some(request)
                    }
                    _ => None,
                })
            };
            app.update_window(window, |_, window, cx| {
                settings.update(cx, |settings, cx| {
                    settings.set_prompt("tone", true, "Rejected tone".into(), window, cx);
                });
            })?;
            let a = prompt_request("llm.prompt_overrides.tone");
            let a_id = a.id;
            driver.send(a);
            assert_eq!(entered.recv_timeout(Duration::from_secs(5))?, 1);

            app.update_window(window, |_, window, cx| {
                settings.update(cx, |settings, cx| -> anyhow::Result<()> {
                    assert_eq!(
                        settings.config()["llm"]["prompt_overrides"]["tone"]["prompt"],
                        "Rejected tone"
                    );
                    if quit_flush {
                        settings.prompts["persona"].update(cx, |input, cx| {
                            input.focus(window, cx);
                            input.set_value("Accepted persona", window, cx);
                            cx.emit(InputEvent::Change);
                        });
                    } else {
                        settings.set_prompt("persona", true, "Accepted persona".into(), window, cx);
                    }
                    Ok(())
                })
            })??;
            if quit_flush {
                app.update(|cx| settings.update(cx, |settings, cx| settings.flush(cx)))?;
            }
            let b = prompt_request("llm.prompt_overrides.persona");
            let b_id = b.id;
            driver.send(b);
            bridge_event(&ui, |event| match event {
                UiEvent::Backend { method, params, .. }
                    if method == "config_changed"
                        && params["config"]["llm"]["prompt_overrides"]["persona"]["prompt"]
                            == "Accepted persona" =>
                {
                    Some(())
                }
                _ => None,
            });
            std::fs::remove_file(&path)?;
            std::fs::create_dir(&path)?;
            release.send(())?;
            assert_eq!(entered.recv_timeout(Duration::from_secs(5))?, 2);
            bridge_event(&ui, |event| match event {
                UiEvent::Backend { method, params, .. }
                    if method == "rpc_error" && params["request_id"] == a_id =>
                {
                    Some(())
                }
                _ => None,
            });
            std::fs::remove_dir(&path)?;
            release.send(())?;
            bridge_event(&ui, |event| match event {
                UiEvent::Backend { method, params, .. }
                    if method == "rpc_response" && params["request_id"] == b_id =>
                {
                    Some(())
                }
                _ => None,
            });
            assert_eq!(
                ConfigRepository::open(&path)?
                    .config
                    .get("llm.prompt_overrides"),
                &json!({"persona":{"enabled":!quit_flush,"prompt":"Accepted persona"}})
            );
            driver.close();
            app.update_window(window, |_, window, _| window.remove_window())?;
        }
        Ok(())
    }

    #[test]
    fn snapshot_resync_preserves_dirty_prompt_draft_and_masked_api_key() -> anyhow::Result<()> {
        let data = tempfile::tempdir()?;
        let (_driver, sink, _ui) = BackendDriver::start(
            vocal_more_backend::application::Options::new(data.path().into()),
        )?;
        let mut app = HeadlessAppContext::new(Arc::new(NoopTextSystem::new()));
        app.update(gpui_kit::init);
        app.update(theme::install)?;
        let mut snapshot = json!({"config":{
            "api_key":"",
            "ui":{"onboarding_completed":true},
            "llm":{"prompt_overrides":{"output_type":{"enabled":true,"prompt":"Saved prompt"}}}
        },"api_key_set":true});
        let (window, settings) = app.update(|cx| super::open(snapshot.clone(), sink, cx))?;
        visit_controls(
            &mut app,
            window,
            &settings,
            &[
                super::Tab::Engine,
                super::Tab::General,
                super::Tab::Recognition,
                super::Tab::Recognition,
            ],
        )?;
        let (prompt, key, proxy, endpoint) = app.update(|cx| {
            let settings = settings.read(cx);
            let input = |key| {
                let Control::Input(input) = &settings.controls[key] else {
                    panic!("expected text input {key}");
                };
                input.clone()
            };
            (
                settings.prompts["output_type"].clone(),
                input("api_key"),
                input("network.proxy_url"),
                input("asr.realtime_url"),
            )
        });
        app.update_window(window, |_, window, cx| {
            prompt.update(cx, |input, cx| {
                input.set_value("Unsaved prompt", window, cx);
                cx.emit(InputEvent::Change);
            });
            key.update(cx, |input, cx| {
                input.set_value("synthetic-unsaved-key", window, cx);
                cx.emit(InputEvent::Change);
            });
            proxy.update(cx, |input, cx| {
                input.set_value("http://localhost:8000", window, cx);
                cx.emit(InputEvent::Change);
            });
        })?;
        snapshot["config"]["network"] = json!({"proxy_url":"http://localhost:8001"});
        snapshot["config"]["asr"] = json!({"realtime_url":"first remote update"});
        snapshot["config"]["llm"]["prompt_overrides"]["output_type"]["prompt"] =
            json!("Incoming prompt");
        app.update_window(window, |_, window, cx| {
            settings.update(cx, |settings, cx| {
                settings.on_event("resync", &snapshot, window, cx)
            });
        })?;
        snapshot["config"]["ui"]["advanced_settings"] = json!(true);
        snapshot["config"]["asr"]["realtime_url"] = json!("second remote update");
        app.update_window(window, |_, window, cx| {
            settings.update(cx, |settings, cx| {
                settings.on_event("config_changed", &snapshot, window, cx);
            });
        })?;
        app.update(|cx| {
            assert_eq!(prompt.read(cx).value().as_ref(), "Unsaved prompt");
            assert_eq!(key.read(cx).value().as_ref(), "synthetic-unsaved-key");
            assert!(key.read(cx).presentation().is_masked());
            assert_eq!(proxy.read(cx).value().as_ref(), "http://localhost:8000");
            assert_eq!(endpoint.read(cx).value().as_ref(), "second remote update");
            assert!(!settings.read(cx).input_is_dirty("asr.realtime_url"));
            key.update(cx, |_, cx| cx.emit(InputEvent::Blur));
        });
        app.update(|cx| {
            assert!(key.read(cx).value().is_empty());
            assert!(settings.read(cx).dirty_api_key.is_none());
            settings.update(cx, |settings, cx| settings.flush(cx))
        })?;
        app.update(|cx| {
            let settings = settings.read(cx);
            assert!(settings.dirty_fields.is_empty());
            assert!(settings.dirty_prompts.is_empty());
        });
        app.update_window(window, |_, window, _| window.remove_window())?;
        Ok(())
    }

    #[test]
    fn rejected_config_edits_restore_only_their_own_controls() -> anyhow::Result<()> {
        let data = tempfile::tempdir()?;
        let (_driver, sink, _ui) = BackendDriver::start(
            vocal_more_backend::application::Options::new(data.path().into()),
        )?;
        let mut app = HeadlessAppContext::new(Arc::new(NoopTextSystem::new()));
        app.update(gpui_kit::init);
        app.update(theme::install)?;
        let snapshot = json!({"config":{
            "api_key":"",
            "network":{"proxy_url":""},
            "llm":{"prompt_overrides":{"output_type":{"enabled":true,"prompt":"Saved prompt"}}}
        },"api_key_set":false});
        let (window, settings) = app.update(|cx| super::open(snapshot.clone(), sink, cx))?;
        visit_controls(
            &mut app,
            window,
            &settings,
            &[
                super::Tab::Engine,
                super::Tab::General,
                super::Tab::Dictionary,
                super::Tab::Recognition,
            ],
        )?;
        let (key, proxy, exclusions, prompt, other_prompt) = app.update(|cx| {
            let settings = settings.read(cx);
            let input = |key| {
                let Control::Input(input) = &settings.controls[key] else {
                    panic!("expected text input {key}");
                };
                input.clone()
            };
            (
                input("api_key"),
                input("network.proxy_url"),
                input("dictionary_learning.excluded_bundle_ids"),
                settings.prompts["output_type"].clone(),
                settings.prompts["level"].clone(),
            )
        });
        app.update_window(window, |_, window, cx| {
            proxy.update(cx, |input, cx| {
                input.set_value("http://localhost:8000", window, cx);
                cx.emit(InputEvent::Change);
            });
        })?;
        app.update_window(window, |_, window, cx| {
            settings.update(cx, |settings, cx| {
                settings.set_config("api_key", json!("submitted-key"), window, cx);
                settings.set_config(
                    "dictionary_learning.excluded_bundle_ids",
                    json!(["com.example.submitted"]),
                    window,
                    cx,
                );
                settings.apply_form_patch(
                    json!({"api_key":"","network":{"proxy_url":"http://localhost:8000"}}),
                    window,
                    cx,
                );
                settings.set_prompt("output_type", true, "Submitted prompt".into(), window, cx);
            });
            for (input, draft) in [(&key, "key draft"), (&exclusions, "com.example.draft")] {
                input.update(cx, |input, cx| {
                    input.set_value(draft, window, cx);
                    cx.emit(InputEvent::Change);
                });
            }
            for (input, draft) in [(&prompt, "prompt draft"), (&other_prompt, "other draft")] {
                input.update(cx, |input, cx| {
                    input.set_value(draft, window, cx);
                    cx.emit(InputEvent::Change);
                });
            }
        })?;
        app.update_window(window, |_, window, cx| {
            settings.update(cx, |settings, cx| {
                settings.on_event("config_changed", &snapshot, window, cx);
                assert_eq!(proxy.read(cx).value().as_ref(), "http://localhost:8000");
                for failed in [
                    "sync_form_state",
                    "dictionary_learning.excluded_bundle_ids",
                    "llm.prompt_overrides.output_type",
                    "api_key",
                ] {
                    let request_id = settings
                        .pending
                        .iter()
                        .find_map(|(id, action)| (action == failed).then_some(*id))
                        .expect("submitted config request");
                    settings.on_event(
                        "rpc_error",
                        &json!({"request_id":request_id,"message":"save failed"}),
                        window,
                        cx,
                    );
                    assert_eq!(other_prompt.read(cx).value().as_ref(), "other draft");
                    assert_eq!(key.read(cx).value().as_ref(), "key draft");
                    assert!(key.read(cx).presentation().is_masked());
                    assert_eq!(exclusions.read(cx).value().as_ref(), "com.example.draft");
                    assert_eq!(prompt.read(cx).value().as_ref(), "prompt draft");
                }
                assert!(proxy.read(cx).value().is_empty());
                assert!(settings.dirty_prompts.contains_key("level"));
            });
        })?;
        app.update_window(window, |_, window, _| window.remove_window())?;
        Ok(())
    }

    #[test]
    fn ordinary_mic_test_timer_from_take_a_cannot_stop_take_b() -> anyhow::Result<()> {
        let data = tempfile::tempdir()?;
        let (_driver, sink, ui) = BackendDriver::start(
            vocal_more_backend::application::Options::new(data.path().into()),
        )?;
        let mut app = HeadlessAppContext::new(Arc::new(NoopTextSystem::new()));
        app.update(gpui_kit::init);
        app.update(theme::install)?;
        let (window, settings) = app.update(|cx| {
            super::open(
                json!({"config":{"ui":{"onboarding_completed":true}}}),
                sink,
                cx,
            )
        })?;
        let acknowledge_start = |app: &mut HeadlessAppContext, generation| -> anyhow::Result<()> {
            let request = std::iter::from_fn(|| ui.events.try_recv().ok())
                .find_map(|event| match event {
                    UiEvent::Request(request) if request.params["action"] == "startMicTest" => {
                        Some(request)
                    }
                    _ => None,
                })
                .expect("mic start request");
            app.update_window(window, |_, window, cx| {
                settings.update(cx, |settings, cx| {
                    if generation == 2 {
                        settings.on_event("mic_test_started", &json!({"generation":1}), window, cx);
                        assert!(settings.mic == MicState::Starting);
                    }
                    settings.on_event("rpc_response", &json!({
                        "request_id":request.id,"method":"ui_action","result":{"generation":generation}
                    }), window, cx);
                    settings.on_event("mic_test_started", &json!({"generation":generation}), window, cx);
                });
            })?;
            app.run_until_parked();
            Ok(())
        };
        app.update(|cx| settings.update(cx, |settings, cx| settings.start_mic(cx)));
        acknowledge_start(&mut app, 1)?;
        app.advance_clock(Duration::from_millis(1000));
        app.update(|cx| settings.update(cx, |settings, _| settings.stop_mic()));
        app.update_window(window, |_, window, cx| {
            settings.update(cx, |settings, cx| {
                settings.on_event("mic_test_complete", &json!({"generation":1}), window, cx);
            });
        })?;
        app.update(|cx| settings.update(cx, |settings, cx| settings.start_mic(cx)));
        acknowledge_start(&mut app, 2)?;
        app.advance_clock(Duration::from_millis(4500));
        app.run_until_parked();
        let stale_stop = std::iter::from_fn(|| ui.events.try_recv().ok()).any(|event| {
            matches!(event, UiEvent::Request(request) if request.params["action"] == "stopMicTest")
        });
        assert!(!stale_stop, "take A's 5,500 ms timer stopped take B");
        app.update_window(window, |_, window, cx| {
            settings.update(cx, |settings, cx| {
                for event in ["mic_test_complete", "mic_test_error", "mic_test_playback"] {
                    settings.on_event(event, &json!({"generation":1}), window, cx);
                    assert!(settings.mic == MicState::Recording);
                    assert!(!settings.mic_playable);
                }
            });
        })?;
        app.advance_clock(Duration::from_millis(1000));
        app.run_until_parked();
        assert!(std::iter::from_fn(|| ui.events.try_recv().ok()).any(|event| {
            matches!(event, UiEvent::Request(request) if request.params["action"] == "stopMicTest")
        }));
        app.update(|cx| settings.update(cx, |settings, cx| settings.start_calibration(cx)));
        acknowledge_start(&mut app, 3)?;
        app.update_window(window, |_, window, cx| {
            settings.update(cx, |settings, cx| {
                settings.on_event(
                    "mic_test_level",
                    &json!({"generation":3,"rms":0.01}),
                    window,
                    cx,
                );
                settings.on_event("mic_test_complete", &json!({"generation":3}), window, cx);
            });
        })?;
        acknowledge_start(&mut app, 4)?;
        app.update_window(window, |_, window, cx| {
            settings.update(cx, |settings, cx| {
                settings.on_event(
                    "mic_test_level",
                    &json!({"generation":4,"rms":0.02}),
                    window,
                    cx,
                );
                settings.on_event(
                    "mic_test_level",
                    &json!({"generation":3,"rms":0.8}),
                    window,
                    cx,
                );
                settings.on_event("mic_test_complete", &json!({"generation":3}), window, cx);
                assert_eq!(
                    settings.calibration.phase,
                    Some(calibration::Phase::Whisper)
                );
                assert_eq!(settings.calibration.quiet, [0.01]);
                assert_eq!(settings.calibration.whisper, [0.02]);
                assert!(settings.mic == MicState::Recording);
            });
        })?;
        app.update_window(window, |_, window, _| window.remove_window())?;
        Ok(())
    }

    #[test]
    fn mic_samples_and_input_commits_use_separate_notification_paths() -> anyhow::Result<()> {
        let data = tempfile::tempdir()?;
        let (_driver, sink, ui) = BackendDriver::start(
            vocal_more_backend::application::Options::new(data.path().into()),
        )?;
        let events = ui.events;
        let mut app = HeadlessAppContext::new(Arc::new(NoopTextSystem::new()));
        app.update(gpui_kit::init);
        app.update(theme::install)?;
        let mut config = json!({});
        put(&mut config, "ui.onboarding_completed", json!(true));
        put(&mut config, "network.proxy_url", json!(""));
        let (window, settings) =
            app.update(|cx| super::open(json!({"config":config}), sink, cx))?;
        let root_notifies = Rc::new(Cell::new(0));
        let meter_notifies = Rc::new(Cell::new(0));
        let meter = app.update(|cx| settings.read(cx).calibration_meter.clone());
        let (_root_observer, _meter_observer) = app.update(|cx| {
            let root_count = root_notifies.clone();
            let meter_count = meter_notifies.clone();
            (
                cx.observe(&settings, move |_, _| root_count.set(root_count.get() + 1)),
                cx.observe(&meter, move |_, _| meter_count.set(meter_count.get() + 1)),
            )
        });
        app.update(|cx| {
            settings.update(cx, |settings, _| {
                settings.mic = MicState::Recording;
                settings.mic_generation = Some(1);
                settings.calibration.phase = Some(calibration::Phase::Quiet);
            });
        });
        for rms in [0.01, 0.01, 0.02] {
            app.update_window(window, |_, window, cx| {
                settings.update(cx, |settings, cx| {
                    settings.on_event(
                        "mic_test_level",
                        &json!({"generation":1,"rms":rms}),
                        window,
                        cx,
                    );
                });
            })?;
        }
        assert_eq!(root_notifies.get(), 0);
        assert_eq!(meter_notifies.get(), 2);
        app.update(|cx| assert_eq!(settings.read(cx).calibration.quiet, [0.01, 0.01, 0.02]));

        visit_controls(&mut app, window, &settings, &[super::Tab::General])?;
        let input = app.update(|cx| {
            let super::Control::Input(input) = &settings.read(cx).controls["network.proxy_url"]
            else {
                panic!("proxy must be a text input");
            };
            input.clone()
        });
        for (value, event) in [
            ("http://localhost:8000", InputEvent::Blur),
            (
                "http://localhost:8001",
                InputEvent::PressEnter {
                    secondary: false,
                    shift: false,
                },
            ),
        ] {
            app.update_window(window, |_, window, cx| {
                input.update(cx, |input, cx| {
                    input.set_value(value, window, cx);
                    cx.emit(InputEvent::Change);
                    cx.emit(InputEvent::Focus);
                });
            })?;
            let before = root_notifies.get();
            app.update(|cx| {
                assert_ne!(get(settings.read(cx).config(), "network.proxy_url"), value);
                input.update(cx, |_, cx| cx.emit(event));
            });
            app.update(|cx| {
                assert_eq!(get(settings.read(cx).config(), "network.proxy_url"), value)
            });
            assert_eq!(root_notifies.get(), before + 1);
            let requests = std::iter::from_fn(|| events.try_recv().ok())
                .filter_map(|event| match event {
                    UiEvent::Request(request) => Some(request),
                    _ => None,
                })
                .collect::<Vec<_>>();
            assert_eq!(requests.len(), 1);
            assert_eq!(requests[0].method, "set_config");
            assert_eq!(
                requests[0].params,
                json!({"key":"network.proxy_url","value":value})
            );
        }
        app.update_window(window, |_, window, _| window.remove_window())?;
        drop(input);
        drop(meter);
        drop(settings);
        app.run_until_parked();
        Ok(())
    }

    #[test]
    fn semantic_memory_events_and_actions_sync_cleanly() -> anyhow::Result<()> {
        let data = tempfile::tempdir()?;
        let (_driver, sink, ui) = BackendDriver::start(
            vocal_more_backend::application::Options::new(data.path().into()),
        )?;
        let events = ui.events;
        let mut app = HeadlessAppContext::new(Arc::new(NoopTextSystem::new()));
        app.update(gpui_kit::init);
        app.update(theme::install)?;
        let mut config = json!({});
        put(&mut config, "ui.onboarding_completed", json!(true));
        put(&mut config, "semantic_memory.enabled", json!(true));
        let (window, settings) = app.update(|cx| {
            super::open(
                json!({
                    "config": config,
                    "initial_tab": "smart-context",
                }),
                sink,
                cx,
            )
        })?;
        let payload = json!({
            "schema_version": 2,
            "view_rev": 2,
            "enabled": true,
            "model": "qwen4-max",
            "digesting": false,
            "pending_count": 1,
            "last_compacted_at": 1700000000,
            "last_dream_at": 1700000000,
            "last_error": null,
            "total_digest_cost_cny": 0.0012,
            "total_digest_runs": 2,
            "long_term": [
                {"id": "l1", "kind": "user_note", "text": "偏好简洁中文表达", "updated_at": 1700000000, "manual": true, "source_apps": []}
            ],
            "apps": [
                {
                    "app_bundle_id": "com.microsoft.VSCode",
                    "app_name": "Visual Studio Code",
                    "last_used_at": 1700000000,
                    "last_compacted_at": 1700000000,
                    "pending_count": 1,
                    "recent_count": 2,
                    "focus": [
                        {"id": "f1", "kind": "focus", "text": "GPUI 设置页开发", "confidence": "high", "updated_at": 1700000000, "mentions": 2}
                    ],
                    "durable": [
                        {"id": "d1", "kind": "term", "text": "Vocal More", "confidence": "high", "updated_at": 1700000000, "mentions": 3}
                    ]
                }
            ]
        });
        let stale_payload = json!({
            "schema_version": 2,
            "view_rev": 1,
            "enabled": true,
            "model": "qwen4-max",
            "digesting": false,
            "pending_count": 9,
            "long_term": [],
            "apps": []
        });
        app.update_window(window, |_, window, cx| {
            settings.update(cx, |settings, cx| {
                settings.on_event("semantic_memory_changed", &payload, window, cx);
                assert_eq!(settings.snapshot["semantic_memory"], payload);
                // Out-of-order lower view_rev must be ignored across both event and snapshot sync.
                settings.on_event("semantic_memory_changed", &stale_payload, window, cx);
                assert_eq!(settings.snapshot["semantic_memory"], payload);
                let mut stale_snapshot = settings.snapshot.clone();
                stale_snapshot["semantic_memory"] = stale_payload.clone();
                settings.on_event("snapshot", &stale_snapshot, window, cx);
                assert_eq!(settings.snapshot["semantic_memory"], payload);

                let note = settings
                    .memory_note_input
                    .clone()
                    .expect("memory note input");
                note.update(cx, |input, cx| {
                    input.set_value("常用 Rust 与 GPUI", window, cx)
                });
                settings.submit_memory_note(window, cx);
                // Draft remains intact until the backend confirms the write.
                assert_eq!(note.read(cx).value().as_ref(), "常用 Rust 与 GPUI");
                settings.action(
                    "deleteSemanticMemoryItem",
                    json!({"layer": "focus", "id": "f1", "app_bundle_id": "com.microsoft.VSCode"}),
                    cx,
                );
                settings.action(
                    "deleteSemanticMemoryItem",
                    json!({"layer": "durable", "id": "d1", "app_bundle_id": "com.microsoft.VSCode"}),
                    cx,
                );
                settings.action(
                    "clearSemanticMemory",
                    json!({"scope": "app", "app_bundle_id": "com.microsoft.VSCode"}),
                    cx,
                );
                settings.action("clearSemanticMemory", json!({"scope": "apps"}), cx);
                settings.action("refreshSemanticMemory", json!({}), cx);
            });
        })?;
        let requests = std::iter::from_fn(|| events.try_recv().ok())
            .filter_map(|event| match event {
                UiEvent::Request(request) => Some(request),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(
            requests
                .iter()
                .map(|r| (r.method.clone(), r.params.clone()))
                .collect::<Vec<_>>(),
            vec![
                (
                    "add_semantic_memory_note".to_owned(),
                    json!({"text": "常用 Rust 与 GPUI"}),
                ),
                (
                    "delete_semantic_memory_item".to_owned(),
                    json!({"layer": "focus", "id": "f1", "app_bundle_id": "com.microsoft.VSCode"}),
                ),
                (
                    "delete_semantic_memory_item".to_owned(),
                    json!({"layer": "durable", "id": "d1", "app_bundle_id": "com.microsoft.VSCode"}),
                ),
                (
                    "clear_semantic_memory".to_owned(),
                    json!({"scope": "app", "app_bundle_id": "com.microsoft.VSCode"}),
                ),
                ("clear_semantic_memory".to_owned(), json!({"scope": "apps"}),),
                ("refresh_semantic_memory".to_owned(), json!({})),
            ]
        );
        let add_id = requests[0].id;
        let delete_focus_id = requests[1].id;
        let delete_durable_id = requests[2].id;
        let clear_app_id = requests[3].id;
        let clear_apps_id = requests[4].id;
        let refresh_id = requests[5].id;
        app.update_window(window, |_, window, cx| {
            settings.update(cx, |settings, cx| {
                let note = settings
                    .memory_note_input
                    .clone()
                    .expect("memory note input");
                // 1. Rejection preserves the user's manual note draft.
                settings.on_event(
                    "rpc_error",
                    &json!({"request_id": add_id, "message": "memory note rejected"}),
                    window,
                    cx,
                );
                assert_eq!(note.read(cx).value().as_ref(), "常用 Rust 与 GPUI");
                assert!(settings.pending_memory_note_draft.is_none());

                // 2. Resubmitting and receiving success clears the draft and updates snapshot.
                settings.submit_memory_note(window, cx);
                let retry_req = std::iter::from_fn(|| events.try_recv().ok())
                    .find_map(|event| match event {
                        UiEvent::Request(request)
                            if request.method == "add_semantic_memory_note" =>
                        {
                            Some(request)
                        }
                        _ => None,
                    })
                    .expect("retry add_semantic_memory_note request");
                assert_eq!(note.read(cx).value().as_ref(), "常用 Rust 与 GPUI");
                let after_add = json!({
                    "schema_version": 2,
                    "view_rev": 3,
                    "enabled": true,
                    "digesting": false,
                    "apps": [],
                    "long_term": [{"id": "l2", "kind": "user_note", "text": "常用 Rust 与 GPUI", "manual": true, "source_apps": []}]
                });
                settings.on_event(
                    "rpc_response",
                    &json!({
                        "request_id": retry_req.id,
                        "method": "add_semantic_memory_note",
                        "result": {"ok": true, "semantic_memory": after_add}
                    }),
                    window,
                    cx,
                );
                assert!(note.read(cx).value().is_empty());
                assert_eq!(settings.snapshot["semantic_memory"], after_add);

                // 3. Newer edits typed while awaiting RPC are never clobbered on success.
                note.update(cx, |input, cx| input.set_value("第一条备注", window, cx));
                settings.submit_memory_note(window, cx);
                let edit_req = std::iter::from_fn(|| events.try_recv().ok())
                    .find_map(|event| match event {
                        UiEvent::Request(request)
                            if request.method == "add_semantic_memory_note" =>
                        {
                            Some(request)
                        }
                        _ => None,
                    })
                    .expect("second add_semantic_memory_note request");
                note.update(cx, |input, cx| {
                    input.set_value("用户正在输入的新内容", window, cx)
                });
                settings.on_event(
                    "rpc_response",
                    &json!({
                        "request_id": edit_req.id,
                        "method": "add_semantic_memory_note",
                        "result": {"ok": true, "semantic_memory": after_add}
                    }),
                    window,
                    cx,
                );
                assert_eq!(note.read(cx).value().as_ref(), "用户正在输入的新内容");

                // 4. Stale RPC responses cannot roll back a newer view_rev.
                settings.on_event(
                    "rpc_response",
                    &json!({
                        "request_id": delete_focus_id,
                        "method": "delete_semantic_memory_item",
                        "result": {"ok": true, "deleted": true, "semantic_memory": stale_payload}
                    }),
                    window,
                    cx,
                );
                assert_eq!(settings.snapshot["semantic_memory"], after_add);

                // 5. Monotonic delete / clear / refresh RPC responses keep snapshot["semantic_memory"] current.
                let after_delete = json!({
                    "schema_version": 2,
                    "view_rev": 4,
                    "enabled": true,
                    "digesting": false,
                    "apps": [],
                    "long_term": []
                });
                settings.on_event(
                    "rpc_response",
                    &json!({
                        "request_id": delete_durable_id,
                        "method": "delete_semantic_memory_item",
                        "result": {"ok": true, "deleted": true, "semantic_memory": after_delete}
                    }),
                    window,
                    cx,
                );
                assert_eq!(settings.snapshot["semantic_memory"], after_delete);

                let after_clear_app = json!({
                    "schema_version": 2,
                    "view_rev": 5,
                    "enabled": true,
                    "digesting": false,
                    "apps": [],
                    "long_term": [],
                    "pending_count": 0
                });
                settings.on_event(
                    "rpc_response",
                    &json!({
                        "request_id": clear_app_id,
                        "method": "clear_semantic_memory",
                        "result": {"ok": true, "scope": "app", "semantic_memory": after_clear_app}
                    }),
                    window,
                    cx,
                );
                assert_eq!(settings.snapshot["semantic_memory"], after_clear_app);

                let after_clear_apps = json!({
                    "schema_version": 2,
                    "view_rev": 6,
                    "enabled": true,
                    "digesting": false,
                    "apps": [],
                    "long_term": [],
                    "pending_count": 0
                });
                settings.on_event(
                    "rpc_response",
                    &json!({
                        "request_id": clear_apps_id,
                        "method": "clear_semantic_memory",
                        "result": {"ok": true, "scope": "apps", "semantic_memory": after_clear_apps}
                    }),
                    window,
                    cx,
                );
                assert_eq!(settings.snapshot["semantic_memory"], after_clear_apps);

                let after_refresh = json!({
                    "schema_version": 2,
                    "view_rev": 7,
                    "enabled": true,
                    "digesting": true,
                    "apps": [],
                    "long_term": [],
                    "pending_count": 0
                });
                settings.on_event(
                    "rpc_response",
                    &json!({
                        "request_id": refresh_id,
                        "method": "refresh_semantic_memory",
                        "result": after_refresh
                    }),
                    window,
                    cx,
                );
                assert_eq!(settings.snapshot["semantic_memory"], after_refresh);
            });
        })?;
        app.update_window(window, |_, window, _| window.remove_window())?;
        drop(settings);
        app.run_until_parked();
        Ok(())
    }

    #[test]
    fn icloud_sync_snapshot_default_events_and_actions() -> anyhow::Result<()> {
        let mut snap = json!({"config": {}});
        super::normalize_snapshot(&mut snap);
        assert_eq!(snap["icloud_sync"]["enabled"], json!(false));
        assert_eq!(snap["icloud_sync"]["available"], json!(true));
        assert_eq!(snap["icloud_sync"]["status"], json!("disabled"));
        assert_eq!(snap["icloud_sync"]["device_count"], json!(0));
        assert_eq!(snap["icloud_sync"]["pending_downloads"], json!(0));
        assert!(snap["icloud_sync"]["last_synced_at"].is_null());
        assert!(snap["icloud_sync"]["last_error"].is_null());

        let data = tempfile::tempdir()?;
        let (_driver, sink, ui) = BackendDriver::start(Options::new(data.path().into()))?;
        let events = ui.events;
        let mut app = HeadlessAppContext::new(Arc::new(NoopTextSystem::new()));
        app.update(gpui_kit::init);
        app.update(theme::install)?;
        let (window, settings) = app.update(|cx| {
            super::open(
                json!({
                    "version": "0.9.6",
                    "config_revision": 1,
                    "initial_tab": "general",
                    "config": {
                        "ui": {"onboarding_completed": true, "language": "zh"},
                        "icloud_sync": {"enabled": true}
                    }
                }),
                sink,
                cx,
            )
        })?;
        app.update_window(window, |_, window, cx| {
            settings.update(cx, |settings, cx| {
                settings.switch_tab(super::Tab::General, window, cx);
                assert_eq!(settings.snapshot["icloud_sync"]["status"], "disabled");

                let synced = json!({
                    "enabled": true,
                    "available": true,
                    "status": "synced",
                    "device_count": 2,
                    "last_synced_at": 1_760_000_000.0,
                    "pending_downloads": 0,
                    "last_error": null
                });
                settings.on_event("icloud_sync_changed", &synced, window, cx);
                assert_eq!(settings.snapshot["icloud_sync"], synced);

                let sync_req_id = settings.action("syncIcloudNow", json!({}), cx);
                let files_req_id = settings.action("openFilesAndFoldersSettings", json!({}), cx);
                assert_ne!(sync_req_id, 0);
                assert_ne!(files_req_id, 0);

                let requests: Vec<(u64, String, serde_json::Value)> =
                    std::iter::from_fn(|| events.try_recv().ok())
                        .filter_map(|event| match event {
                            UiEvent::Request(req) => Some((req.id, req.method, req.params)),
                            _ => None,
                        })
                        .collect();
                assert!(
                    requests.iter().any(|(id, method, _)| {
                        *id == sync_req_id && method == "sync_icloud_now"
                    })
                );
                assert!(requests.iter().any(|(id, method, _)| {
                    *id == files_req_id && method == "open_files_and_folders_settings"
                }));

                let syncing_view = json!({
                    "enabled": true,
                    "available": true,
                    "status": "syncing",
                    "device_count": 2,
                    "last_synced_at": 1_760_000_000.0,
                    "pending_downloads": 0,
                    "last_error": null
                });
                settings.on_event(
                    "rpc_response",
                    &json!({
                        "request_id": sync_req_id,
                        "method": "sync_icloud_now",
                        "result": {"started": true, "status": syncing_view}
                    }),
                    window,
                    cx,
                );
                assert_eq!(settings.snapshot["icloud_sync"], syncing_view);
            });
        })?;
        app.update_window(window, |_, window, _| window.remove_window())?;
        drop(settings);
        app.run_until_parked();
        Ok(())
    }
}
