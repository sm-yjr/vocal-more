// SPDX-License-Identifier: GPL-3.0-only
use super::{class, ffi, ns};
use crate::bridge::{CommandSink, ControlIntent};
use objc2::{
    msg_send,
    rc::{Retained, autoreleasepool},
    runtime::AnyObject,
};
use serde_json::{Value, json};
use std::{
    collections::BTreeSet,
    ptr,
    sync::{
        Arc, LazyLock, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use vocal_more_core::diagnostics::{self, Stage, monotonic_ms};

pub const CAPTURE_LEASE_TTL: Duration = Duration::from_secs(15);
const COMMAND_MASK: u64 = 0x100000;
const SHORTCUT_MODIFIER_MASK: u64 = 0x9e0000;

#[derive(Clone, Copy)]
struct CaptureLease {
    lease_id: u64,
    expires_at: Instant,
}

struct CapturedKey {
    lease_id: u64,
    code: u16,
    name: &'static str,
    modifier: bool,
    mask: u64,
}

#[derive(Default)]
struct EventOutcome {
    consume: bool,
    control: Option<ControlIntent>,
    capture: Option<CapturedKey>,
    ended: Option<u64>,
}

#[derive(Default)]
struct TapEvent {
    kind: u32,
    code: u16,
    flags: u64,
    repeat: bool,
    character: Option<char>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Binding {
    code: u16,
    modifier: bool,
    flags: u64,
}
#[derive(Default)]
struct State {
    bindings: Vec<Binding>,
    modifiers: BTreeSet<u16>,
    regular: BTreeSet<u16>,
    capture: Option<CaptureLease>,
    last_lease_id: u64,
    last_gesture_id: u64,
    active_gesture_id: Option<u64>,
    capture_modifiers: BTreeSet<u16>,
    double_cmd: bool,
    double_tap_threshold: std::time::Duration,
    cmd_down: BTreeSet<u16>,
    cmd_interrupted: bool,
    last_cmd_up: Option<std::time::Instant>,
    tap: usize,
    run_loop: usize,
    stopping: bool,
    suspended: bool,
    cancel_armed: bool,
    disabled_count: u64,
}
impl State {
    fn pressed(&self) -> bool {
        !self.modifiers.is_empty() || !self.regular.is_empty()
    }
    fn configure(&mut self, config: &Value) {
        self.bindings.clear();
        let active = config
            .pointer("/hotkey/active_hotkeys")
            .and_then(Value::as_array);
        let uses_fn = active.map(|a| a.iter().any(|v| v == "fn")).unwrap_or(true);
        if uses_fn {
            self.bindings.push(Binding {
                code: 63,
                modifier: true,
                flags: 0x800000,
            });
        }
        self.double_cmd = active.is_some_and(|a| a.iter().any(|v| v == "double_cmd"))
            || config
                .pointer("/hotkey/double_cmd")
                .and_then(Value::as_bool)
                .unwrap_or(false);
        self.double_tap_threshold = std::time::Duration::from_secs_f64(
            config
                .pointer("/hotkey/double_tap_threshold")
                .and_then(Value::as_f64)
                .filter(|value| value.is_finite())
                .unwrap_or(0.3)
                .clamp(0.15, 0.5),
        );
        self.cmd_down.clear();
        self.cmd_interrupted = false;
        self.last_cmd_up = None;
        let keys = config
            .pointer("/hotkey/custom_keys")
            .and_then(Value::as_array);
        let legacy = config.pointer("/hotkey/custom_key");
        for value in keys
            .filter(|a| !a.is_empty())
            .map(|a| a.iter().collect::<Vec<_>>())
            .unwrap_or_else(|| legacy.filter(|v| v.is_object()).into_iter().collect())
        {
            let Some(code) = value["key_code"]
                .as_u64()
                .and_then(|v| u16::try_from(v).ok())
            else {
                continue;
            };
            if let Some((_, modifier, flags)) = key_definition(code)
                && value["is_modifier"].as_bool() == Some(modifier)
                && value["flag_mask"].as_u64() == Some(flags)
            {
                self.bindings.push(Binding {
                    code,
                    modifier,
                    flags,
                });
            }
        }
        self.modifiers
            .retain(|key| self.bindings.iter().any(|b| b.modifier && b.code == *key));
        self.regular
            .retain(|key| self.bindings.iter().any(|b| !b.modifier && b.code == *key));
    }
    fn clear_held(&mut self) -> Option<u64> {
        self.modifiers.clear();
        self.regular.clear();
        self.capture_modifiers.clear();
        self.cmd_down.clear();
        self.cmd_interrupted = false;
        self.last_cmd_up = None;
        self.active_gesture_id.take()
    }
    fn begin_capture(&mut self, now: Instant) -> u64 {
        self.last_lease_id += 1;
        let lease_id = self.last_lease_id;
        self.capture = Some(CaptureLease {
            lease_id,
            expires_at: now + CAPTURE_LEASE_TTL,
        });
        lease_id
    }
    fn end_capture(&mut self, lease_id: Option<u64>) -> Option<u64> {
        let capture = self.capture?;
        if lease_id.is_some_and(|id| id != capture.lease_id) {
            return None;
        }
        self.capture = None;
        self.capture_modifiers.clear();
        Some(capture.lease_id)
    }
    fn expire_capture(&mut self, now: Instant) -> Option<u64> {
        let capture = self.capture?;
        if now >= capture.expires_at {
            self.end_capture(Some(capture.lease_id))
        } else {
            None
        }
    }
    #[cfg(test)]
    fn note_pointer_down(&mut self) {
        self.cmd_interrupted = true;
        self.last_cmd_up = None;
    }

    fn event_at(&mut self, event: TapEvent, now: Instant, edge_ms: u64) -> EventOutcome {
        let TapEvent {
            kind,
            code,
            flags,
            repeat,
            character,
        } = event;
        let mut output = EventOutcome {
            ended: self.expire_capture(now),
            ..EventOutcome::default()
        };
        if kind >= 0xffff_fffe {
            self.disabled_count += 1;
            if let Some(gesture_id) = self.clear_held() {
                output.control = Some(ControlIntent::HotkeyReconcileReleased {
                    gesture_id,
                    edge_ms,
                    admitted_at: now,
                });
            }
            return output;
        }
        if self.suspended {
            return output;
        }
        if let Some(capture) = self.capture {
            let close_chord = matches!(character, Some('w' | 'W'))
                && flags & SHORTCUT_MODIFIER_MASK == COMMAND_MASK;
            let escape = kind == 10 && code == 53;
            if close_chord || escape {
                if escape || (kind == 10 && !repeat) {
                    output.ended = self.end_capture(Some(capture.lease_id));
                }
                // Let AppKit's Cmd-W action reach the Settings window.
                output.consume = escape;
                return output;
            }
            output.consume = true;
            if let Some((name, modifier, mask)) = key_definition(code) {
                let down = if modifier && kind == 12 {
                    if self.capture_modifiers.remove(&code) {
                        false
                    } else if modifier_down(code, flags, mask) {
                        self.capture_modifiers.insert(code);
                        true
                    } else {
                        false
                    }
                } else {
                    !modifier && kind == 10
                };
                if down && !repeat {
                    output.capture = Some(CapturedKey {
                        lease_id: capture.lease_id,
                        code,
                        name,
                        modifier,
                        mask,
                    });
                }
            }
            return output;
        }
        let before = self.pressed();
        if let Some(binding) = self.bindings.iter().copied().find(|b| b.code == code) {
            self.last_cmd_up = None;
            self.cmd_interrupted = true;
            if binding.modifier && kind == 12 {
                // flags aggregate both siblings. A physical key's second change
                // is its release even if the other sibling keeps the flag set.
                if !self.modifiers.remove(&code) && modifier_down(code, flags, binding.flags) {
                    self.modifiers.insert(code);
                }
            } else if !binding.modifier && kind == 10 && !repeat {
                self.regular.insert(code);
            } else if !binding.modifier && kind == 11 {
                self.regular.remove(&code);
            }
            let after = self.pressed();
            if !before && after {
                self.last_gesture_id += 1;
                self.active_gesture_id = Some(self.last_gesture_id);
                output.control = Some(ControlIntent::HotkeyPressed {
                    gesture_id: self.last_gesture_id,
                    edge_ms,
                    admitted_at: now,
                });
            } else if before
                && !after
                && let Some(gesture_id) = self.active_gesture_id.take()
            {
                output.control = Some(ControlIntent::HotkeyReleased {
                    gesture_id,
                    edge_ms,
                    admitted_at: now,
                });
            }
            output.consume = true;
            return output;
        }
        if kind == 10 && code == 53 && !repeat && (self.cancel_armed || self.pressed()) {
            output.control = Some(ControlIntent::Cancel {
                edge_ms,
                admitted_at: now,
            });
        }
        if self.double_cmd && kind == 12 && matches!(code, 54 | 55) {
            let was_down = self.cmd_down.remove(&code);
            if !was_down && modifier_down(code, flags, COMMAND_MASK) {
                if self.cmd_down.is_empty() {
                    self.cmd_interrupted = false;
                } else {
                    // Both physical Command keys held together form one chord,
                    // never two taps when their releases arrive separately.
                    self.cmd_interrupted = true;
                    self.last_cmd_up = None;
                }
                self.cmd_down.insert(code);
            } else if was_down && self.cmd_down.is_empty() && !self.cmd_interrupted {
                if self.last_cmd_up.take().is_some_and(|time| {
                    now.saturating_duration_since(time) <= self.double_tap_threshold
                }) {
                    output.control = Some(ControlIntent::ToggleRecording {
                        edge_ms,
                        admitted_at: now,
                    });
                } else {
                    self.last_cmd_up = Some(now);
                }
            }
        } else if kind == 10 || kind == 12 {
            self.last_cmd_up = None;
            self.cmd_interrupted = true;
        }
        output
    }
}

// Quartz includes per-side IOKit flags for physical modifiers. When held
// state was just invalidated, a sibling's aggregate flag can survive a release.
fn modifier_down(code: u16, flags: u64, aggregate: u64) -> bool {
    let (left, right, is_left) = match code {
        54 | 55 => (0x8, 0x10, code == 55),
        56 | 60 => (0x2, 0x4, code == 56),
        58 | 61 => (0x20, 0x40, code == 58),
        59 | 62 => (0x1, 0x2000, code == 59),
        _ => return flags & aggregate != 0,
    };
    if flags & (left | right) != 0 {
        flags & if is_left { left } else { right } != 0
    } else {
        flags & aggregate != 0
    }
}

struct TapContext {
    state: Arc<Mutex<State>>,
    running: Arc<AtomicBool>,
    lifecycle_epoch: Arc<AtomicU64>,
    publish_lock: Arc<Mutex<()>>,
    commands: CommandSink,
}
impl TapContext {
    fn publish_control(&self, intent: ControlIntent, epoch: u64) {
        let _publication = self.publish_lock.lock().unwrap_or_else(|e| e.into_inner());
        self.commands
            .send_control_if_current(intent, &self.lifecycle_epoch, epoch);
    }
}

fn edge_ms_from_timestamp(timestamp_ns: u64) -> u64 {
    if timestamp_ns == 0 {
        monotonic_ms()
    } else {
        timestamp_ns / 1_000_000
    }
}

// Quartz timestamps use nanoseconds on the Mach absolute clock.
fn mach_now_ns() -> u64 {
    static TIMEBASE: LazyLock<ffi::MachTimebaseInfo> = LazyLock::new(|| {
        let mut info = ffi::MachTimebaseInfo::default();
        if unsafe { ffi::mach_timebase_info(&mut info) } == 0 && info.denom != 0 {
            info
        } else {
            ffi::MachTimebaseInfo { numer: 0, denom: 1 }
        }
    });
    let ticks = unsafe { ffi::mach_absolute_time() };
    (u128::from(ticks) * u128::from(TIMEBASE.numer) / u128::from(TIMEBASE.denom))
        .try_into()
        .unwrap_or(u64::MAX)
}

fn physical_edge_latency(callback_ns: u64, event_ns: u64) -> Duration {
    if event_ns == 0 {
        Duration::ZERO
    } else {
        Duration::from_nanos(callback_ns.saturating_sub(event_ns))
    }
}

#[cfg(any(test, feature = "ui-test"))]
pub(crate) struct QuartzReplay {
    context: TapContext,
    press_timestamp_ns: u64,
}

#[cfg(any(test, feature = "ui-test"))]
impl QuartzReplay {
    pub(crate) fn new(commands: CommandSink) -> Self {
        let mut state = State::default();
        state.configure(&json!({}));
        Self {
            context: TapContext {
                state: Arc::new(Mutex::new(state)),
                running: Arc::new(AtomicBool::new(true)),
                lifecycle_epoch: Arc::default(),
                publish_lock: Arc::default(),
                commands,
            },
            press_timestamp_ns: mach_now_ns().saturating_sub(400_000_000),
        }
    }

    pub(crate) fn edge(&mut self, down: bool) -> anyhow::Result<()> {
        use anyhow::Context as _;

        // Invoke the production callback with a private Quartz event. The
        // event timestamps model a 370 ms hold without depending on scheduling.
        let (flags, timestamp) = if down {
            (0x800000, self.press_timestamp_ns)
        } else {
            (0, self.press_timestamp_ns + 370_000_000)
        };
        unsafe {
            let event =
                ffi::Owned::from_create(ffi::CGEventCreateKeyboardEvent(ptr::null(), 63, down))
                    .context("could not create fixture keyboard event")?;
            ffi::CGEventSetFlags(event.as_ptr(), flags);
            ffi::CGEventSetTimestamp(event.as_ptr(), timestamp);
            callback(
                ptr::null_mut(),
                12,
                event.as_ptr().cast_mut(),
                (&mut self.context as *mut TapContext).cast(),
            );
        }
        Ok(())
    }
}

fn event_character(event: ffi::Ref) -> Option<char> {
    let mut length = 0;
    let mut utf16 = [0; 2];
    // SAFETY: the tap owns a live keyboard event and the buffer has two units.
    unsafe {
        ffi::CGEventKeyboardGetUnicodeString(event, 2, &mut length, utf16.as_mut_ptr());
    }
    let mut chars = char::decode_utf16(utf16.get(..length as usize)?.iter().copied());
    let character = chars.next()?.ok()?;
    chars.next().is_none().then_some(character)
}

unsafe extern "C" fn callback(
    _: ffi::MutRef,
    kind: u32,
    event: ffi::MutRef,
    user: ffi::MutRef,
) -> ffi::MutRef {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let context = unsafe { &*(user.cast::<TapContext>()) };
        if !context.running.load(Ordering::Acquire) {
            return event;
        }
        let now = Instant::now();
        let callback_ns = if diagnostics::enabled() {
            mach_now_ns()
        } else {
            0
        };
        let disabled = kind >= 0xffff_fffe;
        // Disable notifications need no CGEvent. Ignore our own clipboard keys.
        let key = if disabled {
            TapEvent {
                kind,
                ..TapEvent::default()
            }
        } else {
            if event.is_null()
                || unsafe { ffi::CGEventGetIntegerValueField(event, 42) }
                    == super::paste::OWN_EVENT_TAG
            {
                return event;
            }
            let flags = unsafe { ffi::CGEventGetFlags(event) };
            TapEvent {
                kind,
                code: unsafe { ffi::CGEventGetIntegerValueField(event, 9) as u16 },
                flags,
                repeat: unsafe { ffi::CGEventGetIntegerValueField(event, 8) != 0 },
                character: if matches!(kind, 10 | 11)
                    && flags & SHORTCUT_MODIFIER_MASK == COMMAND_MASK
                {
                    event_character(event)
                } else {
                    None
                },
            }
        };
        let timestamp_ns = if disabled {
            0
        } else {
            unsafe { ffi::CGEventGetTimestamp(event) }
        };
        let edge_ms = edge_ms_from_timestamp(timestamp_ns);
        let (outcome, tap, epoch) = {
            let mut state = context.state.lock().unwrap_or_else(|p| p.into_inner());
            if state.stopping {
                return event;
            }
            let epoch = context.lifecycle_epoch.load(Ordering::Acquire);
            let outcome = state.event_at(key, now, edge_ms);
            let tap = if disabled && !state.suspended {
                unsafe { ffi::Owned::retain(state.tap as ffi::Ref) }
            } else {
                None
            };
            (outcome, tap, epoch)
        };
        if let Some(intent) = outcome.control {
            if matches!(
                intent,
                ControlIntent::HotkeyPressed { .. } | ControlIntent::HotkeyReleased { .. }
            ) {
                diagnostics::record(
                    Stage::PhysicalEdge,
                    physical_edge_latency(callback_ns, timestamp_ns),
                );
            }
            context.publish_control(intent, epoch);
        }
        if let Some(lease_id) = outcome.ended {
            context
                .commands
                .send_control(ControlIntent::EndHotkeyCapture { lease_id });
        }
        if let Some(key) = outcome.capture {
            context.commands.emit(
                "hotkey_capture",
                json!({
                    "lease_id":key.lease_id,"key_code":key.code,"display_name":key.name,
                    "is_modifier":key.modifier,"flag_mask":key.mask,"repeat":false
                }),
            );
        }
        if disabled {
            if let Some(tap) = tap {
                unsafe { ffi::CGEventTapEnable(tap.as_ptr(), true) };
            }
            invalidate_status(&context.commands, false);
        }
        if outcome.consume {
            ptr::null_mut()
        } else {
            event
        }
    }))
    .unwrap_or(event)
}

pub(super) fn invalidate_status(commands: &CommandSink, refresh_permissions: bool) {
    commands.request(
        "platform_event",
        json!({"method":"platform_status_invalidated","params":{"refresh_permissions":refresh_permissions}}),
    );
}

fn send_reconcile(commands: &CommandSink, gesture_id: u64) {
    commands.send_control(ControlIntent::HotkeyReconcileReleased {
        gesture_id,
        edge_ms: monotonic_ms(),
        admitted_at: Instant::now(),
    });
}

pub struct Hotkeys {
    state: Arc<Mutex<State>>,
    commands: CommandSink,
    worker: Option<JoinHandle<()>>,
    exited: Option<mpsc::Receiver<()>>,
    running: Arc<AtomicBool>,
    lifecycle_epoch: Arc<AtomicU64>,
    publish_lock: Arc<Mutex<()>>,
    guard: FnGuard,
    disabled: bool,
    asleep: bool,
    session_inactive: bool,
    screen_locked: bool,
}
impl Hotkeys {
    pub fn new(
        commands: CommandSink,
        config: &Value,
        disabled: bool,
        session_inactive: bool,
    ) -> Self {
        let mut state = State {
            suspended: session_inactive,
            ..State::default()
        };
        state.configure(config);
        Self {
            state: Arc::new(Mutex::new(state)),
            commands,
            worker: None,
            exited: None,
            running: Arc::new(AtomicBool::new(false)),
            lifecycle_epoch: Arc::new(AtomicU64::new(0)),
            publish_lock: Arc::new(Mutex::new(())),
            guard: FnGuard::default(),
            disabled,
            asleep: false,
            session_inactive,
            screen_locked: false,
        }
    }
    pub(super) fn sync_guard(&mut self) {
        if self.disabled {
            return;
        }
        let (tap, running, uses_fn) = {
            let s = self.state.lock().unwrap();
            (
                unsafe { ffi::Owned::retain(s.tap as ffi::Ref) },
                self.running.load(Ordering::Acquire),
                !s.suspended && (s.capture.is_some() || s.bindings.iter().any(|b| b.code == 63)),
            )
        };
        let needs_fn = uses_fn
            && running
            && tap.is_some_and(|tap| unsafe {
                ffi::AXIsProcessTrusted() && ffi::CGEventTapIsEnabled(tap.as_ptr())
            });
        if needs_fn {
            self.guard.suppress();
        } else {
            self.guard.restore();
        }
    }
    pub(super) fn start(&mut self) -> std::io::Result<()> {
        if self.disabled || self.state.lock().unwrap().suspended {
            return Ok(());
        }
        if self.worker.as_ref().is_some_and(|t| !t.is_finished()) {
            return Ok(());
        }
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
        let state = self.state.clone();
        let commands = self.commands.clone();
        let (exit, exited) = mpsc::channel();
        let running = self.running.clone();
        let lifecycle_epoch = self.lifecycle_epoch.clone();
        let publish_lock = self.publish_lock.clone();
        let worker = thread::Builder::new()
            .name("vocal-more-event-tap".into())
            .spawn(move || {
                let _exit = exit;
                autoreleasepool(|_| {
                    let mut context = Box::new(TapContext {
                        state: state.clone(),
                        running: running.clone(),
                        lifecycle_epoch,
                        publish_lock,
                        commands,
                    });
                    let mask = (1u64 << 10) | (1u64 << 11) | (1u64 << 12);
                    let Some(tap) = (unsafe {
                        ffi::Owned::from_create(ffi::CGEventTapCreate(
                            0,
                            0,
                            0,
                            mask,
                            callback,
                            (&mut *context as *mut TapContext).cast(),
                        ))
                    }) else {
                        invalidate_status(&context.commands, false);
                        return;
                    };
                    let Some(source) = (unsafe {
                        ffi::Owned::from_create(ffi::CFMachPortCreateRunLoopSource(
                            ptr::null(),
                            tap.as_ptr(),
                            0,
                        ))
                    }) else {
                        invalidate_status(&context.commands, false);
                        return;
                    };
                    let run_loop = unsafe { ffi::CFRunLoopGetCurrent() };
                    unsafe {
                        ffi::CFRunLoopAddSource(
                            run_loop,
                            source.as_ptr(),
                            ffi::kCFRunLoopCommonModes,
                        );
                        ffi::CGEventTapEnable(tap.as_ptr(), true);
                    }
                    let started = {
                        let mut s = state.lock().unwrap();
                        if !s.stopping {
                            s.tap = tap.as_ptr() as usize;
                            s.run_loop = run_loop as usize;
                            running.store(true, Ordering::Release);
                        }
                        !s.stopping
                    };
                    if started {
                        invalidate_status(&context.commands, false);
                        if running.load(Ordering::Acquire) {
                            unsafe { ffi::CFRunLoopRun() };
                        }
                    }
                    let reconcile = {
                        let mut s = state.lock().unwrap();
                        running.store(false, Ordering::Release);
                        s.tap = 0;
                        s.run_loop = 0;
                        s.clear_held().filter(|_| !s.stopping)
                    };
                    if let Some(gesture_id) = reconcile {
                        send_reconcile(&context.commands, gesture_id);
                    }
                    unsafe {
                        ffi::CGEventTapEnable(tap.as_ptr(), false);
                        ffi::CFRunLoopRemoveSource(
                            run_loop,
                            source.as_ptr(),
                            ffi::kCFRunLoopCommonModes,
                        );
                        ffi::CFMachPortInvalidate(tap.as_ptr());
                    }
                    invalidate_status(&context.commands, false);
                })
            })?;
        self.worker = Some(worker);
        self.exited = Some(exited);
        Ok(())
    }
    pub fn configure(&mut self, config: &Value) {
        self.reconcile_transition(|state| {
            state.configure(config);
            let reconcile = if state.pressed() {
                None
            } else {
                state.active_gesture_id.take()
            };
            ((), reconcile)
        });
        self.sync_guard();
    }
    pub fn begin_capture(&mut self) -> Option<u64> {
        let tap = {
            let state = self.state.lock().unwrap();
            if state.suspended || !self.running.load(Ordering::Acquire) {
                return None;
            }
            unsafe { ffi::Owned::retain(state.tap as ffi::Ref) }
        }?;
        if !unsafe { ffi::AXIsProcessTrusted() && ffi::CGEventTapIsEnabled(tap.as_ptr()) } {
            return None;
        }
        let lease_id = self.reconcile_transition(|state| {
            if state.tap != tap.as_ptr() as usize {
                return (None, None);
            }
            let reconcile = state.clear_held();
            (Some(state.begin_capture(Instant::now())), reconcile)
        })?;
        self.sync_guard();
        Some(lease_id)
    }
    fn reconcile_transition<T>(
        &self,
        transition: impl FnOnce(&mut State) -> (T, Option<u64>),
    ) -> T {
        // Sequence state invalidation and reconciliation against publication of
        // a callback that has parsed an edge and released the State lock.
        let _publication = self.publish_lock.lock().unwrap();
        let (result, reconcile) = {
            let mut state = self.state.lock().unwrap();
            let (result, reconcile) = transition(&mut state);
            if reconcile.is_some() {
                self.lifecycle_epoch.fetch_add(1, Ordering::AcqRel);
            }
            (result, reconcile)
        };
        if let Some(gesture_id) = reconcile {
            send_reconcile(&self.commands, gesture_id);
        }
        result
    }
    pub fn set_cancel_armed(&self, armed: bool) {
        self.state.lock().unwrap().cancel_armed = armed;
    }
    pub fn end_capture(&mut self, lease_id: Option<u64>) {
        self.state.lock().unwrap().end_capture(lease_id);
        self.sync_guard();
    }
    pub(super) fn capture_deadline(&self) -> Option<Instant> {
        self.state
            .lock()
            .unwrap()
            .capture
            .map(|lease| lease.expires_at)
    }
    pub(super) fn expire_capture(&mut self, now: Instant) -> bool {
        let expired = self.state.lock().unwrap().expire_capture(now);
        if let Some(lease_id) = expired {
            self.commands
                .send_control(ControlIntent::EndHotkeyCapture { lease_id });
            self.sync_guard();
        }
        expired.is_some()
    }
    pub(super) fn handle_app_deactivated(&mut self) {
        self.end_capture(None);
        // Also invalidates a begin still queued behind bulk requests.
        self.commands
            .send_control(ControlIntent::EndHotkeyCapture { lease_id: 0 });
    }
    pub(super) fn set_asleep(&mut self, asleep: bool) {
        self.asleep = asleep;
        if asleep {
            self.handle_sleep_or_lock();
        } else {
            self.resume_if_active();
        }
    }
    pub(super) fn set_session_inactive(&mut self, inactive: bool) {
        self.session_inactive = inactive;
        if inactive {
            self.handle_sleep_or_lock();
        } else {
            self.resume_if_active();
        }
    }
    pub(super) fn set_initial_screen_locked(&mut self, locked: bool) {
        self.screen_locked = locked;
        if locked {
            self.state.lock().unwrap().suspended = true;
        }
    }
    pub(super) fn set_screen_locked(&mut self, locked: bool) {
        self.screen_locked = locked;
        if locked {
            self.handle_sleep_or_lock();
        } else {
            self.resume_if_active();
        }
    }
    pub(super) fn is_suspended(&self) -> bool {
        self.asleep
            || self.session_inactive
            || self.screen_locked
            || self.state.lock().unwrap().suspended
    }
    pub fn handle_sleep_or_lock(&mut self) {
        {
            let _publication = self.publish_lock.lock().unwrap();
            {
                let mut state = self.state.lock().unwrap();
                state.suspended = true;
                state.clear_held();
                state.end_capture(None);
                self.lifecycle_epoch.fetch_add(1, Ordering::AcqRel);
            }
            self.commands.send_control(ControlIntent::Cancel {
                edge_ms: monotonic_ms(),
                admitted_at: Instant::now(),
            });
        }
        self.commands
            .send_control(ControlIntent::EndHotkeyCapture { lease_id: 0 });
        self.sync_guard();
    }
    fn resume_if_active(&mut self) {
        if !self.asleep && !self.session_inactive && !self.screen_locked {
            let mut state = self.state.lock().unwrap();
            if state.suspended {
                state.clear_held();
                state.suspended = false;
            }
        }
        self.enable_live_tap();
    }
    pub fn handle_wake(&mut self) {
        self.resume_if_active();
        self.tick();
    }
    pub fn tick(&mut self) {
        self.expire_capture(Instant::now());
        if let Err(error) = self.start() {
            self.commands.emit(
                "platform_error",
                json!({"message":format!("Could not start the hotkey listener: {error}")}),
            );
        }
        self.enable_live_tap();
        // If TCC or a system disable made filtering unavailable, release the
        // standalone Fn preference. Reacquire it after the listener recovers.
        self.sync_guard();
    }
    fn enable_live_tap(&self) {
        let tap = {
            let state = self.state.lock().unwrap();
            if state.suspended {
                return;
            }
            unsafe { ffi::Owned::retain(state.tap as ffi::Ref) }
        };
        if let Some(tap) = tap {
            unsafe {
                if !ffi::CGEventTapIsEnabled(tap.as_ptr()) {
                    ffi::CGEventTapEnable(tap.as_ptr(), true);
                }
            }
        }
    }
    pub fn status(&self) -> Value {
        let (tap, running, bindings, modifiers, regular, capture, disabled_count, uses_fn) = {
            let s = self.state.lock().unwrap();
            (
                unsafe { ffi::Owned::retain(s.tap as ffi::Ref) },
                self.running.load(Ordering::Acquire),
                s.bindings.len(),
                s.modifiers.len(),
                s.regular.len(),
                s.capture.is_some(),
                s.disabled_count,
                s.bindings.iter().any(|b| b.code == 63),
            )
        };
        let enabled = tap
            .as_ref()
            .is_some_and(|tap| unsafe { ffi::CGEventTapIsEnabled(tap.as_ptr()) });
        json!({"running":running,"event_tap_present":tap.is_some(),"event_tap_enabled":enabled,
            "event_thread_alive":self.worker.as_ref().is_some_and(|t| !t.is_finished()),
            "configured_dictation_triggers":bindings,"pressed_modifier_count":modifiers,
            "pressed_regular_count":regular,"capture":capture,"disabled_count":disabled_count,
            "uses_fn_key":uses_fn,"fn_suppressed":self.guard.suppressed})
    }
}
impl Drop for Hotkeys {
    fn drop(&mut self) {
        let run_loop = {
            let mut s = self.state.lock().unwrap();
            s.stopping = true;
            self.running.store(false, Ordering::Release);
            unsafe { ffi::Owned::retain(s.run_loop as ffi::Ref) }
        };
        if let Some(run_loop) = run_loop {
            // Schedule the stop so it also takes effect if the worker has
            // published its run loop but has yet to enter CFRunLoopRun.
            let stop = block2::RcBlock::new(|| unsafe {
                ffi::CFRunLoopStop(ffi::CFRunLoopGetCurrent());
            });
            unsafe {
                ffi::CFRunLoopPerformBlock(run_loop.as_ptr(), ffi::kCFRunLoopCommonModes, &stop);
                ffi::CFRunLoopWakeUp(run_loop.as_ptr());
            }
        }
        if let (Some(worker), Some(exited)) = (self.worker.take(), self.exited.take())
            && exited.recv_timeout(Duration::from_millis(250))
                != Err(mpsc::RecvTimeoutError::Timeout)
        {
            let _ = worker.join();
        }
        // On timeout, the worker still owns the tap and its callback context.
        if !self.disabled {
            self.guard.restore();
        }
    }
}

#[derive(Default)]
struct FnGuard {
    suppressed: bool,
    clean_verified: bool,
}
const PREF_DOMAIN: &str = "com.sm-yjr.vocal-more";
const FN_DOMAIN: &str = "com.apple.HIToolbox";
const FN_KEY: &str = "AppleFnUsageType";
const SUPPRESSED_FN_VALUE: i32 = 0;
const RECOVERY: [&str; 3] = [
    "FnSystemActionGuardActive",
    "FnSystemActionGuardOriginalValue",
    "FnSystemActionGuardOriginalWasExplicit",
];
#[cfg(test)]
static PREFERENCE_OPERATIONS: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);
fn copy_pref(key: &str, domain: &str) -> Option<ffi::Owned> {
    #[cfg(test)]
    PREFERENCE_OPERATIONS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    unsafe {
        ffi::Owned::from_create(ffi::CFPreferencesCopyValue(
            (&*ns(key) as *const objc2_foundation::NSString).cast(),
            (&*ns(domain) as *const objc2_foundation::NSString).cast(),
            ffi::kCFPreferencesCurrentUser,
            ffi::kCFPreferencesAnyHost,
        ))
    }
}
fn set_pref(key: &str, value: ffi::Ref, domain: &str) {
    #[cfg(test)]
    PREFERENCE_OPERATIONS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    unsafe {
        ffi::CFPreferencesSetValue(
            (&*ns(key) as *const objc2_foundation::NSString).cast(),
            value,
            (&*ns(domain) as *const objc2_foundation::NSString).cast(),
            ffi::kCFPreferencesCurrentUser,
            ffi::kCFPreferencesAnyHost,
        );
    }
}
fn synchronize(domain: &str) -> bool {
    #[cfg(test)]
    PREFERENCE_OPERATIONS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    unsafe {
        ffi::CFPreferencesSynchronize(
            (&*ns(domain) as *const objc2_foundation::NSString).cast(),
            ffi::kCFPreferencesCurrentUser,
            ffi::kCFPreferencesAnyHost,
        )
    }
}
fn number(value: isize) -> Retained<AnyObject> {
    unsafe { msg_send![class(c"NSNumber"), numberWithInteger:value] }
}
fn boolean(value: bool) -> Retained<AnyObject> {
    unsafe { msg_send![class(c"NSNumber"),numberWithBool:value] }
}
fn integer(value: &ffi::Owned) -> Option<isize> {
    const SINT64_TYPE: isize = 4;
    let mut exact = 0_i64;
    unsafe {
        if ffi::CFGetTypeID(value.as_ptr()) != ffi::CFNumberGetTypeID()
            || !ffi::CFNumberGetValue(value.as_ptr(), SINT64_TYPE, (&mut exact as *mut i64).cast())
        {
            return None;
        }
    }
    isize::try_from(exact).ok()
}
fn truth(value: &ffi::Owned) -> Option<bool> {
    unsafe {
        if ffi::CFGetTypeID(value.as_ptr()) != ffi::CFBooleanGetTypeID() {
            return None;
        }
        Some(msg_send![&*(value.as_ptr().cast::<AnyObject>()), boolValue])
    }
}
fn tis() -> Option<(
    *mut std::ffi::c_void,
    unsafe extern "C" fn() -> i32,
    unsafe extern "C" fn(i32),
)> {
    unsafe {
        let handle = ffi::dlopen(
            c"/System/Library/Frameworks/Carbon.framework/Carbon".as_ptr(),
            1,
        );
        if handle.is_null() {
            return None;
        }
        let get = ffi::dlsym(handle, c"TISGetFnUsageType".as_ptr());
        let set = ffi::dlsym(handle, c"TISUpdateFnUsageType".as_ptr());
        if get.is_null() || set.is_null() {
            ffi::dlclose(handle);
            return None;
        }
        Some((
            handle,
            std::mem::transmute::<ffi::MutRef, unsafe extern "C" fn() -> i32>(get),
            std::mem::transmute::<ffi::MutRef, unsafe extern "C" fn(i32)>(set),
        ))
    }
}
fn valid_saved_fn(value: Option<isize>, explicit: Option<bool>) -> Option<(i32, bool)> {
    let value = value.filter(|value| (0..4).contains(value))?;
    Some((value as i32, explicit?))
}

fn finish_fn_recovery(
    live: Option<isize>,
    restore: impl FnOnce() -> bool,
    clear_recovery: impl FnOnce() -> bool,
) -> bool {
    (live != Some(SUPPRESSED_FN_VALUE as isize) || restore()) && clear_recovery()
}

#[test]
fn fn_teardown_restores_owned_value_or_preserves_a_new_user_choice() {
    use std::cell::Cell;

    for (live, expected, writes) in [(0, 1, 1), (2, 2, 0)] {
        let live = Cell::new(live);
        let saved = Cell::new(Some(1));
        let system_writes = Cell::new(0);
        assert!(finish_fn_recovery(
            Some(live.get()),
            || {
                system_writes.set(system_writes.get() + 1);
                live.set(saved.get().unwrap());
                true
            },
            || {
                saved.set(None);
                true
            },
        ));
        assert_eq!(live.get(), expected);
        assert_eq!(system_writes.get(), writes);
        assert_eq!(saved.get(), None);
    }
}

#[test]
fn fn_restore_requires_a_valid_saved_value_and_explicitness() {
    assert_eq!(valid_saved_fn(None, Some(false)), None);
    assert_eq!(valid_saved_fn(Some(255), Some(false)), None);
    assert_eq!(valid_saved_fn(Some(1), None), None);
    assert_eq!(valid_saved_fn(Some(0), Some(false)), Some((0, false)));
}

impl FnGuard {
    fn recovery() -> Option<(i32, bool)> {
        if !truth(&copy_pref(RECOVERY[0], PREF_DOMAIN)?)? {
            return None;
        }
        let value = integer(&copy_pref(RECOVERY[1], PREF_DOMAIN)?)?;
        let explicit = truth(&copy_pref(RECOVERY[2], PREF_DOMAIN)?)?;
        valid_saved_fn(Some(value), Some(explicit))
    }
    fn suppress(&mut self) -> bool {
        if self.suppressed {
            return true;
        }
        let Some((handle, get, set)) = tis() else {
            return false;
        };
        self.clean_verified = false;
        let result = (|| {
            if Self::recovery().is_none() {
                let effective = unsafe { get() };
                if !(0..4).contains(&effective) {
                    return false;
                }
                let original_pref = copy_pref(FN_KEY, FN_DOMAIN);
                let saved = original_pref
                    .as_ref()
                    .and_then(integer)
                    .filter(|v| (0..4).contains(v));
                if original_pref.is_some() && saved.is_none() {
                    return false;
                }
                set_pref(
                    RECOVERY[1],
                    Retained::as_ptr(&number(saved.unwrap_or(effective as isize))).cast(),
                    PREF_DOMAIN,
                );
                set_pref(
                    RECOVERY[2],
                    Retained::as_ptr(&boolean(saved.is_some())).cast(),
                    PREF_DOMAIN,
                );
                set_pref(
                    RECOVERY[0],
                    Retained::as_ptr(&boolean(true)).cast(),
                    PREF_DOMAIN,
                );
                if !synchronize(PREF_DOMAIN) {
                    return false;
                }
            }
            unsafe {
                set(SUPPRESSED_FN_VALUE);
                get() == SUPPRESSED_FN_VALUE
            }
        })();
        unsafe {
            ffi::dlclose(handle);
        }
        self.suppressed = result;
        result
    }
    fn restore(&mut self) -> bool {
        if self.clean_verified {
            return true;
        }
        let Some((original, explicit)) = Self::recovery() else {
            if self.suppressed {
                return false;
            }
            self.clean_verified = true;
            return true;
        };
        // Reload the preferences domain before reading so an edit from
        // System Settings takes precedence over this process's cached value.
        if !synchronize(FN_DOMAIN) {
            return false;
        }
        let Some((handle, get, set)) = tis() else {
            return false;
        };
        let live = match copy_pref(FN_KEY, FN_DOMAIN) {
            Some(value) => integer(&value),
            None => Some(unsafe { get() } as isize),
        };
        let restored = finish_fn_recovery(
            live,
            || {
                unsafe { set(original) };
                let implicit_ok = explicit || {
                    set_pref(FN_KEY, ptr::null(), FN_DOMAIN);
                    synchronize(FN_DOMAIN)
                };
                implicit_ok && unsafe { get() == original }
            },
            || {
                for key in RECOVERY {
                    set_pref(key, ptr::null(), PREF_DOMAIN);
                }
                synchronize(PREF_DOMAIN)
            },
        );
        unsafe { ffi::dlclose(handle) };
        if !restored {
            return false;
        }
        self.suppressed = false;
        self.clean_verified = true;
        true
    }
}

pub fn key_definition(code: u16) -> Option<(&'static str, bool, u64)> {
    let modifier = match code {
        54 => Some(("Right Command", 0x100000)),
        55 => Some(("Left Command", 0x100000)),
        56 => Some(("Left Shift", 0x20000)),
        60 => Some(("Right Shift", 0x20000)),
        58 => Some(("Left Option", 0x80000)),
        61 => Some(("Right Option", 0x80000)),
        59 => Some(("Left Control", 0x40000)),
        62 => Some(("Right Control", 0x40000)),
        57 => Some(("Caps Lock", 0x10000)),
        63 => Some(("Fn", 0x800000)),
        _ => None,
    };
    if let Some((name, flag)) = modifier {
        return Some((name, true, flag));
    }
    let name = match code {
        0 => "A",
        1 => "S",
        2 => "D",
        3 => "F",
        4 => "H",
        5 => "G",
        6 => "Z",
        7 => "X",
        8 => "C",
        9 => "V",
        11 => "B",
        12 => "Q",
        13 => "W",
        14 => "E",
        15 => "R",
        16 => "Y",
        17 => "T",
        18 => "1",
        19 => "2",
        20 => "3",
        21 => "4",
        22 => "6",
        23 => "5",
        24 => "=",
        25 => "9",
        26 => "7",
        27 => "-",
        28 => "8",
        29 => "0",
        30 => "]",
        31 => "O",
        32 => "U",
        33 => "[",
        34 => "I",
        35 => "P",
        36 => "Return",
        37 => "L",
        38 => "J",
        39 => "'",
        40 => "K",
        41 => ";",
        42 => "\\",
        43 => ",",
        44 => "/",
        45 => "N",
        46 => "M",
        47 => ".",
        48 => "Tab",
        49 => "Space",
        50 => "`",
        51 => "Delete",
        53 => "Escape",
        64 => "F17",
        65 => "Numpad .",
        67 => "Numpad *",
        69 => "Numpad +",
        71 => "Numpad Clear",
        75 => "Numpad /",
        76 => "Numpad Enter",
        78 => "Numpad -",
        79 => "F18",
        80 => "F19",
        81 => "Numpad =",
        82 => "Numpad 0",
        83 => "Numpad 1",
        84 => "Numpad 2",
        85 => "Numpad 3",
        86 => "Numpad 4",
        87 => "Numpad 5",
        88 => "Numpad 6",
        89 => "Numpad 7",
        90 => "F20",
        91 => "Numpad 8",
        92 => "Numpad 9",
        96 => "F5",
        97 => "F6",
        98 => "F7",
        99 => "F3",
        100 => "F8",
        101 => "F9",
        103 => "F11",
        105 => "F13",
        106 => "F16",
        107 => "F14",
        109 => "F10",
        111 => "F12",
        113 => "F15",
        114 => "Help",
        115 => "Home",
        116 => "Page Up",
        117 => "Forward Delete",
        118 => "F4",
        119 => "End",
        120 => "F2",
        121 => "Page Down",
        122 => "F1",
        123 => "Left Arrow",
        124 => "Right Arrow",
        125 => "Down Arrow",
        126 => "Up Arrow",
        _ => return None,
    };
    Some((name, false, 0))
}

/// Drives the native tap state machine with synthetic events and no active tap.
#[cfg(any(test, feature = "perf-test", feature = "ui-test"))]
#[doc(hidden)]
pub struct HotkeyReplay(State, crate::host::CaptureRequests);

#[cfg(any(test, feature = "perf-test", feature = "ui-test"))]
impl Default for HotkeyReplay {
    fn default() -> Self {
        let mut state = State::default();
        state.configure(&Value::Null);
        Self(state, crate::host::CaptureRequests::default())
    }
}

#[cfg(any(test, feature = "perf-test", feature = "ui-test"))]
impl HotkeyReplay {
    pub fn begin_capture(&mut self, now: Instant) -> u64 {
        self.0.begin_capture(now)
    }

    pub fn begin_capture_request(
        &mut self,
        request: &crate::bridge::Request,
        now: Instant,
    ) -> Option<u64> {
        self.1
            .allows_begin(request.id)
            .then(|| self.begin_capture(now))
    }

    pub fn end_capture_request(&mut self, request: &crate::bridge::Request) {
        self.0.end_capture(self.1.end(request));
    }

    pub fn key_down(&mut self, code: u16, now: Instant, edge_ms: u64) -> (bool, Option<u64>) {
        let event = TapEvent {
            kind: 10,
            code,
            ..TapEvent::default()
        };
        let outcome = self.0.event_at(event, now, edge_ms);
        (outcome.consume, outcome.ended)
    }

    pub fn tap_disabled(&mut self, edge_ms: u64) -> Option<ControlIntent> {
        self.0
            .event_at(
                TapEvent {
                    kind: 0xffff_fffe,
                    ..TapEvent::default()
                },
                Instant::now(),
                edge_ms,
            )
            .control
    }

    pub fn fn_edge(&mut self, down: bool, edge_ms: u64) -> Option<ControlIntent> {
        self.0
            .event_at(
                TapEvent {
                    kind: 12,
                    code: 63,
                    flags: if down { 0x800000 } else { 0 },
                    ..TapEvent::default()
                },
                Instant::now(),
                edge_ms,
            )
            .control
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bridge::{BackendDriver, ControlEvent};
    use vocal_more_backend::application::Options;

    fn key_event(kind: u32, code: u16, flags: u64, repeat: bool) -> TapEvent {
        TapEvent {
            kind,
            code,
            flags,
            repeat,
            character: None,
        }
    }

    #[test]
    fn binding_removal_reconciles_before_a_delayed_callback_can_publish_press() -> anyhow::Result<()>
    {
        use std::sync::Barrier;

        let (mut listener, commands, ui, driver, _directory) = listener_fixture(&json!({}));
        let context = TapContext {
            state: listener.state.clone(),
            running: listener.running.clone(),
            lifecycle_epoch: listener.lifecycle_epoch.clone(),
            publish_lock: listener.publish_lock.clone(),
            commands: commands.clone(),
        };
        let parsed = Barrier::new(2);
        let publish = Barrier::new(2);
        thread::scope(|scope| {
            scope.spawn(|| {
                let (press, epoch) = {
                    let mut state = context.state.lock().unwrap();
                    let epoch = context.lifecycle_epoch.load(Ordering::Acquire);
                    let press = state
                        .event_at(key_event(12, 63, 0x800000, false), Instant::now(), 42)
                        .control
                        .unwrap();
                    (press, epoch)
                };
                parsed.wait();
                publish.wait();
                context.publish_control(press, epoch);
            });
            parsed.wait();
            listener.configure(&json!({"hotkey":{"active_hotkeys":[]}}));
            publish.wait();
        });
        let ControlEvent::Intent(ControlIntent::HotkeyReconcileReleased { .. }, reconcile) =
            ui.controls.try_recv()?
        else {
            panic!("binding removal did not reconcile the held shortcut");
        };
        assert!(
            ui.controls.is_empty(),
            "delayed press escaped reconciliation"
        );
        let reconcile_id = reconcile.id;
        driver.send_control(reconcile);
        let status = commands.request("status", json!({}));
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut reconciled = false;
        loop {
            match ui.events.try_recv() {
                Ok(crate::bridge::UiEvent::Request(request)) => driver.send(request),
                Ok(crate::bridge::UiEvent::Backend { method, params, .. })
                    if method == "rpc_response" =>
                {
                    reconciled |= params["request_id"] == reconcile_id;
                    if params["request_id"] == status {
                        assert!(reconciled);
                        assert_eq!(params["result"]["generation"], 0);
                        assert_eq!(params["result"]["state"], "idle");
                        break;
                    }
                }
                _ => {
                    assert!(Instant::now() < deadline);
                    thread::sleep(Duration::from_millis(1));
                }
            }
        }
        Ok(())
    }

    #[test]
    fn physical_edge_latency_uses_hardware_clock_and_handles_synthetic_events() {
        assert_eq!(
            physical_edge_latency(80_000_000, 50_000_000),
            Duration::from_millis(30)
        );
        assert_eq!(physical_edge_latency(80_000_000, 0), Duration::ZERO);
        assert_eq!(
            physical_edge_latency(80_000_000, 90_000_000),
            Duration::ZERO
        );
    }

    #[test]
    fn hardware_edge_interval_is_independent_of_asymmetric_callback_delay() {
        let hardware_start_ns = 10_000_500_000;
        let start = Instant::now();
        for (hold_ms, press_delay, release_delay) in [(330, 5, 30), (370, 45, 5)] {
            let mut state = State::default();
            state.configure(&json!({}));
            let press_arrival = start + Duration::from_millis(press_delay);
            let release_arrival = start + Duration::from_millis(hold_ms + release_delay);
            let Some(ControlIntent::HotkeyPressed {
                edge_ms: press,
                admitted_at,
                ..
            }) = state
                .event_at(
                    key_event(12, 63, 0x800000, false),
                    press_arrival,
                    edge_ms_from_timestamp(hardware_start_ns),
                )
                .control
            else {
                panic!("missing press")
            };
            assert_eq!(admitted_at, press_arrival);
            let Some(ControlIntent::HotkeyReleased {
                edge_ms: release,
                admitted_at,
                ..
            }) = state
                .event_at(
                    key_event(12, 63, 0, false),
                    release_arrival,
                    edge_ms_from_timestamp(hardware_start_ns + hold_ms * 1_000_000),
                )
                .control
            else {
                panic!("missing release")
            };
            assert_eq!(admitted_at, release_arrival);
            assert_eq!(release - press, hold_ms);
            assert_ne!(
                release_arrival.duration_since(press_arrival) >= Duration::from_millis(350),
                release - press >= 350
            );
        }
    }

    #[test]
    fn sleep_epoch_suppresses_a_pre_sleep_press_and_toggle() {
        let (mut listener, commands, ui, _driver, _directory) = listener_fixture(&json!({}));
        let context = TapContext {
            state: listener.state.clone(),
            running: listener.running.clone(),
            lifecycle_epoch: listener.lifecycle_epoch.clone(),
            publish_lock: listener.publish_lock.clone(),
            commands,
        };
        let now = Instant::now();
        let (press, epoch) = {
            let mut state = context.state.lock().unwrap();
            let epoch = context.lifecycle_epoch.load(Ordering::Acquire);
            let press = state
                .event_at(key_event(12, 63, 0x800000, false), now, 42)
                .control
                .unwrap();
            (press, epoch)
        };
        listener.set_asleep(true);
        listener.set_asleep(false);
        assert!(context.lifecycle_epoch.load(Ordering::Acquire) > epoch);
        context.publish_control(press, epoch);
        context.publish_control(
            ControlIntent::ToggleRecording {
                edge_ms: 42,
                admitted_at: now,
            },
            epoch,
        );
        assert!(matches!(
            ui.controls.try_recv(),
            Ok(ControlEvent::Intent(ControlIntent::Cancel { .. }, _))
        ));
        assert!(matches!(
            ui.controls.try_recv(),
            Ok(ControlEvent::Intent(
                ControlIntent::EndHotkeyCapture { .. },
                _
            ))
        ));
        assert!(ui.controls.is_empty());

        let fresh = context
            .state
            .lock()
            .unwrap()
            .event_at(key_event(12, 63, 0x800000, false), now, 43)
            .control
            .unwrap();
        context.publish_control(fresh, context.lifecycle_epoch.load(Ordering::Acquire));
        assert!(matches!(
            ui.controls.try_recv(),
            Ok(ControlEvent::Intent(
                ControlIntent::HotkeyPressed { edge_ms: 43, .. },
                _
            ))
        ));
    }

    #[test]
    fn translated_command_w_ends_capture_on_a_non_us_key_code() {
        let mut state = State::default();
        let now = Instant::now();
        let lease_id = state.begin_capture(now);
        let output = state.event_at(
            TapEvent {
                character: Some('w'),
                ..key_event(10, 6, COMMAND_MASK, false)
            },
            now,
            42,
        );
        assert!(!output.consume);
        assert_eq!(output.ended, Some(lease_id));
        assert!(output.capture.is_none());
        assert!(state.capture.is_none());
    }

    #[test]
    fn initially_inactive_session_keeps_the_listener_suspended() {
        let (_listener, sink, _ui, _driver, _directory) = listener_fixture(&json!({}));
        let mut listener = Hotkeys::new(sink, &json!({}), false, true);
        listener.start().unwrap();
        let started = listener.worker.is_some();
        // Keep the rest of the fixture independent of TCC and user preferences.
        listener.disabled = true;
        assert!(!started);
        assert!(listener.is_suspended());
        assert!(listener.begin_capture().is_none());
        assert!(
            listener
                .state
                .lock()
                .unwrap()
                .event_at(key_event(12, 63, 0x800000, false), Instant::now(), 42)
                .control
                .is_none()
        );
        listener.set_session_inactive(false);
        assert!(!listener.is_suspended());
    }

    #[test]
    fn capture_lease_auto_expires_and_passes_keys_after_15s() {
        let mut state = State::default();
        let start = Instant::now();
        let lease_id = state.begin_capture(start);
        assert!(
            state
                .event_at(key_event(10, 0, 0, false), start, 42)
                .consume
        );
        assert!(
            state
                .event_at(
                    key_event(10, 0, 0, false),
                    start + Duration::from_millis(14_999),
                    42
                )
                .consume
        );
        let expired = state.event_at(
            key_event(10, 0, 0, false),
            start + Duration::from_secs(15),
            42,
        );
        assert_eq!(expired.ended, Some(lease_id));
        assert!(!expired.consume);
        assert!(expired.capture.is_none());

        let (mut listener, _, ui, _driver, _directory) = listener_fixture(&json!({}));
        let idle_lease = listener.state.lock().unwrap().begin_capture(Instant::now());
        listener
            .state
            .lock()
            .unwrap()
            .capture
            .as_mut()
            .unwrap()
            .expires_at = Instant::now();
        listener.tick();
        assert!(listener.state.lock().unwrap().capture.is_none());
        assert!(matches!(
            ui.controls.try_recv(),
            Ok(ControlEvent::Intent(ControlIntent::EndHotkeyCapture { lease_id }, _))
                if lease_id == idle_lease
        ));
    }

    #[test]
    fn capture_escape_and_window_close_release_keyboard_immediately() {
        let (mut listener, sink, ui, _driver, _directory) = listener_fixture(&json!({}));
        let escaping = listener.state.lock().unwrap().begin_capture(Instant::now());
        while !ui.events.is_full() {
            sink.request("fixture_bulk", json!({}));
        }
        let escape = listener.state.lock().unwrap().event_at(
            key_event(10, 53, 0, false),
            Instant::now(),
            42,
        );
        assert!(escape.consume);
        assert_eq!(escape.ended, Some(escaping));
        assert!(escape.control.is_none());
        assert!(
            !listener
                .state
                .lock()
                .unwrap()
                .event_at(key_event(10, 0, 0, false), Instant::now(), 42)
                .consume
        );

        let closing = listener.state.lock().unwrap().begin_capture(Instant::now());
        assert!(closing > escaping);
        listener.end_capture(Some(escaping));
        assert_eq!(
            listener.state.lock().unwrap().capture.unwrap().lease_id,
            closing
        );
        let mut close = key_event(10, 13, COMMAND_MASK, false);
        close.character = Some('w');
        let close_chord = listener
            .state
            .lock()
            .unwrap()
            .event_at(close, Instant::now(), 42);
        assert_eq!(close_chord.ended, Some(closing));
        assert!(!close_chord.consume);

        let closing = listener.state.lock().unwrap().begin_capture(Instant::now());
        listener.end_capture(Some(closing));
        assert!(listener.state.lock().unwrap().capture.is_none());
        assert!(ui.events.is_full());

        listener.state.lock().unwrap().begin_capture(Instant::now());
        listener.handle_app_deactivated();
        assert!(listener.state.lock().unwrap().capture.is_none());
        assert!(
            std::iter::from_fn(|| ui.controls.try_recv().ok()).any(|event| matches!(
                event,
                ControlEvent::Intent(ControlIntent::EndHotkeyCapture { lease_id: 0 }, _)
            ))
        );
    }

    #[test]
    fn tap_disabled_while_key_held_emits_reconcile_not_short_tap_latch() {
        let mut state = State::default();
        state.configure(&json!({}));
        let now = Instant::now();
        assert!(matches!(
            state.event_at(key_event(12, 63, 0x800000, false), now, 42).control,
            Some(ControlIntent::HotkeyPressed { admitted_at, edge_ms: 42, gesture_id: 1 }) if admitted_at == now
        ));
        assert!(matches!(
            state
                .event_at(key_event(0xffff_fffe, 0, 0, false), now, 42)
                .control,
            Some(ControlIntent::HotkeyReconcileReleased { .. })
        ));
        assert!(!state.pressed());
        assert!(
            state
                .event_at(key_event(12, 63, 0, false), now, 42)
                .control
                .is_none()
        );
    }

    #[test]
    fn sleep_and_wake_invalidate_held_key_without_latch_or_hold_trigger() {
        let (mut listener, _, ui, _driver, _directory) = listener_fixture(&json!({"hotkey":{
            "active_hotkeys":["fn","double_cmd"],
            "custom_keys":[
                {"key_code":105,"is_modifier":false,"flag_mask":0},
                {"key_code":56,"is_modifier":true,"flag_mask":0x20000}
            ]
        }}));
        let now = Instant::now();
        let event = |kind, code, flags, repeat, at| {
            listener
                .state
                .lock()
                .unwrap()
                .event_at(key_event(kind, code, flags, repeat), at, 42)
        };
        assert!(matches!(
            event(12, 63, 0x800000, false, now).control,
            Some(ControlIntent::HotkeyPressed { .. })
        ));
        assert!(event(10, 105, 0, false, now).control.is_none());
        event(12, 55, 0x100000, false, now);
        event(12, 56, 0x20002, false, now);
        listener.set_asleep(true);
        listener.set_session_inactive(true);
        assert!(matches!(
            ui.controls.try_recv(),
            Ok(ControlEvent::Intent(ControlIntent::Cancel { .. }, _))
        ));
        listener.set_asleep(false);
        listener.handle_wake();
        assert!(listener.is_suspended());
        listener.set_session_inactive(false);
        listener.handle_wake();
        assert!(!listener.is_suspended());

        // Independent screen-lock flag stays suspended across sleep/wake until unlocked.
        listener.set_screen_locked(true);
        listener.set_asleep(true);
        assert!(listener.is_suspended());
        listener.set_asleep(false);
        listener.handle_wake();
        assert!(listener.is_suspended());
        listener.set_screen_locked(false);
        listener.handle_wake();
        assert!(!listener.is_suspended());

        let wake = now + Duration::from_secs(60 * 60);
        let mut state = listener.state.lock().unwrap();
        assert!(!state.pressed());
        for (kind, code, flags, repeat) in [
            (10, 105, 0, true),
            (11, 105, 0, false),
            (12, 63, 0, false),
            (12, 55, 0, false),
            (12, 56, 0x20004, false),
        ] {
            assert!(
                state
                    .event_at(key_event(kind, code, flags, repeat), wake, 42)
                    .control
                    .is_none()
            );
        }
        assert!(matches!(
            state
                .event_at(key_event(12, 63, 0x800000, false), wake, 42)
                .control,
            Some(ControlIntent::HotkeyPressed { .. })
        ));
    }

    fn listener_fixture(
        config: &Value,
    ) -> (
        Hotkeys,
        CommandSink,
        crate::bridge::UiReceivers,
        BackendDriver,
        tempfile::TempDir,
    ) {
        let directory = tempfile::tempdir().unwrap();
        let (driver, sink, ui) =
            BackendDriver::start(Options::new(directory.path().into())).unwrap();
        (
            Hotkeys::new(sink.clone(), config, true, false),
            sink,
            ui,
            driver,
            directory,
        )
    }

    #[test]
    fn held_sibling_and_regular_repeats_preserve_edges() {
        let mut s = State {
            bindings: vec![
                Binding {
                    code: 55,
                    modifier: true,
                    flags: 0x100000,
                },
                Binding {
                    code: 105,
                    modifier: false,
                    flags: 0,
                },
            ],
            ..State::default()
        };
        let now = Instant::now();
        assert!(matches!(
            s.event_at(key_event(12, 55, 0x100000, false), now, 42)
                .control,
            Some(ControlIntent::HotkeyPressed { .. })
        ));
        assert!(
            s.event_at(key_event(10, 105, 0, false), now, 42)
                .control
                .is_none()
        );
        assert!(
            s.event_at(key_event(10, 105, 0, true), now, 42)
                .control
                .is_none()
        );
        assert!(
            s.event_at(key_event(12, 55, 0x100000, false), now, 42)
                .control
                .is_none()
        );
        assert!(matches!(
            s.event_at(key_event(11, 105, 0, false), now, 42).control,
            Some(ControlIntent::HotkeyReleased { .. })
        ));
    }
    #[test]
    fn capture_suppresses_dictation_and_resolves_physical_variant() {
        let mut s = State::default();
        let now = Instant::now();
        let lease_id = s.begin_capture(now);
        let output = s.event_at(key_event(12, 61, 0x80000, false), now, 42);
        assert!(output.consume);
        let key = output.capture.unwrap();
        assert_eq!(key.lease_id, lease_id);
        assert_eq!(key.name, "Right Option");
        assert!(
            s.event_at(key_event(12, 61, 0x80000, false), now, 42)
                .capture
                .is_none()
        );
        assert!(
            s.event_at(key_event(10, 4, 0, true), now, 42)
                .capture
                .is_none()
        );
        assert_eq!(
            s.event_at(key_event(10, 4, 0, false), now, 42)
                .capture
                .unwrap()
                .code,
            4
        );
    }
    #[test]
    fn malformed_custom_binding_cannot_change_modifier_semantics() {
        let mut s = State::default();
        s.configure(&json!({"hotkey":{"active_hotkeys":[],"custom_keys":[{"key_code":55,"is_modifier":false,"flag_mask":0}]}}));
        assert!(s.bindings.is_empty());
    }
    fn double_cmd_state(threshold: f64) -> State {
        let mut state = State::default();
        state.configure(
            &json!({"hotkey":{"active_hotkeys":["double_cmd"],"double_tap_threshold":threshold}}),
        );
        state
    }
    fn command_tap(state: &mut State, code: u16, release: Instant) -> Option<ControlIntent> {
        let output = state.event_at(
            key_event(12, code, 0x100000, false),
            release - Duration::from_millis(10),
            42,
        );
        assert!(!output.consume);
        assert!(output.control.is_none());
        let output = state.event_at(key_event(12, code, 0, false), release, 42);
        assert!(!output.consume);
        output.control
    }
    #[test]
    fn double_command_taps_use_configured_threshold_and_emit_once() {
        let mut state = double_cmd_state(0.3);
        let now = std::time::Instant::now();
        assert!(command_tap(&mut state, 55, now).is_none());
        let output = command_tap(&mut state, 54, now + std::time::Duration::from_millis(300));
        assert!(matches!(
            output,
            Some(ControlIntent::ToggleRecording { .. })
        ));
        assert!(
            command_tap(&mut state, 55, now + std::time::Duration::from_millis(310),).is_none()
        );
        assert!(
            command_tap(&mut state, 54, now + std::time::Duration::from_millis(611),).is_none()
        );
        state.configure(
            &json!({"hotkey":{"active_hotkeys":["double_cmd"],"double_tap_threshold":9}}),
        );
        assert_eq!(
            state.double_tap_threshold,
            std::time::Duration::from_millis(500)
        );
        state.configure(
            &json!({"hotkey":{"active_hotkeys":["double_cmd"],"double_tap_threshold":0}}),
        );
        assert_eq!(
            state.double_tap_threshold,
            std::time::Duration::from_millis(150)
        );
    }
    #[test]
    fn command_click_cannot_count_as_a_command_tap() {
        let mut state = double_cmd_state(0.3);
        let now = Instant::now();
        assert!(
            state
                .event_at(key_event(12, 55, COMMAND_MASK, false), now, 42)
                .control
                .is_none()
        );
        state.note_pointer_down();
        assert!(
            state
                .event_at(key_event(12, 55, 0, false), now, 42)
                .control
                .is_none()
        );
        assert!(command_tap(&mut state, 55, now + Duration::from_millis(30)).is_none());
        assert!(matches!(
            command_tap(&mut state, 55, now + Duration::from_millis(60)),
            Some(ControlIntent::ToggleRecording { .. })
        ));
    }

    #[test]
    fn click_between_command_taps_clears_pending_sequence() {
        let mut state = double_cmd_state(0.3);
        let now = Instant::now();
        assert!(command_tap(&mut state, 55, now).is_none());
        state.note_pointer_down();
        assert!(command_tap(&mut state, 55, now + Duration::from_millis(30)).is_none());
    }

    #[test]
    fn command_shortcuts_and_overlapping_siblings_cannot_count_as_taps() {
        let mut state = double_cmd_state(0.3);
        let now = std::time::Instant::now();
        assert!(command_tap(&mut state, 55, now).is_none());
        state.event_at(key_event(12, 55, 0x100000, false), now, 42);
        state.event_at(key_event(10, 9, 0x100000, false), now, 42); // Command+V
        assert!(
            state
                .event_at(key_event(12, 55, 0, false), now, 42)
                .control
                .is_none()
        );
        assert!(command_tap(&mut state, 55, now).is_none());
        state.event_at(key_event(12, 55, 0x100000, false), now, 42);
        state.event_at(key_event(12, 54, 0x100000, false), now, 42);
        assert!(
            state
                .event_at(key_event(12, 55, 0x100000, false), now, 42)
                .control
                .is_none()
        );
        assert!(
            state
                .event_at(key_event(12, 54, 0, false), now, 42)
                .control
                .is_none()
        );
        assert!(command_tap(&mut state, 54, now).is_none());
    }
    #[test]
    fn custom_command_binding_has_press_release_priority_over_double_taps() {
        let mut state = double_cmd_state(0.3);
        state.configure(&json!({"hotkey":{"active_hotkeys":["double_cmd"],"custom_keys":[{"key_code":55,"is_modifier":true,"flag_mask":0x100000}]}}));
        let now = std::time::Instant::now();
        for _ in 0..2 {
            let press = state.event_at(key_event(12, 55, 0x100000, false), now, 42);
            assert!(press.consume);
            assert!(matches!(
                press.control,
                Some(ControlIntent::HotkeyPressed { .. })
            ));
            let release = state.event_at(key_event(12, 55, 0, false), now, 42);
            assert!(release.consume);
            assert!(matches!(
                release.control,
                Some(ControlIntent::HotkeyReleased { .. })
            ));
        }
    }
    #[test]
    fn ordinary_configuration_never_enables_legacy_double_command() {
        let mut state = State::default();
        state.configure(&json!({"hotkey":{"active_hotkeys":["fn"]}}));
        let now = std::time::Instant::now();
        assert!(!state.double_cmd);
        assert!(command_tap(&mut state, 55, now).is_none());
        assert!(command_tap(&mut state, 55, now).is_none());
    }
    #[test]
    fn isolated_listener_configuration_and_capture_never_touch_fn_preferences() {
        use crate::bridge::BackendDriver;
        let directory = tempfile::tempdir().unwrap();
        let (driver, sink, _) = BackendDriver::start(
            vocal_more_backend::application::Options::new(directory.path().into()),
        )
        .unwrap();
        let before = PREFERENCE_OPERATIONS.load(std::sync::atomic::Ordering::SeqCst);
        let mut listener = Hotkeys::new(
            sink,
            &json!({"hotkey":{"active_hotkeys":["fn"]}}),
            true,
            false,
        );
        listener.configure(&json!({"hotkey":{"active_hotkeys":[],"custom_keys":[]}}));
        assert!(listener.begin_capture().is_none());
        listener.tick();
        drop(listener);
        assert_eq!(
            PREFERENCE_OPERATIONS.load(std::sync::atomic::Ordering::SeqCst),
            before
        );
        driver.close();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while !driver.finished() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        assert!(driver.finished());
    }
}
