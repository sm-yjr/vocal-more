// SPDX-License-Identifier: GPL-3.0-only
//! Main-thread presentation and platform policy. Business state stays in the
//! backend; stale screen frames and paste work never cross session boundaries.
#[cfg(any(test, feature = "ui-test"))]
use crate::bridge::ControlEvent;
#[cfg(feature = "ui-test")]
use crate::bridge::UiReceivers;
use crate::{
    bridge::{
        BackendDriver, CommandSink, ControlIntent, DriverExit, Request, ShutdownFailures, UiEvent,
        UiInput, config_revision, durable_request, preserve_snapshot_config,
    },
    capsule::Capsule,
    delivery::{Delivery, FinalPasteFence, PasteLane, TargetBinding, ordered_pending_pastes},
    options::DesktopOptions,
    platform::{
        self, Platform,
        screen::{CapturedFrame, ScreenFingerprint, ScreenSource},
    },
    settings::{self, Settings},
    theme::{self, UiPreferences},
};
use anyhow::{Context as _, Result};
#[cfg(test)]
use base64::{Engine as _, engine::general_purpose::STANDARD};
use gpui_kit::{
    ActivityGuard, AnyWindowHandle, App, AppContext, Context, Entity, Global, MenuItem, WeakEntity,
    WindowId,
};
use objc2::MainThreadMarker;
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
use vocal_more_core::diagnostics::{self, Stage};

gpui_kit::actions!(
    vocal_more,
    [OpenSettingsFromDock, ExportDiagnosticsFromDock]
);

struct ReopenHost(WeakEntity<DesktopHost>);
impl Global for ReopenHost {}

struct QuitTrace(Instant);

impl QuitTrace {
    fn start() -> Self {
        let started_at = Instant::now();
        diagnostics::record(Stage::QuitStart, Duration::ZERO);
        Self(started_at)
    }

    fn complete(self) {
        diagnostics::record(Stage::QuitComplete, self.0.elapsed());
    }
}

fn dispatch_ui_pair(
    audio_level: Option<UiEvent>,
    next: UiEvent,
    mut dispatch: impl FnMut(UiEvent, bool),
) {
    // The second event is already out of the channel. Quit may drain the
    // channel only once both events have been handled.
    if let Some(audio_level) = audio_level {
        dispatch(audio_level, false);
    }
    dispatch(next, true);
}

#[derive(Clone, Copy)]
struct ProvisionalStart {
    request_id: u64,
    epoch: u64,
    admitted_at: Instant,
    previous_generation: u64,
}

impl ProvisionalStart {
    fn for_request(request: &Request, snapshot: &Value, commands: &CommandSink) -> Option<Self> {
        (snapshot["state"] == "idle"
            && matches!(
                request.method.as_str(),
                "hotkey_pressed" | "toggle_recording"
            )
            && commands.can_start_in_epoch(request.epoch))
        .then_some(Self {
            request_id: request.id,
            epoch: request.epoch,
            admitted_at: request.admitted_at,
            previous_generation: session_generation(snapshot).max(commands.generation()),
        })
    }

    fn cancelled_by(self, epoch: u64) -> bool {
        self.epoch <= epoch
    }

    fn matches_response(self, response: &Value) -> bool {
        matches!(
            response["method"].as_str(),
            Some("hotkey_pressed" | "toggle_recording")
        ) && response["request_id"].as_u64() == Some(self.request_id)
            && response["_ui_epoch"].as_u64() == Some(self.epoch)
    }

    fn ended_by(self, response: &Value, failed: bool) -> bool {
        self.matches_response(response)
            && (failed
                || response["result"]["ignored"] == true
                || response["result"]["generation"].as_u64().is_none())
    }

    fn resolved_by(self, session: &Value) -> bool {
        session["_ui_epoch"].as_u64() == Some(self.epoch)
            && (session["state"] != "idle"
                || session_generation(session) > self.previous_generation)
    }
}

fn take_provisional_start(provisional: &mut Option<ProvisionalStart>, request_id: u64) -> bool {
    provisional
        .take_if(|start| start.request_id == request_id)
        .is_some()
}

fn dictation_activity_needed(state: &Value, provisional: &Option<ProvisionalStart>) -> bool {
    provisional.is_some() || state != "idle"
}

fn sync_activity(
    activity: &mut Option<ActivityGuard>,
    active: bool,
    acquire: impl FnOnce() -> ActivityGuard,
) {
    if active {
        activity.get_or_insert_with(acquire);
    } else {
        activity.take();
    }
}

const CLOSED_SESSION_TARGET_LEASE: Duration = Duration::from_secs(2);

struct SessionPasteTarget {
    request: u64,
    epoch: u64,
    previous_generation: u64,
    generation: Option<u64>,
    target: platform::PasteTarget,
    expires: Option<Instant>,
}

impl SessionPasteTarget {
    fn bind(&mut self, epoch: u64, generation: u64) {
        if self.epoch == epoch && generation > self.previous_generation && self.generation.is_none()
        {
            self.generation = Some(generation);
        }
    }

    fn close_at(&mut self, now: Instant) {
        self.expires
            .get_or_insert_with(|| now + CLOSED_SESSION_TARGET_LEASE);
    }

    fn is_live_at(&self, now: Instant) -> bool {
        self.expires.is_none_or(|deadline| now < deadline)
    }
}

struct PasteWork {
    data: Value,
    epoch: u64,
    bound_identity: Option<platform::AxIdentity>,
    observe_identity: Option<platform::AxIdentity>,
}

fn select_post_paste_identity<T: Clone>(
    observe_correction: bool,
    pasted: bool,
    bound: Option<&T>,
    actual: Option<&T>,
    same: impl Fn(&T, &T) -> bool,
) -> Option<T> {
    if !observe_correction || !pasted {
        return None;
    }
    match (bound, actual) {
        (Some(expected), Some(live)) if same(expected, live) => Some(live.clone()),
        _ => None,
    }
}
enum Pending {
    Claim(Delivery),
    Prepare(Delivery),
    SnapshotForSettings(String, bool),
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ContextCaptureMode {
    Full,
    PrivacyOnly,
}

fn context_capture_mode(snapshot: &Value) -> Option<ContextCaptureMode> {
    let config = &snapshot["config"];
    if config["cursor_context_enabled"] == true {
        Some(ContextCaptureMode::Full)
    } else if config["semantic_memory"]["enabled"] == true
        || config["screen_context_enabled"] == true
    {
        Some(ContextCaptureMode::PrivacyOnly)
    } else {
        None
    }
}

fn privacy_only_snapshot(snapshot: &Value) -> Value {
    let mut out = json!({
        "app_bundle_id": snapshot["app_bundle_id"].as_str().unwrap_or(""),
        "is_secure": snapshot["is_secure"] == true,
        "excluded": snapshot["excluded"] == true,
    });
    if let Some(app_name) = snapshot["app_name"].as_str().filter(|s| !s.is_empty()) {
        out["app_name"] = json!(app_name);
    }
    out
}

struct CursorContextSession {
    request: u64,
    epoch: u64,
    mode: ContextCaptureMode,
    generation: Option<u64>,
    snapshot: Option<Value>,
    awaiting_followup: bool,
}
impl CursorContextSession {
    fn reserve(
        slot: &mut Option<Self>,
        request: &mut Request,
        commands: &CommandSink,
        mode: ContextCaptureMode,
    ) -> bool {
        if !commands.can_start_in_epoch(request.epoch)
            || slot.as_ref().is_some_and(|ctx| ctx.epoch == request.epoch)
        {
            return false;
        }
        if mode == ContextCaptureMode::Full {
            request.params["await_cursor_context"] = json!(true);
        }
        *slot = Some(Self {
            request: request.id,
            epoch: request.epoch,
            mode,
            generation: None,
            snapshot: None,
            awaiting_followup: false,
        });
        true
    }
    fn complete_start(slot: &mut Option<Self>, id: u64, generation: Option<u64>) {
        if let Some(ctx) = slot.as_mut().filter(|ctx| ctx.request == id) {
            if generation.is_some() {
                ctx.generation = generation;
            } else {
                *slot = None;
            }
        }
    }
    fn capture(slot: &mut Option<Self>, params: &Value, paste_epoch: u64) -> bool {
        let Some(ctx) = slot.as_mut() else {
            return false;
        };
        if !ctx.matches(&params["request_id"]) || ctx.epoch != paste_epoch {
            return false;
        }
        let snapshot = &params["snapshot"];
        let keep_for_followup = ctx.mode == ContextCaptureMode::Full
            && params["has_followup"] == true
            && snapshot.is_object()
            && snapshot["is_secure"] != true
            && snapshot["excluded"] != true;
        ctx.awaiting_followup = keep_for_followup;
        ctx.snapshot = Some(if snapshot.is_object() {
            match ctx.mode {
                ContextCaptureMode::Full => snapshot.clone(),
                ContextCaptureMode::PrivacyOnly => privacy_only_snapshot(snapshot),
            }
        } else {
            Value::Null
        });
        true
    }
    fn fail_capture(slot: &mut Option<Self>, request: u64, epoch: u64) {
        if let Some(ctx) = slot.as_mut()
            && ctx.request == request
            && ctx.epoch == epoch
        {
            ctx.awaiting_followup = false;
            ctx.snapshot = Some(Value::Null);
        }
    }
    fn take_if_ready(slot: &mut Option<Self>, paste_epoch: u64) -> Option<(u64, Value)> {
        let ctx = slot.as_mut()?;
        if ctx.epoch != paste_epoch {
            *slot = None;
            return None;
        }
        let mode = ctx.mode;
        let keep_for_followup = ctx.awaiting_followup;
        let ready = ctx.take_ready()?;
        if !keep_for_followup {
            *slot = None;
        }
        if mode == ContextCaptureMode::PrivacyOnly && ready.1.is_null() {
            return None;
        }
        Some(ready)
    }
    fn matches(&self, request_id: &Value) -> bool {
        request_id["request"].as_u64() == Some(self.request)
            && request_id["epoch"].as_u64() == Some(self.epoch)
    }
    fn take_ready(&mut self) -> Option<(u64, Value)> {
        let generation = self.generation?;
        self.snapshot.take().map(|snapshot| (generation, snapshot))
    }
}
struct ScreenSession {
    request: u64,
    epoch: u64,
    generation: Option<u64>,
    pending_frame: Option<(CapturedFrame, ScreenSource)>,
    dedup: ScreenDedup,
    started: Instant,
    last_capture: Instant,
}
impl ScreenSession {
    fn reserve(slot: &mut Option<Self>, request: &mut Request, commands: &CommandSink) -> bool {
        if !commands.can_start_in_epoch(request.epoch)
            || slot
                .as_ref()
                .is_some_and(|screen| screen.epoch == request.epoch)
        {
            return false;
        }
        let now = Instant::now();
        request.params["screen_context"] = json!(true);
        *slot = Some(Self {
            request: request.id,
            epoch: request.epoch,
            generation: None,
            pending_frame: None,
            dedup: ScreenDedup::default(),
            started: now,
            last_capture: now,
        });
        true
    }

    fn complete_start(slot: &mut Option<Self>, id: u64, generation: Option<u64>) -> bool {
        let Some(screen) = slot.as_mut().filter(|screen| screen.request == id) else {
            return false;
        };
        let Some(generation) = generation else {
            *slot = None;
            return false;
        };
        screen.generation = Some(generation);
        screen.started = Instant::now();
        true
    }

    fn capture_deadline(&self, state: &str, now: Instant) -> Option<Instant> {
        (self.generation.is_some()
            && now.duration_since(self.started) < Duration::from_secs(230)
            && matches!(state, "starting" | "recording"))
        .then(|| self.last_capture + Duration::from_secs(2))
    }
    fn matches_frame(&self, job: &ScreenJob) -> bool {
        job.request == self.request
            && job.epoch == self.epoch
            && (job.initial || job.generation == self.generation)
    }
    fn take_pending_frame(&mut self) -> Option<(u64, (CapturedFrame, ScreenSource))> {
        let generation = self.generation?;
        self.pending_frame.take().map(|frame| (generation, frame))
    }
}

#[derive(Default)]
struct ScreenDedup(Option<ScreenFingerprint>);

impl ScreenDedup {
    fn confirm(&mut self, fingerprint: Option<ScreenFingerprint>, accepted: bool) {
        if accepted {
            self.0 = fingerprint;
        }
    }
}

struct ScreenFlight {
    request: u64,
    serial: u64,
    submitted: Instant,
}

#[derive(Debug)]
struct ScreenJob {
    serial: u64,
    request: u64,
    epoch: u64,
    generation: Option<u64>,
    initial: bool,
    previous: Option<ScreenFingerprint>,
    excluded_bundle_ids: Vec<String>,
}

#[derive(Debug)]
struct ScreenReply {
    job: ScreenJob,
    frame: Result<Option<(CapturedFrame, ScreenSource)>>,
}

fn screen_reply_slot() -> (
    async_channel::Sender<ScreenReply>,
    async_channel::Receiver<ScreenReply>,
) {
    async_channel::bounded(1)
}

struct ScreenReceipt {
    id: u64,
    request: u64,
    epoch: u64,
    fingerprint: Option<ScreenFingerprint>,
}

struct ScreenWorker {
    jobs: async_channel::Sender<ScreenJob>,
    replies: async_channel::Receiver<ScreenReply>,
}

impl ScreenWorker {
    fn new(wake: async_channel::Sender<()>) -> Result<Self> {
        let (jobs, receiver) = async_channel::bounded::<ScreenJob>(1);
        let (latest, replies) = screen_reply_slot();
        std::thread::Builder::new()
            .name("vocal-more-screen-context".into())
            .spawn(move || {
                while let Ok(job) = receiver.recv_blocking() {
                    if receiver.is_closed() {
                        break;
                    }
                    let frame = platform::screen::capture_context_frame(
                        false,
                        job.previous.as_ref(),
                        &job.excluded_bundle_ids,
                    );
                    if latest.force_send(ScreenReply { job, frame }).is_err() {
                        break;
                    }
                    let _ = wake.try_send(());
                }
            })
            .context("could not start the screen context worker")?;
        Ok(Self { jobs, replies })
    }
}

impl Drop for ScreenWorker {
    fn drop(&mut self) {
        self.jobs.close();
        self.replies.close();
        // Discard queued work without waiting for a native callback.
        let _ = self.replies.try_recv();
    }
}

#[derive(Default)]
pub(crate) struct CaptureRequests {
    last_unscoped_end: u64,
}

impl CaptureRequests {
    pub(crate) fn end(&mut self, request: &Request) -> Option<u64> {
        let lease_id = request.params["lease_id"].as_u64().filter(|id| *id != 0);
        if lease_id.is_none() {
            // A priority end can overtake an earlier bulk begin.
            self.last_unscoped_end = self.last_unscoped_end.max(request.id);
        }
        lease_id
    }

    pub(crate) fn allows_begin(&self, request_id: u64) -> bool {
        request_id > self.last_unscoped_end
    }
}

pub struct DesktopHost {
    driver: BackendDriver,
    events: async_channel::Receiver<UiEvent>,
    commands: CommandSink,
    capsule: Option<Capsule>,
    platform: Option<Platform>,
    dock_menu_english: Option<bool>,
    applied_ui_preferences: Option<UiPreferences>,
    termination: platform::TerminationGate,
    settings: Option<(AnyWindowHandle, Entity<Settings>)>,
    sandbox_focused: Arc<AtomicBool>,
    snapshot: Value,
    learning_snapshot_revision: u64,
    no_hotkeys: bool,
    show_settings_on_start: bool,
    pending: HashMap<u64, Pending>,
    capture_requests: CaptureRequests,
    pastes: HashMap<String, PasteWork>,
    deliveries: PasteLane,
    final_paste: FinalPasteFence,
    session_paste_target: Option<SessionPasteTarget>,
    legacy_stream_generation: Option<u64>,
    final_paste_requested: Option<u64>,
    native_delivery: Option<Delivery>,
    activity: Option<ActivityGuard>,
    provisional_start: Option<ProvisionalStart>,
    capsule_show_since: Option<Instant>,
    last_text: String,
    prompt_hint: String,
    cursor_context: Option<CursorContextSession>,
    screen: Option<ScreenSession>,
    screen_worker: Option<ScreenWorker>,
    screen_serial: u64,
    screen_inflight: Option<ScreenFlight>,
    screen_receipt: Option<ScreenReceipt>,
    wake: async_channel::Sender<()>,
    closing: bool,
    shutdown_failed_requests: usize,
    driver_exit_reported: bool,
    #[cfg(feature = "ui-test")]
    fixture_quit_complete: Option<Box<dyn FnOnce()>>,
}

impl DesktopHost {
    fn new(
        driver: BackendDriver,
        commands: CommandSink,
        events: async_channel::Receiver<UiEvent>,
        wake: async_channel::Sender<()>,
        no_hotkeys: bool,
        show_settings: bool,
    ) -> Result<Self> {
        let termination = platform::TerminationGate::install(
            MainThreadMarker::new().context("desktop must run on the macOS main thread")?,
            commands.clone(),
        )?;
        Ok(Self {
            driver,
            events,
            commands,
            capsule: None,
            platform: None,
            dock_menu_english: None,
            applied_ui_preferences: None,
            termination,
            settings: None,
            sandbox_focused: Arc::new(AtomicBool::new(false)),
            snapshot: json!({}),
            learning_snapshot_revision: 0,
            no_hotkeys,
            show_settings_on_start: show_settings,
            pending: HashMap::new(),
            capture_requests: CaptureRequests::default(),
            pastes: HashMap::new(),
            deliveries: PasteLane::default(),
            final_paste: FinalPasteFence::default(),
            session_paste_target: None,
            legacy_stream_generation: None,
            final_paste_requested: None,
            native_delivery: None,
            activity: None,
            provisional_start: None,
            capsule_show_since: None,
            last_text: String::new(),
            prompt_hint: String::new(),
            cursor_context: None,
            screen: None,
            screen_worker: None,
            screen_serial: 0,
            screen_inflight: None,
            screen_receipt: None,
            wake,
            closing: false,
            shutdown_failed_requests: 0,
            driver_exit_reported: false,
            #[cfg(feature = "ui-test")]
            fixture_quit_complete: None,
        })
    }

    pub fn start(options: DesktopOptions, cx: &mut App) -> Result<Entity<Self>> {
        let DesktopOptions {
            backend,
            no_hotkeys,
            show_settings,
            quit_after_ms,
            capsule_fixtures: _,
        } = options;
        let (driver, commands, ui) = BackendDriver::start_desktop(backend)?;
        let (wake, wake_rx) = async_channel::bounded(1);
        let this = Self::new(
            driver,
            commands,
            ui.events.clone(),
            wake,
            no_hotkeys,
            show_settings,
        )?;
        let host = cx.new(|cx: &mut Context<Self>| {
            let drain_commands = this.commands.clone();
            cx.spawn(async move |host, cx| {
                let mut audio_level = None;
                'drain: loop {
                    for _ in 0..128 {
                        for (_, request) in drain_commands.take_control_fallback() {
                            if host.update(cx, |host, cx| host.control(request, cx)).is_err() {
                                break 'drain;
                            }
                        }
                        if ui.events.is_empty()
                            && let Some(event) = audio_level.take()
                            && host.update(cx, |host, cx| host.event(event, true, cx)).is_err()
                        {
                            break 'drain;
                        }

                        match ui.next().await {
                            Ok(UiInput::Control(request)) => {
                                if host.update(cx, |host, cx| host.control(request, cx)).is_err() {
                                    break 'drain;
                                }
                            }
                            Ok(UiInput::Bulk(event)) => {
                                if matches!(&event, UiEvent::Backend { method, .. } if method == "audio_level") {
                                    audio_level = Some(event);
                                } else if host.update(cx, |host, cx| {
                                    dispatch_ui_pair(audio_level.take(), event, |event, poll| {
                                        host.event(event, poll, cx);
                                    });
                                }).is_err() {
                                    break 'drain;
                                }
                            }
                            Err(_) => break 'drain,
                        }
                    }
                    if let Some(event) = audio_level.take()
                        && host.update(cx, |host, cx| host.event(event, true, cx)).is_err()
                    {
                        break;
                    }
                    futures_lite::future::yield_now().await;
                }
            })
            .detach();
            cx.spawn(async move |host, cx| {
                loop {
                    let duration = match host.update(cx, |host, _| host.tick_interval()) {
                        Ok(value) => value,
                        Err(_) => break,
                    };
                    let timer = cx.background_executor().timer(duration);
                    futures_lite::future::or(
                        async {
                            timer.await;
                        },
                        async {
                            let _ = wake_rx.recv().await;
                        },
                    )
                    .await;
                    if host.update(cx, |host, cx| host.tick(cx)).is_err() {
                        break;
                    }
                }
            })
            .detach();
            this
        });
        cx.set_global(ReopenHost(host.downgrade()));
        cx.on_action(|_: &OpenSettingsFromDock, cx| Self::reopen_settings(cx));
        cx.on_action(|_: &ExportDiagnosticsFromDock, cx| {
            let Some(host) = cx
                .try_global::<ReopenHost>()
                .and_then(|global| global.0.upgrade())
            else {
                return;
            };
            host.update(cx, |host, _| {
                if let Some(platform) = &mut host.platform {
                    platform.begin_export_diagnostics();
                }
            });
        });
        let quit_host = host.clone();
        cx.on_app_quit(move |cx| {
            let finished = quit_host.update(cx, |host, cx| {
                if let Some(platform) = &mut host.platform {
                    platform.flush_clipboard_restore();
                }
                host.close(cx);
                host.driver.exit_watcher()
            });
            let bg = cx.background_executor().clone();
            async move {
                let deadline = Instant::now() + Duration::from_millis(180);
                while !finished() && Instant::now() < deadline {
                    bg.timer(Duration::from_millis(10)).await;
                }
            }
        })
        .detach();
        let closed_host = host.clone();
        cx.on_window_closed(move |cx, id| {
            closed_host.update(cx, |host, cx| host.window_closed(id, cx));
        })
        .detach();
        if let Some(milliseconds) = quit_after_ms {
            let timed_host = host.clone();
            cx.spawn(async move |cx| {
                cx.background_executor()
                    .timer(Duration::from_millis(milliseconds))
                    .await;
                timed_host.update(cx, |host, cx| host.begin_quit(cx));
            })
            .detach();
        }
        Ok(host)
    }

    pub fn reopen_settings(cx: &mut App) {
        if let Some(host) = cx
            .try_global::<ReopenHost>()
            .and_then(|host| host.0.upgrade())
        {
            host.update(cx, |host, cx| {
                if host.closing {
                    return;
                }
                if host.snapshot["config"].is_object() {
                    host.open_settings("", false, cx);
                    host.send("snapshot", json!({}), None);
                } else {
                    host.show_settings_on_start = true;
                }
            });
        }
    }
    fn event(&mut self, event: UiEvent, poll_admission: bool, cx: &mut Context<Self>) {
        if self.closing {
            self.retain_shutdown_error(&event);
            return;
        }
        match event {
            UiEvent::Request(request) => self.request(request, false, cx),
            UiEvent::Backend {
                method,
                params,
                queued_at,
            } => {
                if matches!(
                    method.as_str(),
                    "state_changed" | "partial_result" | "final_result" | "paste_requested"
                ) {
                    vocal_more_core::diagnostics::record(
                        vocal_more_core::diagnostics::Stage::BackendToMain,
                        queued_at.elapsed(),
                    );
                }
                self.backend_event(&method, params, cx)
            }
        }
        if poll_admission {
            self.poll_admission(cx);
        }
    }
    fn control(&mut self, request: Request, cx: &mut Context<Self>) {
        if !self.closing && self.commands.take_quit_request() {
            self.begin_quit(cx);
        }
        if self.closing {
            return;
        }
        vocal_more_core::diagnostics::record(
            vocal_more_core::diagnostics::Stage::ControlQueueWait,
            request.admitted_at.elapsed(),
        );
        self.request(request, true, cx);
        self.poll_admission(cx);
    }
    fn poll_admission(&mut self, cx: &mut Context<Self>) {
        if self.closing {
            return;
        }
        if self.commands.take_quit_request() {
            self.begin_quit(cx);
            return;
        }
        self.check_driver_exit(cx);
        if let Some(error) = self.commands.take_overflow() {
            self.backend_event("rpc_error", error, cx);
        }
    }
    fn send(&mut self, method: &str, params: Value, pending: Option<Pending>) -> u64 {
        match self.commands.request_checked(method, params) {
            Ok(id) => {
                if let Some(pending) = pending {
                    self.pending.insert(id, pending);
                }
                id
            }
            Err(error) => {
                if let Some(Pending::Claim(delivery) | Pending::Prepare(delivery)) = pending {
                    self.pastes.remove(&delivery.token);
                    self.complete_delivery(&delivery);
                }
                self.notify(&error.to_string());
                0
            }
        }
    }
    fn request(&mut self, mut request: Request, priority: bool, cx: &mut Context<Self>) {
        if request.method == "cancel" {
            let _ = self.wake.try_send(());
        }
        let provisional_start = if matches!(
            request.method.as_str(),
            "hotkey_pressed" | "hotkey_released" | "hotkey_reconcile_released" | "toggle_recording"
        ) {
            vocal_more_core::diagnostics::record(
                vocal_more_core::diagnostics::Stage::HotkeyToMain,
                request.admitted_at.elapsed(),
            );
            if self.provisional_start.is_none() {
                ProvisionalStart::for_request(&request, &self.snapshot, &self.commands)
            } else {
                None
            }
        } else {
            None
        };
        if request.method == "platform_event" {
            let method = request.params["method"].as_str().unwrap_or("").to_owned();
            self.backend_event(&method, request.params["params"].take(), cx);
            return;
        }
        if matches!(request.method.as_str(), "platform_quit" | "quit") {
            self.begin_quit(cx);
            return;
        }
        if matches!(
            request.method.as_str(),
            "platform_show_settings" | "show_settings"
        ) {
            let tab = request.params["tab"].as_str().unwrap_or("").to_owned();
            let open_calibration = request.params["open_calibration"] == true;
            let (open_now, refresh) = settings_open_plan(&self.snapshot, &tab, open_calibration);
            if open_now {
                self.open_settings(&tab, open_calibration, cx);
            }
            for (method, pending) in refresh {
                self.send(method, json!({}), pending);
            }
            return;
        }
        if request.method == "platform_apply_audio_preset" {
            let audio_busy = self.snapshot["state"] != "idle"
                || self.snapshot["audio_input_status"]["phase"]
                    .as_str()
                    .is_some_and(|phase| ["starting", "active", "stopping"].contains(&phase));
            if audio_busy {
                return;
            }
        }
        if request.method == "platform_copy_last" {
            if let Some(platform) = &self.platform
                && let Err(error) = platform.copy_text(&self.last_text)
            {
                eprintln!("Vocal More: copy last transcript failed: {error}");
                self.notify(&error.to_string());
                let title = if language(&self.snapshot) == "zh" {
                    "复制失败，请重试"
                } else {
                    "Copy failed — try again"
                };
                self.show_transcript_notice(title);
            }
            return;
        }
        if request.method == "end_hotkey_capture" {
            let lease_id = self.capture_requests.end(&request);
            if let Some(platform) = &mut self.platform {
                platform.end_hotkey_capture(lease_id);
            }
            let _ = self.wake.try_send(());
            self.backend_event(
                "hotkey_capture_ended",
                json!({"lease_id":lease_id,"request_id":request.id}),
                cx,
            );
            return;
        }
        if request.method == "begin_hotkey_capture" {
            let lease_id = if self.capture_requests.allows_begin(request.id)
                && self.settings.is_some()
            {
                let lease_id = self
                    .platform
                    .as_mut()
                    .and_then(Platform::begin_hotkey_capture);
                if lease_id.is_none() {
                    let message = if language(&self.snapshot) == "zh" {
                        "快捷键监听当前不可用。请检查辅助功能权限后重试。"
                    } else {
                        "Shortcut capture is unavailable. Check Accessibility permission and try again."
                    };
                    self.backend_event(
                        "rpc_error",
                        json!({
                            "request_id":request.id,"_ui_epoch":request.epoch,
                            "method":request.method,"durable":false,"message":message
                        }),
                        cx,
                    );
                    return;
                }
                lease_id
            } else {
                None
            };
            let _ = self.wake.try_send(());
            self.backend_event(
                "rpc_response",
                json!({
                    "request_id":request.id,"_ui_epoch":request.epoch,
                    "method":request.method,"durable":false,"result":{"lease_id":lease_id}
                }),
                cx,
            );
            return;
        }
        let durable = durable_request(&request);
        let action = self
            .platform
            .as_mut()
            .map(|platform| platform.action(&request.method, &request.params));
        match action {
            Some(Ok(true)) => {
                let _ = self.wake.try_send(());
                self.backend_event(
                    "rpc_response",
                    json!({
                        "request_id":request.id,"_ui_epoch":request.epoch,
                        "method":request.method,"durable":durable,"result":{"ok":true}
                    }),
                    cx,
                );
                return;
            }
            Some(Err(error)) => {
                self.backend_event(
                    "rpc_error",
                    json!({
                        "request_id":request.id,"_ui_epoch":request.epoch,
                        "method":request.method,"durable":durable,"message":error.to_string()
                    }),
                    cx,
                );
                return;
            }
            _ => {}
        }
        struct DeferredStartCapture {
            request_id: u64,
            epoch: u64,
            previous_generation: u64,
            need_paste_target: bool,
            cursor_context_mode: Option<ContextCaptureMode>,
            need_screen_capture: bool,
        }
        // Phase 1: Pure in-memory reservation before waking the audio backend.
        // Heavy synchronous macOS calls (AX focus capture, CGWindowList, capsule
        // window presentation) run immediately after dispatch on this same
        // main-thread turn so audio capture starts without waiting on UI/AX IPC.
        let deferred_start = if matches!(
            request.method.as_str(),
            "start" | "hotkey_pressed" | "toggle_recording"
        ) && self.snapshot["state"] == "idle"
            && self.commands.can_start_in_epoch(request.epoch)
        {
            let request_id = request.id;
            let epoch = request.epoch;
            let previous_generation =
                session_generation(&self.snapshot).max(self.commands.generation());
            let need_paste_target = self.session_paste_target.as_ref().is_none_or(|target| {
                target.epoch != epoch || target.previous_generation != previous_generation
            });
            let cursor_context_mode = self
                .platform
                .is_some()
                .then(|| context_capture_mode(&self.snapshot))
                .flatten()
                .filter(|&mode| {
                    CursorContextSession::reserve(
                        &mut self.cursor_context,
                        &mut request,
                        &self.commands,
                        mode,
                    )
                });
            let need_screen_capture = self.reserve_screen_context(&mut request);
            Some(DeferredStartCapture {
                request_id,
                epoch,
                previous_generation,
                need_paste_target,
                cursor_context_mode,
                need_screen_capture,
            })
        } else {
            None
        };
        if request.method == "cancel" && !self.commands.cancel_is_stale(request.epoch) {
            if self
                .cursor_context
                .as_ref()
                .is_some_and(|ctx| ctx.epoch <= request.epoch)
            {
                self.cursor_context = None;
            }
            if self
                .screen
                .as_ref()
                .is_some_and(|screen| screen.epoch <= request.epoch)
            {
                self.screen = None;
            }
            self.clear_paste_work();
            match self.provisional_start {
                Some(start) if start.cancelled_by(request.epoch) => {
                    self.rollback_reversible_capsule(start.request_id, None);
                }
                None => {
                    self.capsule_show_since = None;
                    if let Some(capsule) = &mut self.capsule {
                        capsule.hide();
                    }
                }
                _ => {}
            }
            self.update_activity(cx);
        }
        // Phase 2: Hand off to the backend driver immediately.
        if priority || request.method == "audio_lifecycle" {
            self.driver.send_control(request);
        } else {
            self.driver.send(request);
        }
        // Phase 3: Kick off non-blocking background context/screen workers
        // immediately after backend dispatch so AX/screen capture runs in
        // parallel with synchronous paste-target capture and capsule show
        // instead of waiting behind them inside the 60ms startup window.
        if let Some(prep) = &deferred_start {
            if let Some(mode) = prep.cursor_context_mode
                && self.commands.can_start_in_epoch(prep.epoch)
            {
                let capture_id = match mode {
                    ContextCaptureMode::Full => {
                        json!({"request": prep.request_id, "epoch": prep.epoch})
                    }
                    ContextCaptureMode::PrivacyOnly => {
                        json!({"request": prep.request_id, "epoch": prep.epoch, "privacy_only": true})
                    }
                };
                let failed = self
                    .platform
                    .as_mut()
                    .is_none_or(|platform| platform.capture_context(capture_id).is_err());
                if failed {
                    CursorContextSession::fail_capture(
                        &mut self.cursor_context,
                        prep.request_id,
                        prep.epoch,
                    );
                    self.send_cursor_context();
                }
            }
            if prep.need_screen_capture && self.commands.can_start_in_epoch(prep.epoch) {
                self.capture_screen(true);
            }
        }
        // Complete synchronous paste-target capture (before touching any UI
        // window), then present the reversible starting capsule on this same
        // main-thread turn.
        if let Some(prep) = &deferred_start
            && prep.need_paste_target
            && self.commands.can_start_in_epoch(prep.epoch)
        {
            let target =
                platform::capture_target_with_sandbox(self.sandbox_focused.load(Ordering::Acquire));
            if self.commands.can_start_in_epoch(prep.epoch) {
                self.session_paste_target = Some(SessionPasteTarget {
                    request: prep.request_id,
                    epoch: prep.epoch,
                    previous_generation: prep.previous_generation,
                    generation: None,
                    target,
                    expires: None,
                });
            }
        }
        if let Some(start) = provisional_start
            && self.commands.can_start_in_epoch(start.epoch)
        {
            self.show_reversible_starting_capsule(start);
            // Keep the occluded accessory app responsive through startup and delivery.
            self.update_activity(cx);
        }
    }
    fn prompt_enabled(&self) -> bool {
        self.snapshot["config"]["enable_polish"] == true
            && self.snapshot["config"]["llm"]["polish_mode"] == "prompt"
    }
    fn backend_event(&mut self, method: &str, mut params: Value, cx: &mut Context<Self>) {
        let _ui_span = match method {
            "state_changed" => Some(vocal_more_core::diagnostics::Span::new(
                vocal_more_core::diagnostics::Stage::StateUiUpdate,
            )),
            "partial_result" => Some(vocal_more_core::diagnostics::Span::new(
                vocal_more_core::diagnostics::Stage::PreviewUiUpdate,
            )),
            _ => None,
        };
        match method {
            "initialized" => {
                guard_config_snapshot(&self.snapshot, &mut params);
                guard_learning_snapshot(
                    &mut self.learning_snapshot_revision,
                    &self.snapshot,
                    &mut params,
                );
                self.snapshot = params.clone();
                self.last_text = params["last_result"]["text"].as_str().unwrap_or("").into();
                self.commands.update_session(
                    params["state"].as_str().unwrap_or("idle"),
                    params["generation"].as_u64().unwrap_or(0),
                );
                if let Some(capsule) = &mut self.capsule {
                    capsule.set_language(language(&self.snapshot));
                    capsule.set_placement(&self.snapshot["config"]);
                }
                match Platform::new(
                    MainThreadMarker::new().unwrap(),
                    self.commands.clone(),
                    &params["config"],
                    self.no_hotkeys,
                ) {
                    Ok(mut platform) => {
                        platform.update_excluded_bundles(platform::effective_excluded_bundle_ids(
                            &self.snapshot,
                        ));
                        platform.set_paste_wake(self.wake.clone());
                        platform.set_sandbox_focused(self.sandbox_focused.clone());
                        platform.set_has_result(!self.last_text.is_empty());
                        platform.update_menu(&self.snapshot);
                        let suspended = platform.is_suspended();
                        self.platform = Some(platform);
                        if !suspended {
                            self.commands
                                .send_control(ControlIntent::AudioLifecycle { suspended: false });
                        }
                    }
                    Err(error) => self.notify(&error.to_string()),
                }
                self.apply_ui_preferences(cx);
                let _ = self.wake.try_send(());
                if self.show_settings_on_start {
                    self.open_settings("", false, cx);
                    self.send("snapshot", json!({}), None);
                }
            }
            "rpc_response" => {
                if params["method"] == "snapshot" {
                    self.apply_snapshot(&mut params["result"], cx);
                }
                self.response(&params, cx);
            }
            "rpc_error" => {
                let id = params["request_id"].as_u64().unwrap_or(0);
                self.complete_screen_receipt(id, false);
                self.session_paste_target
                    .take_if(|target| target.request == id && target.generation.is_none());
                if self
                    .provisional_start
                    .is_some_and(|start| start.ended_by(&params, true))
                {
                    self.rollback_reversible_capsule(
                        id,
                        Some(params["message"].as_str().unwrap_or("Operation failed")),
                    );
                    self.update_activity(cx);
                }
                if let Some(Pending::Claim(delivery) | Pending::Prepare(delivery)) =
                    self.pending.remove(&id)
                {
                    self.pastes.remove(&delivery.token);
                    self.complete_delivery(&delivery);
                }
                if self
                    .screen
                    .as_ref()
                    .is_some_and(|screen| screen.request == id)
                {
                    self.screen = None;
                }
                if self
                    .cursor_context
                    .as_ref()
                    .is_some_and(|ctx| ctx.request == id)
                {
                    self.cursor_context = None;
                }
                if !matches!(
                    params["method"].as_str(),
                    Some("append_screen_frame" | "update_session_context")
                ) {
                    self.notify(params["message"].as_str().unwrap_or("Operation failed"));
                }
                if matches!(
                    params["method"].as_str(),
                    Some(
                        "set_config"
                            | "set_asr_model"
                            | "set_device"
                            | "set_active_hotkeys"
                            | "sync_form_state"
                    )
                ) {
                    self.send("snapshot", json!({}), None);
                }
            }
            "state_changed" => {
                if !self.accepts_session_state(&params) {
                    return;
                }
                let new_generation =
                    session_generation(&params) > session_generation(&self.snapshot);
                merge(&mut self.snapshot, &params);
                self.reconcile_session(&params, new_generation, cx);
                self.finish_legacy_stream();
            }
            "gesture_changed" => {
                if params["latched"] == true
                    && current(&self.snapshot, &params)
                    && self.event_epoch(&params)
                {
                    let prompt_enabled = self.prompt_enabled();
                    self.initialize_capsule();
                    if let Some(capsule) = &mut self.capsule {
                        capsule.latch_hands_free(prompt_enabled, &self.prompt_hint);
                    }
                }
            }
            "audio_level" => {
                if current(&self.snapshot, &params)
                    && self.event_epoch(&params)
                    && let Some(capsule) = &mut self.capsule
                {
                    let (level, rms) = audio_level_sample(&params);
                    if capsule.queue_audio_level_with_rms(level, rms) {
                        let _ = self.wake.try_send(());
                    }
                }
            }
            "partial_result" => {
                if current(&self.snapshot, &params)
                    && self.event_epoch(&params)
                    && let Some(capsule) = &mut self.capsule
                    && capsule.queue_streaming_text(params["text"].as_str().unwrap_or(""))
                {
                    let _ = self.wake.try_send(());
                }
            }
            "processing_stage" => {
                if current(&self.snapshot, &params)
                    && self.event_epoch(&params)
                    && let Some(capsule) = &mut self.capsule
                {
                    capsule
                        .set_processing_stage(params["stage"].as_str().unwrap_or("transcribing"));
                }
            }
            "prompt_hint" => {
                if current(&self.snapshot, &params) && self.event_epoch(&params) {
                    self.prompt_hint = params["hint"].as_str().unwrap_or("").into();
                    if let Some(capsule) = &mut self.capsule
                        && capsule.queue_prompt_hint(&self.prompt_hint)
                    {
                        let _ = self.wake.try_send(());
                    }
                }
            }
            "connection_status" => {
                if (params.get("generation").is_none()
                    || (current(&self.snapshot, &params) && self.event_epoch(&params)))
                    && let Some(capsule) = &mut self.capsule
                {
                    capsule.show_connection(&params);
                    let _ = self.wake.try_send(());
                }
            }
            "final_result" => {
                if !(current(&self.snapshot, &params) && self.event_epoch(&params)) {
                    return;
                }
                self.snapshot["last_result"] = params.clone();
                self.last_text = params["text"].as_str().unwrap_or("").into();
                if let Some(platform) = &mut self.platform {
                    platform.set_has_result(!self.last_text.is_empty());
                }
                if params["audio_discontinuity"] == true || params["partial"] == true {
                    let title = if language(&self.snapshot) == "zh" {
                        "麦克风已变更，录音已提前结束"
                    } else {
                        "Microphone changed — recording stopped"
                    };
                    self.show_transcript_notice(title);
                } else if self.snapshot["config"]["auto_paste"] != true
                    && !self.last_text.is_empty()
                    && self.commands.can_paste(
                        params["_ui_epoch"].as_u64().unwrap_or(u64::MAX),
                        params["generation"].as_u64().unwrap_or(0),
                    )
                    && let Some(platform) = &self.platform
                {
                    if platform.paste_is_pending() {
                        self.show_paste_fallback("Previous paste is still reading the clipboard");
                    } else if let Err(error) = platform.copy_text(&self.last_text) {
                        self.show_paste_fallback(&error.to_string());
                    } else {
                        self.notify(if language(&self.snapshot) == "zh" {
                            "转写完成，已复制到剪贴板"
                        } else {
                            "Transcription copied to clipboard"
                        });
                    }
                }
            }
            "result_durable" => {
                if params["durable"] == false {
                    if self.matches_last_result(&params) {
                        self.show_save_failure();
                    } else {
                        self.notify(if language(&self.snapshot) == "zh" {
                            "此前的转写保存失败。"
                        } else {
                            "An earlier transcript could not be saved."
                        });
                    }
                }
            }
            "paste_requested" => {
                self.enqueue_paste(&params);
                self.next_delivery();
            }
            "platform_cursor_context" => self.cursor_context_captured(&params),
            "observation_poll" => {
                if let Some(platform) = &mut self.platform
                    && let Some(id) = params["observation_id"].as_str()
                {
                    let _ = platform.observe_seq(id, params["poll_seq"].as_u64());
                }
            }
            "observation_ended" => {
                if let Some(platform) = &mut self.platform
                    && let Some(id) = params["observation_id"].as_str()
                {
                    let _ = platform.end_observation(id);
                }
            }
            "platform_system_sleep" => {
                self.commands
                    .send_control(ControlIntent::AudioLifecycle { suspended: true });
                if let Some(platform) = &mut self.platform {
                    platform.invalidate_status(false);
                    let _ = self.wake.try_send(());
                }
            }
            "platform_system_wake" => {
                if let Some(platform) = &mut self.platform {
                    platform.system_wake();
                    if !platform.is_suspended() {
                        self.commands
                            .send_control(ControlIntent::AudioLifecycle { suspended: false });
                    }
                    let _ = self.wake.try_send(());
                }
                self.maybe_trigger_icloud_sync_on_activate();
            }
            "platform_error" => self.notify(
                params["message"]
                    .as_str()
                    .unwrap_or("Platform operation failed"),
            ),
            "platform_status_invalidated" => {
                let refresh_permissions = params["refresh_permissions"] == true;
                if let Some(platform) = &mut self.platform {
                    platform.invalidate_status(refresh_permissions);
                    let _ = self.wake.try_send(());
                }
                if refresh_permissions {
                    self.maybe_trigger_icloud_sync_on_activate();
                }
            }
            "config_changed" => {
                if config_revision(&params) < config_revision(&self.snapshot) {
                    return;
                }
                self.snapshot["config"] = params["config"].clone();
                self.snapshot["api_key_set"] = params["api_key_set"].clone();
                self.snapshot["config_revision"] = params["config_revision"].clone();
                if params
                    .get("effective_excluded_bundle_ids")
                    .is_some_and(Value::is_array)
                    && effective_excluded_rev(&params) >= effective_excluded_rev(&self.snapshot)
                {
                    self.snapshot["effective_excluded_bundle_ids"] =
                        params["effective_excluded_bundle_ids"].clone();
                    if params.get("effective_excluded_rev").is_some() {
                        self.snapshot["effective_excluded_rev"] =
                            params["effective_excluded_rev"].clone();
                    }
                }
                if let Some(capsule) = &mut self.capsule {
                    capsule.set_language(language(&self.snapshot));
                    capsule.set_placement(&self.snapshot["config"]);
                }
                if !self.screen_context_eligible() {
                    self.screen = None;
                }
                if let Some(platform) = &mut self.platform {
                    platform.update_config(
                        &self.snapshot["config"],
                        platform::effective_excluded_bundle_ids(&self.snapshot),
                    );
                    platform.update_menu(&self.snapshot);
                    let _ = self.wake.try_send(());
                }
                self.apply_ui_preferences(cx);
            }
            "devices_changed" => {
                if devices_revision(&params) < devices_revision(&self.snapshot) {
                    return;
                }
                for key in DEVICE_FIELDS {
                    self.snapshot[key] = params[key].clone();
                }
                if let Some(platform) = &mut self.platform {
                    platform.update_menu(&self.snapshot);
                }
            }
            "audio_input_status" => {
                self.snapshot["audio_input_status"] = params.clone();
                if let Some(platform) = &mut self.platform {
                    platform.update_menu_status(&self.snapshot);
                }
            }
            "environment_changed" => {
                self.snapshot["environment_checks"] = params.clone();
                if let Some(platform) = &mut self.platform {
                    platform.update_menu_status(&self.snapshot);
                }
            }
            "dictionary_changed" => self.snapshot["dictionary"] = params.clone(),
            "semantic_memory_changed" => self.snapshot["semantic_memory"] = params.clone(),
            "icloud_sync_changed" => self.snapshot["icloud_sync"] = params.clone(),
            "always_on_changed" => {
                self.snapshot["always_on"] = params.clone();
                if let Some(platform) = &mut self.platform {
                    platform.update_menu(&self.snapshot);
                }
                self.update_activity(cx);
            }
            "effective_excluded_changed" => {
                if let Some(ids) = params.get("bundle_ids").filter(|value| value.is_array())
                    && effective_excluded_rev(&params) >= effective_excluded_rev(&self.snapshot)
                {
                    self.snapshot["effective_excluded_bundle_ids"] = ids.clone();
                    if params.get("effective_excluded_rev").is_some() {
                        self.snapshot["effective_excluded_rev"] =
                            params["effective_excluded_rev"].clone();
                    }
                    if let Some(platform) = &mut self.platform {
                        platform.update_excluded_bundles(platform::effective_excluded_bundle_ids(
                            &self.snapshot,
                        ));
                    }
                }
            }
            "smart_context_updated" | "smart_context_cleared" => {
                let incoming_rev = params.get("view_rev").and_then(Value::as_u64);
                let current_rev = self.snapshot["smart_context"]
                    .get("view_rev")
                    .and_then(Value::as_u64);
                if incoming_rev.is_none_or(|rev| current_rev.is_none_or(|cur| rev >= cur)) {
                    self.snapshot["smart_context"] = params.clone();
                }
            }
            "dictionary_learning_changed" => {
                if !accept_learning_revision(&mut self.learning_snapshot_revision, &params) {
                    return;
                }
                self.snapshot["learning_snapshot_revision"] =
                    params["learning_snapshot_revision"].clone();
                self.snapshot["dictionary"] = params["dictionary"].clone();
                self.snapshot["dictionary_learning_records"] = params["records"].clone();
            }
            "dictionary_learning_summary" => {
                let terms = params["terms"]
                    .as_array()
                    .map(|terms| {
                        terms
                            .iter()
                            .filter_map(Value::as_str)
                            .collect::<Vec<_>>()
                            .join(if language(&self.snapshot) == "en" {
                                ", "
                            } else {
                                "、"
                            })
                    })
                    .unwrap_or_default();
                let prefix = self
                    .platform
                    .as_ref()
                    .map(|platform| platform.localized("dictionary_learning_summary"))
                    .unwrap_or_default();
                self.notify(&format!("{prefix}{terms}"));
            }
            "recordings_changed" => {
                self.snapshot["recordings"] = params["recordings"].clone();
                self.snapshot["recording_storage"] = params["storage"].clone();
            }
            "recording_deleted" => {
                if let Some(platform) = &mut self.platform {
                    platform.stop_playback(params["id"].as_str());
                }
                self.send("list_recordings", json!({}), None);
            }
            "recording_compaction_complete" => {
                self.send("list_recordings", json!({}), None);
            }
            "copy_transcript" => {
                if let Some(platform) = &mut self.platform {
                    let _ = platform.action(method, &params);
                }
            }
            "play_recording" => {
                let _ = self.wake.try_send(());
                if let Some(platform) = &mut self.platform
                    && let (Some(id), Some(path)) = (params["id"].as_str(), params["path"].as_str())
                    && let Err(error) = platform.play(id, &PathBuf::from(path))
                {
                    let message = error.to_string();
                    self.notify(&message);
                    self.forward_settings(
                        "recording_playback_error",
                        &json!({"id":id,"message":message}),
                        cx,
                    );
                }
            }
            "stop_recording" => {
                if let Some(platform) = &mut self.platform {
                    platform.stop_playback(params["id"].as_str());
                }
            }
            "mic_test_playback" => {
                let allowed = self
                    .settings
                    .as_ref()
                    .is_some_and(|(_, view)| view.read(cx).allows_mic_playback(&params));
                if !allowed {
                    return;
                }
                let _ = self.wake.try_send(());
                if let Some(platform) = &mut self.platform
                    && let Err(error) = platform.action(method, &params)
                {
                    let message = error.to_string();
                    self.notify(&message);
                    self.forward_settings(
                        "mic_test_playback_error",
                        &json!({"generation":params["generation"],"message":message}),
                        cx,
                    );
                    return;
                }
            }
            "open_file" | "open_url" | "microphone_permission_required" => {
                if let Some(platform) = &mut self.platform
                    && let Err(error) = platform.action(method, &params)
                {
                    self.notify(&error.to_string());
                }
            }
            "resync" => {
                if let Some(platform) = &self.platform {
                    platform.invalidate_ax_leases();
                }
                self.apply_snapshot(&mut params, cx);
            }
            "snapshot" => self.apply_snapshot(&mut params, cx),
            "error" | "warning" => {
                let message = params["message"].as_str().unwrap_or("Operation failed");
                if method == "error"
                    && params.get("generation").is_some()
                    && current(&self.snapshot, &params)
                    && self.event_epoch(&params)
                {
                    self.show_capsule_failure(
                        params["message"].as_str().unwrap_or("Dictation failed"),
                    );
                    let _ = self.wake.try_send(());
                } else if method == "warning"
                    && message.starts_with("Recording history save failed:")
                    && self.matches_last_result(&params)
                {
                    self.show_save_failure();
                } else if method == "warning"
                    && params.get("generation").is_some()
                    && current(&self.snapshot, &params)
                    && self.event_epoch(&params)
                    && (message.to_lowercase().contains("polish") || message.contains("润色"))
                {
                    self.initialize_capsule();
                    if let Some(capsule) = &mut self.capsule {
                        capsule.show_warning(if language(&self.snapshot) == "zh" {
                            "润色未完成，已保留原始识别文本。"
                        } else {
                            "Polishing failed; original transcript preserved."
                        });
                    }
                    let _ = self.wake.try_send(());
                }
                self.notify(message);
            }
            "backend_disconnected" => {
                self.report_driver_loss(params["message"].as_str().unwrap_or("Driver stopped"), cx)
            }
            _ => {}
        }
        self.forward_settings(method, &params, cx);
    }
    fn check_driver_exit(&mut self, cx: &mut Context<Self>) {
        if !self.driver_exit_reported
            && let Some(DriverExit::DriverLost(message)) = self.driver.exit_status()
        {
            self.report_driver_loss(&message, cx);
        }
    }

    fn report_driver_loss(&mut self, message: &str, cx: &mut Context<Self>) {
        if std::mem::replace(&mut self.driver_exit_reported, true) {
            return;
        }
        self.provisional_start = None;
        self.screen = None;
        self.clear_paste_work();
        self.snapshot["state"] = json!("idle");
        if let Some(platform) = &mut self.platform {
            platform.close();
        }
        self.update_activity(cx);
        self.initialize_capsule();
        if let Some(capsule) = &mut self.capsule {
            capsule.close();
        }
        let notice = driver_lost_notice(language(&self.snapshot), message);
        self.notify(&notice);
        self.show_capsule_failure(&notice);
        let _ = self.wake.try_send(());
    }

    fn accepts_session_state(&self, session: &Value) -> bool {
        let Some(state) = session["state"].as_str() else {
            return false;
        };
        let generation = session_generation(session);
        let current = session_generation(&self.snapshot);
        if generation < current {
            return false;
        }
        if state != "idle"
            && !session["_ui_epoch"]
                .as_u64()
                .is_some_and(|epoch| self.commands.can_start_in_epoch(epoch))
        {
            return false;
        }
        // Deferred snapshots and events queued behind a resync can describe
        // an earlier phase of the same session.
        generation > current
            || session_phase(state)
                >= session_phase(self.snapshot["state"].as_str().unwrap_or_default())
    }

    fn reconcile_session(&mut self, session: &Value, new_generation: bool, cx: &mut Context<Self>) {
        let state = session["state"].as_str().unwrap_or("idle");
        let generation = session_generation(session);
        self.commands.update_session(state, generation);
        if state == "idle"
            && let Some(target) = &mut self.session_paste_target
            && target.generation == Some(generation)
        {
            target.close_at(Instant::now());
        }
        self.session_paste_target
            .take_if(|target| target.generation.is_some_and(|bound| bound < generation));
        let resolved = self
            .provisional_start
            .take_if(|start| start.resolved_by(session))
            .is_some();
        if state == "idle" {
            if self.screen.as_ref().is_some_and(|screen| {
                Some(screen.epoch) == session["_ui_epoch"].as_u64()
                    && screen.generation == Some(generation)
            }) {
                self.screen = None;
            }
            if self.cursor_context.as_ref().is_some_and(|ctx| {
                Some(ctx.epoch) == session["_ui_epoch"].as_u64()
                    && ctx.generation == Some(generation)
            }) {
                self.cursor_context = None;
            }
            if self.provisional_start.is_none() {
                self.capsule_show_since = None;
                if let Some(capsule) = &mut self.capsule
                    && !capsule.is_failure()
                {
                    if resolved || capsule.current_state() == "starting" {
                        capsule.close();
                    } else if capsule.current_state() != "hidden" {
                        capsule.hide();
                    }
                }
            }
        } else if session["microphone_test"] != true {
            let mode = if session["latched"] == true {
                "handsFree"
            } else {
                capsule_mode(&self.snapshot["current_mode"])
            };
            let prompt_enabled = self.prompt_enabled();
            let adopted = self
                .capsule
                .as_mut()
                .is_some_and(|capsule| capsule.adopt_starting_mode(mode, prompt_enabled));
            if !adopted
                && (new_generation
                    || self
                        .capsule
                        .as_ref()
                        .is_none_or(|capsule| capsule.current_state() == "hidden"))
            {
                self.show_starting_capsule(mode);
            }
            if let Some(capsule) = &mut self.capsule {
                capsule.update_state(if state == "cancelling" {
                    "processing"
                } else {
                    state
                });
            }
        }
        if let Some(platform) = &mut self.platform {
            platform.update_menu_status(&self.snapshot);
        }
        self.update_activity(cx);
        let _ = self.wake.try_send(());
    }

    fn apply_snapshot(&mut self, params: &mut Value, cx: &mut Context<Self>) {
        let config_current = guard_config_snapshot(&self.snapshot, params);
        guard_effective_excluded(&self.snapshot, params);
        guard_learning_snapshot(&mut self.learning_snapshot_revision, &self.snapshot, params);
        if let (Some(current_rev), Some(incoming_rev)) = (
            self.snapshot["semantic_memory"]
                .get("view_rev")
                .and_then(Value::as_u64),
            params["semantic_memory"]
                .get("view_rev")
                .and_then(Value::as_u64),
        ) && incoming_rev < current_rev
        {
            params["semantic_memory"] = self.snapshot["semantic_memory"].clone();
        }
        if let (Some(current_rev), Some(incoming_rev)) = (
            self.snapshot["smart_context"]
                .get("view_rev")
                .and_then(Value::as_u64),
            params["smart_context"]
                .get("view_rev")
                .and_then(Value::as_u64),
        ) && incoming_rev < current_rev
        {
            params["smart_context"] = self.snapshot["smart_context"].clone();
        }
        if devices_revision(params) < devices_revision(&self.snapshot) {
            for key in DEVICE_FIELDS {
                params[key] = self.snapshot[key].clone();
            }
        }
        let session_current = self.accepts_session_state(params);
        let new_generation = session_generation(params) > session_generation(&self.snapshot);
        if !session_current {
            for key in [
                "state",
                "generation",
                "_ui_epoch",
                "current_mode",
                "latched",
                "microphone_test",
            ] {
                params[key] = self.snapshot[key].clone();
            }
            if params["audio_input_status"].is_object() {
                params["audio_input_status"]["phase"] =
                    self.snapshot["audio_input_status"]["phase"].clone();
            }
        }
        self.snapshot = params.clone();
        if session_current {
            self.reconcile_session(params, new_generation, cx);
        }
        if let Some(text) = recovered_text(params, self.commands.paste_epoch()) {
            self.last_text = text.to_owned();
            if let Some(platform) = &mut self.platform {
                platform.set_has_result(!self.last_text.is_empty());
            }
        }
        if config_current {
            self.backend_event("config_changed", params.clone(), cx);
        }
        for paste in ordered_pending_pastes(&params["pending_pastes"]) {
            self.enqueue_paste(paste);
        }
        self.next_delivery();
        self.finish_legacy_stream();
    }

    fn finish_legacy_stream(&mut self) {
        let generation = session_generation(&self.snapshot);
        if self.snapshot["state"] == "idle"
            && self
                .legacy_stream_generation
                .take_if(|legacy| *legacy == generation)
                .is_some()
            && self.final_paste_requested != Some(generation)
            && recovered_text(&self.snapshot, self.commands.paste_epoch()).is_some()
        {
            self.show_paste_fallback(
                "The backend produced no final paste token; copy the full transcript",
            );
        }
    }

    fn response(&mut self, response: &Value, cx: &mut Context<Self>) {
        let id = response["request_id"].as_u64().unwrap_or(0);
        let result = &response["result"];
        self.complete_screen_receipt(id, result["accepted"] == true);
        if let Some(target) = &mut self.session_paste_target
            && target.request == id
            && result["recording_id"].is_string()
            && let Some(generation) = result["generation"].as_u64()
        {
            target.bind(
                response["_ui_epoch"].as_u64().unwrap_or(u64::MAX),
                generation,
            );
        }
        self.session_paste_target
            .take_if(|target| target.request == id && target.generation.is_none());
        match self.pending.remove(&id) {
            Some(Pending::SnapshotForSettings(tab, open_calibration)) => {
                self.open_settings(&tab, open_calibration, cx);
            }
            Some(Pending::Claim(delivery)) => {
                let epoch = delivery.epoch;
                let generation = result["generation"].as_u64().unwrap_or(0);
                if result["cancelled"] == true
                    || result["token"] != delivery.token
                    || generation != delivery.generation
                    || !self.commands.can_paste(epoch, generation)
                {
                    self.complete_delivery(&delivery);
                    return;
                }
                let token = delivery.token.clone();
                if !delivery.final_paste || result["streaming"] == true {
                    // Drain interim tokens from older backends without writing
                    // the clipboard; otherwise their pending queue can fill.
                    self.send(
                        "prepare_paste_observation",
                        json!({"token":token,"snapshot":null}),
                        Some(Pending::Prepare(delivery)),
                    );
                    return;
                }
                let mut data = result.clone();
                // Older backends emitted interim chunks and put only a tail
                // in the final token. Always use the matching full result unless
                // the backend explicitly delivered a cursor-adjusted complete paste.
                if self.matches_last_result(result)
                    && result["delivery_kind"] != "complete_adjusted"
                {
                    data["text"] = self.snapshot["last_result"]["text"].clone();
                } else if result["paste_seq"].is_null()
                    && self.snapshot["config"]["streaming_paste"] == true
                {
                    self.show_paste_fallback(
                        "The complete transcript could not be verified for automatic paste",
                    );
                    self.send(
                        "prepare_paste_observation",
                        json!({"token":token,"snapshot":null}),
                        None,
                    );
                    self.complete_delivery(&delivery);
                    return;
                }
                self.pastes.insert(
                    token.clone(),
                    PasteWork {
                        data,
                        epoch,
                        bound_identity: None,
                        observe_identity: None,
                    },
                );
                let _ = self.wake.try_send(());
                self.deliver_paste(&token, cx);
            }
            Some(Pending::Prepare(delivery)) => {
                let Some(work) = self.pastes.remove(&delivery.token) else {
                    self.complete_delivery(&delivery);
                    return;
                };
                if let Some(id) = result["observation_id"].as_str() {
                    let retained = work
                        .observe_identity
                        .filter(|_| self.commands.can_paste(work.epoch, delivery.generation))
                        .is_some_and(|identity| {
                            self.platform.as_mut().is_some_and(|platform| {
                                platform.retain_observation_identity(id, identity).is_ok()
                            })
                        });
                    if !retained {
                        self.send("cancel_observation", json!({"observation_id": id}), None);
                    }
                }
                self.complete_delivery(&delivery);
            }
            None => self.reconcile_start_reply(response, cx),
        }
        let generation = result["generation"].as_u64();
        if ScreenSession::complete_start(&mut self.screen, id, generation) {
            let _ = self.wake.try_send(());
        }
        CursorContextSession::complete_start(&mut self.cursor_context, id, generation);
        self.send_pending_screen_frame();
        self.send_cursor_context();
    }
    fn reconcile_start_reply(&mut self, response: &Value, cx: &mut Context<Self>) {
        let Some(start) = self
            .provisional_start
            .filter(|start| start.matches_response(response))
        else {
            return;
        };
        if !start.ended_by(response, false) {
            // The driver binds the generation before sending the reply. The
            // reply can establish ownership even if the starting event is lost.
            let result = &response["result"];
            let mut accepted = json!({
                "state": result["state"].as_str().unwrap_or("starting"),
                "generation": result["generation"],
                "_ui_epoch": start.epoch
            });
            if let Some(mode) = result.get("current_mode") {
                accepted["current_mode"] = mode.clone();
            }
            self.backend_event("state_changed", accepted, cx);
            if self.provisional_start.is_none() {
                return;
            }
            if self.snapshot["state"] != "idle" && self.commands.can_start_in_epoch(start.epoch) {
                // A newer cached phase has already established presentation.
                self.provisional_start = None;
                self.update_activity(cx);
                return;
            }
        }
        self.rollback_reversible_capsule(start.request_id, None);
        self.update_activity(cx);
    }
    fn cursor_context_captured(&mut self, params: &Value) {
        if CursorContextSession::capture(
            &mut self.cursor_context,
            params,
            self.commands.paste_epoch(),
        ) {
            self.send_cursor_context();
        }
    }
    fn send_cursor_context(&mut self) {
        let Some((generation, snapshot)) = CursorContextSession::take_if_ready(
            &mut self.cursor_context,
            self.commands.paste_epoch(),
        ) else {
            return;
        };
        self.send(
            "update_session_context",
            json!({"generation": generation, "snapshot": snapshot}),
            None,
        );
    }
    fn deliver_paste(&mut self, token: &str, cx: &mut Context<Self>) {
        let Some(work) = self.pastes.get_mut(token) else {
            return;
        };
        let delivery = Delivery {
            token: token.into(),
            epoch: work.epoch,
            generation: work.data["generation"].as_u64().unwrap_or_default(),
            final_paste: true,
        };
        let target = self
            .session_paste_target
            .take_if(|target| {
                target.epoch == delivery.epoch
                    && target.generation == Some(delivery.generation)
                    && target.is_live_at(Instant::now())
            })
            .map(|target| target.target)
            .unwrap_or(TargetBinding::Blocked(
                "The original paste target could not be verified",
            ));
        work.bound_identity = match &target {
            TargetBinding::AxTextElement { element_ref, .. } => {
                Some(platform::AxIdentity::new(element_ref))
            }
            _ => None,
        };
        work.observe_identity = None;
        let result = if let Some(platform) = &mut self.platform {
            platform.paste_bound(
                work.data["text"].as_str().unwrap_or(""),
                work.data["restore_clipboard"] == true,
                work.data["native_fast_paste"] == true,
                (delivery.epoch, delivery.generation),
                target,
            )
        } else {
            Err(anyhow::anyhow!("Platform integration is unavailable"))
        };
        if matches!(&result, Ok(paste) if paste.pasted)
            && self
                .platform
                .as_ref()
                .is_some_and(Platform::paste_is_delivering)
        {
            self.native_delivery = Some(delivery);
        } else {
            self.finish_native_delivery(delivery, result);
        }
        self.update_activity(cx);
    }

    fn finish_native_delivery(
        &mut self,
        delivery: Delivery,
        result: Result<platform::PasteResult>,
    ) {
        let Some(work) = self.pastes.get_mut(&delivery.token) else {
            return;
        };
        let pasted = matches!(&result, Ok(paste) if paste.pasted);
        let post_paste_identity = select_post_paste_identity(
            work.data["observe_correction"] == true,
            pasted,
            work.bound_identity.as_ref(),
            result
                .as_ref()
                .ok()
                .and_then(|paste| paste.target_identity.as_ref()),
            platform::AxIdentity::same_identity,
        );
        work.observe_identity = post_paste_identity;
        let post_paste = work.observe_identity.is_some();
        if !pasted && self.commands.can_paste(delivery.epoch, delivery.generation) {
            let message = result
                .as_ref()
                .err()
                .map(ToString::to_string)
                .unwrap_or_else(|| "Clipboard ownership changed before paste".into());
            self.show_paste_fallback(&message);
        }
        // Only prepare post-paste observation after the actual clipboard post/rollback.
        self.send(
            "prepare_paste_observation",
            json!({"token":delivery.token,"snapshot":null,"post_paste":post_paste}),
            Some(Pending::Prepare(delivery)),
        );
    }

    fn enqueue_paste(&mut self, params: &Value) {
        if !current(&self.snapshot, params) || !self.event_epoch(params) {
            return;
        }
        let Some(generation) = params["generation"].as_u64() else {
            return;
        };
        let final_paste = params["streaming"] != true;
        if final_paste {
            self.final_paste_requested = Some(generation);
        } else {
            self.legacy_stream_generation = Some(generation);
        }
        let Some(token) = params["token"].as_str().filter(|token| !token.is_empty()) else {
            return;
        };
        if let Err(error) = self.deliveries.enqueue(Delivery {
            token: token.into(),
            epoch: self.commands.paste_epoch(),
            generation,
            final_paste,
        }) {
            self.send("cancel", json!({}), None);
            self.clear_paste_work();
            self.show_paste_fallback(error);
        }
    }

    fn clear_paste_work(&mut self) {
        self.session_paste_target = None;
        self.pastes.clear();
        self.deliveries.clear();
        self.native_delivery.take();
        if let Some(platform) = &mut self.platform {
            platform.invalidate_ax_leases();
            if let Err(error) = platform.cancel_paste() {
                self.notify(&error.to_string());
            }
        }
    }

    fn event_epoch(&self, params: &Value) -> bool {
        params["_ui_epoch"].as_u64() == Some(self.commands.paste_epoch())
    }
    fn next_delivery(&mut self) {
        if self.native_delivery.is_some()
            || self
                .platform
                .as_ref()
                .is_some_and(Platform::paste_is_delivering)
        {
            return;
        }
        while let Some(delivery) = self
            .deliveries
            .next(self.commands.paste_epoch(), self.commands.generation())
        {
            if self.commands.can_paste(delivery.epoch, delivery.generation)
                && (!delivery.final_paste || self.final_paste.claim(delivery.generation))
            {
                self.send(
                    "claim_paste",
                    json!({"token":delivery.token}),
                    Some(Pending::Claim(delivery)),
                );
                return;
            }
            self.deliveries.complete(&delivery);
        }
    }
    fn complete_delivery(&mut self, delivery: &Delivery) {
        self.deliveries.complete(delivery);
        self.next_delivery();
    }
    fn screen_context_eligible(&self) -> bool {
        screen_context_eligible(
            &self.snapshot,
            self.platform.is_none() || platform::screen::has_screen_capture_permission(),
        )
    }

    fn reserve_screen_context(&mut self, request: &mut Request) -> bool {
        self.screen_context_eligible()
            && ScreenSession::reserve(&mut self.screen, request, &self.commands)
    }

    fn capture_screen(&mut self, initial: bool) {
        if !self.screen_context_eligible() {
            self.screen = None;
            return;
        }
        let Some(screen) = &self.screen else {
            return;
        };
        if screen.pending_frame.is_some()
            || self
                .screen_receipt
                .as_ref()
                .is_some_and(|receipt| receipt.request == screen.request)
        {
            return;
        }
        if self.screen_inflight.as_ref().is_some_and(|flight| {
            flight.request == screen.request && flight.submitted.elapsed() < Duration::from_secs(10)
        }) {
            return;
        }
        self.screen_serial += 1;
        let serial = self.screen_serial;
        let job = ScreenJob {
            serial,
            request: screen.request,
            epoch: screen.epoch,
            generation: screen.generation,
            initial,
            previous: screen.dedup.0,
            excluded_bundle_ids: platform::effective_excluded_bundle_ids(&self.snapshot),
        };
        if self.screen_worker.is_none() {
            match ScreenWorker::new(self.wake.clone()) {
                Ok(worker) => self.screen_worker = Some(worker),
                Err(error) => {
                    self.screen = None;
                    self.notify(&error.to_string());
                    return;
                }
            }
        }
        if self
            .screen_worker
            .as_ref()
            .is_some_and(|worker| worker.jobs.force_send(job).is_ok())
        {
            self.screen_inflight = Some(ScreenFlight {
                request: screen.request,
                serial,
                submitted: Instant::now(),
            });
        }
    }

    fn poll_screen_frame(&mut self) {
        let Some(ScreenReply { job, frame }) = self
            .screen_worker
            .as_ref()
            .and_then(|worker| worker.replies.try_recv().ok())
        else {
            return;
        };
        if self.screen_inflight.as_ref().map(|flight| flight.serial) != Some(job.serial) {
            return;
        }
        self.screen_inflight = None;
        let Some(screen) = self.screen.as_mut().filter(|screen| {
            screen.matches_frame(&job) && screen.epoch == self.commands.paste_epoch()
        }) else {
            return;
        };
        match frame {
            Ok(Some(frame)) => {
                screen.pending_frame = Some(frame);
                self.send_pending_screen_frame();
            }
            Ok(None) => {}
            Err(error) if is_screen_permission_error(&error) => {
                self.screen = None;
            }
            Err(error) if job.initial => {
                self.screen = None;
                self.notify(&error.to_string());
            }
            Err(_) => {} // A periodic failure can recover at the next capture.
        }
    }

    fn send_pending_screen_frame(&mut self) {
        let Some(screen) = &mut self.screen else {
            return;
        };
        if screen.epoch != self.commands.paste_epoch() || self.screen_receipt.is_some() {
            return;
        }
        let Some((generation, (frame, source))) = screen.take_pending_frame() else {
            return;
        };
        let params = json!({
            "generation": generation,
            "jpeg_base64": frame.jpeg_base64,
            "bundle_id": frame.bundle_id,
        });
        if let Some(id) = self.driver.try_send_screen_frame(screen.epoch, params) {
            self.screen_receipt = Some(ScreenReceipt {
                id,
                request: screen.request,
                epoch: screen.epoch,
                fingerprint: frame.fingerprint.map(|luma| (source, luma)),
            });
        }
    }

    fn complete_screen_receipt(&mut self, id: u64, accepted: bool) {
        let Some(receipt) = self.screen_receipt.take_if(|receipt| receipt.id == id) else {
            return;
        };
        if let Some(screen) = self.screen.as_mut().filter(|screen| {
            screen.request == receipt.request
                && screen.epoch == receipt.epoch
                && screen.epoch == self.commands.paste_epoch()
        }) {
            screen.dedup.confirm(receipt.fingerprint, accepted);
        }
        self.send_pending_screen_frame();
    }
    fn apply_ui_preferences(&mut self, cx: &mut Context<Self>) {
        let prefs = UiPreferences::from_config(&self.snapshot["config"]);
        let previous = self.applied_ui_preferences.as_ref();
        if prefs.appearance_changed(previous) {
            let applied_to_window = self.settings.as_ref().is_some_and(|(window, _)| {
                window
                    .update(cx, |_, window, cx| {
                        theme::apply_appearance(&prefs, Some(window), cx)
                    })
                    .is_ok()
            });
            if !applied_to_window {
                theme::apply_appearance(&prefs, None, cx);
            }
        }
        if let Some(platform) = &mut self.platform {
            let english = language(&self.snapshot) == "en";
            if self.dock_menu_english != Some(english) {
                let (settings_title, diagnostics_title) = if english {
                    ("Open Settings…", "Export Diagnostics…")
                } else {
                    ("打开设置…", "导出诊断包…")
                };
                cx.set_dock_menu(vec![
                    MenuItem::action(settings_title, OpenSettingsFromDock),
                    MenuItem::action(diagnostics_title, ExportDiagnosticsFromDock),
                ]);
                self.dock_menu_english = Some(english);
            }
            // Platform caches successful icon changes and retries a rejected
            // dock activation policy on the next authoritative snapshot.
            platform.apply_icon_visibility(prefs.icon_visibility, cx);
            if previous.is_none_or(|old| old.app_icon != prefs.app_icon) {
                platform.apply_app_icon(prefs.app_icon);
            }
        }
        self.applied_ui_preferences = Some(prefs);
    }

    fn maybe_trigger_icloud_sync_on_activate(&self) {
        if self.snapshot["config"]["icloud_sync"]["enabled"] == true {
            self.commands
                .request("sync_icloud_now", json!({"reason": "activate"}));
        }
    }

    fn open_settings(&mut self, tab: &str, open_calibration: bool, cx: &mut Context<Self>) {
        self.maybe_trigger_icloud_sync_on_activate();
        if let Some((window, view)) = &self.settings {
            let view = view.clone();
            if window
                .update(cx, |_, window, cx| {
                    if !tab.is_empty() || open_calibration {
                        view.update(cx, |settings, cx| {
                            settings.on_event(
                                "settings_focus",
                                &json!({"tab":tab,"open_calibration":open_calibration}),
                                window,
                                cx,
                            )
                        });
                    }
                    window.activate_window();
                })
                .is_ok()
            {
                cx.activate(true);
                return;
            }
        }
        let mut snapshot = self.snapshot.clone();
        snapshot["initial_tab"] = json!(tab);
        snapshot["open_calibration"] = json!(open_calibration);
        self.display_channel(&mut snapshot["config"]);
        match settings::open_with_sandbox_focus(
            snapshot,
            self.commands.clone(),
            self.sandbox_focused.clone(),
            cx,
        ) {
            Ok(settings) => {
                self.settings = Some(settings);
                let needs_perm = self.needs_permission_poll();
                if let Some(platform) = &mut self.platform {
                    platform.set_permission_poll_active(needs_perm);
                }
                cx.activate(true);
            }
            Err(error) => self.notify(&error.to_string()),
        }
    }
    fn needs_permission_poll(&self) -> bool {
        let screen_enabled = self.snapshot["config"]["screen_context_enabled"] == true;
        self.snapshot["environment_checks"]
            .as_array()
            .is_some_and(|checks| {
                checks.iter().any(|check| {
                    let key = check["key"].as_str().unwrap_or("");
                    let missing = check["status"] != "ok";
                    missing
                        && (matches!(
                            key,
                            "microphone_permission" | "microphone" | "accessibility"
                        ) || (screen_enabled && key == "screen_recording"))
                })
            })
    }
    fn forward_settings(&mut self, method: &str, params: &Value, cx: &mut Context<Self>) {
        let Some((window, view)) = &self.settings else {
            return;
        };
        if !settings_handles(method) {
            return;
        }
        let mut display_params;
        let params = if matches!(method, "config_changed" | "resync" | "snapshot")
            || method == "rpc_response" && params["method"] == "snapshot"
        {
            display_params = params.clone();
            if method == "rpc_response" {
                self.display_channel(&mut display_params["result"]["config"]);
            } else {
                self.display_channel(&mut display_params["config"]);
            }
            &display_params
        } else {
            params
        };
        let view = view.clone();
        let _ = window.update(cx, |_, window, cx| {
            view.update(cx, |settings, cx| {
                settings.on_event(method, params, window, cx)
            })
        });
    }
    fn display_channel(&self, config: &mut Value) {
        if config["update_channel"].is_null()
            && let Some(platform) = &self.platform
        {
            config["update_channel"] = platform.updater_channel();
        }
    }
    fn window_closed(&mut self, id: WindowId, cx: &mut Context<Self>) {
        if self
            .settings
            .as_ref()
            .is_some_and(|(window, _)| window.window_id() == id)
            && let Some((_, view)) = self.settings.take()
        {
            self.sandbox_focused.store(false, Ordering::Release);
            if let Some(platform) = &mut self.platform {
                platform.set_permission_poll_active(false);
                platform.end_hotkey_capture(None);
            }
            let flushed = view.update(cx, |settings, cx| {
                let result = settings.flush(cx);
                settings.close();
                result
            });
            if let Err(error) = flushed {
                self.notify(&error.to_string());
            }
        }
    }
    fn notify(&self, message: &str) {
        if let Some(platform) = &self.platform {
            platform.notify(message);
        } else {
            eprintln!("Vocal More: {message}");
        }
    }
    fn update_activity(&mut self, cx: &Context<Self>) {
        let cancel_armed =
            dictation_activity_needed(&self.snapshot["state"], &self.provisional_start)
                || self.native_delivery.is_some()
                || self.deliveries.has_work()
                || !self.pastes.is_empty()
                || self
                    .platform
                    .as_ref()
                    .is_some_and(Platform::paste_is_pending);
        let prevent_nap = cancel_armed || self.snapshot["always_on"]["capturing"] == true;
        if let Some(platform) = &self.platform {
            platform.set_cancel_armed(cancel_armed);
        }
        sync_activity(&mut self.activity, prevent_nap, || {
            cx.background_executor()
                .prevent_app_nap("Vocal More dictation")
        });
    }
    fn show_starting_capsule(&mut self, mode: &str) {
        let prompt_enabled = self.prompt_enabled();
        self.initialize_capsule();
        if let Some(capsule) = &mut self.capsule {
            capsule.show_starting(mode, prompt_enabled, &self.prompt_hint);
            if let Some(admitted_at) = self.capsule_show_since.take() {
                vocal_more_core::diagnostics::record(
                    vocal_more_core::diagnostics::Stage::CapsuleShow,
                    admitted_at.elapsed(),
                );
            }
        }
    }

    fn show_reversible_starting_capsule(&mut self, start: ProvisionalStart) {
        self.capsule_show_since = Some(start.admitted_at);
        self.provisional_start = Some(start);
        let mode = capsule_mode(&self.snapshot["config"]["default_mode"]);
        self.show_starting_capsule(mode);
    }

    fn rollback_reversible_capsule(&mut self, request_id: u64, error: Option<&str>) {
        if !take_provisional_start(&mut self.provisional_start, request_id) {
            return;
        }
        self.capsule_show_since = None;
        if self.capsule.as_ref().is_some_and(Capsule::is_failure) {
            return;
        }
        if let Some(error) = error {
            self.show_capsule_failure(error);
            let _ = self.wake.try_send(());
        } else if let Some(capsule) = &mut self.capsule {
            capsule.close();
        }
    }

    fn matches_last_result(&self, event: &Value) -> bool {
        let last = &self.snapshot["last_result"];
        current(&self.snapshot, event)
            && self.event_epoch(last)
            && last["generation"] == event["generation"]
            && last["recording_id"].is_string()
            && last["recording_id"] == event["recording_id"]
    }

    fn show_paste_fallback(&mut self, reason: &str) {
        eprintln!("Vocal More: automatic paste skipped: {reason}");
        let text = self.snapshot["last_result"]["text"]
            .as_str()
            .unwrap_or("")
            .to_owned();
        let copied = !text.is_empty()
            && self
                .platform
                .as_ref()
                .is_some_and(|platform| platform.copy_text(&text).is_ok());
        let base_title = localized_paste_skip_title(language(&self.snapshot), reason);
        let title = if copied {
            if language(&self.snapshot) == "zh" {
                format!("已复制，按 ⌘V 粘贴（{base_title}）")
            } else {
                format!("Copied, press ⌘V ({base_title})")
            }
        } else {
            base_title
        };
        self.show_transcript_notice(&title);
    }

    fn show_save_failure(&mut self) {
        let title = if language(&self.snapshot) == "zh" {
            "转写保存失败"
        } else {
            "Transcript save failed"
        };
        self.show_transcript_notice(title);
    }

    fn show_transcript_notice(&mut self, title: &str) {
        if self.last_text.is_empty() {
            return;
        }
        self.initialize_capsule();
        if let Some(capsule) = &mut self.capsule {
            capsule.show_result_notice(title, &self.last_text);
            let _ = self.wake.try_send(());
        }
    }

    fn initialize_capsule(&mut self) {
        if self.capsule.is_some() {
            return;
        }
        match Capsule::new(MainThreadMarker::new().unwrap(), self.commands.clone()) {
            Ok(mut capsule) => {
                capsule.set_language(language(&self.snapshot));
                capsule.set_placement(&self.snapshot["config"]);
                self.capsule = Some(capsule);
            }
            Err(error) => self.notify(&error.to_string()),
        }
    }
    fn show_capsule_failure(&mut self, message: &str) -> bool {
        self.initialize_capsule();
        if let Some(capsule) = &mut self.capsule {
            capsule.show_failure(message);
            true
        } else {
            false
        }
    }
    fn screen_deadline(&self, now: Instant) -> Option<Instant> {
        self.screen
            .as_ref()?
            .capture_deadline(self.snapshot["state"].as_str()?, now)
    }
    fn tick_interval(&self) -> Duration {
        let now = Instant::now();
        let mut ui = self
            .capsule
            .as_ref()
            .and_then(|capsule| capsule.next_tick_delay(now))
            .unwrap_or(Duration::from_secs(30));
        if let Some(deadline) = self
            .session_paste_target
            .as_ref()
            .and_then(|target| target.expires)
        {
            ui = ui.min(deadline.saturating_duration_since(now));
        }
        if let Some(deadline) = self.screen_deadline(now) {
            ui = ui.min(deadline.saturating_duration_since(now));
        }
        self.platform.as_ref().map_or(ui, |platform| {
            ui.min(platform.next_tick_delay(self.activity.is_none()))
        })
    }
    fn tick(&mut self, cx: &mut Context<Self>) {
        if self.closing {
            return;
        }
        if self.commands.take_quit_request() {
            self.begin_quit(cx);
            return;
        }
        let now = Instant::now();
        self.session_paste_target
            .take_if(|target| !target.is_live_at(now));
        if let Some(capsule) = &mut self.capsule {
            capsule.tick();
        }
        let delivery = self.platform.as_mut().and_then(Platform::poll_paste_bound);
        if let Some(result) = delivery
            && let Some(delivery) = self.native_delivery.take()
        {
            self.finish_native_delivery(delivery, result);
        }
        self.poll_screen_frame();
        self.next_delivery();
        self.update_activity(cx);
        if let Some(platform) = &mut self.platform {
            platform.tick(self.activity.is_none());
        }
        if self
            .screen_deadline(now)
            .is_some_and(|deadline| deadline <= now)
        {
            if !self.screen_context_eligible() {
                self.screen = None;
            } else if let Some(screen) = &mut self.screen {
                screen.last_capture = now;
                self.capture_screen(false);
            }
        }
        self.check_driver_exit(cx);
        if let Some(error) = self.commands.take_overflow() {
            self.backend_event("rpc_error", error, cx);
        }
    }
    fn close(&mut self, cx: &mut Context<Self>) {
        if self.closing {
            return;
        }
        if let Some((_, view)) = self.settings.take() {
            if let Some(platform) = &mut self.platform {
                platform.set_permission_poll_active(false);
                platform.end_hotkey_capture(None);
            }
            let flushed = view.update(cx, |settings, cx| {
                let result = settings.flush(cx);
                settings.close();
                result
            });
            if let Err(error) = flushed {
                self.shutdown_failed_requests = self.shutdown_failed_requests.saturating_add(1);
                self.notify(&error.to_string());
            }
        }
        let mut durable = Vec::new();
        while let Ok(event) = self.events.try_recv() {
            self.retain_shutdown_error(&event);
            if let UiEvent::Request(request) = event
                && durable_request(&request)
            {
                durable.push(request);
            }
        }
        while let Some(error) = self.commands.take_overflow() {
            if error["durable"] == true {
                self.shutdown_failed_requests = self.shutdown_failed_requests.saturating_add(1);
            }
            self.notify(
                error["message"]
                    .as_str()
                    .unwrap_or("Operation was not accepted"),
            );
        }
        self.closing = true;
        self.screen = None;
        self.screen_worker.take();
        self.clear_paste_work();
        if let Some(capsule) = &mut self.capsule {
            capsule.close();
        }
        if let Err(error) = self.driver.close_with_requests(durable) {
            self.notify(&error.to_string());
            self.driver.close();
        }
        // Close admission now, but keep the clipboard cleanup owner until the
        // deferred quit loop has observed its read grace and bounded retry.
        if let Some(platform) = &mut self.platform {
            platform.close();
        }
    }
    fn retain_shutdown_error(&mut self, event: &UiEvent) {
        if let UiEvent::Backend { method, params, .. } = event
            && method == "rpc_error"
            && params["durable"] == true
        {
            self.shutdown_failed_requests = self.shutdown_failed_requests.saturating_add(1);
        }
    }
    fn begin_quit(&mut self, cx: &mut Context<Self>) {
        if self.closing {
            return;
        }
        let trace = QuitTrace::start();
        self.close(cx);
        cx.spawn(async move |host, cx| {
            const QUIT_FLUSH_BUDGET: Duration = Duration::from_millis(500);
            loop {
                let done = match host.update(cx, |host, _| {
                    let platform_done = host
                        .platform
                        .as_mut()
                        .is_none_or(Platform::shutdown_finished);
                    if platform_done {
                        host.activity.take();
                    }
                    let driver_done = host.driver.finished();
                    driver_done && platform_done
                }) {
                    Ok(value) => value,
                    Err(_) => return,
                };
                if done || trace.0.elapsed() >= QUIT_FLUSH_BUDGET {
                    break;
                }
                cx.background_executor()
                    .timer(Duration::from_millis(10))
                    .await;
            }
            let _ = host.update(cx, |host, cx| {
                while let Ok(event) = host.events.try_recv() {
                    host.retain_shutdown_error(&event);
                }
                if let Some(platform) = &mut host.platform {
                    platform.flush_clipboard_restore();
                }
                host.platform.take();
                host.activity.take();
                if let Some(mut capsule) = host.capsule.take() {
                    capsule.close();
                }
                trace.complete();
                #[cfg(feature = "ui-test")]
                if let Some(complete) = host.fixture_quit_complete.take() {
                    complete();
                }
                if let Err(error) = host.termination.finish() {
                    host.notify(&error.to_string());
                    cx.quit();
                }
            });
        })
        .detach();
    }
}
#[allow(dead_code)]
fn driver_lost_notice(language: &str, message: &str) -> String {
    if language == "zh" {
        format!("后台驱动意外退出。{message}")
    } else {
        format!("The backend driver stopped unexpectedly. {message}")
    }
}

#[allow(dead_code)]
fn shutdown_notice(language: &str, failures: ShutdownFailures) -> Option<String> {
    if !failures.any() {
        return None;
    }
    let zh = language.to_lowercase().starts_with("zh");
    let failed_requests = failures.failed_durable_requests;
    let mut message = if failed_requests > 0 {
        if zh {
            format!("退出前有 {failed_requests} 项更改未能保存。")
        } else {
            format!("Could not save {failed_requests} changes before quitting.")
        }
    } else {
        String::new()
    };
    if failures.cleanup_failed {
        if !message.is_empty() {
            message.push(' ');
        }
        message.push_str(if zh {
            "退出清理失败，请重新启动应用。"
        } else {
            "Cleanup failed. Restart the app before using it again."
        });
    }
    (!message.is_empty()).then_some(message)
}
fn settings_handles(method: &str) -> bool {
    matches!(
        method,
        "resync"
            | "snapshot"
            | "config_changed"
            | "api_key_revealed"
            | "rpc_response"
            | "rpc_error"
            | "request_failed"
            | "devices_changed"
            | "audio_input_status"
            | "state_changed"
            | "final_result"
            | "environment_changed"
            | "dictionary_changed"
            | "dictionary_learning_changed"
            | "semantic_memory_changed"
            | "icloud_sync_changed"
            | "always_on_changed"
            | "smart_context_updated"
            | "smart_context_cleared"
            | "recordings_changed"
            | "recording_deleted"
            | "recording_compaction_started"
            | "recording_compaction_complete"
            | "recording_compaction_failed"
            | "recordingPlaybackStarted"
            | "recording_playback_started"
            | "stop_recording"
            | "recording_playback_ended"
            | "recordingPlaybackEnded"
            | "recording_playback_error"
            | "copiedFeedback"
            | "copied_feedback"
            | "retry_started"
            | "retry_completed"
            | "retry_failed"
            | "mic_test_started"
            | "mic_test_level"
            | "mic_test_complete"
            | "mic_test_error"
            | "mic_test_playback"
            | "mic_test_playback_ended"
            | "micTestPlaybackEnded"
            | "mic_test_playback_error"
            | "model_check_started"
            | "model_check_complete"
            | "hotkey_capture"
            | "hotkey_capture_ended"
            | "settings_focus"
            | "select_tab"
            | "backend_disconnected"
    )
}

fn settings_open_plan(
    snapshot: &Value,
    tab: &str,
    open_calibration: bool,
) -> (bool, [(&'static str, Option<Pending>); 2]) {
    let cached = snapshot["config"].is_object();
    let pending = (!cached).then(|| Pending::SnapshotForSettings(tab.to_owned(), open_calibration));
    (cached, [("refresh_devices", None), ("snapshot", pending)])
}

fn accept_learning_revision(revision: &mut u64, payload: &Value) -> bool {
    let incoming = payload["learning_snapshot_revision"].as_u64().unwrap_or(0);
    if incoming < *revision {
        return false;
    }
    *revision = incoming;
    true
}

fn guard_learning_snapshot(revision: &mut u64, cached: &Value, payload: &mut Value) {
    if !accept_learning_revision(revision, payload) {
        payload["dictionary_learning_records"] = cached["dictionary_learning_records"].clone();
        payload["learning_snapshot_revision"] = json!(*revision);
    }
}

const DEVICE_FIELDS: [&str; 3] = ["devices", "audio_input_status", "devices_revision"];

fn guard_config_snapshot(cached: &Value, incoming: &mut Value) -> bool {
    if config_revision(incoming) < config_revision(cached) {
        preserve_snapshot_config(cached, incoming);
        return false;
    }
    true
}

fn effective_excluded_rev(payload: &Value) -> u64 {
    payload["effective_excluded_rev"].as_u64().unwrap_or(0)
}

fn guard_effective_excluded(cached: &Value, incoming: &mut Value) -> bool {
    if effective_excluded_rev(incoming) < effective_excluded_rev(cached) {
        if cached.get("effective_excluded_bundle_ids").is_some() {
            incoming["effective_excluded_bundle_ids"] =
                cached["effective_excluded_bundle_ids"].clone();
        }
        if cached.get("effective_excluded_rev").is_some() {
            incoming["effective_excluded_rev"] = cached["effective_excluded_rev"].clone();
        }
        return false;
    }
    true
}

fn devices_revision(payload: &Value) -> u64 {
    payload["devices_revision"].as_u64().unwrap_or(0)
}

fn session_generation(payload: &Value) -> u64 {
    payload["generation"].as_u64().unwrap_or(0)
}

fn session_phase(state: &str) -> u8 {
    match state {
        "starting" => 1,
        "recording" => 2,
        "processing" => 3,
        "cancelling" => 4,
        "idle" => 5,
        _ => 0,
    }
}

fn capsule_mode(mode: &Value) -> &'static str {
    if mode == "realtime_long" {
        "handsFree"
    } else {
        "pushToTalk"
    }
}

fn selected_asr_model_supports_screen_context(snapshot: &Value) -> bool {
    let asr_models = snapshot["asr_models"].as_array();
    let all_asr_models = snapshot["all_asr_models"].as_array();
    let has_catalog = asr_models.is_some_and(|models| !models.is_empty())
        || all_asr_models.is_some_and(|models| !models.is_empty());
    if !has_catalog {
        return true;
    }
    let Some(selected) = snapshot["config"]["asr"]["model"]
        .as_str()
        .filter(|id| !id.is_empty())
    else {
        return false;
    };
    asr_models
        .into_iter()
        .chain(all_asr_models)
        .flatten()
        .find(|model| model["id"].as_str() == Some(selected))
        .is_some_and(|model| model["supports_screen_context"] == true)
}

fn selected_llm_model_supports_vision(snapshot: &Value) -> bool {
    let Some(models) = snapshot["llm_models"].as_array().filter(|m| !m.is_empty()) else {
        return false;
    };
    let Some(selected) = snapshot["config"]["llm"]["model"]
        .as_str()
        .filter(|id| !id.is_empty())
    else {
        return false;
    };
    models
        .iter()
        .find(|model| model["id"].as_str() == Some(selected))
        .is_some_and(|model| model["supports_vision"] == true)
}

fn screen_context_eligible(snapshot: &Value, has_permission: bool) -> bool {
    if snapshot["config"]["screen_context_enabled"] != true || !has_permission {
        return false;
    }
    if selected_asr_model_supports_screen_context(snapshot) {
        return true;
    }
    snapshot["config"]["enable_polish"] == true && selected_llm_model_supports_vision(snapshot)
}

fn is_screen_permission_error(error: &anyhow::Error) -> bool {
    error
        .to_string()
        .contains("Screen Recording permission required")
}

fn language(snapshot: &Value) -> &str {
    snapshot["config"]["ui"]["language"]
        .as_str()
        .unwrap_or("en")
}

fn localized_paste_skip_title(lang: &str, reason: &str) -> String {
    let (zh, en) = if reason.contains("password") || reason.contains("secure") {
        ("密码框已保护", "Secure field")
    } else if reason.contains("Paste target changed") {
        ("输入焦点已切换", "Focus changed")
    } else if reason.contains("Permission to post") {
        ("缺少辅助功能权限", "Accessibility needed")
    } else if reason.contains("Could not verify") || reason.contains("original paste target") {
        ("无法确认输入目标", "Target unverified")
    } else if reason.contains("Clipboard ownership changed")
        || reason.contains("Clipboard changed")
        || reason.contains("Previous paste")
    {
        ("剪贴板已变更", "Clipboard changed")
    } else if ["Clipboard", "clipboard", "剪贴板"]
        .iter()
        .any(|marker| reason.contains(marker))
    {
        ("剪贴板无法备份", "Clipboard unavailable")
    } else {
        ("", "")
    };
    let (prefix, detail) = if lang == "zh" {
        ("自动粘贴已跳过", zh)
    } else {
        ("Automatic paste skipped", en)
    };
    if detail.is_empty() {
        prefix.into()
    } else {
        format!("{prefix} · {detail}")
    }
}

fn current(snapshot: &Value, event: &Value) -> bool {
    event.get("generation").is_none() || event["generation"] == snapshot["generation"]
}
fn recovered_text(snapshot: &Value, epoch: u64) -> Option<&str> {
    let result = &snapshot["last_result"];
    (result["generation"] == snapshot["generation"] && result["_ui_epoch"].as_u64() == Some(epoch))
        .then(|| result["text"].as_str())
        .flatten()
}
fn merge(target: &mut Value, source: &Value) {
    if let Some(object) = source.as_object() {
        for (key, value) in object {
            target[key] = value.clone();
        }
    }
}

#[cfg(any(test, feature = "ui-test"))]
async fn trace_provider(stream: tokio::net::TcpStream, transcript: &str) -> Result<()> {
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    let mut stream = BufReader::new(stream);
    let mut length = None;
    loop {
        let mut line = String::new();
        anyhow::ensure!(stream.read_line(&mut line).await? > 0);
        if line == "\r\n" {
            break;
        }
        let line = line.to_ascii_lowercase();
        anyhow::ensure!(!line.starts_with("authorization:"));
        if let Some(value) = line.strip_prefix("content-length:") {
            length = Some(value.trim().parse::<usize>()?);
        }
    }
    let mut request = vec![0; length.context("provider request length")?];
    stream.read_exact(&mut request).await?;
    assert_eq!(
        serde_json::from_slice::<Value>(&request)?["model"],
        "qwen3.5-omni-plus"
    );
    let body = json!({"choices":[{"message":{"content":transcript},"finish_reason":"stop"}],
                     "usage":{"input_tokens":1,"output_tokens":1}});
    let reply = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.to_string().len(),
    );
    stream.get_mut().write_all(reply.as_bytes()).await?;
    Ok(())
}

#[cfg(feature = "ui-test")]
mod lifecycle_tests;
#[cfg(feature = "ui-test")]
#[doc(hidden)]
pub use lifecycle_tests::{
    run_host_delivery_trace, run_host_lifecycle_checks, validate_host_delivery_trace,
};

fn audio_level_sample(params: &Value) -> (f64, Option<f64>) {
    (
        params["waveform_level"].as_f64().unwrap_or(0.0),
        params["rms"].as_f64(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bridge::ControlIntent;
    use vocal_more_backend::{application::Options, dictionary::Dictionary};

    #[test]
    fn paste_target_has_no_active_deadline_and_expires_once_closed() {
        let mut target = SessionPasteTarget {
            request: 1,
            epoch: 2,
            previous_generation: 3,
            generation: None,
            target: TargetBinding::Blocked("unused in lease test"),
            expires: None,
        };
        target.bind(2, 4);
        assert_eq!(target.generation, Some(4));
        let idle_at = Instant::now() + Duration::from_secs(24 * 60 * 60);
        assert!(target.is_live_at(idle_at));
        target.close_at(idle_at);
        target.close_at(idle_at + Duration::from_secs(1));
        let deadline = idle_at + CLOSED_SESSION_TARGET_LEASE;
        assert_eq!(target.expires, Some(deadline));
        assert!(target.is_live_at(deadline - Duration::from_millis(1)));
        assert!(!target.is_live_at(deadline));
    }

    #[test]
    fn paste_skip_titles_explain_known_reasons_in_chinese_and_english() {
        for (reasons, zh, en) in [
            (
                &["The focused control is a password or secure field"][..],
                "自动粘贴已跳过 · 密码框已保护",
                "Automatic paste skipped · Secure field",
            ),
            (
                &["Paste target changed"],
                "自动粘贴已跳过 · 输入焦点已切换",
                "Automatic paste skipped · Focus changed",
            ),
            (
                &["Permission to post paste events is unavailable"],
                "自动粘贴已跳过 · 缺少辅助功能权限",
                "Automatic paste skipped · Accessibility needed",
            ),
            (
                &[
                    "Could not verify the foreground window",
                    "Could not verify the focused text control",
                    "The original paste target could not be verified",
                ],
                "自动粘贴已跳过 · 无法确认输入目标",
                "Automatic paste skipped · Target unverified",
            ),
            (
                &[
                    "Clipboard ownership changed before paste",
                    "Clipboard changed while it was being checked",
                    "Previous paste is still reading the clipboard",
                ],
                "自动粘贴已跳过 · 剪贴板已变更",
                "Automatic paste skipped · Clipboard changed",
            ),
            (
                &["Could not read clipboard data", "无法写入系统剪贴板"],
                "自动粘贴已跳过 · 剪贴板无法备份",
                "Automatic paste skipped · Clipboard unavailable",
            ),
            (
                &["Platform integration is unavailable"],
                "自动粘贴已跳过",
                "Automatic paste skipped",
            ),
        ] {
            for reason in reasons {
                assert_eq!(localized_paste_skip_title("zh", reason), zh, "{reason}");
                assert_eq!(localized_paste_skip_title("en", reason), en, "{reason}");
            }
        }
    }

    #[tokio::test]
    async fn priority_capture_end_invalidates_older_bulk_begin() -> Result<()> {
        use crate::platform::HotkeyReplay;
        let data = tempfile::tempdir()?;
        let (_driver, commands, ui) = BackendDriver::start(Options::new(data.path().into()))?;
        let mut replay = HotkeyReplay::default();
        let now = Instant::now();
        replay.begin_capture(now);
        commands.request_checked("begin_hotkey_capture", json!({}))?;
        let end = commands.send_control(ControlIntent::EndHotkeyCapture { lease_id: 0 });
        let UiInput::Control(request) = ui.next().await? else {
            anyhow::bail!("bulk begin overtook lease end");
        };
        assert_eq!(request.id, end);
        replay.end_capture_request(&request);
        assert!(!replay.key_down(0, now, 1).0);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            if let UiInput::Bulk(UiEvent::Request(request)) =
                tokio::time::timeout_at(deadline, ui.next()).await??
            {
                assert_eq!(request.method, "begin_hotkey_capture");
                assert!(replay.begin_capture_request(&request, now).is_none());
                break;
            }
        }
        Ok(())
    }

    #[test]
    fn hotkey_press_shows_reversible_starting_capsule_before_backend_reply() -> Result<()> {
        let data = tempfile::tempdir()?;
        let (_driver, commands, ui) = BackendDriver::start(Options::new(data.path().into()))?;
        for intent in [
            ControlIntent::HotkeyPressed {
                gesture_id: 1,
                edge_ms: 1,
                admitted_at: Instant::now(),
            },
            ControlIntent::ToggleRecording {
                edge_ms: 2,
                admitted_at: Instant::now(),
            },
        ] {
            commands.send_control(intent);
            let ControlEvent::Intent(_, request) = ui.controls.try_recv()?;
            let snapshot = json!({"state":"idle","generation":0});
            let start = ProvisionalStart::for_request(&request, &snapshot, &commands)
                .expect("show starting on admission");
            assert_eq!(start.request_id, request.id);
            assert_eq!(start.admitted_at, request.admitted_at);
            assert!(
                !start
                    .resolved_by(&json!({"state":"idle","_ui_epoch":request.epoch,"generation":0}))
            );
            assert!(start.resolved_by(
                &json!({"state":"starting","_ui_epoch":request.epoch,"generation":1})
            ));
        }
        Ok(())
    }

    #[test]
    fn ignored_or_failed_start_rolls_back_reversible_starting_capsule() {
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        };

        for (result, failed) in [(json!({"ignored":true}), false), (Value::Null, true)] {
            let mut provisional = Some(ProvisionalStart {
                request_id: 7,
                epoch: 3,
                admitted_at: Instant::now(),
                previous_generation: 0,
            });
            let response =
                json!({"request_id":7,"_ui_epoch":3,"method":"hotkey_pressed","result":result});
            let released = Arc::new(AtomicBool::new(false));
            let on_drop = released.clone();
            let idle = json!("idle");
            let mut guard = None;
            sync_activity(
                &mut guard,
                dictation_activity_needed(&idle, &provisional),
                || ActivityGuard::new(move || on_drop.store(true, Ordering::Relaxed)),
            );
            assert!(guard.is_some());
            assert!(provisional.is_some_and(|start| start.ended_by(&response, failed)));
            assert!(take_provisional_start(&mut provisional, 7));
            sync_activity(
                &mut guard,
                dictation_activity_needed(&idle, &provisional),
                || panic!("rolled-back start reacquired activity"),
            );
            assert!(released.load(Ordering::Relaxed));
            assert!(guard.is_none());
        }
    }

    #[test]
    fn show_settings_opens_from_cached_snapshot_without_waiting_for_refresh_devices() {
        let (open_now, refresh) = settings_open_plan(&json!({"config":{}}), "dictionary", true);
        assert!(open_now);
        assert!(matches!(
            refresh,
            [("refresh_devices", None), ("snapshot", None)]
        ));
        let (open_now, refresh) = settings_open_plan(&json!({}), "dictionary", true);
        assert!(!open_now);
        assert!(matches!(
            refresh,
            [("refresh_devices", None), ("snapshot", Some(Pending::SnapshotForSettings(tab, true)))]
                if tab == "dictionary"
        ));
        assert!(settings_handles("icloud_sync_changed"));
    }

    #[test]
    fn delayed_snapshot_cannot_restore_learning_records_after_newer_clear_event() {
        let mut revision = 1;
        let mut cached = json!({"dictionary_learning_records":[{"id":"cleared"}]});
        let clear = json!({"learning_snapshot_revision":2,"records":[]});
        assert!(accept_learning_revision(&mut revision, &clear));
        cached["dictionary_learning_records"] = clear["records"].clone();

        let mut delayed = json!({"learning_snapshot_revision":1,
            "dictionary_learning_records":[{"id":"cleared"}],"devices":[{"id":"new"}]});
        guard_learning_snapshot(&mut revision, &cached, &mut delayed);
        assert_eq!(delayed["dictionary_learning_records"], json!([]));
        assert_eq!(delayed["learning_snapshot_revision"], 2);
        assert_eq!(delayed["devices"], json!([{"id":"new"}]));
        assert!(!accept_learning_revision(
            &mut revision,
            &json!({"learning_snapshot_revision":1,"records":[{"id":"cleared"}]})
        ));
    }

    #[test]
    fn delayed_host_snapshot_keeps_rollback_and_newer_hotkey_config() {
        let stale = json!({"config_revision":2,"api_key_set":true,
            "config":{"hotkey":{"active_hotkeys":["fn"]}},"devices_revision":2});
        for (revision, hotkeys) in [(3, json!([])), (4, json!(["double_cmd"]))] {
            let cached = json!({"config_revision":revision,"api_key_set":false,
                "config":{"hotkey":{"active_hotkeys":hotkeys}},"devices_revision":1});
            let mut incoming = stale.clone();
            assert!(!guard_config_snapshot(&cached, &mut incoming));
            for field in ["config", "api_key_set", "config_revision"] {
                assert_eq!(incoming[field], cached[field], "{field}");
            }
            assert_eq!(incoming["devices_revision"], 2);
        }
    }

    const TRACE_TRANSCRIPT: &str = "trace fixture words";
    const TRACE_API_KEY: &str = "synthetic-key-must-not-appear-in-gesture-trace";

    async fn trace_event(
        ui: &crate::bridge::UiReceivers,
        event: &str,
        matches: impl Fn(&Value) -> bool,
    ) -> Result<Value> {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let UiEvent::Backend { method, params, .. } = ui.events.recv().await? {
                    anyhow::ensure!(
                        !["rpc_error", "backend_disconnected", "error"].contains(&method.as_str()),
                        "{method}: {params}"
                    );
                    if method == event && matches(&params) {
                        return Ok(params);
                    }
                }
            }
        })
        .await
        .with_context(|| format!("waiting for {event}"))?
    }

    async fn trace_call(
        driver: &BackendDriver,
        commands: &CommandSink,
        ui: &crate::bridge::UiReceivers,
        method: &str,
        params: Value,
    ) -> Result<Value> {
        let id = commands.request_checked(method, params)?;
        let request = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let UiEvent::Request(request) = ui.events.recv().await? {
                    return Ok::<_, anyhow::Error>(request);
                }
            }
        })
        .await??;
        assert_eq!(request.id, id);
        driver.send(request);
        Ok(
            trace_event(ui, "rpc_response", |params| params["request_id"] == id).await?["result"]
                .clone(),
        )
    }

    async fn run_single_gesture_trace() -> Result<()> {
        use vocal_more_backend::{config::ConfigRepository, provider::Endpoints};
        diagnostics::init();
        let data = tempfile::tempdir()?;
        let mut config = ConfigRepository::open(&data.path().join("config.yaml"))?;
        for (key, value) in [
            ("asr.model", json!("qwen3.5-omni-plus")),
            ("enable_polish", json!(false)),
            ("dictionary_learning.enabled", json!(true)),
        ] {
            config.update(key, &value)?;
        }

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?;
        let provider = tokio::spawn(async move {
            trace_provider(listener.accept().await?.0, TRACE_TRANSCRIPT).await
        });
        let mut options = Options::new(data.path().into());
        options.allow_test_sources = true;
        options.environment_key = Some(TRACE_API_KEY.into());
        options.endpoints =
            Endpoints::loopback(&format!("http://{address}"), &format!("ws://{address}"))?;
        let (driver, commands, ui) = BackendDriver::start(options)?;
        trace_event(&ui, "initialized", |_| true).await?;
        trace_call(
            &driver,
            &commands,
            &ui,
            "set_config",
            json!({"key":"asr.model","value":"qwen3.5-omni-plus"}),
        )
        .await?;
        let mut quartz = platform::QuartzReplay::new(commands.clone());

        quartz.edge(true)?;
        let ControlEvent::Intent(ControlIntent::HotkeyPressed { gesture_id: 1, .. }, mut press) =
            ui.controls.try_recv()?
        else {
            anyhow::bail!("missing Quartz press");
        };
        assert_eq!(press.params["gesture_id"], 1);
        press.params["source"] = json!({"kind":"stream"});
        let press_id = press.id;
        driver.send_control(press);
        let accepted = trace_event(&ui, "rpc_response", |params| {
            params["request_id"] == press_id
        })
        .await?;
        let generation = accepted["result"]["generation"]
            .as_u64()
            .context("accepted generation")?;
        let call = |method, params| trace_call(&driver, &commands, &ui, method, params);
        // Submit enough PCM for file ASR and wait for the recording event
        // before emitting the physical release, regardless of host load.
        let pcm = STANDARD.encode([1u8; 1280]);
        for i in 0..5 {
            call("append", json!({"generation":generation,"pcm_base64":pcm})).await?;
            if i == 0 {
                trace_event(&ui, "audio_level", |params| {
                    params["generation"] == generation
                })
                .await?;
            }
        }

        quartz.edge(false)?;
        let ControlEvent::Intent(ControlIntent::HotkeyReleased { gesture_id: 1, .. }, release) =
            ui.controls.try_recv()?
        else {
            anyhow::bail!("missing Quartz release");
        };
        assert_eq!(release.params["gesture_id"], 1);
        driver.send_control(release);
        let final_result = trace_event(&ui, "final_result", |params| {
            params["generation"] == generation
        })
        .await?;
        let paste = trace_event(&ui, "paste_requested", |params| {
            params["generation"] == generation
        })
        .await?;
        assert_eq!(final_result["text"], TRACE_TRANSCRIPT);
        assert_eq!(paste["recording_id"], final_result["recording_id"]);
        call("flush_recording_saves", json!({})).await?;
        let history = call("list_recordings", json!({})).await?;
        assert_eq!(history[0]["id"], final_result["recording_id"]);
        assert_eq!(history[0]["transcript"], TRACE_TRANSCRIPT);
        assert_eq!(history[0]["status"], "success");

        let token = &paste["token"];
        let claimed = call("claim_paste", json!({"token":token})).await?;
        assert_eq!(claimed["generation"], generation);
        let snapshot = |value| {
            json!({
                "pid":42,"target_id":"trace-editor","value":value,"app_bundle_id":"com.example.trace-editor",
                "app_name":"Fixture Editor","is_secure":false,"selection_start":0,"selection_length":0
            })
        };
        let prepared = call(
            "prepare_paste_observation",
            json!({"token":token,"snapshot":snapshot("")}),
        )
        .await?;
        let observation = prepared["observation_id"]
            .as_str()
            .context("missing observation")?;
        // The fixture recipient consumes the claimed payload. Its AX snapshots
        // go through the real bounded observation projector.
        let recipient = claimed["text"].as_str().context("missing paste text")?;
        let poll = trace_event(&ui, "observation_poll", |params| {
            params["observation_id"] == observation
        })
        .await?;
        let observed = call(
            "poll_observation",
            json!({"observation_id":observation,
            "poll_seq":poll["poll_seq"], "focused":snapshot(recipient)}),
        )
        .await?;
        assert_ne!(observed["stale"], true);
        call(
            "finish_observation",
            json!({"observation_id":observation,
            "focused":snapshot("Trace fixture words")}),
        )
        .await?;
        assert_eq!(recipient, TRACE_TRANSCRIPT);
        diagnostics::record(Stage::RecipientRead, Duration::ZERO);
        provider.await??;

        let quit = QuitTrace::start();
        driver.close();
        tokio::time::timeout(Duration::from_secs(5), async {
            while !driver.finished() {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await?;
        assert!(!driver.shutdown_failures().any());
        quit.complete();
        Ok(())
    }

    #[tokio::test]
    async fn single_quartz_gesture_through_recipient_and_quit_has_content_free_trace() -> Result<()>
    {
        use std::{io::Read, process::Stdio};
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        const CHILD: &str = "VOCAL_MORE_DESKTOP_TRACE_CHILD";
        if std::env::var_os(CHILD).is_some() {
            run_single_gesture_trace().await?;
            // Keep the trace worker alive until the parent has read its output.
            let mut ack = [0];
            std::io::stdin().read_exact(&mut ack)?;
            assert_eq!(ack, [1]);
            return Ok(());
        }

        let mut child = tokio::process::Command::new(std::env::current_exe()?)
            .args([
                "--exact",
                "host::tests::single_quartz_gesture_through_recipient_and_quit_has_content_free_trace",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .env("VOCAL_MORE_TRACE_TIMINGS", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()?;
        let mut ack = child.stdin.take().context("fixture stdin")?;
        let mut lines = BufReader::new(child.stderr.take().context("fixture stderr")?).lines();
        let expected = [
            "physical_edge",
            "accepted_generation",
            "first_pcm",
            "physical_edge",
            "stop_admitted",
            "last_pcm",
            "wav_sealed",
            "provider_final",
            "paste_claim",
            "ax_projection",
            "recipient_read",
            "quit_start",
            "quit_complete",
        ];
        let mut index = 0;
        let mut saw_result_durable = false;
        let mut last = 0;
        let mut child_errors = Vec::new();
        tokio::time::timeout(Duration::from_secs(20), async {
            while let Some(line) = lines.next_line().await? {
                for secret in [TRACE_TRANSCRIPT, "Trace fixture words", TRACE_API_KEY] {
                    assert!(!line.contains(secret), "trace leaked fixture content");
                }
                let Some(timing) = line.strip_prefix("vocal_more_timing stage=") else {
                    child_errors.push(line);
                    continue;
                };
                let fields: Vec<_> = timing.split_ascii_whitespace().collect();
                assert_eq!(fields.len(), 3, "{line}");
                let elapsed: f64 = fields[1]
                    .strip_prefix("elapsed_ms=")
                    .context("elapsed")?
                    .parse()?;
                let timestamp: u64 = fields[2]
                    .strip_prefix("timestamp_ms=")
                    .context("timestamp")?
                    .parse()?;
                assert!(
                    elapsed.is_finite() && elapsed >= 0.0 && timestamp >= last,
                    "{line}"
                );
                last = timestamp;
                if fields[0] == "result_durable" {
                    saw_result_durable = true;
                }
                if expected.contains(&fields[0]) {
                    assert_eq!(expected.get(index), Some(&fields[0]), "{line}");
                    if fields[0] == "physical_edge" {
                        assert!(elapsed >= if index == 0 { 400.0 } else { 30.0 }, "{line}");
                    }
                    index += 1;
                    if index == expected.len() {
                        ack.write_all(&[1]).await?;
                    }
                }
            }
            assert!(
                child.wait().await?.success(),
                "fixture child failed: {}",
                child_errors.join("\n")
            );
            assert_eq!(index, expected.len());
            assert!(saw_result_durable, "missing async result_durable stage");
            Ok::<_, anyhow::Error>(())
        })
        .await
        .with_context(|| format!("waiting for trace stage {:?}", expected.get(index)))??;
        Ok(())
    }

    #[test]
    fn shutdown_notice_ignores_directory_sync_uncertainty() {
        let failures = ShutdownFailures {
            durability_uncertain_writes: 1,
            ..ShutdownFailures::default()
        };
        assert_eq!(shutdown_notice("en", failures), None);
    }

    #[test]
    fn quit_after_flushing_audio_preserves_the_already_dequeued_durable_edit() -> Result<()> {
        let data = tempfile::tempdir()?;
        let (driver, commands, ui) = BackendDriver::start(Options::new(data.path().into()))?;
        assert!(matches!(
            ui.events.recv_blocking()?,
            UiEvent::Backend { method, .. } if method == "initialized"
        ));
        while !matches!(ui.events.recv_blocking()?, UiEvent::Backend { method, .. } if method == "environment_changed")
        {
        }
        assert!(commands.emit("audio_level", json!({"rms":0.1})));
        let edit =
            commands.request_checked("add_dict_entry", json!({"term":"held during quit"}))?;
        let wave = ui.events.try_recv()?;
        let held = ui.events.try_recv()?;
        assert!(matches!(&held, UiEvent::Request(request) if request.id == edit));
        commands.request("platform_quit", json!({}));

        let mut processed = Vec::new();
        dispatch_ui_pair(Some(wave), held, |event, poll| {
            if !processed.contains(&"quit") {
                match event {
                    UiEvent::Request(request) => {
                        driver.send(request);
                        processed.push("edit");
                    }
                    UiEvent::Backend { method, .. } => {
                        assert_eq!(method, "audio_level");
                        processed.push("audio");
                    }
                }
            }
            if poll && commands.take_quit_request() {
                driver.close();
                processed.push("quit");
            }
        });
        assert_eq!(processed, ["audio", "edit", "quit"]);
        let deadline = Instant::now() + Duration::from_secs(5);
        while !driver.finished() {
            anyhow::ensure!(Instant::now() < deadline, "fixture did not finish shutdown");
            std::thread::sleep(Duration::from_millis(1));
        }
        let dictionary = Dictionary::open(&data.path().join("dictionary.yaml"))?;
        assert_eq!(dictionary.entries[0].term, "held during quit");
        Ok(())
    }

    #[test]
    fn revoked_and_ignored_starts_leave_screen_context_available_for_the_next_start() -> Result<()>
    {
        let data = tempfile::tempdir()?;
        let (_driver, commands, ui) = BackendDriver::start(Options::new(data.path().into()))?;
        assert!(matches!(
            ui.events.recv_blocking()?,
            UiEvent::Backend { method, .. } if method == "initialized"
        ));
        while !matches!(ui.events.recv_blocking()?, UiEvent::Backend { method, .. } if method == "environment_changed")
        {
        }
        let start = || -> Result<Request> {
            let id = commands.request("start", json!({}));
            let UiEvent::Request(request) = ui.events.try_recv()? else {
                panic!("missing start request");
            };
            assert_eq!(request.id, id);
            Ok(request)
        };
        let mut revoked = start()?;
        commands.request("cancel", json!({}));
        let mut screen = None;
        assert!(!ScreenSession::reserve(
            &mut screen,
            &mut revoked,
            &commands
        ));
        assert!(screen.is_none());
        assert!(revoked.params.get("screen_context").is_none());

        let mut ignored = start()?;
        assert!(ScreenSession::reserve(&mut screen, &mut ignored, &commands));
        assert!(!ScreenSession::complete_start(
            &mut screen,
            ignored.id,
            None
        ));
        assert!(screen.is_none());
        let mut next = start()?;
        assert_eq!(ignored.epoch, next.epoch);
        assert!(ScreenSession::reserve(&mut screen, &mut next, &commands));
        assert!(!ScreenSession::complete_start(
            &mut screen,
            ignored.id,
            None
        ));
        assert!(ScreenSession::complete_start(
            &mut screen,
            next.id,
            Some(17)
        ));
        assert!(
            matches!(screen, Some(slot) if slot.request == next.id && slot.generation == Some(17))
        );
        Ok(())
    }

    fn screen() -> ScreenSession {
        let now = Instant::now();
        ScreenSession {
            request: 102,
            epoch: 3,
            generation: None,
            pending_frame: None,
            dedup: ScreenDedup::default(),
            started: now,
            last_capture: now,
        }
    }
    #[test]
    fn active_screen_requests_a_two_second_wake_even_without_other_platform_work() {
        let mut session = screen();
        assert_eq!(session.capture_deadline("starting", session.started), None);
        session.generation = Some(8);
        assert_eq!(
            session.capture_deadline("recording", session.started),
            Some(session.started + Duration::from_secs(2))
        );
        assert_eq!(
            session.capture_deadline("processing", session.started),
            None
        );
        assert_eq!(
            session.capture_deadline("recording", session.started + Duration::from_secs(230)),
            None
        );
    }

    #[test]
    fn screen_fingerprint_advances_only_on_an_accepted_receipt() {
        let mut dedup = ScreenDedup::default();
        let submitted = (
            ScreenSource::Window(1),
            [7; platform::screen::FINGERPRINT_LEN],
        );
        // A dropped handoff never even produces a receipt.
        assert_eq!(dedup.0, None);
        dedup.confirm(Some(submitted), false);
        assert_eq!(dedup.0, None);
        dedup.confirm(Some(submitted), true);
        dedup.confirm(
            Some((
                ScreenSource::Window(2),
                [11; platform::screen::FINGERPRINT_LEN],
            )),
            false,
        );
        assert_eq!(dedup.0, Some(submitted));
        assert_eq!(screen().dedup.0, None);
    }

    fn screen_job(serial: u64, request: u64, epoch: u64) -> ScreenJob {
        ScreenJob {
            serial,
            request,
            epoch,
            generation: None,
            initial: true,
            previous: None,
            excluded_bundle_ids: Vec::new(),
        }
    }

    #[test]
    fn screen_reply_slot_retains_only_the_latest_bounded_frame() {
        let (latest, replies) = screen_reply_slot();
        for serial in 1..=100 {
            let dropped = latest
                .force_send(ScreenReply {
                    job: screen_job(serial, 102, 3),
                    frame: Ok(Some((
                        CapturedFrame {
                            jpeg: vec![serial as u8; platform::MAX_JPEG_BYTES],
                            jpeg_base64: String::new(),
                            fingerprint: None,
                            bundle_id: None,
                        },
                        ScreenSource::Window(1),
                    ))),
                })
                .unwrap();
            assert_eq!(
                dropped.map(|reply| reply.job.serial),
                (serial > 1).then_some(serial - 1)
            );
            assert_eq!(replies.len(), 1);
        }
        let reply = replies.try_recv().unwrap();
        assert_eq!(reply.job.serial, 100);
        assert_eq!(
            reply.frame.unwrap().unwrap().0.jpeg.len(),
            platform::MAX_JPEG_BYTES
        );
        assert!(replies.is_empty());
    }

    #[test]
    fn old_initial_frame_cannot_attach_to_new_start_even_with_equal_epoch() {
        let session = screen();
        assert!(!session.matches_frame(&screen_job(1, 101, 3)));
        assert!(session.matches_frame(&screen_job(2, 102, 3)));
        assert!(!session.matches_frame(&screen_job(3, 102, 1)));
    }
    #[test]
    fn first_image_is_retained_until_start_generation_is_known_and_consumed_once() {
        let mut session = screen();
        session.pending_frame = Some((
            CapturedFrame {
                jpeg: b"fixture-jpeg".to_vec(),
                jpeg_base64: String::new(),
                fingerprint: None,
                bundle_id: None,
            },
            ScreenSource::Window(1),
        ));
        assert!(session.take_pending_frame().is_none());
        session.generation = Some(8);
        let (generation, (frame, _)) = session.take_pending_frame().unwrap();
        assert_eq!(generation, 8);
        assert_eq!(frame.jpeg, b"fixture-jpeg");
        assert!(session.take_pending_frame().is_none());
    }
    #[test]
    fn resync_recovers_dropped_final_text_only_from_the_current_session() {
        let snapshot = json!({"generation":8,"last_result":{
            "generation":8,"_ui_epoch":3,"text":"Recovered transcription"}});
        assert_eq!(
            recovered_text(&snapshot, 3),
            Some("Recovered transcription")
        );
        assert_eq!(recovered_text(&snapshot, 4), None);
        let stale = json!({"generation":9,"last_result":snapshot["last_result"]});
        assert_eq!(recovered_text(&stale, 3), None);
    }
    #[test]
    fn delayed_snapshot_with_same_config_revision_never_overwrites_newer_effective_excluded() {
        let cached = json!({
            "config_revision": 5,
            "effective_excluded_rev": 2,
            "effective_excluded_bundle_ids": ["com.example.a", "com.example.overflow280"]
        });
        let mut delayed_snapshot = json!({
            "config_revision": 5,
            "effective_excluded_rev": 1,
            "effective_excluded_bundle_ids": ["com.example.a"]
        });
        assert!(guard_config_snapshot(&cached, &mut delayed_snapshot));
        assert!(!guard_effective_excluded(&cached, &mut delayed_snapshot));
        assert_eq!(delayed_snapshot["effective_excluded_rev"], 2);
        assert_eq!(
            delayed_snapshot["effective_excluded_bundle_ids"],
            json!(["com.example.a", "com.example.overflow280"])
        );
    }
    #[test]
    fn rapid_second_toggle_finish_releases_its_activity_marker() {
        let marker = ProvisionalStart {
            request_id: 2,
            epoch: 2,
            admitted_at: Instant::now(),
            previous_generation: 0,
        };
        assert!(!marker.ended_by(
            &json!({"request_id":1,"_ui_epoch":1,"method":"toggle_recording",
                "result":{"ok":true,"generation":8}}),
            false,
        ));
        // A finish has no new generation, even if session events carry an older epoch.
        assert!(marker.ended_by(
            &json!({"request_id":2,"_ui_epoch":2,"method":"toggle_recording",
                "result":{"ok":true}}),
            false,
        ));
    }

    #[test]
    fn successful_start_reply_matches_ownership_without_rejecting_it() {
        let marker = ProvisionalStart {
            request_id: 2,
            epoch: 2,
            admitted_at: Instant::now(),
            previous_generation: 0,
        };
        assert!(!marker.ended_by(
            &json!({"request_id":2,"_ui_epoch":2,"method":"hotkey_pressed",
                "result":{"ok":true,"generation":8}}),
            false,
        ));
    }

    #[test]
    fn foreign_or_failed_hotkey_responses_preserve_request_ownership() {
        let marker = ProvisionalStart {
            request_id: 2,
            epoch: 2,
            admitted_at: Instant::now(),
            previous_generation: 0,
        };
        for response in [
            json!({"request_id":1,"_ui_epoch":2,"method":"hotkey_pressed"}),
            json!({"request_id":2,"_ui_epoch":1,"method":"hotkey_pressed"}),
            json!({"request_id":2,"_ui_epoch":2,"method":"set_config"}),
        ] {
            assert!(!marker.ended_by(&response, true));
        }
        assert!(marker.ended_by(
            &json!({"request_id":2,"_ui_epoch":2,"method":"hotkey_pressed"}),
            true,
        ));
    }

    #[test]
    fn post_paste_observation_requires_same_bound_ax_field_and_skips_on_field_switch() {
        // Same field in same app with observe_correction=true and pasted=true -> observe.
        assert_eq!(
            select_post_paste_identity(true, true, Some(&"field-a"), Some(&"field-a"), |a, b| a
                == b),
            Some("field-a")
        );
        // Switching to a different input field in the same app -> paste still succeeds,
        // observation is skipped for safety so we never learn from the wrong field.
        assert_eq!(
            select_post_paste_identity(true, true, Some(&"field-a"), Some(&"field-b"), |a, b| a
                == b),
            None
        );
        // Session bound to non-text PidAndWindow or missing live AX target -> skip observation.
        assert_eq!(
            select_post_paste_identity(true, true, None, Some(&"field-a"), |a, b| a == b),
            None
        );
        assert_eq!(
            select_post_paste_identity(true, true, Some(&"field-a"), None, |a, b| a == b),
            None
        );
        // Paste failed or observe_correction=false -> skip observation even on same field.
        assert_eq!(
            select_post_paste_identity(true, false, Some(&"field-a"), Some(&"field-a"), |a, b| a
                == b),
            None
        );
        assert_eq!(
            select_post_paste_identity(false, true, Some(&"field-a"), Some(&"field-a"), |a, b| a
                == b),
            None
        );
    }

    #[test]
    fn paste_work_has_zero_pre_paste_ax_wait_state() {
        let work = PasteWork {
            data: json!({"generation": 8, "observe_correction": true, "text": "hello"}),
            epoch: 3,
            bound_identity: None,
            observe_identity: None,
        };
        assert_eq!(work.epoch, 3);
        assert!(work.bound_identity.is_none());
        assert!(work.observe_identity.is_none());
    }

    #[test]
    fn cursor_context_reserve_attaches_await_flag_and_ignores_revoked_starts() -> Result<()> {
        let data = tempfile::tempdir()?;
        let (_driver, commands, ui) = BackendDriver::start(Options::new(data.path().into()))?;
        assert!(matches!(
            ui.events.recv_blocking()?,
            UiEvent::Backend { method, .. } if method == "initialized"
        ));
        while !matches!(ui.events.recv_blocking()?, UiEvent::Backend { method, .. } if method == "environment_changed")
        {
        }
        let start = || -> Result<Request> {
            let id = commands.request("start", json!({}));
            let UiEvent::Request(request) = ui.events.try_recv()? else {
                panic!("missing start request");
            };
            assert_eq!(request.id, id);
            Ok(request)
        };

        let mut revoked = start()?;
        commands.request("cancel", json!({}));
        let mut cursor = None;
        assert!(!CursorContextSession::reserve(
            &mut cursor,
            &mut revoked,
            &commands,
            ContextCaptureMode::Full,
        ));
        assert!(cursor.is_none());
        assert!(revoked.params.get("await_cursor_context").is_none());

        let mut first = start()?;
        assert!(CursorContextSession::reserve(
            &mut cursor,
            &mut first,
            &commands,
            ContextCaptureMode::Full,
        ));
        assert_eq!(first.params["await_cursor_context"], json!(true));

        let mut duplicate = start()?;
        assert!(!CursorContextSession::reserve(
            &mut cursor,
            &mut duplicate,
            &commands,
            ContextCaptureMode::Full,
        ));
        assert!(duplicate.params.get("await_cursor_context").is_none());

        CursorContextSession::complete_start(&mut cursor, first.id, None);
        assert!(cursor.is_none());

        let mut next = start()?;
        assert!(CursorContextSession::reserve(
            &mut cursor,
            &mut next,
            &commands,
            ContextCaptureMode::Full,
        ));
        assert_eq!(next.params["await_cursor_context"], json!(true));
        Ok(())
    }

    #[test]
    fn privacy_only_context_capture_runs_without_await_delay_and_strips_cursor_text() -> Result<()>
    {
        assert_eq!(
            context_capture_mode(&json!({
                "config": {
                    "cursor_context_enabled": false,
                    "semantic_memory": {"enabled": false},
                    "screen_context_enabled": false,
                }
            })),
            None
        );
        assert_eq!(
            context_capture_mode(&json!({
                "config": {
                    "cursor_context_enabled": true,
                    "semantic_memory": {"enabled": false},
                    "screen_context_enabled": false,
                }
            })),
            Some(ContextCaptureMode::Full)
        );
        assert_eq!(
            context_capture_mode(&json!({
                "config": {
                    "cursor_context_enabled": false,
                    "semantic_memory": {"enabled": true},
                    "screen_context_enabled": false,
                }
            })),
            Some(ContextCaptureMode::PrivacyOnly)
        );
        assert_eq!(
            context_capture_mode(&json!({
                "config": {
                    "cursor_context_enabled": false,
                    "semantic_memory": {"enabled": false},
                    "screen_context_enabled": true,
                }
            })),
            Some(ContextCaptureMode::PrivacyOnly)
        );

        let data = tempfile::tempdir()?;
        let (_driver, commands, ui) = BackendDriver::start(Options::new(data.path().into()))?;
        assert!(matches!(
            ui.events.recv_blocking()?,
            UiEvent::Backend { method, .. } if method == "initialized"
        ));
        while !matches!(ui.events.recv_blocking()?, UiEvent::Backend { method, .. } if method == "environment_changed")
        {
        }
        let start = || -> Result<Request> {
            let id = commands.request("start", json!({}));
            let UiEvent::Request(request) = ui.events.try_recv()? else {
                panic!("missing start request");
            };
            assert_eq!(request.id, id);
            Ok(request)
        };

        let mut cursor = None;
        let mut req = start()?;
        assert!(CursorContextSession::reserve(
            &mut cursor,
            &mut req,
            &commands,
            ContextCaptureMode::PrivacyOnly,
        ));
        // Must NOT delay audio/WS startup when cursor_context_enabled is false.
        assert!(req.params.get("await_cursor_context").is_none());
        CursorContextSession::complete_start(&mut cursor, req.id, Some(31));
        assert!(CursorContextSession::capture(
            &mut cursor,
            &json!({
                "request_id": {"request": req.id, "epoch": req.epoch},
                "snapshot": {
                    "app_bundle_id": "Com.1Password.1Password",
                    "app_name": "1Password",
                    "is_secure": true,
                    "excluded": true,
                    "window_title": "Vault",
                    "before_cursor": "secret",
                    "after_cursor": "more",
                    "selected_text": "pin",
                }
            }),
            commands.paste_epoch()
        ));
        assert_eq!(
            CursorContextSession::take_if_ready(&mut cursor, commands.paste_epoch()),
            Some((
                31,
                json!({
                    "app_bundle_id": "Com.1Password.1Password",
                    "app_name": "1Password",
                    "is_secure": true,
                    "excluded": true,
                })
            ))
        );
        assert!(cursor.is_none());

        // Failed / null capture in PrivacyOnly mode resolves cleanly without sending a no-op RPC.
        let mut req = start()?;
        assert!(CursorContextSession::reserve(
            &mut cursor,
            &mut req,
            &commands,
            ContextCaptureMode::PrivacyOnly,
        ));
        CursorContextSession::fail_capture(&mut cursor, req.id, req.epoch);
        CursorContextSession::complete_start(&mut cursor, req.id, Some(32));
        assert_eq!(
            CursorContextSession::take_if_ready(&mut cursor, commands.paste_epoch()),
            None
        );
        assert!(cursor.is_none());
        Ok(())
    }

    #[test]
    fn cursor_context_null_and_failed_capture_resolve_once_generation_binds_and_respect_cancel()
    -> Result<()> {
        let data = tempfile::tempdir()?;
        let (_driver, commands, ui) = BackendDriver::start(Options::new(data.path().into()))?;
        assert!(matches!(
            ui.events.recv_blocking()?,
            UiEvent::Backend { method, .. } if method == "initialized"
        ));
        while !matches!(ui.events.recv_blocking()?, UiEvent::Backend { method, .. } if method == "environment_changed")
        {
        }
        let start = || -> Result<Request> {
            let id = commands.request("start", json!({}));
            let UiEvent::Request(request) = ui.events.try_recv()? else {
                panic!("missing start request");
            };
            assert_eq!(request.id, id);
            Ok(request)
        };

        let mut cursor = None;

        // Null snapshot arriving before generation binds resolves as soon as generation arrives.
        let mut req = start()?;
        assert!(CursorContextSession::reserve(
            &mut cursor,
            &mut req,
            &commands,
            ContextCaptureMode::Full,
        ));
        assert!(CursorContextSession::capture(
            &mut cursor,
            &json!({"request_id": {"request": req.id, "epoch": req.epoch}, "snapshot": null}),
            commands.paste_epoch()
        ));
        assert_eq!(
            CursorContextSession::take_if_ready(&mut cursor, commands.paste_epoch()),
            None
        );
        CursorContextSession::complete_start(&mut cursor, req.id, Some(17));
        assert_eq!(
            CursorContextSession::take_if_ready(&mut cursor, commands.paste_epoch()),
            Some((17, Value::Null))
        );
        assert!(cursor.is_none());

        // Null snapshot arriving after generation binds resolves immediately.
        let mut req = start()?;
        assert!(CursorContextSession::reserve(
            &mut cursor,
            &mut req,
            &commands,
            ContextCaptureMode::Full,
        ));
        CursorContextSession::complete_start(&mut cursor, req.id, Some(18));
        assert!(CursorContextSession::capture(
            &mut cursor,
            &json!({"request_id": {"request": req.id, "epoch": req.epoch}, "snapshot": null}),
            commands.paste_epoch()
        ));
        assert_eq!(
            CursorContextSession::take_if_ready(&mut cursor, commands.paste_epoch()),
            Some((18, Value::Null))
        );
        assert!(cursor.is_none());

        // Failed capture_context resolves with null once generation binds.
        let mut req = start()?;
        assert!(CursorContextSession::reserve(
            &mut cursor,
            &mut req,
            &commands,
            ContextCaptureMode::Full,
        ));
        CursorContextSession::fail_capture(&mut cursor, req.id, req.epoch);
        assert_eq!(
            CursorContextSession::take_if_ready(&mut cursor, commands.paste_epoch()),
            None
        );
        CursorContextSession::complete_start(&mut cursor, req.id, Some(19));
        assert_eq!(
            CursorContextSession::take_if_ready(&mut cursor, commands.paste_epoch()),
            Some((19, Value::Null))
        );
        assert!(cursor.is_none());

        // Cancel revokes the epoch so stale captures never send update_session_context.
        let mut req = start()?;
        assert!(CursorContextSession::reserve(
            &mut cursor,
            &mut req,
            &commands,
            ContextCaptureMode::Full,
        ));
        CursorContextSession::complete_start(&mut cursor, req.id, Some(20));
        commands.request("cancel", json!({}));
        assert!(!CursorContextSession::capture(
            &mut cursor,
            &json!({"request_id": {"request": req.id, "epoch": req.epoch}, "snapshot": null}),
            commands.paste_epoch()
        ));
        assert_eq!(
            CursorContextSession::take_if_ready(&mut cursor, commands.paste_epoch()),
            None
        );
        assert!(cursor.is_none());

        // Cancel after capture but before generation also drops the stale update.
        let mut req = start()?;
        assert!(CursorContextSession::reserve(
            &mut cursor,
            &mut req,
            &commands,
            ContextCaptureMode::Full,
        ));
        assert!(CursorContextSession::capture(
            &mut cursor,
            &json!({"request_id": {"request": req.id, "epoch": req.epoch}, "snapshot": {"app_name": "Notes"}}),
            commands.paste_epoch()
        ));
        commands.request("cancel", json!({}));
        CursorContextSession::complete_start(&mut cursor, req.id, Some(21));
        assert_eq!(
            CursorContextSession::take_if_ready(&mut cursor, commands.paste_epoch()),
            None
        );
        assert!(cursor.is_none());

        Ok(())
    }

    #[test]
    fn cursor_context_two_phase_delivers_fast_then_enriched_and_drops_followup_on_cancel()
    -> Result<()> {
        let data = tempfile::tempdir()?;
        let (_driver, commands, ui) = BackendDriver::start(Options::new(data.path().into()))?;
        assert!(matches!(
            ui.events.recv_blocking()?,
            UiEvent::Backend { method, .. } if method == "initialized"
        ));
        while !matches!(ui.events.recv_blocking()?, UiEvent::Backend { method, .. } if method == "environment_changed")
        {
        }
        let start = || -> Result<Request> {
            let id = commands.request("start", json!({}));
            let UiEvent::Request(request) = ui.events.try_recv()? else {
                panic!("missing start request");
            };
            assert_eq!(request.id, id);
            Ok(request)
        };

        let mut cursor = None;
        let mut req = start()?;
        assert!(CursorContextSession::reserve(
            &mut cursor,
            &mut req,
            &commands,
            ContextCaptureMode::Full,
        ));
        CursorContextSession::complete_start(&mut cursor, req.id, Some(41));

        // Phase A fast capture delivers immediately while keeping the slot open for Phase B.
        assert!(CursorContextSession::capture(
            &mut cursor,
            &json!({
                "request_id": {"request": req.id, "epoch": req.epoch},
                "phase": "fast",
                "has_followup": true,
                "snapshot": {"is_secure": false, "app_name": "T3 Code", "before_cursor": "fix "},
            }),
            commands.paste_epoch()
        ));
        assert_eq!(
            CursorContextSession::take_if_ready(&mut cursor, commands.paste_epoch()),
            Some((
                41,
                json!({"is_secure": false, "app_name": "T3 Code", "before_cursor": "fix "})
            ))
        );
        assert!(cursor.is_some());
        assert_eq!(
            CursorContextSession::take_if_ready(&mut cursor, commands.paste_epoch()),
            None
        );

        // Phase B enriched capture delivers second update and clears the slot.
        assert!(CursorContextSession::capture(
            &mut cursor,
            &json!({
                "request_id": {"request": req.id, "epoch": req.epoch},
                "phase": "visible_ui",
                "has_followup": false,
                "snapshot": {
                    "is_secure": false,
                    "app_name": "T3 Code",
                    "before_cursor": "fix ",
                    "visible_text": "Assistant reply above composer",
                },
            }),
            commands.paste_epoch()
        ));
        assert_eq!(
            CursorContextSession::take_if_ready(&mut cursor, commands.paste_epoch()),
            Some((
                41,
                json!({
                    "is_secure": false,
                    "app_name": "T3 Code",
                    "before_cursor": "fix ",
                    "visible_text": "Assistant reply above composer",
                })
            ))
        );
        assert!(cursor.is_none());

        // Cancel between Phase A and Phase B drops Phase B and clears the slot.
        let mut req = start()?;
        assert!(CursorContextSession::reserve(
            &mut cursor,
            &mut req,
            &commands,
            ContextCaptureMode::Full,
        ));
        CursorContextSession::complete_start(&mut cursor, req.id, Some(42));
        assert!(CursorContextSession::capture(
            &mut cursor,
            &json!({
                "request_id": {"request": req.id, "epoch": req.epoch},
                "phase": "fast",
                "has_followup": true,
                "snapshot": {"is_secure": false, "app_name": "T3 Code"},
            }),
            commands.paste_epoch()
        ));
        assert!(CursorContextSession::take_if_ready(&mut cursor, commands.paste_epoch()).is_some());
        assert!(cursor.is_some());

        commands.request("cancel", json!({}));
        assert!(!CursorContextSession::capture(
            &mut cursor,
            &json!({
                "request_id": {"request": req.id, "epoch": req.epoch},
                "phase": "visible_ui",
                "has_followup": false,
                "snapshot": {"is_secure": false, "app_name": "T3 Code", "visible_text": "stale"},
            }),
            commands.paste_epoch()
        ));
        assert_eq!(
            CursorContextSession::take_if_ready(&mut cursor, commands.paste_epoch()),
            None
        );
        assert!(cursor.is_none());

        // Secure or excluded Phase A never keeps the slot open even if has_followup is set.
        for snapshot in [
            json!({"is_secure": true, "app_name": "T3 Code"}),
            json!({"is_secure": false, "excluded": true, "app_name": "1Password"}),
        ] {
            let mut req = start()?;
            assert!(CursorContextSession::reserve(
                &mut cursor,
                &mut req,
                &commands,
                ContextCaptureMode::Full,
            ));
            CursorContextSession::complete_start(&mut cursor, req.id, Some(43));
            assert!(CursorContextSession::capture(
                &mut cursor,
                &json!({
                    "request_id": {"request": req.id, "epoch": req.epoch},
                    "has_followup": true,
                    "snapshot": snapshot,
                }),
                commands.paste_epoch()
            ));
            assert!(
                CursorContextSession::take_if_ready(&mut cursor, commands.paste_epoch()).is_some()
            );
            assert!(cursor.is_none());
        }

        Ok(())
    }

    #[test]
    fn screen_context_eligibility_honors_model_capability_toggle_and_permission() -> Result<()> {
        let data = tempfile::tempdir()?;
        let (_driver, commands, ui) = BackendDriver::start(Options::new(data.path().into()))?;
        assert!(matches!(
            ui.events.recv_blocking()?,
            UiEvent::Backend { method, .. } if method == "initialized"
        ));
        while !matches!(ui.events.recv_blocking()?, UiEvent::Backend { method, .. } if method == "environment_changed")
        {
        }
        let start = || -> Result<Request> {
            let id = commands.request("start", json!({}));
            let UiEvent::Request(request) = ui.events.try_recv()? else {
                panic!("missing start request");
            };
            assert_eq!(request.id, id);
            Ok(request)
        };

        let models = json!([
            {"id": "qwen-audio-3.1-asr-flash-message", "supports_screen_context": false},
            {"id": "qwen-audio-3.1-asr-flash"},
            {"id": "qwen3.8-omni-flash-realtime", "supports_screen_context": true}
        ]);

        let unsupported = json!({
            "config": {
                "screen_context_enabled": true,
                "asr": {"model": "qwen-audio-3.1-asr-flash-message"}
            },
            "asr_models": models
        });
        assert!(!screen_context_eligible(&unsupported, true));
        let mut req = start()?;
        let mut screen = None;
        assert!(
            !(screen_context_eligible(&unsupported, true)
                && ScreenSession::reserve(&mut screen, &mut req, &commands))
        );
        assert!(req.params.get("screen_context").is_none());
        assert!(screen.is_none());

        let omitted_flag = json!({
            "config": {
                "screen_context_enabled": true,
                "asr": {"model": "qwen-audio-3.1-asr-flash"}
            },
            "asr_models": models
        });
        assert!(!screen_context_eligible(&omitted_flag, true));

        let supported = json!({
            "config": {
                "screen_context_enabled": true,
                "asr": {"model": "qwen3.8-omni-flash-realtime"}
            },
            "asr_models": models
        });
        assert!(!screen_context_eligible(&supported, false));
        assert!(screen_context_eligible(&supported, true));
        let mut req = start()?;
        assert!(
            screen_context_eligible(&supported, true)
                && ScreenSession::reserve(&mut screen, &mut req, &commands)
        );
        assert_eq!(req.params["screen_context"], json!(true));
        assert!(screen.is_some());

        let minimal_fixture = json!({"config": {"screen_context_enabled": true}});
        assert!(screen_context_eligible(&minimal_fixture, true));
        assert!(!screen_context_eligible(
            &json!({"config": {"screen_context_enabled": false}}),
            true
        ));

        let from_all_models = json!({
            "config": {
                "screen_context_enabled": true,
                "asr": {"model": "qwen3.8-omni-flash-realtime"}
            },
            "all_asr_models": [
                {"id": "qwen3.8-omni-flash-realtime", "supports_screen_context": true}
            ]
        });
        assert!(screen_context_eligible(&from_all_models, true));

        // Option B: Stage 1 ASR without native video is still eligible when
        // enable_polish is true and Stage 2 LLM supports vision.
        let llm_models = json!([
            {"id": "deepseek-v4.1-flash-1214", "supports_vision": true},
            {"id": "qwen4-max", "supports_vision": false}
        ]);
        let stage2_vision = json!({
            "config": {
                "screen_context_enabled": true,
                "enable_polish": true,
                "asr": {"model": "qwen-audio-3.1-asr-flash-message"},
                "llm": {"model": "deepseek-v4.1-flash-1214"}
            },
            "asr_models": models,
            "llm_models": llm_models
        });
        assert!(screen_context_eligible(&stage2_vision, true));
        assert!(!screen_context_eligible(&stage2_vision, false));

        let stage2_polish_off = json!({
            "config": {
                "screen_context_enabled": true,
                "enable_polish": false,
                "asr": {"model": "qwen-audio-3.1-asr-flash-message"},
                "llm": {"model": "deepseek-v4.1-flash-1214"}
            },
            "asr_models": models,
            "llm_models": llm_models
        });
        assert!(!screen_context_eligible(&stage2_polish_off, true));

        let stage2_non_vision = json!({
            "config": {
                "screen_context_enabled": true,
                "enable_polish": true,
                "asr": {"model": "qwen-audio-3.1-asr-flash-message"},
                "llm": {"model": "qwen4-max"}
            },
            "asr_models": models,
            "llm_models": llm_models
        });
        assert!(!screen_context_eligible(&stage2_non_vision, true));

        assert!(is_screen_permission_error(&anyhow::anyhow!(
            "Screen Recording permission required (System Settings -> Privacy & Security -> Screen Recording)"
        )));
        assert!(!is_screen_permission_error(&anyhow::anyhow!(
            "屏幕帧 JPEG 编码失败"
        )));
        Ok(())
    }

    #[test]
    fn audio_level_event_extracts_visual_waveform_and_linear_rms_separately() {
        assert_eq!(
            audio_level_sample(&json!({"waveform_level": 0.0, "rms": 0.001})),
            (0.0, Some(0.001))
        );
        assert_eq!(
            audio_level_sample(&json!({"waveform_level": 0.15, "rms": 0.002})),
            (0.15, Some(0.002))
        );
        assert_eq!(
            audio_level_sample(&json!({"waveform_level": 0.0, "rms": 0.0})),
            (0.0, Some(0.0))
        );
        assert_eq!(
            audio_level_sample(&json!({"waveform_level": 0.35, "rms": 0.015})),
            (0.35, Some(0.015))
        );
        assert_eq!(
            audio_level_sample(&json!({"waveform_level": 0.4})),
            (0.4, None)
        );
        assert_eq!(audio_level_sample(&json!({"rms": 0.01})), (0.0, Some(0.01)));
    }
}
