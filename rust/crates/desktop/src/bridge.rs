// SPDX-License-Identifier: GPL-3.0-only
//! Bounded, nonblocking UI intents and backend events. Cocoa stays on the main
//! thread; one driver thread owns the backend's Tokio runtime and shutdown.
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
};
use std::time::Instant;
use tokio::{
    sync::{Notify, oneshot},
    task::JoinSet,
};
use vocal_more_backend::{
    application::{Application, CloseFailure, Options},
    audio_profile,
};
use vocal_more_core::diagnostics;

pub const UI_QUEUE_CAPACITY: usize = 1024;
pub const COMMAND_QUEUE_CAPACITY: usize = 64;
pub const CONTROL_EVENT_CAPACITY: usize = 64;
pub const CONTROL_COMMAND_CAPACITY: usize = 32;
/// Checked requests reserve their error slot before UI admission. Rejections
/// can therefore always retain pending IDs without an unbounded error queue.
pub const REQUEST_CAPACITY: usize = UI_QUEUE_CAPACITY + COMMAND_QUEUE_CAPACITY;

#[derive(Debug)]
struct RequestPermit(Arc<AtomicUsize>);
impl RequestPermit {
    fn acquire(budget: &Arc<AtomicUsize>) -> Option<Self> {
        let mut count = budget.load(Ordering::Acquire);
        while count < REQUEST_CAPACITY {
            match budget.compare_exchange_weak(
                count,
                count + 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return Some(Self(budget.clone())),
                Err(current) => count = current,
            }
        }
        None
    }
}
impl Drop for RequestPermit {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

#[derive(Debug)]
pub struct Request {
    pub id: u64,
    pub admitted_at: std::time::Instant,
    forwarded_at: std::time::Instant,
    /// Delivery epoch at admission, before this request's main-thread hop.
    pub epoch: u64,
    pub method: String,
    pub params: Value,
    // Requests have one owner: cloning an accepted ID could duplicate both
    // backend actions and the error slot protected by this reservation.
    permit: Option<RequestPermit>,
    #[cfg(feature = "perf-test")]
    driver_timing: Option<oneshot::Sender<(Instant, Instant)>>,
}

pub(crate) fn config_revision(payload: &Value) -> u64 {
    payload["config_revision"].as_u64().unwrap_or(0)
}

pub(crate) fn preserve_snapshot_config(cached: &Value, incoming: &mut Value) {
    for key in ["config", "api_key_set", "config_revision"] {
        incoming[key] = cached[key].clone();
    }
    if cached.get("effective_excluded_bundle_ids").is_some() {
        incoming["effective_excluded_bundle_ids"] = cached["effective_excluded_bundle_ids"].clone();
    }
    if cached.get("effective_excluded_rev").is_some() {
        incoming["effective_excluded_rev"] = cached["effective_excluded_rev"].clone();
    }
}

pub(crate) fn canonicalize_command(method: &str, params: Value) -> (&str, Value) {
    match method {
        "platform_apply_audio_preset" => {
            let preset = params["preset"].as_str().unwrap_or("normal");
            (
                "set_config_batch",
                json!({"updates": audio_profile::audio_preset_updates(preset)}),
            )
        }
        "rejectAllDictionaryLearning" => ("reject_all_dictionary_learning", params),
        "ui_action" if params["action"] == "rejectAllDictionaryLearning" => {
            ("reject_all_dictionary_learning", params)
        }
        _ => (method, params),
    }
}

impl Request {
    fn canonicalize(&mut self) {
        let (method, params) = canonicalize_command(&self.method, self.params.take());
        if method != self.method {
            self.method = method.into();
        }
        self.params = params;
    }
}

#[cfg(feature = "perf-test")]
impl Request {
    /// Returns the actual forward and dequeue timestamps for this request.
    #[doc(hidden)]
    pub fn observe_driver_dequeue(&mut self) -> oneshot::Receiver<(Instant, Instant)> {
        let (send, receive) = oneshot::channel();
        self.driver_timing = Some(send);
        receive
    }
}

#[derive(Debug)]
pub struct RequestError {
    pub request: Box<Request>,
    pub message: &'static str,
}
impl RequestError {
    pub fn into_params(self) -> Value {
        self.params()
    }
    fn params(&self) -> Value {
        json!({"request_id":self.request.id,"_ui_epoch":self.request.epoch,
            "method":self.request.method,"durable":durable_request(&self.request),"message":self.message})
    }
}
impl std::fmt::Display for RequestError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{}: {}", self.request.method, self.message)
    }
}
impl std::error::Error for RequestError {}

#[derive(Default)]
struct Overflow {
    errors: VecDeque<RequestError>,
    untracked_count: u64,
    last_untracked: Option<RequestError>,
}
impl Overflow {
    fn aggregate(&mut self, error: RequestError) {
        self.untracked_count = self.untracked_count.saturating_add(1);
        self.last_untracked = Some(error);
    }
}

/// Durable edits admitted before quit must survive shutdown. Starting new
/// recording/provider work is deliberately excluded once paste is revoked.
pub fn durable_request(request: &Request) -> bool {
    durable_method(&request.method, &request.params)
}

fn durable_method(method: &str, params: &Value) -> bool {
    if method == "ui_action" {
        return matches!(
            params["action"].as_str(),
            Some(
                "setConfig"
                    | "setConfigBatch"
                    | "syncFormState"
                    | "setAsrModel"
                    | "setDevice"
                    | "setActiveHotkeys"
                    | "addDictEntry"
                    | "updateDictEntry"
                    | "batchAddDictEntries"
                    | "removeDictEntry"
                    | "restoreDictEntries"
                    | "approveDictionaryLearning"
                    | "rejectDictionaryLearning"
                    | "rejectAllDictionaryLearning"
                    | "undoDictionaryLearning"
                    | "clearDictionaryLearningHistory"
                    | "deleteRecording"
            )
        );
    }
    matches!(
        method,
        "set_config"
            | "set_config_batch"
            | "sync_form_state"
            | "platform_apply_audio_preset"
            | "set_asr_model"
            | "set_device"
            | "set_active_hotkeys"
            | "set_mode"
            | "save_dictation_scene"
            | "select_dictation_scene"
            | "delete_dictation_scene"
            | "add_dict_entry"
            | "update_dict_entry"
            | "batch_add_dict_entries"
            | "remove_dict_entry"
            | "restore_dict_entries"
            | "approve_dictionary_learning"
            | "reject_dictionary_learning"
            | "reject_all_dictionary_learning"
            | "rejectAllDictionaryLearning"
            | "undo_dictionary_learning"
            | "clear_dictionary_learning_history"
            | "delete_recording"
    )
}

#[derive(Debug)]
pub enum UiEvent {
    Request(Request),
    Backend {
        method: String,
        params: Value,
        queued_at: std::time::Instant,
    },
}

#[derive(Debug, Clone)]
pub enum ControlIntent {
    HotkeyPressed {
        gesture_id: u64,
        edge_ms: u64,
        admitted_at: Instant,
    },
    HotkeyReleased {
        gesture_id: u64,
        edge_ms: u64,
        admitted_at: Instant,
    },
    HotkeyReconcileReleased {
        gesture_id: u64,
        edge_ms: u64,
        admitted_at: Instant,
    },
    ToggleRecording {
        edge_ms: u64,
        admitted_at: Instant,
    },
    Cancel {
        edge_ms: u64,
        admitted_at: Instant,
    },
    EndHotkeyCapture {
        lease_id: u64,
    },
    AudioLifecycle {
        suspended: bool,
    },
}

impl ControlIntent {
    fn from_rpc(method: &str, params: &Value, admitted_at: Instant) -> Option<Self> {
        let edge_ms = || {
            params["edge_ms"]
                .as_u64()
                .unwrap_or_else(diagnostics::monotonic_ms)
        };
        Some(match method {
            "hotkey_pressed" => Self::HotkeyPressed {
                gesture_id: params["gesture_id"].as_u64().unwrap_or_default(),
                edge_ms: edge_ms(),
                admitted_at,
            },
            "hotkey_released" => Self::HotkeyReleased {
                gesture_id: params["gesture_id"].as_u64().unwrap_or_default(),
                edge_ms: edge_ms(),
                admitted_at,
            },
            "hotkey_reconcile_released" => Self::HotkeyReconcileReleased {
                gesture_id: params["gesture_id"].as_u64().unwrap_or_default(),
                edge_ms: edge_ms(),
                admitted_at,
            },
            "toggle_recording" => Self::ToggleRecording {
                edge_ms: edge_ms(),
                admitted_at,
            },
            "cancel" => Self::Cancel {
                edge_ms: edge_ms(),
                admitted_at,
            },
            "end_hotkey_capture" => Self::EndHotkeyCapture {
                lease_id: params["lease_id"].as_u64().unwrap_or_default(),
            },
            "audio_lifecycle" => Self::AudioLifecycle {
                suspended: params["suspended"] == true,
            },
            _ => return None,
        })
    }

    fn edge_ms(&self) -> Option<u64> {
        match self {
            Self::HotkeyPressed { edge_ms, .. }
            | Self::HotkeyReleased { edge_ms, .. }
            | Self::HotkeyReconcileReleased { edge_ms, .. }
            | Self::ToggleRecording { edge_ms, .. }
            | Self::Cancel { edge_ms, .. } => Some(*edge_ms),
            Self::EndHotkeyCapture { .. } | Self::AudioLifecycle { .. } => None,
        }
    }
}

#[derive(Debug)]
pub enum ControlEvent {
    // Keep the correlated request, including its admission epoch, legacy RPC
    // params and any reserved error slot, across the main-thread hop.
    Intent(ControlIntent, Request),
}

pub struct UiReceivers {
    pub events: async_channel::Receiver<UiEvent>,
    pub controls: async_channel::Receiver<ControlEvent>,
}

mod ui_input {
    use super::{Request, UiEvent};

    #[doc(hidden)]
    pub enum UiInput {
        Control(Request),
        Bulk(UiEvent),
    }
}

#[cfg(feature = "perf-test")]
#[doc(hidden)]
pub use ui_input::UiInput;
#[cfg(not(feature = "perf-test"))]
pub(crate) use ui_input::UiInput;

impl UiReceivers {
    pub(crate) async fn next(&self) -> Result<UiInput, async_channel::RecvError> {
        tokio::select! {
            biased;
            control = self.controls.recv() => {
                let ControlEvent::Intent(_, request) = control?;
                Ok(UiInput::Control(request))
            }
            event = self.events.recv() => event.map(UiInput::Bulk),
        }
    }

    #[cfg(feature = "perf-test")]
    #[doc(hidden)]
    pub async fn next_for_test(&self) -> Result<UiInput, async_channel::RecvError> {
        self.next().await
    }
}

const UNPAIRED_TERMINAL: &str = "Hotkey press was not accepted";
const RETAINED_TERMINAL: &str = "A terminal for an earlier hotkey gesture is still pending";

fn gesture_id(request: &Request) -> u64 {
    request.params["gesture_id"].as_u64().unwrap_or_default()
}

fn is_terminal(request: &Request) -> bool {
    matches!(
        request.method.as_str(),
        "hotkey_released" | "hotkey_reconcile_released"
    )
}

fn owns_terminal(held: &Request, incoming: &Request) -> bool {
    let held_id = gesture_id(held);
    is_terminal(held) && held_id != 0 && held_id != gesture_id(incoming)
}

#[derive(Default)]
struct RejectedGestures {
    ids: [u64; CONTROL_COMMAND_CAPACITY],
    next: usize,
}

impl RejectedGestures {
    fn remember_press(&mut self, request: &Request) {
        if request.method == "hotkey_pressed" {
            let id = gesture_id(request);
            if id != 0 && !self.ids.contains(&id) {
                self.ids[self.next] = id;
                self.next = (self.next + 1) % self.ids.len();
            }
        }
    }

    fn rejects_terminal(&self, request: &Request) -> bool {
        if !is_terminal(request) {
            return false;
        }
        let id = gesture_id(request);
        id != 0 && self.ids.contains(&id)
    }
}

type QueuedControl = (ControlIntent, Request);
const CONTROL_FALLBACK_CAPACITY: usize = 6;

#[derive(Default)]
struct ControlFallback {
    control_cancel_pending: AtomicBool,
    control_release_pending: AtomicBool,
    control_reconcile_pending: AtomicBool,
    control_capture_end_pending: AtomicBool,
    control_press_pending: AtomicBool,
    control_audio_lifecycle_pending: AtomicBool,
    // The admission lock sequences rejected IDs with direct sends, fallback
    // replacement, and the consumer's fallback drain.
    rejected: Mutex<RejectedGestures>,
    // Retain one request per control kind on the overflow path.
    requests: Mutex<[Option<QueuedControl>; CONTROL_FALLBACK_CAPACITY]>,
}

impl ControlFallback {
    fn pending_flags(&self) -> [&AtomicBool; CONTROL_FALLBACK_CAPACITY] {
        [
            &self.control_cancel_pending,
            &self.control_release_pending,
            &self.control_reconcile_pending,
            &self.control_capture_end_pending,
            &self.control_press_pending,
            &self.control_audio_lifecycle_pending,
        ]
    }

    fn pending(&self) -> bool {
        self.pending_flags()
            .into_iter()
            .any(|pending| pending.load(Ordering::Acquire))
    }

    fn retain(&self, intent: ControlIntent, request: Request) -> Option<Request> {
        let slot = match &intent {
            ControlIntent::Cancel { .. } => 0,
            ControlIntent::HotkeyReleased { .. } => 1,
            ControlIntent::HotkeyReconcileReleased { .. } => 2,
            ControlIntent::EndHotkeyCapture { .. } => 3,
            ControlIntent::HotkeyPressed { .. } => 4,
            ControlIntent::AudioLifecycle { .. } => 5,
            _ => return Some(request),
        };
        let mut requests = self.requests.lock().unwrap_or_else(|e| e.into_inner());
        let blocks_press = matches!(
            intent,
            ControlIntent::HotkeyPressed {
                gesture_id: 1..,
                ..
            }
        ) && requests
            .iter()
            .flatten()
            .any(|(_, held)| owns_terminal(held, &request));
        if blocks_press
            || requests[slot]
                .as_ref()
                .is_some_and(|(_, held)| held.id > request.id || owns_terminal(held, &request))
        {
            return Some(request);
        }
        self.pending_flags()[slot].store(true, Ordering::Release);
        requests[slot]
            .replace((intent, request))
            .map(|(_, request)| request)
    }

    // The caller holds the control admission lock. Return whether the backlog
    // is empty, stopping at the first failed send to preserve FIFO order.
    fn flush(&self, events: &async_channel::Sender<ControlEvent>) -> bool {
        let mut requests = self.requests.lock().unwrap_or_else(|e| e.into_inner());
        let flags = self.pending_flags();
        while let Some((_, slot)) = requests
            .iter()
            .enumerate()
            .filter_map(|(slot, entry)| entry.as_ref().map(|(_, request)| (request.id, slot)))
            .min()
        {
            let (intent, request) = requests[slot].take().unwrap();
            match events.try_send(ControlEvent::Intent(intent, request)) {
                Ok(()) => flags[slot].store(false, Ordering::Release),
                Err(error) => {
                    let ControlEvent::Intent(intent, request) = error.into_inner();
                    requests[slot] = Some((intent, request));
                    return false;
                }
            }
        }
        true
    }

    fn take(&self) -> [Option<QueuedControl>; CONTROL_FALLBACK_CAPACITY] {
        let mut requests = self.requests.lock().unwrap_or_else(|e| e.into_inner());
        for pending in self.pending_flags() {
            pending.store(false, Ordering::Release);
        }
        std::mem::take(&mut *requests)
    }
}

struct Shared {
    sequence: AtomicU64,
    // Low bit is cancellation; upper bits are the epoch. One atomic admission
    // prevents concurrent start/cancel callbacks from mixing the two states.
    admission: AtomicU64,
    control_admission: Mutex<()>,
    accepted_epoch: AtomicU64,
    generation: AtomicU64,
    closing: AtomicBool,
    quit_requested: AtomicBool,
    budget: Arc<AtomicUsize>,
    overflow: Mutex<Overflow>,
    control_fallback: ControlFallback,
    shutdown_requests: Mutex<Option<Vec<Request>>>,
}

#[derive(Default)]
struct DriverControlState {
    terminals: [Option<Request>; 4],
    rejected: RejectedGestures,
}

#[derive(Default)]
struct DriverControlFallback {
    // The same lock sequences admission into the channel and these terminal slots.
    // It never covers response delivery, backend work, or a capacity wait.
    state: Mutex<DriverControlState>,
    ready: Notify,
}

impl DriverControlFallback {
    fn send(
        &self,
        queue: &async_channel::Sender<Request>,
        request: Request,
    ) -> Option<(Request, &'static str)> {
        const UNAVAILABLE: &str =
            "Backend control queue is unavailable or full; the requested action was not accepted";
        const SUPERSEDED: &str = "Backend control was superseded by a newer request";
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.rejected.rejects_terminal(&request) {
            return Some((request, UNPAIRED_TERMINAL));
        }
        let request = if state.terminals.iter().all(Option::is_none) {
            match queue.try_send(request) {
                Ok(()) => return None,
                Err(async_channel::TrySendError::Full(request)) => request,
                Err(async_channel::TrySendError::Closed(request)) => {
                    state.rejected.remember_press(&request);
                    return Some((request, UNAVAILABLE));
                }
            }
        } else {
            request
        };
        let slot = match request.method.as_str() {
            "hotkey_released" => 0,
            "hotkey_reconcile_released" => 1,
            "cancel" => 2,
            "audio_lifecycle" => 3,
            _ => {
                state.rejected.remember_press(&request);
                return Some((request, UNAVAILABLE));
            }
        };
        if queue.is_closed() {
            return Some((request, UNAVAILABLE));
        }
        if let Some(held) = &state.terminals[slot] {
            if owns_terminal(held, &request) {
                return Some((request, RETAINED_TERMINAL));
            }
            if held.id > request.id {
                return Some((request, SUPERSEDED));
            }
        }
        let superseded = state.terminals[slot].replace(request);
        drop(state);
        self.ready.notify_one();
        superseded.map(|request| (request, SUPERSEDED))
    }

    async fn recv(&self, queue: &async_channel::Receiver<Request>) -> Request {
        loop {
            self.ready.notified().await;
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let terminals = &mut state.terminals;
            // A sender may have filled the channel after select polled it.
            // Recheck under the admission lock before taking a fallback slot.
            if let Ok(request) = queue.try_recv() {
                self.ready.notify_one();
                return request;
            }
            if let Some(slot) = terminals
                .iter_mut()
                .filter(|slot| slot.is_some())
                .min_by_key(|slot| slot.as_ref().unwrap().id)
            {
                let request = slot.take().unwrap();
                if terminals.iter().any(Option::is_some) {
                    self.ready.notify_one();
                }
                return request;
            }
        }
    }

    fn clear(&self) {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .terminals
            .fill_with(|| None);
    }
}

#[derive(Clone)]
pub struct CommandSink {
    events: async_channel::Sender<UiEvent>,
    control_events: async_channel::Sender<ControlEvent>,
    shared: Arc<Shared>,
}

impl CommandSink {
    /// Enqueue a UI intent without blocking a key event tap or Cocoa callback.
    /// Epoch revocation happens before the main-thread hop, so a queued paste
    /// cannot outrun a cancel received on the keyboard listener thread.
    pub fn request(&self, method: &str, params: Value) -> u64 {
        self.unchecked(self.enqueue(method, params, Instant::now(), false))
    }

    /// Menu intents are canonical before entering the durable UI queue.
    pub fn request_menu(&self, method: &str, params: Value) -> u64 {
        let (method, params) = canonicalize_command(method, params);
        self.request(method, params)
    }

    pub fn send_control(&self, intent: ControlIntent) -> u64 {
        self.send_control_guarded(intent, || true).unwrap()
    }

    pub(crate) fn send_control_if_current(
        &self,
        intent: ControlIntent,
        lifecycle_epoch: &AtomicU64,
        observed_epoch: u64,
    ) {
        let is_current = || lifecycle_epoch.load(Ordering::Acquire) == observed_epoch;
        if is_current() {
            self.send_control_guarded(intent, is_current);
        }
    }

    fn send_control_guarded(
        &self,
        intent: ControlIntent,
        is_current: impl FnOnce() -> bool,
    ) -> Option<u64> {
        let (method, params, admitted_at) = match intent {
            ControlIntent::HotkeyPressed {
                gesture_id,
                edge_ms,
                admitted_at,
            } => (
                "hotkey_pressed",
                json!({"gesture_id":gesture_id,"edge_ms":edge_ms}),
                admitted_at,
            ),
            ControlIntent::HotkeyReleased {
                gesture_id,
                edge_ms,
                admitted_at,
            } => (
                "hotkey_released",
                json!({"gesture_id":gesture_id,"edge_ms":edge_ms}),
                admitted_at,
            ),
            ControlIntent::HotkeyReconcileReleased {
                gesture_id,
                edge_ms,
                admitted_at,
            } => (
                "hotkey_reconcile_released",
                json!({"gesture_id":gesture_id,"edge_ms":edge_ms}),
                admitted_at,
            ),
            ControlIntent::ToggleRecording {
                edge_ms,
                admitted_at,
            } => ("toggle_recording", json!({"edge_ms":edge_ms}), admitted_at),
            ControlIntent::Cancel {
                edge_ms,
                admitted_at,
            } => ("cancel", json!({"edge_ms":edge_ms}), admitted_at),
            ControlIntent::EndHotkeyCapture { lease_id } => (
                "end_hotkey_capture",
                json!({"lease_id":lease_id}),
                Instant::now(),
            ),
            ControlIntent::AudioLifecycle { suspended } => (
                "audio_lifecycle",
                json!({"suspended":suspended}),
                Instant::now(),
            ),
        };
        let result = {
            let _order = self
                .shared
                .control_admission
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            // An edge can go stale while waiting behind another producer.
            // Recheck before it can reopen the epoch revoked by sleep cancel.
            if !is_current() {
                return None;
            }
            self.enqueue_ordered(method, params, admitted_at, false, Some(intent))
        };
        Some(self.unchecked(result))
    }

    fn unchecked(&self, result: std::result::Result<u64, RequestError>) -> u64 {
        match result {
            Ok(id) => id,
            Err(error) => {
                let id = error.request.id;
                if !self.shared.closing.load(Ordering::Acquire) {
                    self.shared
                        .overflow
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .aggregate(error);
                }
                id
            }
        }
    }

    /// Callers establish pending state only after successful admission. A full
    /// or closed queue returns the exact rejected request directly to the UI.
    pub fn request_checked(
        &self,
        method: &str,
        params: Value,
    ) -> std::result::Result<u64, RequestError> {
        self.enqueue(method, params, Instant::now(), true)
    }

    fn enqueue(
        &self,
        method: &str,
        mut params: Value,
        admitted_at: Instant,
        checked: bool,
    ) -> std::result::Result<u64, RequestError> {
        let intent = ControlIntent::from_rpc(method, &params, admitted_at);
        if let Some(edge_ms) = intent.as_ref().and_then(ControlIntent::edge_ms) {
            if !params.is_object() {
                params = json!({});
            }
            params["edge_ms"] = json!(edge_ms);
        }
        // Serialize epoch admission and queue publication for controls and
        // bulk start aliases. The lock covers only in-memory admission.
        let _order = (intent.is_some() || session_start(method, &params)).then(|| {
            self.shared
                .control_admission
                .lock()
                .unwrap_or_else(|e| e.into_inner())
        });
        self.enqueue_ordered(method, params, admitted_at, checked, intent)
    }

    fn enqueue_ordered(
        &self,
        method: &str,
        params: Value,
        admitted_at: Instant,
        checked: bool,
        intent: Option<ControlIntent>,
    ) -> std::result::Result<u64, RequestError> {
        let id = self.shared.sequence.fetch_add(1, Ordering::Relaxed) + 1;
        let closing = self.shared.closing.load(Ordering::Acquire);
        if !closing && matches!(method, "platform_quit" | "quit") {
            self.shared.quit_requested.store(true, Ordering::Release);
        }
        let epoch = if closing {
            self.paste_epoch()
        } else {
            self.admit_epoch(method, &params)
        };
        let mut request = Request {
            id,
            admitted_at,
            forwarded_at: admitted_at,
            epoch,
            method: method.into(),
            params,
            permit: None,
            #[cfg(feature = "perf-test")]
            driver_timing: None,
        };
        if closing {
            return Err(RequestError {
                request: Box::new(request),
                message: "UI command queue is closed; the requested action was not accepted",
            });
        }
        if checked {
            request.permit = RequestPermit::acquire(&self.shared.budget);
            if request.permit.is_none() {
                self.remember_rejected_press(&request);
                return Err(RequestError {
                    request: Box::new(request),
                    message: "Too many UI requests are awaiting completion; the requested action was not accepted",
                });
            }
        }
        if let Some(intent) = intent {
            return self.enqueue_control(intent, request);
        }
        match self.events.try_send(UiEvent::Request(request)) {
            Ok(()) => Ok(id),
            Err(error) => {
                let message = if error.is_full() {
                    "UI command queue is full; the requested action was not accepted"
                } else {
                    "UI command queue is closed; the requested action was not accepted"
                };
                let UiEvent::Request(request) = error.into_inner() else {
                    unreachable!()
                };
                Err(RequestError {
                    request: Box::new(request),
                    message,
                })
            }
        }
    }

    fn enqueue_control(
        &self,
        intent: ControlIntent,
        request: Request,
    ) -> std::result::Result<u64, RequestError> {
        let id = request.id;
        let fallback = &self.shared.control_fallback;
        if is_terminal(&request)
            && gesture_id(&request) != 0
            && fallback
                .rejected
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .rejects_terminal(&request)
        {
            return Err(RequestError {
                request: Box::new(request),
                message: UNPAIRED_TERMINAL,
            });
        }
        let backlog_remains = fallback.pending() && !fallback.flush(&self.control_events);
        let event = ControlEvent::Intent(intent, request);
        let send = if !backlog_remains {
            self.control_events.try_send(event)
        } else if self.control_events.is_closed() {
            Err(async_channel::TrySendError::Closed(event))
        } else {
            // A slot that opens after flushing still belongs to the backlog.
            Err(async_channel::TrySendError::Full(event))
        };
        let error = match send {
            Ok(()) => return Ok(id),
            Err(error) => error,
        };
        let full = error.is_full();
        let ControlEvent::Intent(intent, request) = error.into_inner();
        let incoming_gesture = gesture_id(&request);
        let rejected = if full {
            let rejected = self.retain_control_fallback(intent, request);
            match rejected {
                Some(older) if older.id != id => {
                    if gesture_id(&older) != incoming_gesture {
                        self.remember_rejected_press(&older);
                    }
                    self.retain_error(RequestError {
                        request: Box::new(older),
                    message: "UI control queue is full; a newer control superseded the requested action",
                    });
                    None
                }
                rejected => rejected,
            }
        } else {
            Some(request)
        };
        if let Some(request) = rejected {
            self.remember_rejected_press(&request);
            return Err(RequestError {
                request: Box::new(request),
                message: if full {
                    "UI control queue is full; the requested action was not accepted"
                } else {
                    "UI control queue is closed; the requested action was not accepted"
                },
            });
        }
        Ok(id)
    }

    fn remember_rejected_press(&self, request: &Request) {
        if request.method == "hotkey_pressed" && gesture_id(request) != 0 {
            self.shared
                .control_fallback
                .rejected
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remember_press(request);
        }
    }

    fn retain_control_fallback(&self, intent: ControlIntent, request: Request) -> Option<Request> {
        let fallback = &self.shared.control_fallback;
        let rejected = fallback.retain(intent, request);
        // The consumer may have freed a slot or parked since the failed send.
        let _ = fallback.flush(&self.control_events);
        rejected
    }

    /// Retained controls follow the queued controls, even if the queue was
    /// refilled while it was being drained.
    pub fn take_control_fallback(&self) -> impl Iterator<Item = (ControlIntent, Request)> {
        let mut requests =
            if self.shared.control_fallback.pending() && self.control_events.is_empty() {
                let _order = self
                    .shared
                    .control_admission
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                if self.control_events.is_empty() {
                    self.shared.control_fallback.take()
                } else {
                    Default::default()
                }
            } else {
                Default::default()
            };
        // Preserve the relative order of the surviving overflow intents.
        requests.sort_unstable_by_key(|entry| entry.as_ref().map(|(_, request)| request.id));
        requests.into_iter().flatten()
    }

    pub fn paste_epoch(&self) -> u64 {
        self.shared.admission.load(Ordering::Acquire) >> 1
    }
    pub fn generation(&self) -> u64 {
        self.shared.generation.load(Ordering::Acquire)
    }
    pub fn can_paste(&self, epoch: u64, generation: u64) -> bool {
        self.can_start_in_epoch(epoch) && self.generation() == generation
    }
    pub(crate) fn can_start_in_epoch(&self, epoch: u64) -> bool {
        let admission = self.shared.admission.load(Ordering::Acquire);
        !self.shared.closing.load(Ordering::Acquire)
            && !self.shared.quit_requested.load(Ordering::Acquire)
            && admission & 1 == 0
            && admission >> 1 == epoch
    }
    pub(crate) fn cancel_is_stale(&self, epoch: u64) -> bool {
        epoch < self.shared.accepted_epoch.load(Ordering::Acquire)
    }
    fn admit_epoch(&self, method: &str, params: &Value) -> u64 {
        let mut admission = self.shared.admission.load(Ordering::Acquire);
        loop {
            let cancel = method == "cancel";
            // Only reopen a revoked epoch. UI state can still say "idle"
            // when multiple starts have already been admitted.
            if !cancel && !(admission & 1 != 0 && session_start(method, params)) {
                return admission >> 1;
            }
            let next = ((admission & !1).wrapping_add(2)) | u64::from(cancel);
            match self.shared.admission.compare_exchange_weak(
                admission,
                next,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return next >> 1,
                Err(current) => admission = current,
            }
        }
    }
    pub fn update_session(&self, _state: &str, generation: u64) {
        self.publish_generation(generation);
    }
    fn publish_generation(&self, generation: u64) {
        // An older state event can still be queued when the driver accepts a
        // newer generation. UI delivery cannot roll the paste guard back.
        self.shared
            .generation
            .fetch_max(generation, Ordering::AcqRel);
    }
    /// Quit survives a saturated event queue and immediately revokes paste.
    pub fn take_quit_request(&self) -> bool {
        self.shared.quit_requested.swap(false, Ordering::AcqRel)
    }
    pub fn emit(&self, method: &str, params: Value) -> bool {
        !self.shared.closing.load(Ordering::Acquire)
            && self
                .events
                .try_send(UiEvent::Backend {
                    queued_at: std::time::Instant::now(),
                    method: method.into(),
                    params,
                })
                .is_ok()
    }
    pub fn take_overflow(&self) -> Option<Value> {
        let (error, count) = {
            let mut overflow = self
                .shared
                .overflow
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(error) = overflow.errors.pop_front() {
                (error, None)
            } else {
                let error = overflow.last_untracked.take()?;
                (error, Some(std::mem::take(&mut overflow.untracked_count)))
            }
        };
        // Build the reply after releasing the callback-facing lock.
        let mut params = error.into_params();
        if let Some(count) = count {
            params["rejected_count"] = json!(count);
        }
        Some(params)
    }

    fn retain_error(&self, mut error: RequestError) {
        // A checked request already reserved this slot. Untracked callback
        // failures may use spare slots, then coalesce when the budget is full.
        if error.request.permit.is_none() {
            error.request.permit = RequestPermit::acquire(&self.shared.budget);
        }
        let mut overflow = self
            .shared
            .overflow
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if error.request.permit.is_some() {
            debug_assert!(overflow.errors.len() < REQUEST_CAPACITY);
            overflow.errors.push_back(error);
        } else {
            overflow.aggregate(error);
        }
    }
}

/// Final shutdown outcome. Counts and flags deliberately exclude request
/// identifiers, configuration keys/values, prompts and raw error text.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ShutdownFailures {
    pub failed_durable_requests: usize,
    pub durability_uncertain_writes: usize,
    pub cleanup_failed: bool,
}
impl ShutdownFailures {
    pub fn any(&self) -> bool {
        self.failed_durable_requests > 0
            || self.durability_uncertain_writes > 0
            || self.cleanup_failed
    }

    pub fn summary(&self) -> String {
        format!("{self:?}")
    }

    fn record_durable_failure(&mut self) {
        self.failed_durable_requests = self.failed_durable_requests.saturating_add(1);
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DriverExit {
    Saved,
    Failed(ShutdownFailures),
    DriverLost(String),
}

#[derive(Default)]
struct PublishedDriverExit(Mutex<Option<DriverExit>>);
impl PublishedDriverExit {
    fn status(&self) -> Option<DriverExit> {
        self.0
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }
}

struct DriverSupervisor<'a> {
    exit: &'a PublishedDriverExit,
    sink: &'a CommandSink,
    outcome: Option<DriverExit>,
}

impl Drop for DriverSupervisor<'_> {
    fn drop(&mut self) {
        let outcome = self.outcome.take().unwrap_or_else(|| {
            DriverExit::DriverLost("Backend driver exited without a shutdown outcome".into())
        });
        let disconnected = match &outcome {
            DriverExit::DriverLost(message) => Some(message.clone()),
            _ => None,
        };
        *self
            .exit
            .0
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(outcome);
        if let Some(message) = disconnected {
            // Quit and the host read the published outcome even if the UI
            // queue is full/disconnected. Never block on failure notification.
            let _ = self
                .sink
                .emit("backend_disconnected", json!({"message":message}));
        }
    }
}

fn supervise_driver(
    exit: &PublishedDriverExit,
    sink: &CommandSink,
    run: impl FnOnce(&mut ShutdownFailures) -> Result<()>,
) {
    let mut supervisor = DriverSupervisor {
        exit,
        sink,
        outcome: None,
    };
    let mut failures = ShutdownFailures::default();
    supervisor.outcome = Some(
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run(&mut failures))) {
            Err(_) => {
                DriverExit::DriverLost("Backend driver panicked before saving finished".into())
            }
            Ok(Err(error)) => DriverExit::DriverLost(error.to_string()),
            Ok(Ok(())) if !sink.shared.closing.load(Ordering::Acquire) => {
                DriverExit::DriverLost("Backend driver stopped unexpectedly".into())
            }
            Ok(Ok(())) if failures.any() => DriverExit::Failed(failures),
            Ok(Ok(())) => DriverExit::Saved,
        },
    );
}

// Tokio Runtime::drop can wait indefinitely for a blocking task. During
// unwinding, detach that runtime so publishing DriverLost cannot wait on it.
struct DriverRuntime(Option<tokio::runtime::Runtime>);
impl Drop for DriverRuntime {
    fn drop(&mut self) {
        if let Some(runtime) = self.0.take() {
            runtime.shutdown_background();
        }
    }
}

pub struct BackendDriver {
    commands: async_channel::Sender<Request>,
    control_commands: async_channel::Sender<Request>,
    control_fallback: Arc<DriverControlFallback>,
    sink: CommandSink,
    exit: Arc<PublishedDriverExit>,
}

impl BackendDriver {
    pub fn start(options: Options) -> Result<(Self, CommandSink, UiReceivers)> {
        Self::start_with_payload(options, true)
    }

    pub(crate) fn start_desktop(options: Options) -> Result<(Self, CommandSink, UiReceivers)> {
        Self::start_with_payload(options, false)
    }

    fn start_with_payload(
        options: Options,
        full_startup: bool,
    ) -> Result<(Self, CommandSink, UiReceivers)> {
        let (events, event_rx) = async_channel::bounded(UI_QUEUE_CAPACITY);
        let (control_events, controls) = async_channel::bounded(CONTROL_EVENT_CAPACITY);
        let sink = CommandSink {
            events,
            control_events,
            shared: Arc::new(Shared {
                sequence: AtomicU64::new(0),
                admission: AtomicU64::new(0),
                control_admission: Mutex::new(()),
                accepted_epoch: AtomicU64::new(0),
                generation: AtomicU64::new(0),
                closing: AtomicBool::new(false),
                quit_requested: AtomicBool::new(false),
                budget: Arc::new(AtomicUsize::new(0)),
                overflow: Mutex::new(Overflow::default()),
                control_fallback: ControlFallback::default(),
                shutdown_requests: Mutex::new(None),
            }),
        };
        let (commands, incoming) = async_channel::bounded(COMMAND_QUEUE_CAPACITY);
        let (control_commands, control_incoming) = async_channel::bounded(CONTROL_COMMAND_CAPACITY);
        let control_fallback = Arc::new(DriverControlFallback::default());
        let exit = Arc::new(PublishedDriverExit::default());
        let thread_sink = sink.clone();
        let thread_exit = exit.clone();
        let thread_fallback = control_fallback.clone();
        std::thread::Builder::new()
            .name("vocal-more-backend-driver".into())
            .spawn(move || {
                supervise_driver(&thread_exit, &thread_sink, |failures| {
                    run_driver(
                        (options, full_startup),
                        incoming,
                        control_incoming,
                        &thread_fallback,
                        &thread_sink,
                        failures,
                    )
                });
            })
            .context("could not start the backend driver")?;
        Ok((
            Self {
                commands,
                control_commands,
                control_fallback,
                sink: sink.clone(),
                exit,
            },
            sink,
            UiReceivers {
                events: event_rx,
                controls,
            },
        ))
    }

    // The host allows one outstanding screen receipt. Go directly to the
    // bounded driver lane so image data never traverses the bulk UI queue.
    pub(crate) fn try_send_screen_frame(&self, epoch: u64, params: Value) -> Option<u64> {
        let shared = &self.sink.shared;
        if shared.closing.load(Ordering::Acquire) || epoch != self.sink.paste_epoch() {
            return None;
        }
        let permit = RequestPermit::acquire(&shared.budget)?;
        let id = shared.sequence.fetch_add(1, Ordering::Relaxed) + 1;
        let now = Instant::now();
        self.commands
            .try_send(Request {
                id,
                admitted_at: now,
                forwarded_at: now,
                epoch,
                params,
                method: "append_screen_frame".into(),
                permit: Some(permit),
                #[cfg(feature = "perf-test")]
                driver_timing: None,
            })
            .ok()?;
        Some(id)
    }

    pub fn send(&self, mut request: Request) {
        request.canonicalize();
        request.forwarded_at = Instant::now();
        if let Err(error) = self.commands.try_send(request) {
            self.reject(error.into_inner(),
                "Backend command queue is unavailable or full; the requested action was not accepted");
        }
    }

    #[cfg(any(test, feature = "perf-test"))]
    #[doc(hidden)]
    pub fn bulk_queue_is_full(&self) -> bool {
        self.pending_bulk_requests() == COMMAND_QUEUE_CAPACITY
    }

    /// Requests still in the bulk lane, excluding any already being dispatched.
    pub fn pending_bulk_requests(&self) -> usize {
        self.commands.len()
    }

    pub fn send_control(&self, mut request: Request) {
        request.forwarded_at = Instant::now();
        if let Some((rejected, message)) =
            self.control_fallback.send(&self.control_commands, request)
        {
            self.reject(rejected, message);
        }
    }

    fn reject(&self, request: Request, message: &'static str) {
        let error = RequestError {
            request: Box::new(request),
            message,
        };
        if self
            .sink
            .events
            .try_send(UiEvent::Backend {
                queued_at: Instant::now(),
                method: "rpc_error".into(),
                params: error.params(),
            })
            .is_err()
        {
            self.sink.retain_error(error);
        }
    }

    pub fn close(&self) {
        let _ = self.close_with_requests(Vec::new());
    }

    /// Transfer the bounded UI queue once; the main thread never waits for
    /// backend capacity. Accepted backend commands precede these UI requests.
    pub fn close_with_requests(&self, mut requests: Vec<Request>) -> Result<()> {
        ensure!(
            requests.len() <= UI_QUEUE_CAPACITY,
            "shutdown handoff exceeds UI queue capacity ({UI_QUEUE_CAPACITY})"
        );
        let mut handoff = self
            .sink
            .shared
            .shutdown_requests
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if self.sink.shared.closing.load(Ordering::Acquire) {
            return Ok(());
        }
        requests.retain(durable_request);
        *handoff = Some(requests);
        // Publication follows the handoff, so the driver cannot observe close
        // and finish before the accepted UI edits have become available.
        self.sink.shared.closing.store(true, Ordering::Release);
        self.sink.shared.admission.fetch_add(2, Ordering::AcqRel);
        self.commands.close();
        self.control_commands.close();
        self.control_fallback.clear();
        self.sink.events.close();
        self.sink.control_events.close();
        Ok(())
    }
    pub fn finished(&self) -> bool {
        self.exit_status().is_some()
    }
    pub fn exit_watcher(&self) -> impl Fn() -> bool + Send + use<> {
        let exit = self.exit.clone();
        move || exit.status().is_some()
    }
    pub fn exit_status(&self) -> Option<DriverExit> {
        self.exit.status()
    }
    pub fn shutdown_failures(&self) -> ShutdownFailures {
        match self.exit_status() {
            Some(DriverExit::Failed(failures)) => failures,
            Some(DriverExit::DriverLost(_)) => ShutdownFailures {
                cleanup_failed: true,
                ..Default::default()
            },
            _ => ShutdownFailures::default(),
        }
    }
}
impl Drop for BackendDriver {
    fn drop(&mut self) {
        self.close();
    }
}

fn session_start(method: &str, params: &Value) -> bool {
    matches!(
        method,
        "start" | "toggle_recording" | "hotkey_pressed" | "start_mic_test"
    ) || (method == "ui_action" && params["action"] == "startMicTest")
}

/// The backend increments generation only for a new session, never for cancel.
/// Tag events by that session's admitted request, even when the UI has already
/// admitted cancel and another start before the driver drains old events.
/// Old evicted generations remain untagged and delivery must reject them.
#[derive(Default)]
struct SessionEpochs {
    entries: VecDeque<(u64, u64)>,
}
const SESSION_EPOCH_CAPACITY: usize = 128;
impl SessionEpochs {
    fn remember_start(&mut self, starts_session: bool, epoch: u64, result: &Value) -> Option<u64> {
        if starts_session
            && let Some(generation) = result["generation"].as_u64()
            && result["recording_id"].is_string()
            && !self.entries.iter().any(|(known, _)| *known == generation)
        {
            if self.entries.len() == SESSION_EPOCH_CAPACITY {
                self.entries.pop_front();
            }
            self.entries.push_back((generation, epoch));
            return Some(generation);
        }
        None
    }
    fn annotate(&self, data: &mut Value) {
        let Some(object) = data.as_object_mut() else {
            return;
        };
        if let Some(generation) = object.get("generation").and_then(Value::as_u64) {
            // Never trust an epoch supplied by a caller or reconstruct it from
            // the current UI epoch: missing provenance is a rejected delivery.
            object.remove("_ui_epoch");
            if let Some((_, epoch)) = self.entries.iter().find(|(known, _)| *known == generation) {
                object.insert("_ui_epoch".into(), json!(epoch));
            }
        }
        if let Some(pastes) = object
            .get_mut("pending_pastes")
            .and_then(Value::as_array_mut)
        {
            for paste in pastes {
                self.annotate(paste);
            }
        }
        if let Some(result) = object.get_mut("last_result") {
            self.annotate(result);
        }
    }
}

enum DriverInput {
    Request(Result<Request, async_channel::RecvError>),
    Event(Result<Value, tokio::sync::broadcast::error::RecvError>),
    Completed(Result<BackgroundReply, tokio::task::JoinError>),
    Resync(Result<Value>),
}

const BACKGROUND_REPLY_CAPACITY: usize = COMMAND_QUEUE_CAPACITY;
type BackgroundReply = (Request, Result<Value>);

#[derive(Default)]
struct BackgroundReplies {
    durable: JoinSet<BackgroundReply>,
    transient: JoinSet<BackgroundReply>,
    resync: Option<oneshot::Receiver<Result<Value>>>,
}

impl BackgroundReplies {
    fn len(&self) -> usize {
        self.durable.len() + self.transient.len()
    }
}

async fn next_driver_input(
    control_commands: &async_channel::Receiver<Request>,
    control_fallback: &DriverControlFallback,
    commands: &async_channel::Receiver<Request>,
    events: &mut tokio::sync::broadcast::Receiver<Value>,
    background: &mut BackgroundReplies,
    receive_events: bool,
) -> DriverInput {
    let receive_events = receive_events && background.resync.is_none();
    tokio::select! {
        biased;
        request = control_commands.recv() => DriverInput::Request(request),
        request = control_fallback.recv(control_commands) => DriverInput::Request(Ok(request)),
        bulk = async {
            tokio::select! {
                request = commands.recv() => DriverInput::Request(request),
                event = events.recv(), if receive_events => DriverInput::Event(event),
                Some(reply) = background.durable.join_next(), if !background.durable.is_empty() => DriverInput::Completed(reply),
                Some(reply) = background.transient.join_next(), if !background.transient.is_empty() => DriverInput::Completed(reply),
                result = async { background.resync.as_mut().unwrap().await }, if background.resync.is_some() => {
                    background.resync = None;
                    DriverInput::Resync(result.context("backend stopped before resync").and_then(|result| result))
                }
            }
        } => bulk,
    }
}

fn run_driver(
    (options, full_startup): (Options, bool),
    commands: async_channel::Receiver<Request>,
    control_commands: async_channel::Receiver<Request>,
    control_fallback: &DriverControlFallback,
    sink: &CommandSink,
    failures: &mut ShutdownFailures,
) -> Result<()> {
    let mut runtime = DriverRuntime(Some(
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .max_blocking_threads(4)
            .thread_name("vocal-more-backend")
            .enable_all()
            .build()?,
    ));
    let result = runtime.0.as_ref().expect("driver runtime").block_on(async {
        let app = Application::open(options).await?;
        let mut events = app.subscribe();
        let mut epochs = SessionEpochs::default();
        let mut snapshot = app.call("initialize", json!({})).await?;
        if !full_startup && let Some(object) = snapshot.as_object_mut() {
            for key in ["recordings", "recording_storage", "dictionary", "dictionary_learning_records"] {
                object.remove(key);
            }
        }
        epochs.annotate(&mut snapshot);
        let _=sink.events.send(UiEvent::Backend { queued_at: std::time::Instant::now(), method: "initialized".into(), params: snapshot }).await;
        let mut fatal = None;
        let mut background = BackgroundReplies::default();
        loop {
            if sink.shared.closing.load(Ordering::Acquire) {
                break;
            }
            let receive_events = !sink.events.is_full() || background.len() == 0;
            let input = next_driver_input(&control_commands, control_fallback, &commands, &mut events, &mut background, receive_events).await;
            let (request, completed) = match input {
                DriverInput::Completed(Ok((request, result))) => (request, Some(result)),
                DriverInput::Completed(Err(error)) => { fatal = Some(error.into()); break; }
                DriverInput::Request(Err(_)) => {
                    if !sink.shared.closing.load(Ordering::Acquire) {
                        fatal = Some(anyhow::anyhow!("Backend driver command channel closed unexpectedly"));
                    }
                    break;
                },
                DriverInput::Request(Ok(request)) => {
                    let dequeued_at = Instant::now();
                    diagnostics::record(diagnostics::Stage::MainToBackend, dequeued_at.duration_since(request.forwarded_at));
                    #[cfg(feature = "perf-test")]
                    let request = {
                        let mut request = request;
                        if let Some(timing) = request.driver_timing.take() {
                            let _ = timing.send((request.forwarded_at, dequeued_at));
                        }
                        request
                    };
                    if !Application::has_background_reply(&request.method, &request.params) {
                        (request, None)
                    } else if background.len() >= BACKGROUND_REPLY_CAPACITY {
                        (request, Some(Err(anyhow::anyhow!("Backend background reply queue is full"))))
                    } else {
                        let span = diagnostics::Span::new(diagnostics::Stage::BackendRequest);
                        // Submit on the driver to preserve bulk admission
                        // order. Only waiting for the reply runs concurrently.
                        match app.submit(&request.method, request.params.clone()).await {
                            Ok(receipt) => {
                                let replies = if durable_request(&request) { &mut background.durable } else { &mut background.transient };
                                replies.spawn(async move {
                                    let _span = span;
                                    (request, receipt.await.context("backend stopped before replying").and_then(|result| result))
                                });
                                continue;
                            }
                            Err(error) => (request, Some(Err(error))),
                        }
                    }
                }
                DriverInput::Event(event) => {
                    let event = match event {
                        Ok(event) => {
                            let mut params = event["params"].clone();
                            epochs.annotate(&mut params);
                            UiEvent::Backend {
                                queued_at: Instant::now(),
                                method:event["method"].as_str().unwrap_or("error").into(), params,
                            }
                        },
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                            match app.submit("snapshot", json!({})).await {
                                Ok(receipt) => background.resync = Some(receipt),
                                Err(error) => { fatal = Some(error); break; }
                            }
                            continue;
                        }
                        Err(_) => {
                            fatal = Some(anyhow::anyhow!("Backend event stream closed unexpectedly"));
                            break;
                        },
                    };
                    if sink.events.send(event).await.is_err() && !sink.shared.closing.load(Ordering::Acquire) {
                        fatal = Some(anyhow::anyhow!("Desktop event receiver disconnected"));
                        break;
                    }
                    continue;
                }
                DriverInput::Resync(result) => {
                    let mut params = match result {
                        Ok(params) => params,
                        Err(error) => { fatal = Some(error); break; }
                    };
                    epochs.annotate(&mut params);
                    if sink.events.send(UiEvent::Backend { queued_at: Instant::now(), method:"resync".into(), params }).await.is_err() {
                        break;
                    }
                    continue;
                }
            };
            let durable = durable_request(&request);
            let starts_session = session_start(&request.method, &request.params);
            // A priority cancel can overtake an older bulk start. Reject
            // that start before it can open a microphone after cancellation.
            // A delayed or retained cancel cannot act on a newer accepted
            // generation, even if it reached this queue after the restart.
            let result = if let Some(result) = completed {
                result
            } else if (starts_session && !sink.can_start_in_epoch(request.epoch))
                || (request.method == "cancel" && sink.cancel_is_stale(request.epoch))
                || (request.method == "append_screen_frame" && request.epoch != sink.paste_epoch())
            {
                Ok(json!({"ok":true,"ignored":true}))
            } else {
                let _span = vocal_more_core::diagnostics::Span::new(vocal_more_core::diagnostics::Stage::BackendRequest);
                app.call(&request.method, request.params).await
            };
            let durable_failed = durable && result.is_err();
            let (method, params) = match result {
                Ok(mut result) => {
                    // The accepted generation inherits the request's epoch.
                    // A concurrent cancel may already have revoked it, so
                    // publishing provenance must never reopen admission here.
                    if let Some(generation) = epochs.remember_start(starts_session, request.epoch, &result) {
                        sink.shared.accepted_epoch.store(request.epoch, Ordering::Release);
                        sink.publish_generation(generation);
                    }
                    epochs.annotate(&mut result);
                    if request.method == "claim_paste"
                        && result.get("generation").is_none()
                        && let Some(object) = result.as_object_mut()
                    { object.insert("_ui_epoch".into(), json!(request.epoch)); }
                    ("rpc_response", json!({"request_id":request.id,"_ui_epoch":request.epoch,
                        "method":request.method,"durable":durable,"result":result}))
                },
                Err(error) => ("rpc_error", json!({"request_id":request.id,
                    "_ui_epoch":request.epoch,"method":request.method,"durable":durable,"message":error.to_string()})),
            };
            let response_lost = sink.events.send(UiEvent::Backend { queued_at: std::time::Instant::now(), method:method.into(), params }).await.is_err();
            if response_lost && durable_failed {
                // Closing also releases a response already blocked by
                // a full UI queue. Preserve that in-flight write's
                // failure even though its rpc_error cannot be sent.
                failures.record_durable_failure();
            }
            if response_lost && !sink.shared.closing.load(Ordering::Acquire) {
                fatal = Some(anyhow::anyhow!("Desktop response receiver disconnected"));
                break;
            }
        }
        // Also reached when close wakes a pending commands.recv(). Draining
        // only at the top of the loop would lose the handoff on that path.
        // The local quit gate already revoked paste. Let Application::close
        // persist queued completions before it cancels unfinished work.
        background.transient.abort_all();
        while let Some(result) = background.durable.join_next().await {
            match result {
                Ok((_, Ok(_))) => {}
                Ok((_, Err(_))) => failures.record_durable_failure(),
                Err(_) => failures.cleanup_failed = true,
            }
        }
        let requests = sink.shared.shutdown_requests.lock().unwrap_or_else(|e| e.into_inner()).take().unwrap_or_default();
        close_backend(
            std::iter::from_fn(|| commands.try_recv().ok()).chain(requests),
            failures,
            async |method, params| app.call(method, params).await,
            app.close(),
        ).await;
        fatal.map_or(Ok(()), Err)
    });
    runtime
        .0
        .take()
        .expect("driver runtime")
        .shutdown_timeout(std::time::Duration::from_secs(1));
    result
}

async fn close_backend(
    requests: impl IntoIterator<Item = Request>,
    failures: &mut ShutdownFailures,
    mut call: impl AsyncFnMut(&str, Value) -> Result<Value>,
    close: impl Future<Output = Result<()>>,
) {
    for mut request in requests {
        request.canonicalize();
        if durable_request(&request) && call(&request.method, request.params).await.is_err() {
            failures.record_durable_failure();
        }
    }
    if let Err(error) = close.await {
        if let Some(close) = error.downcast_ref::<CloseFailure>() {
            failures.durability_uncertain_writes = close.durability_uncertain_writes;
            // Config RPC failures were already delivered or counted above.
            failures.cleanup_failed |= !close.configuration_only();
        } else {
            failures.cleanup_failed = true;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};
    use vocal_more_backend::{config::ConfigRepository, dictionary::Dictionary};

    #[test]
    fn guarded_control_rechecks_after_waiting_for_admission() {
        let sink = sink();
        let lifecycle_epoch = AtomicU64::new(0);
        std::thread::scope(|scope| {
            let admission = sink.shared.control_admission.lock().unwrap();
            let (started, waiting) = std::sync::mpsc::channel();
            let lifecycle_epoch = &lifecycle_epoch;
            let sink = &sink;
            let producer = scope.spawn(move || {
                let epoch = lifecycle_epoch.load(Ordering::Acquire);
                started.send(()).unwrap();
                sink.send_control_guarded(
                    ControlIntent::HotkeyPressed {
                        gesture_id: 1,
                        edge_ms: 1,
                        admitted_at: Instant::now(),
                    },
                    || lifecycle_epoch.load(Ordering::Acquire) == epoch,
                )
            });
            waiting.recv().unwrap();
            lifecycle_epoch.fetch_add(1, Ordering::AcqRel);
            drop(admission);
            assert!(producer.join().unwrap().is_none());
        });
        assert_eq!(sink.shared.sequence.load(Ordering::Relaxed), 0);
    }

    fn wait_until(mut ready: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(20);
        while !ready() {
            assert!(Instant::now() < deadline, "backend fixture timed out");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn priority_cancel_overtakes_a_pending_config_receipt() -> Result<()> {
        let data = tempfile::tempdir()?;
        let path = data.path().join("config.yaml");
        ConfigRepository::open(&path)?.update("ui.language", &json!("en"))?;
        let mut options = Options::new(data.path().into());
        options.allow_test_sources = true;
        let (started, entered) = std::sync::mpsc::channel();
        let (release, gate) = std::sync::mpsc::channel();
        let gate = Mutex::new(gate);
        options.set_config_write_hook_for_test(move |_| {
            started.send(()).unwrap();
            gate.lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(8))
                .unwrap();
        });
        let (driver, sink, ui) = BackendDriver::start(options)?;
        wait_until(
            || matches!(ui.events.try_recv(), Ok(UiEvent::Backend { method, .. }) if method == "initialized"),
        );
        let config_id =
            sink.request_checked("set_config", json!({"key":"ui.language","value":"zh"}))?;
        wait_until(|| match ui.events.try_recv() {
            Ok(UiEvent::Request(request)) if request.id == config_id => {
                driver.send(request);
                true
            }
            _ => false,
        });
        entered.recv_timeout(Duration::from_secs(3))?;
        let cancel_id = sink.request_checked("cancel", json!({}))?;
        wait_until(|| match ui.controls.try_recv() {
            Ok(ControlEvent::Intent(_, request)) if request.id == cancel_id => {
                driver.send_control(request);
                true
            }
            _ => false,
        });
        wait_until(
            || matches!(ui.events.try_recv(), Ok(UiEvent::Backend { method, params, .. }) if method == "rpc_response" && params["request_id"] == cancel_id),
        );
        assert_eq!(
            ConfigRepository::open(&path)?.config.get("ui.language"),
            "en"
        );
        release.send(())?;
        wait_until(
            || matches!(ui.events.try_recv(), Ok(UiEvent::Backend { method, params, .. }) if method == "rpc_response" && params["request_id"] == config_id),
        );
        driver.close();
        wait_until(|| driver.finished());
        assert_eq!(driver.shutdown_failures(), ShutdownFailures::default());
        assert_eq!(
            ConfigRepository::open(&path)?.config.get("ui.language"),
            "zh"
        );
        Ok(())
    }

    #[test]
    fn delayed_cancel_cannot_end_a_session_accepted_after_its_epoch() -> Result<()> {
        let data = tempfile::tempdir()?;
        let mut options = Options::new(data.path().into());
        options.allow_test_sources = true;
        options.environment_key = Some("synthetic-fixture-key".into());
        let (driver, sink, ui) = BackendDriver::start(options)?;
        let terminal = |id| {
            let mut response = None;
            wait_until(|| {
                if let Ok(UiEvent::Backend { method, params, .. }) = ui.events.try_recv()
                    && matches!(method.as_str(), "rpc_response" | "rpc_error")
                    && params["request_id"] == id
                {
                    response = Some(params);
                }
                response.is_some()
            });
            response.unwrap()
        };

        // Pause the cancel after epoch admission and before queue publication.
        // Run the real start and receive acceptance before publishing it.
        let cancel = Request {
            id: sink.shared.sequence.fetch_add(1, Ordering::Relaxed) + 1,
            admitted_at: Instant::now(),
            forwarded_at: Instant::now(),
            epoch: sink.admit_epoch("cancel", &json!({})),
            method: "cancel".into(),
            params: json!({}),
            permit: None,
            #[cfg(feature = "perf-test")]
            driver_timing: None,
        };
        let start = sink.request("start_mic_test", json!({"source":{"kind":"stream"}}));
        // Wait for initialized without consuming the start queued beside it.
        let mut start_request = None;
        wait_until(|| {
            if let Ok(UiEvent::Request(request)) = ui.events.try_recv() {
                start_request = Some(request);
            }
            start_request.is_some()
        });
        driver.send(start_request.unwrap());
        let started = terminal(start);
        let generation = started["result"]["generation"]
            .as_u64()
            .context("start failed")?;
        assert!(sink.can_paste(sink.paste_epoch(), generation));
        let cancel_id = cancel.id;
        let intent =
            ControlIntent::from_rpc(&cancel.method, &cancel.params, cancel.admitted_at).unwrap();
        sink.enqueue_control(intent, cancel)?;
        let ControlEvent::Intent(_, cancel) = ui.controls.try_recv()?;
        driver.send_control(cancel);
        assert_eq!(terminal(cancel_id)["result"]["ignored"], true);

        let id = sink.request("status", json!({}));
        let mut status = None;
        wait_until(|| {
            if let Ok(UiEvent::Request(request)) = ui.events.try_recv() {
                status = Some(request);
            }
            status.is_some()
        });
        driver.send(status.unwrap());
        let status = terminal(id);
        assert_eq!(status["result"]["generation"], generation);
        assert!(matches!(
            status["result"]["state"].as_str(),
            Some("starting" | "recording")
        ));
        Ok(())
    }

    #[test]
    fn legacy_hotkey_edge_timestamp_reaches_the_backend_request() -> Result<()> {
        let data = tempfile::tempdir()?;
        let (_driver, sink, ui) = BackendDriver::start(Options::new(data.path().into()))?;
        sink.request("hotkey_released", json!({}));
        let ControlEvent::Intent(ControlIntent::HotkeyReleased { edge_ms, .. }, request) =
            ui.controls.try_recv()?
        else {
            panic!("missing hotkey release");
        };
        assert_eq!(request.params["edge_ms"], edge_ms);
        Ok(())
    }

    #[test]
    fn overflow_release_itself_wakes_the_consumer_when_a_slot_opens() -> Result<()> {
        let (control_events, controls) = async_channel::bounded(1);
        let sink = CommandSink {
            control_events,
            ..sink()
        };
        sink.request("toggle_recording", json!({}));
        let filler = controls.try_recv()?;
        let id = sink.request_checked("hotkey_released", json!({"edge_ms":42}))?;
        let release = controls.try_recv()?;
        sink.control_events.try_send(filler)?;
        let overflow = sink.control_events.try_send(release).unwrap_err();
        assert!(overflow.is_full());
        // Simulate the consumer freeing space after the failed send.
        controls.try_recv()?;
        let ControlEvent::Intent(intent, request) = overflow.into_inner();
        let _order = sink.shared.control_admission.lock().unwrap();
        assert!(sink.retain_control_fallback(intent, request).is_none());
        let ControlEvent::Intent(ControlIntent::HotkeyReleased { edge_ms: 42, .. }, request) =
            controls.try_recv()?
        else {
            panic!("the freed slot must contain the retained release");
        };
        assert_eq!(request.id, id);
        assert!(request.permit.is_some());
        assert!(!sink.shared.control_fallback.pending());
        Ok(())
    }

    #[tokio::test]
    async fn driver_fallback_wakes_without_a_followup_request() -> Result<()> {
        let (sender, receiver) = async_channel::bounded(1);
        let fallback = DriverControlFallback::default();
        let mut waiting = std::pin::pin!(fallback.recv(&receiver));
        assert!(
            futures_lite::future::poll_once(waiting.as_mut())
                .await
                .is_none()
        );
        let now = Instant::now();
        let make = |id, method: &str| Request {
            id,
            method: method.into(),
            params: json!({"edge_ms":42}),
            admitted_at: now,
            forwarded_at: now,
            epoch: 7,
            permit: None,
            #[cfg(feature = "perf-test")]
            driver_timing: None,
        };
        sender.try_send(make(1, "hotkey_pressed"))?;
        assert!(fallback.send(&sender, make(2, "hotkey_released")).is_none());
        assert_eq!(receiver.try_recv()?.id, 1);
        let release = tokio::time::timeout(std::time::Duration::from_secs(1), waiting).await?;
        assert_eq!(release.id, 2);
        assert_eq!(release.epoch, 7);
        assert_eq!(release.params["edge_ms"], 42);
        assert_eq!(release.forwarded_at, now);
        Ok(())
    }

    #[test]
    fn overflow_release_is_delivered_before_a_later_press_under_continuous_refill() -> Result<()> {
        let data = tempfile::tempdir()?;
        let (_driver, sink, ui) = BackendDriver::start(Options::new(data.path().into()))?;
        for _ in 0..CONTROL_EVENT_CAPACITY {
            sink.request("toggle_recording", json!({}));
        }
        let release = sink.request_checked("hotkey_released", json!({}))?;
        ui.controls.try_recv()?;
        let press = sink.send_control(ControlIntent::HotkeyPressed {
            gesture_id: 1,
            edge_ms: 42,
            admitted_at: Instant::now(),
        });
        // This later intent has a lower-numbered fallback slot than the press.
        let capture_end = sink.send_control(ControlIntent::EndHotkeyCapture { lease_id: 7 });

        let mut delivered = Vec::new();
        for _ in 0..CONTROL_EVENT_CAPACITY + 2 {
            let ControlEvent::Intent(_, request) = ui.controls.try_recv()?;
            delivered.push(request.id);
            let _ = sink.request_checked("toggle_recording", json!({}));
            assert_eq!(ui.controls.len(), CONTROL_EVENT_CAPACITY);
        }
        assert!(delivered.windows(2).all(|pair| pair[0] < pair[1]));
        assert_eq!(
            delivered[CONTROL_EVENT_CAPACITY - 1..],
            [release, press, capture_end]
        );
        Ok(())
    }

    #[test]
    fn refilled_control_queue_defers_fallback_until_the_paired_press_is_drained() -> Result<()> {
        let data = tempfile::tempdir()?;
        let (_driver, sink, ui) = BackendDriver::start(Options::new(data.path().into()))?;
        for _ in 0..CONTROL_EVENT_CAPACITY {
            sink.request("toggle_recording", json!({}));
        }
        ui.controls.try_recv()?;
        let press = sink.request("hotkey_pressed", json!({}));
        let release = sink.request_checked("hotkey_released", json!({}))?;
        for _ in 0..CONTROL_EVENT_CAPACITY - 1 {
            ui.controls.try_recv()?;
        }
        assert_eq!(ui.controls.len(), 1);
        assert_eq!(sink.take_control_fallback().count(), 0);
        let ControlEvent::Intent(_, request) = ui.controls.try_recv()?;
        assert_eq!(request.id, press);
        let fallback: Vec<_> = sink.take_control_fallback().collect();
        assert_eq!(fallback.len(), 1);
        assert_eq!(fallback[0].1.id, release);
        assert!(fallback[0].1.permit.is_some());
        Ok(())
    }

    #[tokio::test]
    async fn quit_handoff_drains_durable_edits_then_closes_without_a_cancel_rpc() {
        let make_request = |id, method: &str, params| Request {
            id,
            method: method.into(),
            params,
            admitted_at: Instant::now(),
            forwarded_at: Instant::now(),
            epoch: 0,
            permit: None,
            #[cfg(feature = "perf-test")]
            driver_timing: None,
        };
        let operations = std::cell::RefCell::new(Vec::new());
        let mut failures = ShutdownFailures::default();
        close_backend(
            [
                make_request(1, "set_config", json!({"key":"ui.language","value":"en"})),
                make_request(2, "cancel", json!({})),
                make_request(3, "platform_apply_audio_preset", json!({"preset":"quiet"})),
            ],
            &mut failures,
            async |method: &str, _| {
                operations.borrow_mut().push(method.to_owned());
                Ok(Value::Null)
            },
            async {
                operations.borrow_mut().push("close".into());
                Ok(())
            },
        )
        .await;
        assert_eq!(
            operations.into_inner(),
            ["set_config", "set_config_batch", "close"]
        );
        assert_eq!(failures, ShutdownFailures::default());
    }

    #[tokio::test]
    async fn driver_prioritizes_controls_and_services_events_during_continuous_bulk_traffic()
    -> Result<()> {
        let (bulk_tx, commands) = async_channel::bounded(1);
        let (control_tx, controls) = async_channel::bounded(1);
        let (events_tx, mut events) = tokio::sync::broadcast::channel(1);
        let make_request = |id, method: &str| Request {
            id,
            method: method.into(),
            params: json!({}),
            admitted_at: Instant::now(),
            forwarded_at: Instant::now(),
            epoch: 0,
            permit: None,
            #[cfg(feature = "perf-test")]
            driver_timing: None,
        };
        bulk_tx.try_send(make_request(1, "status"))?;
        events_tx.send(json!({"method":"final_result"}))?;
        control_tx.try_send(make_request(2, "hotkey_released"))?;
        let mut background = BackgroundReplies::default();
        let fallback = DriverControlFallback::default();
        assert!(matches!(
            next_driver_input(&controls, &fallback, &commands, &mut events, &mut background, true).await,
            DriverInput::Request(Ok(request)) if request.id == 2
        ));
        for id in 3..131 {
            match next_driver_input(
                &controls,
                &fallback,
                &commands,
                &mut events,
                &mut background,
                true,
            )
            .await
            {
                DriverInput::Request(Ok(_)) => bulk_tx.try_send(make_request(id, "status"))?,
                DriverInput::Event(Ok(event)) => {
                    assert_eq!(event["method"], "final_result");
                    return Ok(());
                }
                _ => panic!("unexpected driver input"),
            }
        }
        panic!("ready backend event starved behind continuous bulk traffic");
    }

    #[test]
    fn in_flight_durable_failure_is_counted_when_its_rpc_error_cannot_be_delivered() -> Result<()> {
        let data = tempfile::tempdir()?;
        let config_path = data.path().join("config.yaml");
        ConfigRepository::open(&config_path)?.update("ui.language", &json!("en"))?;
        let (driver, sink, ui) = BackendDriver::start(Options::new(data.path().into()))?;
        let events = ui.events;
        wait_until(
            || matches!(events.try_recv(), Ok(UiEvent::Backend { method, .. }) if method == "initialized"),
        );
        let failure_id = sink.request_checked(
            "set_config",
            json!({"key":"api_key","value":"private in-flight value"}),
        )?;
        let later_id = sink.request_checked(
            "add_dict_entry",
            json!({"term":"saved after in-flight failure"}),
        )?;
        let mut failure = None;
        let mut later = None;
        wait_until(|| {
            if let Ok(UiEvent::Request(request)) = events.try_recv() {
                if request.id == failure_id {
                    failure = Some(request);
                } else if request.id == later_id {
                    later = Some(request);
                }
            }
            failure.is_some() && later.is_some()
        });
        for _ in 0..UI_QUEUE_CAPACITY {
            sink.emit("test_filler", json!({}));
        }
        assert_eq!(events.len(), UI_QUEUE_CAPACITY);
        std::fs::remove_file(&config_path)?;
        std::fs::create_dir(&config_path)?;
        driver.send(failure.unwrap());
        // Private queue observation is only a test synchronization barrier:
        // the durable RPC was consumed and is either executing or waiting to
        // deliver its error to the deliberately saturated event channel.
        wait_until(|| driver.commands.is_empty());
        driver.close_with_requests(vec![later.unwrap()])?;
        wait_until(|| driver.finished());
        assert_eq!(
            driver.shutdown_failures(),
            ShutdownFailures {
                failed_durable_requests: 1,
                durability_uncertain_writes: 0,
                cleanup_failed: false,
            }
        );
        assert_eq!(events.len(), UI_QUEUE_CAPACITY);
        assert_eq!(
            Dictionary::open(&data.path().join("dictionary.yaml"))?.entries[0].term,
            "saved after in-flight failure"
        );
        Ok(())
    }

    #[test]
    fn driver_fatal_error_sets_only_the_cleanup_failure_flag() -> Result<()> {
        let data = tempfile::NamedTempFile::new()?;
        // A file cannot be opened as an Application data directory. The fatal
        // driver error is aggregated without retaining its raw message/path.
        let (driver, _sink, _events) = BackendDriver::start(Options::new(data.path().into()))?;
        wait_until(|| driver.finished());
        let failures = driver.shutdown_failures();
        assert_eq!(
            failures,
            ShutdownFailures {
                failed_durable_requests: 0,
                durability_uncertain_writes: 0,
                cleanup_failed: true,
            }
        );
        assert_eq!(
            format!("{failures:?}"),
            "ShutdownFailures { failed_durable_requests: 0, durability_uncertain_writes: 0, cleanup_failed: true }"
        );
        Ok(())
    }

    fn sink() -> CommandSink {
        CommandSink {
            events: async_channel::bounded(8).0,
            control_events: async_channel::bounded(8).0,
            shared: Arc::new(Shared {
                sequence: AtomicU64::new(0),
                admission: AtomicU64::new(0),
                control_admission: Mutex::new(()),
                accepted_epoch: AtomicU64::new(0),
                generation: AtomicU64::new(7),
                closing: AtomicBool::new(false),
                quit_requested: AtomicBool::new(false),
                budget: Arc::new(AtomicUsize::new(0)),
                overflow: Mutex::new(Overflow::default()),
                control_fallback: ControlFallback::default(),
                shutdown_requests: Mutex::new(None),
            }),
        }
    }
    #[test]
    fn panicked_driver_publishes_loss_even_with_a_full_ui_queue() {
        let (events, ui) = async_channel::bounded(1);
        let sink = CommandSink { events, ..sink() };
        assert!(sink.emit("fixture_full", json!({})));
        let driver = BackendDriver {
            commands: async_channel::bounded(1).0,
            control_commands: async_channel::bounded(1).0,
            control_fallback: Arc::new(DriverControlFallback::default()),
            sink: sink.clone(),
            exit: Arc::new(PublishedDriverExit::default()),
        };
        let exit = driver.exit.clone();
        assert!(!driver.finished());
        let (release, held) = std::sync::mpsc::channel();
        let (started, running) = std::sync::mpsc::channel();
        let (done, exited) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            supervise_driver(&exit, &sink, |_| {
                let runtime = DriverRuntime(Some(tokio::runtime::Runtime::new().unwrap()));
                runtime.0.as_ref().unwrap().spawn_blocking(move || {
                    started.send(()).unwrap();
                    let _ = held.recv();
                });
                running.recv_timeout(Duration::from_secs(2)).unwrap();
                panic!("simulated driver failure");
            });
            done.send(()).unwrap();
        });
        exited
            .recv_timeout(Duration::from_secs(2))
            .expect("panic must publish exit while a runtime worker is still blocked");
        assert!(driver.finished());
        assert!(
            matches!(driver.exit_status(), Some(DriverExit::DriverLost(message)) if message.contains("panicked"))
        );
        assert_eq!(ui.len(), 1);
        release.send(()).unwrap();
        worker.join().unwrap();
    }

    #[test]
    fn cancellation_revokes_platform_delivery_before_main_thread_dispatch() {
        let sink = sink();
        assert!(sink.can_paste(0, 7));
        sink.request("cancel", json!({}));
        assert!(!sink.can_paste(0, 7));
    }
    #[test]
    fn quit_revokes_paste_and_survives_a_full_ui_queue() {
        let (events, _receiver) = async_channel::bounded(1);
        let sink = CommandSink { events, ..sink() };
        sink.request_checked("snapshot", json!({})).unwrap();
        assert!(sink.request_checked("platform_quit", json!({})).is_err());
        assert!(!sink.can_paste(0, 7));
        assert!(sink.take_quit_request());
        assert!(!sink.take_quit_request());
    }
    #[test]
    fn an_idle_start_attempt_does_not_revoke_the_current_epoch() {
        let sink = sink();
        assert!(!sink.can_paste(0, 6));
        sink.update_session("idle", 7);
        sink.request("hotkey_pressed", json!({}));
        assert!(sink.can_paste(0, 7));
        sink.update_session("starting", 8);
        sink.update_session("idle", 7);
        assert!(!sink.can_paste(0, 7));
        assert!(sink.can_paste(0, 8));
    }
    #[test]
    fn queued_requests_keep_their_admitted_epoch_after_cancel_and_restart() {
        let sink = sink();
        // Retain a receiver: a disconnected queue deliberately rejects work.
        let (events, requests) = async_channel::bounded(8);
        let (control_events, controls) = async_channel::bounded(8);
        let sink = CommandSink {
            events,
            control_events,
            ..sink
        };
        sink.update_session("idle", 7);
        sink.request("start", json!({}));
        sink.request("cancel", json!({}));
        sink.request("start", json!({}));
        let admitted: Vec<_> = (0..2)
            .map(|_| match requests.try_recv().unwrap() {
                UiEvent::Request(request) => request.epoch,
                _ => unreachable!(),
            })
            .collect();
        let ControlEvent::Intent(_, cancel) = controls.try_recv().unwrap();
        assert_eq!(admitted, [0, 2]);
        assert_eq!(cancel.epoch, 1);
        assert_eq!(sink.paste_epoch(), 2);
        assert!(!sink.can_paste(0, 7));
    }
    #[test]
    fn audio_lifecycle_routes_through_control_lane_and_retains_latest_on_overflow() {
        let (events, _requests) = async_channel::bounded(8);
        let (control_events, controls) = async_channel::bounded(CONTROL_EVENT_CAPACITY);
        let sink = CommandSink {
            events,
            control_events,
            ..sink()
        };
        // Saturate the control channel so fallback retention handles overflow.
        for _ in 0..CONTROL_EVENT_CAPACITY {
            sink.send_control(ControlIntent::ToggleRecording {
                edge_ms: 1,
                admitted_at: Instant::now(),
            });
        }
        sink.send_control(ControlIntent::AudioLifecycle { suspended: false });
        sink.send_control(ControlIntent::AudioLifecycle { suspended: true });
        for _ in 0..CONTROL_EVENT_CAPACITY {
            assert!(controls.try_recv().is_ok());
        }
        let retained: Vec<_> = sink.take_control_fallback().collect();
        assert_eq!(retained.len(), 1);
        assert!(matches!(
            retained[0].0,
            ControlIntent::AudioLifecycle { suspended: true }
        ));
        assert_eq!(retained[0].1.method, "audio_lifecycle");
        assert_eq!(retained[0].1.params["suspended"], true);
    }
    #[test]
    fn provenance_is_bounded_and_snapshot_recovery_does_not_relabel_old_pastes() {
        let mut epochs = SessionEpochs::default();
        for generation in 1..=SESSION_EPOCH_CAPACITY as u64 + 1 {
            epochs.remember_start(
                true,
                generation * 2,
                &json!({"generation":generation,"recording_id":"fixture"}),
            );
        }
        assert_eq!(epochs.entries.len(), SESSION_EPOCH_CAPACITY);
        let mut snapshot = json!({"generation":129,"pending_pastes":[
            {"generation":1,"_ui_epoch":999}, {"generation":128}, {"generation":129}
        ],"last_result":{"generation":128}});
        epochs.annotate(&mut snapshot);
        assert!(snapshot["pending_pastes"][0].get("_ui_epoch").is_none());
        assert_eq!(snapshot["pending_pastes"][1]["_ui_epoch"], 256);
        assert_eq!(snapshot["pending_pastes"][2]["_ui_epoch"], 258);
        assert_eq!(snapshot["last_result"]["_ui_epoch"], 256);
        // A repeated response with the same generation cannot rebind it.
        epochs.remember_start(
            true,
            999,
            &json!({"generation":128,"recording_id":"fixture"}),
        );
        epochs.annotate(&mut snapshot);
        assert_eq!(snapshot["last_result"]["_ui_epoch"], 256);
    }
}
