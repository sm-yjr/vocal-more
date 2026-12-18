// SPDX-License-Identifier: GPL-3.0-only
//! macOS services for the Rust desktop host. AppKit objects never cross threads.
mod accessibility;
pub use accessibility::AX_CAPTURE_BUDGET;
pub(crate) use accessibility::AxIdentity;
// Keep the raw ABI declarations in ffi.rs, including the unused display-crop
// declarations, outside the scope of changes to the capture implementation.
#[allow(dead_code)]
mod ffi;
mod hotkeys;
#[cfg(any(test, feature = "perf-test", feature = "ui-test"))]
#[doc(hidden)]
pub use hotkeys::HotkeyReplay;
#[cfg(any(test, feature = "ui-test"))]
pub(crate) use hotkeys::QuartzReplay;
mod menu;
mod paste;
pub(crate) use paste::{PasteResult, PasteTarget, capture_target_with_sandbox};
mod playback;
pub mod screen;
mod termination;
mod updater;

use crate::bridge::{CommandSink, ControlIntent};
use anyhow::{Context, Result, bail};
use gpui_kit::{ActivationPolicy, App};
use objc2::{
    AnyThread, MainThreadMarker, msg_send,
    rc::Retained,
    runtime::{AnyClass, AnyObject, Bool, Imp, ProtocolObject, Sel},
    sel,
};
use objc2_app_kit::{
    NSApplication, NSImage, NSModalResponseOK, NSRunningApplication, NSSavePanel, NSWorkspace,
    NSWorkspaceApplicationKey, NSWorkspaceDidDeactivateApplicationNotification,
    NSWorkspaceDidWakeNotification, NSWorkspaceSessionDidBecomeActiveNotification,
    NSWorkspaceSessionDidResignActiveNotification, NSWorkspaceWillSleepNotification,
};
use objc2_foundation::{
    NSArray, NSData, NSDistributedNotificationCenter, NSNotification, NSNotificationCenter,
    NSObjectProtocol, NSOperationQueue, NSString,
};
pub use screen::{MAX_JPEG_BYTES, capture_screen, has_screen_capture_permission};
use serde_json::{Value, json};
use std::{
    cell::Cell,
    ffi::CStr,
    panic::{AssertUnwindSafe, catch_unwind},
    path::Path,
    ptr,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
pub use termination::TerminationGate;
pub use updater::effective_channel;

fn ns(value: &str) -> Retained<NSString> {
    NSString::from_str(value)
}
fn class(name: &CStr) -> &'static AnyClass {
    AnyClass::get(name)
        .unwrap_or_else(|| panic!("native class {} unavailable", name.to_string_lossy()))
}

fn catch_callback_unwind(callback: impl FnOnce()) -> bool {
    if let Err(payload) = catch_unwind(AssertUnwindSafe(callback)) {
        // A custom panic payload can also panic in Drop.
        std::mem::forget(payload);
        return false;
    }
    true
}

type ReopenMethod = extern "C-unwind" fn(&AnyObject, Sel, *mut AnyObject, Bool) -> Bool;
static GPUI_REOPEN: OnceLock<ReopenMethod> = OnceLock::new();

/// Let GPUI dispatch its reopen callback even while the capsule panel is visible.
pub fn install_dock_reopen() -> Result<()> {
    let selector = sel!(applicationShouldHandleReopen:hasVisibleWindows:);
    let method = AnyClass::get(c"GPUIApplicationDelegate")
        .and_then(|delegate| delegate.instance_method(selector))
        .context("GPUI's macOS reopen handler is unavailable")?;
    GPUI_REOPEN.get_or_init(|| {
        // SAFETY: gpui-pre-macos 0.3.12 registers this exact selector and ABI.
        // Install only on GPUI's delegate class with the original IMP retained.
        unsafe {
            let original = std::mem::transmute::<Imp, ReopenMethod>(method.implementation());
            method.set_implementation(std::mem::transmute::<ReopenMethod, Imp>(reopen));
            original
        }
    });
    Ok(())
}

extern "C-unwind" fn reopen(
    delegate: &AnyObject,
    selector: Sel,
    app: *mut AnyObject,
    _has_visible_windows: Bool,
) -> Bool {
    let original = GPUI_REOPEN.get().expect("GPUI reopen handler installed");
    original(delegate, selector, app, Bool::NO)
}

const STATUS_POLL_INTERVAL: Duration = Duration::from_secs(300);
const ACTIVE_PERMISSION_POLL_INTERVAL: Duration = Duration::from_secs(1);
const ENVIRONMENT_REFRESH_RETRY: Duration = Duration::from_millis(50);

struct ConsoleSession {
    screen_locked: Option<bool>,
    on_console: Option<bool>,
}
impl ConsoleSession {
    fn current() -> Self {
        let session = unsafe { ffi::Owned::from_create(ffi::CGSessionCopyCurrentDictionary()) };
        let get_flag = |key: &str| -> Option<bool> {
            let dictionary = session.as_ref()?;
            let key = ns(key);
            unsafe {
                let value = ffi::CFDictionaryGetValue(
                    dictionary.as_ptr(),
                    (&*key as *const NSString).cast(),
                );
                if value.is_null() || ffi::CFGetTypeID(value) != ffi::CFBooleanGetTypeID() {
                    return None;
                }
                Some(msg_send![&*(value.cast::<AnyObject>()), boolValue])
            }
        };
        Self {
            screen_locked: get_flag("CGSSessionScreenIsLocked"),
            // The CGSession.h macro kCGSessionOnConsoleKey expands to this string.
            on_console: get_flag("kCGSSessionOnConsoleKey"),
        }
    }
    fn inactive(&self) -> bool {
        self.screen_locked == Some(true) || self.on_console == Some(false)
    }
    fn confirmed_active(&self) -> bool {
        !self.inactive() && (self.on_console == Some(true) || self.screen_locked == Some(false))
    }
}

#[derive(Default)]
struct WakeRecovery {
    wake_pending: Arc<AtomicBool>,
    refresh_environment_pending: bool,
}
impl WakeRecovery {
    fn take_wake(&mut self) -> bool {
        let woke = self.wake_pending.swap(false, Ordering::AcqRel);
        self.refresh_environment_pending |= woke;
        woke
    }
    fn retry_refresh(&mut self, commands: &CommandSink) {
        if self.refresh_environment_pending
            && commands
                .request_checked("refresh_environment", json!({}))
                .is_ok()
        {
            self.refresh_environment_pending = false;
        }
    }
}

struct StatusPoll {
    last_recovery_poll: Instant,
    last_status_publish: Instant,
    active_permission_poll: bool,
}
impl StatusPoll {
    fn new(now: Instant) -> Self {
        Self {
            last_recovery_poll: now,
            last_status_publish: now,
            active_permission_poll: false,
        }
    }
    fn interval(&self) -> Duration {
        if self.active_permission_poll {
            ACTIVE_PERMISSION_POLL_INTERVAL
        } else {
            STATUS_POLL_INTERVAL
        }
    }
    fn recovery_due(&self, now: Instant) -> bool {
        now.duration_since(self.last_recovery_poll) >= self.interval()
    }
    fn publish_due(&self, now: Instant) -> bool {
        now.duration_since(self.last_status_publish) >= self.interval()
    }
    fn record_status_publish(&mut self, now: Instant) {
        self.last_status_publish = now;
    }
    fn next_delay(&self, now: Instant) -> Duration {
        self.interval().saturating_sub(
            now.duration_since(self.last_recovery_poll.min(self.last_status_publish)),
        )
    }
}

struct SystemLifecycleObserver {
    center: Retained<NSNotificationCenter>,
    tokens: Vec<Retained<ProtocolObject<dyn NSObjectProtocol>>>,
    distributed_center: Retained<NSDistributedNotificationCenter>,
    distributed_tokens: Vec<Retained<ProtocolObject<dyn NSObjectProtocol>>>,
}
impl SystemLifecycleObserver {
    fn new(
        commands: CommandSink,
        hotkeys: &Arc<Mutex<hotkeys::Hotkeys>>,
        wake_pending: Arc<AtomicBool>,
    ) -> Self {
        let center = NSWorkspace::sharedWorkspace().notificationCenter();
        let workspace_hotkeys = Arc::downgrade(hotkeys);
        let workspace_commands = commands.clone();
        let workspace_wake = wake_pending.clone();
        let callback = block2::RcBlock::new(move |notification: ptr::NonNull<NSNotification>| {
            let Some(hotkeys) = workspace_hotkeys.upgrade() else {
                return;
            };
            let notification = unsafe { notification.as_ref() };
            let name = notification.name();
            // Update tap-owned state on the main queue before publishing the
            // lifecycle event. A saturated bulk queue cannot defer suspension.
            let method = unsafe {
                if name.isEqualToString(NSWorkspaceWillSleepNotification) {
                    hotkeys.lock().unwrap().set_asleep(true);
                    workspace_commands
                        .send_control(ControlIntent::AudioLifecycle { suspended: true });
                    "platform_system_sleep"
                } else if name.isEqualToString(NSWorkspaceSessionDidResignActiveNotification) {
                    hotkeys.lock().unwrap().set_session_inactive(true);
                    workspace_commands
                        .send_control(ControlIntent::AudioLifecycle { suspended: true });
                    "platform_system_sleep"
                } else if name.isEqualToString(NSWorkspaceDidWakeNotification) {
                    hotkeys.lock().unwrap().set_asleep(false);
                    "platform_system_wake"
                } else if name.isEqualToString(NSWorkspaceSessionDidBecomeActiveNotification) {
                    hotkeys.lock().unwrap().set_session_inactive(false);
                    "platform_system_wake"
                } else {
                    if let Some(app) = notification
                        .userInfo()
                        .and_then(|info| info.objectForKey(NSWorkspaceApplicationKey))
                        .and_then(|app| app.downcast::<NSRunningApplication>().ok())
                    {
                        if app.processIdentifier() == std::process::id() as i32 {
                            hotkeys.lock().unwrap().handle_app_deactivated();
                        } else if app.bundleIdentifier().is_some_and(|id| {
                            id.isEqualToString(&ns("com.apple.systempreferences"))
                        }) {
                            hotkeys::invalidate_status(&workspace_commands, true);
                            workspace_commands.request("refresh_environment", json!({}));
                        }
                    }
                    return;
                }
            };
            if method == "platform_system_wake" {
                workspace_wake.store(true, Ordering::Release);
            }
            workspace_commands.emit(method, json!({}));
        });
        let queue = NSOperationQueue::mainQueue();
        let tokens = unsafe {
            [
                NSWorkspaceDidDeactivateApplicationNotification,
                NSWorkspaceWillSleepNotification,
                NSWorkspaceDidWakeNotification,
                NSWorkspaceSessionDidResignActiveNotification,
                NSWorkspaceSessionDidBecomeActiveNotification,
            ]
            .into_iter()
            .map(|name| {
                center.addObserverForName_object_queue_usingBlock(
                    Some(name),
                    None,
                    Some(&queue),
                    &callback,
                )
            })
            .collect()
        };
        let distributed_center = NSDistributedNotificationCenter::defaultCenter();
        let lock_hotkeys = Arc::downgrade(hotkeys);
        let lock_commands = commands;
        let lock_wake = wake_pending;
        let screen_locked_name = ns("com.apple.screenIsLocked");
        let screen_unlocked_name = ns("com.apple.screenIsUnlocked");
        let distributed_callback =
            block2::RcBlock::new(move |notification: ptr::NonNull<NSNotification>| {
                let Some(hotkeys) = lock_hotkeys.upgrade() else {
                    return;
                };
                let notification = unsafe { notification.as_ref() };
                let name = notification.name();
                if name.isEqualToString(&ns("com.apple.screenIsLocked")) {
                    hotkeys.lock().unwrap().set_screen_locked(true);
                    lock_commands.send_control(ControlIntent::AudioLifecycle { suspended: true });
                    lock_commands.emit("platform_system_sleep", json!({}));
                } else if name.isEqualToString(&ns("com.apple.screenIsUnlocked")) {
                    hotkeys.lock().unwrap().set_screen_locked(false);
                    lock_wake.store(true, Ordering::Release);
                    lock_commands.emit("platform_system_wake", json!({}));
                }
            });
        let distributed_tokens = unsafe {
            [&*screen_locked_name, &*screen_unlocked_name]
                .into_iter()
                .map(|name| {
                    distributed_center.addObserverForName_object_queue_usingBlock(
                        Some(name),
                        None,
                        Some(&queue),
                        &distributed_callback,
                    )
                })
                .collect()
        };
        Self {
            center,
            tokens,
            distributed_center,
            distributed_tokens,
        }
    }
}
impl Drop for SystemLifecycleObserver {
    fn drop(&mut self) {
        for token in &self.tokens {
            unsafe { self.center.removeObserver(token.as_ref()) };
        }
        for token in &self.distributed_tokens {
            unsafe { self.distributed_center.removeObserver(token.as_ref()) };
        }
    }
}

pub(crate) fn excluded_bundle_ids(config: &Value) -> Vec<String> {
    config
        .pointer("/dictionary_learning/excluded_bundle_ids")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect()
}

pub(crate) fn effective_excluded_bundle_ids(snapshot: &Value) -> Vec<String> {
    if let Some(ids) = snapshot
        .get("effective_excluded_bundle_ids")
        .and_then(Value::as_array)
    {
        return ids
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect();
    }
    excluded_bundle_ids(&snapshot["config"])
}

fn hotkey_config_changed(previous: &Value, config: &Value) -> bool {
    [
        "active_hotkeys",
        "double_cmd",
        "double_tap_threshold",
        "custom_keys",
        "custom_key",
    ]
    .into_iter()
    .any(|key| previous["hotkey"][key] != config["hotkey"][key])
}

#[test]
fn config_dispatch_watches_only_affected_subsystems() {
    fn effects(before: &Value, after: &Value) -> (bool, bool, bool) {
        (
            crate::theme::UiPreferences::from_config(after)
                .appearance_changed(Some(&crate::theme::UiPreferences::from_config(before))),
            menu::menu_structure_fields(&json!({"config": before}))
                != menu::menu_structure_fields(&json!({"config": after})),
            hotkey_config_changed(before, after),
        )
    }
    let before = json!({});
    let unrelated = json!({
        "asr":{"model":"different"}, "audio":{"gain":8.0},
        "llm":{"prompt_overrides":{"tone":{"prompt":"changed"}}},
        "auto_paste":false, "dictionary_learning":{"enabled":false},
    });
    assert_eq!(effects(&before, &unrelated), (false, false, false));
    assert_eq!(
        effects(&before, &json!({"ui":{"color_scheme":"dark"}})),
        (true, false, false)
    );
    assert_eq!(
        effects(&before, &json!({"hotkey":{"active_hotkeys":["fn"]}})),
        (false, true, true)
    );
}

pub struct Platform {
    _main_thread: MainThreadMarker,
    commands: CommandSink,
    diagnostics_panel_open: Arc<AtomicBool>,
    sandbox_focused: Arc<AtomicBool>,
    hotkeys: Option<Arc<Mutex<hotkeys::Hotkeys>>>,
    accessibility: Option<accessibility::AccessibilityWorker>,
    excluded_bundles: Vec<String>,
    clipboard: paste::Clipboard,
    menu: menu::Menu,
    playback: playback::Playback,
    updater: updater::Updater,
    applied_app_icon: Option<String>,
    applied_icon_visibility: Option<String>,
    config: Value,
    status_poll: StatusPoll,
    last_status: Option<Value>,
    status_dirty: bool,
    refresh_permissions: bool,
    lifecycle_observer: Option<SystemLifecycleObserver>,
    wake_recovery: WakeRecovery,
    initial_session_inactive: bool,
    closed: bool,
}
impl Platform {
    pub fn new(
        mtm: MainThreadMarker,
        commands: CommandSink,
        config: &Value,
        no_hotkeys: bool,
    ) -> Result<Self> {
        let session = ConsoleSession::current();
        let initial_session_inactive = session.inactive();
        let hotkeys = Arc::new(Mutex::new(hotkeys::Hotkeys::new(
            commands.clone(),
            config,
            no_hotkeys,
            session.on_console == Some(false),
        )));
        if session.screen_locked == Some(true) {
            hotkeys.lock().unwrap().set_initial_screen_locked(true);
        }
        let wake_recovery = WakeRecovery::default();
        let lifecycle_observer = SystemLifecycleObserver::new(
            commands.clone(),
            &hotkeys,
            wake_recovery.wake_pending.clone(),
        );
        if let Err(error) = hotkeys.lock().unwrap().start() {
            commands.emit(
                "platform_error",
                json!({"message":format!("Could not start the hotkey listener: {error}")}),
            );
        }
        let menu = menu::Menu::new(mtm, commands.clone(), !no_hotkeys);
        let playback = playback::Playback::new(commands.clone());
        let updater = updater::Updater::new(mtm, config);
        Ok(Self {
            _main_thread: mtm,
            commands,
            diagnostics_panel_open: Arc::default(),
            sandbox_focused: Arc::default(),
            hotkeys: Some(hotkeys),
            accessibility: None,
            excluded_bundles: excluded_bundle_ids(config),
            clipboard: paste::Clipboard::default(),
            menu,
            playback,
            updater,
            applied_app_icon: None,
            applied_icon_visibility: None,
            config: json!({"hotkey":config["hotkey"],"update_channel":config["update_channel"],"ui":{"language":config["ui"]["language"]}}),
            status_poll: StatusPoll::new(Instant::now()),
            last_status: None,
            status_dirty: true,
            refresh_permissions: false,
            lifecycle_observer: Some(lifecycle_observer),
            wake_recovery,
            initial_session_inactive,
            closed: false,
        })
    }
    pub fn apply_app_icon(&mut self, icon_id: &str) {
        let icon_id = match icon_id {
            "night" | "wave" | "minimal" => icon_id,
            _ => "default",
        };
        if self.applied_app_icon.as_deref().unwrap_or("default") == icon_id {
            return;
        }
        let data = NSData::with_bytes(crate::assets::app_icon_bytes(icon_id));
        if let Some(image) = NSImage::initWithData(NSImage::alloc(), &data) {
            let app = NSApplication::sharedApplication(self._main_thread);
            // SAFETY: the application and decoded image are live on the main thread.
            unsafe {
                app.setApplicationIconImage(Some(&image));
            }
            self.applied_app_icon = Some(icon_id.into());
        }
    }
    pub fn set_status_item_visible(&mut self, visible: bool) {
        self.menu.set_visible(visible);
    }
    pub fn current_activation_policy(&self) -> isize {
        NSApplication::sharedApplication(self._main_thread)
            .activationPolicy()
            .0
    }
    pub fn apply_icon_visibility(&mut self, visibility: &str, cx: &mut App) {
        if self.applied_icon_visibility.as_deref() == Some(visibility) {
            return;
        }
        match visibility {
            "menu_and_dock" => {
                cx.set_activation_policy(ActivationPolicy::Regular);
                self.set_status_item_visible(true);
            }
            "dock_only" => {
                cx.set_activation_policy(ActivationPolicy::Regular);
                let regular = self.current_activation_policy() == 0;
                self.set_status_item_visible(!regular);
                if !regular {
                    // Try again on the next authoritative config or resync.
                    self.applied_icon_visibility = None;
                    return;
                }
            }
            _ => {
                self.set_status_item_visible(true);
                cx.set_activation_policy(ActivationPolicy::Accessory);
            }
        }
        self.applied_icon_visibility = Some(visibility.into());
    }
    pub fn update_excluded_bundles(&mut self, excluded: Vec<String>) {
        if excluded != self.excluded_bundles {
            if let Some(worker) = &self.accessibility {
                worker.set_excluded_bundle_ids(excluded.clone());
            }
            self.excluded_bundles = excluded;
        }
    }
    pub fn update_config(&mut self, config: &Value, excluded: Vec<String>) {
        self.update_excluded_bundles(excluded);
        let hotkeys_changed = hotkey_config_changed(&self.config, config);
        let channel_changed = self.config["update_channel"] != config["update_channel"];
        if hotkeys_changed && let Some(hotkeys) = &mut self.hotkeys {
            hotkeys.lock().unwrap().configure(config);
            self.invalidate_status(false);
        }
        if channel_changed {
            self.updater.update(config);
            self.invalidate_status(false);
        }
        self.config["hotkey"] = config["hotkey"].clone();
        self.config["update_channel"] = config["update_channel"].clone();
        self.config["ui"]["language"] = config["ui"]["language"].clone();
    }
    pub fn update_menu(&mut self, snapshot: &Value) {
        self.menu.update(snapshot);
    }
    pub fn update_menu_status(&mut self, snapshot: &Value) {
        self.menu.update_status(snapshot);
    }
    pub fn updater_channel(&self) -> Value {
        self.updater.status()["channel"].take()
    }
    #[cfg(feature = "ui-test")]
    pub(crate) fn set_fixture_paste_recipient(&mut self, on_read: impl Fn(String) + 'static) {
        self.clipboard.set_fixture_recipient(on_read);
    }
    pub(crate) fn set_paste_wake(&mut self, wake: async_channel::Sender<()>) {
        self.clipboard.set_wake(wake.clone());
        self.playback.set_wake(wake);
    }
    pub(crate) fn set_sandbox_focused(&mut self, flag: Arc<AtomicBool>) {
        self.sandbox_focused = flag.clone();
        self.clipboard.set_sandbox_focused(flag);
    }
    pub fn paste_is_delivering(&self) -> bool {
        self.clipboard.is_delivering()
    }
    pub fn paste_is_pending(&self) -> bool {
        self.clipboard.is_pending() || self.clipboard.is_delivering()
    }
    pub fn poll_paste(&mut self) -> Option<Result<bool>> {
        self.poll_paste_bound()
            .map(|result| result.map(|paste| paste.pasted))
    }
    pub(crate) fn poll_paste_bound(&mut self) -> Option<Result<PasteResult>> {
        self.clipboard.tick();
        match self.clipboard.poll_delivery() {
            Ok(value) => value.map(Ok),
            Err(error) => Some(Err(error)),
        }
    }
    pub(crate) fn cancel_paste(&mut self) -> Result<()> {
        self.clipboard.cancel_delivery()
    }
    pub fn set_has_result(&mut self, has_result: bool) {
        self.menu.set_has_result(has_result);
    }
    pub fn status(&self) -> Value {
        let diagnostics = self
            .hotkeys
            .as_ref()
            .map(|h| h.lock().unwrap().status())
            .unwrap_or(Value::Null);
        json!({"accessibility":unsafe {ffi::AXIsProcessTrusted()},"screen_recording":screen::has_screen_capture_permission(),"hotkey_listener":diagnostics["running"]==true&&diagnostics["event_tap_enabled"]==true,"hotkeys":diagnostics,"updater":self.updater.status()})
    }
    pub fn activation_status(&self) -> Value {
        unsafe {
            let app: Retained<AnyObject> = msg_send![class(c"NSApplication"), sharedApplication];
            let active: bool = msg_send![&*app, isActive];
            let running: bool = msg_send![&*app, isRunning];
            let policy: isize = msg_send![&*app, activationPolicy];
            let key: Option<Retained<AnyObject>> = msg_send![&*app, keyWindow];
            let main: Option<Retained<AnyObject>> = msg_send![&*app, mainWindow];
            let workspace: Retained<AnyObject> = msg_send![class(c"NSWorkspace"), sharedWorkspace];
            let frontmost: Option<Retained<AnyObject>> =
                msg_send![&*workspace, frontmostApplication];
            let pid = frontmost.map(|app| {
                let pid: i32 = msg_send![&*app, processIdentifier];
                pid
            });
            let session = ConsoleSession::current();
            json!({"active":active,"running":running,"activation_policy":policy,"key_window":key.is_some(),"main_window":main.is_some(),"foreground_pid":pid,"self_pid":std::process::id(),"screen_locked":session.screen_locked,"on_console":session.on_console})
        }
    }
    pub fn begin_hotkey_capture(&mut self) -> Option<u64> {
        let mut hotkeys = self.hotkeys.as_ref()?.lock().unwrap();
        let lease_id = hotkeys.begin_capture()?;
        drop(hotkeys);
        self.invalidate_status(false);
        Some(lease_id)
    }
    pub fn set_cancel_armed(&self, armed: bool) {
        if let Some(hotkeys) = &self.hotkeys {
            hotkeys.lock().unwrap().set_cancel_armed(armed);
        }
    }
    pub fn end_hotkey_capture(&mut self, lease_id: Option<u64>) {
        if let Some(hotkeys) = &self.hotkeys {
            hotkeys.lock().unwrap().end_capture(lease_id);
        }
        self.invalidate_status(false);
    }
    pub fn is_suspended(&self) -> bool {
        self.hotkeys
            .as_ref()
            .is_some_and(|hotkeys| hotkeys.lock().unwrap().is_suspended())
            || ConsoleSession::current().inactive()
    }
    pub fn system_wake(&mut self) {
        if self.wake_recovery.take_wake() {
            if let Some(hotkeys) = &self.hotkeys {
                hotkeys.lock().unwrap().handle_wake();
            }
            if ConsoleSession::current().inactive() {
                self.initial_session_inactive = true;
            }
            self.status_poll.last_recovery_poll = Instant::now();
            self.invalidate_status(false);
        }
        self.wake_recovery.retry_refresh(&self.commands);
    }
    pub fn capture_focused(&mut self, request_id: Value) -> Result<()> {
        self.ax()?.capture(request_id, None)
    }
    pub fn capture_context(&mut self, request_id: Value) -> Result<()> {
        self.ax()?.capture_context(request_id)
    }
    pub fn retain_observation(&mut self, id: &str, snapshot: &Value) -> Result<()> {
        self.ax()?.retain(id, snapshot)
    }
    pub(crate) fn retain_observation_identity(
        &mut self,
        id: &str,
        identity: AxIdentity,
    ) -> Result<()> {
        self.ax()?.retain_identity(id, identity)
    }
    pub fn observe(&mut self, id: &str) -> Result<()> {
        self.observe_seq(id, None)
    }
    pub fn observe_seq(&mut self, id: &str, poll_seq: Option<u64>) -> Result<()> {
        self.ax()?.observe(id, poll_seq)
    }
    pub fn end_observation(&self, id: &str) -> Result<()> {
        if self.closed {
            bail!("平台读取服务已关闭");
        }
        self.accessibility
            .as_ref()
            .map_or(Ok(()), |worker| worker.end(id))
    }
    fn ax(&mut self) -> Result<&accessibility::AccessibilityWorker> {
        if self.closed {
            bail!("平台读取服务已关闭");
        }
        if self.accessibility.is_none() {
            let worker = accessibility::AccessibilityWorker::new(self.commands.clone())?;
            worker.set_excluded_bundle_ids(self.excluded_bundles.clone());
            self.accessibility = Some(worker);
        }
        Ok(self.accessibility.as_ref().unwrap())
    }
    pub(crate) fn invalidate_ax_leases(&self) {
        if let Some(worker) = &self.accessibility {
            worker.invalidate();
        }
    }

    pub(crate) fn paste_bound(
        &mut self,
        text: &str,
        restore: bool,
        native_fast: bool,
        session: (u64, u64),
        target: PasteTarget,
    ) -> Result<PasteResult> {
        if self.closed {
            return Ok(PasteResult::skipped());
        }
        self.clipboard
            .paste(&self.commands, text, restore, native_fast, session, target)
    }
    pub fn paste_guarded(
        &mut self,
        text: &str,
        restore: bool,
        native_fast: bool,
        epoch: u64,
        generation: u64,
    ) -> Result<bool> {
        if !self.commands.can_paste(epoch, generation) {
            return Ok(false);
        }
        self.paste_bound(
            text,
            restore,
            native_fast,
            (epoch, generation),
            capture_target_with_sandbox(self.sandbox_focused.load(Ordering::Acquire)),
        )
        .map(|result| result.pasted)
    }
    pub fn paste(&mut self, text: &str, restore: bool, native_fast: bool) -> Result<()> {
        self.paste_guarded(
            text,
            restore,
            native_fast,
            self.commands.paste_epoch(),
            self.commands.generation(),
        )?;
        Ok(())
    }
    pub fn copy_text(&self, text: &str) -> Result<()> {
        paste::copy(text)
    }
    pub fn notify(&self, message: &str) {
        self.menu.notify(message);
    }
    pub fn localized(&self, key: &str) -> String {
        let (zh, en) = match key {
            "screen_context_started" => (
                "已启用屏幕上下文；画面仅在内存中处理，并只用于本次听写。",
                "Screen context is active. Screen frames stay in memory and are sent only during this dictation.",
            ),
            "notification_transcription_complete_title" => ("识别完成", "Transcription Complete"),
            "notification_diagnostics_exported_title" => ("诊断包已导出", "Diagnostics Exported"),
            "dictionary_learning_summary" => ("已学习词条：", "Learned dictionary terms: "),
            "backend_disconnected" => (
                "Rust 服务已退出，请重新启动 Vocal More。",
                "The Rust service stopped. Please restart Vocal More.",
            ),
            "platform_busy" => (
                "系统操作繁忙，请稍后再试",
                "System operations are busy. Please try again shortly.",
            ),
            _ => (key, key),
        };
        if self.config.pointer("/ui/language").and_then(Value::as_str) == Some("en") {
            en
        } else {
            zh
        }
        .into()
    }
    pub fn notify_localized(&self, key: &str) {
        self.notify(&self.localized(key));
    }
    pub fn play(&mut self, id: &str, path: &Path) -> Result<()> {
        self.playback.play(id, path)
    }
    pub fn stop_playback(&mut self, id: Option<&str>) {
        self.playback.stop(id);
    }
    pub fn play_preview(&mut self, wav_base64: &str) -> Result<()> {
        self.playback.preview(wav_base64, None)
    }
    pub fn stop_preview(&mut self) {
        self.playback.stop_preview();
    }
    pub fn check_updates(&mut self) -> Result<()> {
        if self.closed {
            return Ok(());
        }
        let available = self.updater.check();
        self.status_dirty = true;
        if !available {
            open_url("https://github.com/sm-yjr/vocal-more/releases/latest")?;
        }
        Ok(())
    }
    pub fn begin_export_diagnostics(&mut self) -> bool {
        !self.closed
            && begin_diagnostics_export(
                &self.diagnostics_panel_open,
                &self.commands,
                queue_diagnostics_panel,
            )
    }
    pub fn tick(&mut self, idle: bool) {
        if self.closed {
            return;
        }
        self.playback.tick();
        self.status_dirty |= idle && self.updater.tick();
        self.system_wake();
        let now = Instant::now();
        let recover = self.status_poll.recovery_due(now) || self.refresh_permissions;
        let publish = self.status_poll.publish_due(now);
        if let Some(hotkeys) = &self.hotkeys {
            let mut hotkeys = hotkeys.lock().unwrap();
            self.status_dirty |= hotkeys.expire_capture(now);
            if recover {
                // A launch while the screen is locked can precede any workspace
                // transition. Allow the recovery poll to observe the unlock.
                if self.initial_session_inactive && ConsoleSession::current().confirmed_active() {
                    self.initial_session_inactive = false;
                    hotkeys.set_session_inactive(false);
                    hotkeys.set_screen_locked(false);
                    if !hotkeys.is_suspended() {
                        self.commands
                            .send_control(ControlIntent::AudioLifecycle { suspended: false });
                    }
                }
                hotkeys.tick();
                self.status_poll.last_recovery_poll = Instant::now();
            } else if self.status_dirty {
                hotkeys.sync_guard();
            }
        }
        if recover || publish || self.status_dirty {
            self.refresh_permissions = false;
            let status = self.status();
            self.status_dirty = false;
            self.status_poll.record_status_publish(Instant::now());
            if (publish || self.last_status.as_ref() != Some(&status))
                && self
                    .commands
                    .request_checked("platform_status", status.clone())
                    .is_ok()
            {
                self.last_status = Some(status);
            }
        }
    }
    pub fn invalidate_status(&mut self, refresh_permissions: bool) {
        self.status_dirty = true;
        self.refresh_permissions |= refresh_permissions;
    }
    pub fn set_permission_poll_active(&mut self, active: bool) {
        if self.status_poll.active_permission_poll != active {
            self.status_poll.active_permission_poll = active;
            if active {
                self.invalidate_status(true);
            }
        }
    }
    pub fn next_tick_delay(&self, idle: bool) -> Duration {
        let now = Instant::now();
        let status = if self.status_dirty || self.wake_recovery.wake_pending.load(Ordering::Acquire)
        {
            Duration::from_millis(1)
        } else {
            self.status_poll.next_delay(now)
        };
        let capture = self.hotkeys.as_ref().and_then(|hotkeys| {
            hotkeys
                .lock()
                .unwrap()
                .capture_deadline()
                .map(|deadline| deadline.saturating_duration_since(now))
        });
        [
            Some(status),
            self.wake_recovery
                .refresh_environment_pending
                .then_some(ENVIRONMENT_REFRESH_RETRY),
            capture,
            self.clipboard.next_tick_delay(),
            idle.then(|| self.updater.next_tick_delay()).flatten(),
        ]
        .into_iter()
        .flatten()
        .min()
        .unwrap_or(STATUS_POLL_INTERVAL)
        .max(Duration::from_millis(1))
    }
    /// Perform a native action on the main AppKit thread; returns false for
    /// methods owned by the backend or host orchestration.
    pub fn action(&mut self, method: &str, data: &Value) -> Result<bool> {
        match method {
            "open_file" => open_file(data["path"].as_str().context("缺少文件路径")?)?,
            "open_url" => open_url(data["url"].as_str().context("缺少链接")?)?,
            "open_microphone_settings" => {
                self.request_microphone_permission();
                open_url(
                    "x-apple.systempreferences:com.apple.preference.security?Privacy_Microphone",
                )?;
            }
            "open_accessibility_settings" => {
                request_accessibility_permission();
                self.invalidate_status(true);
                if !unsafe { ffi::AXIsProcessTrusted() } {
                    open_url(
                        "x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility",
                    )?;
                }
            }
            "open_screen_recording_settings" => {
                unsafe { ffi::CGRequestScreenCaptureAccess() };
                self.invalidate_status(true);
                if !screen::has_screen_capture_permission() {
                    open_url(
                        "x-apple.systempreferences:com.apple.preference.security?Privacy_ScreenCapture",
                    )?;
                }
            }
            "microphone_permission_required" => self.request_microphone_permission(),
            "request_accessibility_permission" => {
                request_accessibility_permission();
                self.invalidate_status(true);
            }
            "request_screen_permission" => unsafe {
                ffi::CGRequestScreenCaptureAccess();
            },
            "platform_check_updates" | "check_updates" => self.check_updates()?,
            "platform_export_diagnostics" => {
                self.begin_export_diagnostics();
            }
            "play_recording" => self.play(
                data["id"].as_str().context("缺少录音 ID")?,
                Path::new(data["path"].as_str().context("缺少录音路径")?),
            )?,
            "stop_recording" => self.stop_playback(data["id"].as_str()),
            "mic_test_playback" => self.playback.preview(
                data["wav_base64"].as_str().context("缺少麦克风试听数据")?,
                data["generation"].as_u64(),
            )?,
            "stop_mic_test_playback" => self.stop_preview(),
            "recording_deleted" => self.stop_playback(data["id"].as_str()),
            "copy_transcript" | "platform_copy_history" => {
                self.copy_text(data["text"].as_str().context("Missing transcript text")?)?;
                self.commands.request(
                    "platform_event",
                    json!({"method":"copiedFeedback","params":{"id":data["id"]}}),
                );
            }
            _ => return Ok(false),
        }
        Ok(true)
    }
    fn request_microphone_permission(&self) {
        let commands = self.commands.clone();
        let callback = block2::RcBlock::new(move |_allowed: objc2::runtime::Bool| {
            commands.request("refresh_environment", json!({}));
            hotkeys::invalidate_status(&commands, false);
        });
        unsafe {
            let _: () = msg_send![class(c"AVCaptureDevice"),requestAccessForMediaType:&*ns("soun"),completionHandler:&*callback];
        }
    }
    pub fn close(&mut self) {
        if self.closed {
            return;
        }
        self.closed = true;
        self.updater.close();
        if self.clipboard.cancel_delivery().is_err() {
            self.clipboard.mark_failed();
        }
        self.playback.close();
        self.menu.close();
        self.lifecycle_observer.take();
        self.hotkeys.take();
        self.accessibility.take();
    }
    pub fn shutdown_finished(&mut self) -> bool {
        self.clipboard.tick();
        self.closed && !self.clipboard.is_pending() && !self.clipboard.is_delivering()
    }
    pub fn flush_clipboard_restore(&mut self) {
        self.clipboard.flush_restore_now();
    }
    pub fn shutdown_failed(&self) -> bool {
        self.clipboard.failed()
    }
}
impl Drop for Platform {
    fn drop(&mut self) {
        self.close();
    }
}

pub fn open_url(url: &str) -> Result<()> {
    if url.contains('\0') {
        bail!("链接无效");
    }
    unsafe {
        let target: Option<Retained<AnyObject>> =
            msg_send![class(c"NSURL"),URLWithString:&*ns(url)];
        let target = target.context("链接无效")?;
        let workspace: Retained<AnyObject> = msg_send![class(c"NSWorkspace"), sharedWorkspace];
        let ok: bool = msg_send![&*workspace,openURL:&*target];
        if !ok {
            bail!("无法打开链接");
        }
    }
    Ok(())
}
pub fn open_file(path: &str) -> Result<()> {
    if !Path::new(path).is_file() {
        bail!("文件不存在");
    }
    unsafe {
        let file = objc2_foundation::NSURL::fileURLWithPath(&ns(path));
        let workspace = NSWorkspace::sharedWorkspace();
        let editor: Option<Retained<objc2_foundation::NSURL>> =
            msg_send![&*workspace, URLForApplicationToOpenContentType: ffi::UTTypePlainText];
        if let Some(editor) = editor {
            // Match the established text-editor routing for YAML and logs.
            workspace.openURLs_withApplicationAtURL_configuration_completionHandler(
                &NSArray::from_slice(&[&*file]),
                &editor,
                &objc2_app_kit::NSWorkspaceOpenConfiguration::configuration(),
                None,
            );
        } else if !workspace.openURL(&file) {
            bail!("无法打开文件");
        }
    }
    Ok(())
}
fn request_accessibility_permission() {
    unsafe {
        let key = ns("AXTrustedCheckOptionPrompt");
        let key = (&*key as *const NSString).cast();
        let value = ffi::kCFBooleanTrue;
        if let Some(dictionary) = ffi::Owned::from_create(ffi::CFDictionaryCreate(
            ptr::null(),
            &key,
            &value,
            1,
            ffi::kCFTypeDictionaryKeyCallBacks.as_ptr().cast(),
            ffi::kCFTypeDictionaryValueCallBacks.as_ptr().cast(),
        )) {
            ffi::AXIsProcessTrustedWithOptions(dictionary.as_ptr());
        }
    }
}
type DiagnosticsCompletion = Box<dyn FnOnce(isize, Option<String>) + Send + Sync>;

fn begin_diagnostics_export(
    panel_open: &Arc<AtomicBool>,
    commands: &CommandSink,
    present: impl FnOnce(DiagnosticsCompletion),
) -> bool {
    let Some(guard) = DiagnosticsPanelGuard::acquire(panel_open) else {
        return false;
    };
    let commands = commands.clone();
    present(Box::new(move |response, path| {
        let _guard = guard;
        if response == NSModalResponseOK
            && let Some(path) = path
        {
            commands.request("export_diagnostics", json!({"path":path}));
        }
    }));
    true
}

fn queue_diagnostics_panel(complete: DiagnosticsCompletion) {
    let queued = Mutex::new(Some(complete));
    let operation = block2::RcBlock::new(move || {
        catch_callback_unwind(|| {
            let complete = queued.lock().unwrap().take();
            if let Some(complete) = complete {
                show_diagnostics_panel(complete);
            }
        });
    });
    // SAFETY: the captures are Send + Sync. The main queue runs the block on
    // a later main run-loop turn, after the originating GPUI update returns.
    unsafe { NSOperationQueue::mainQueue().addOperationWithBlock(&operation) };
}

fn show_diagnostics_panel(complete: DiagnosticsCompletion) {
    let mtm = MainThreadMarker::new().expect("diagnostics panel runs on the main queue");
    let panel = NSSavePanel::savePanel(mtm);
    panel.setNameFieldStringValue(&ns("vocal-more-diagnostics.json"));
    panel.setAllowsOtherFileTypes(false);
    unsafe {
        let json_type: Retained<AnyObject> =
            msg_send![class(c"UTType"),typeWithIdentifier:&*ns("public.json")];
        let content_types = NSArray::from_slice(&[&*json_type]);
        let _: () = msg_send![&*panel, setAllowedContentTypes:&*content_types];
    }
    // Keep the panel alive until completion and release the captured panel
    // and gate even if AppKit keeps the block after invoking it.
    let presented = Cell::new(Some((panel.clone(), complete)));
    let completion = block2::RcBlock::new(move |response| {
        catch_callback_unwind(|| {
            let Some((panel, complete)) = presented.take() else {
                return;
            };
            let path = if response == NSModalResponseOK {
                panel
                    .URL()
                    .and_then(|url| url.path())
                    .map(|path| path.to_string())
            } else {
                None
            };
            complete(response, path);
        });
    });
    NSApplication::sharedApplication(mtm).activate();
    panel.beginWithCompletionHandler(&completion);
}

/// Synthetic, nonactivating benchmark: no hotkeys, AX, clipboard or microphone.
#[cfg(feature = "perf-test")]
pub fn measure_status_updates(mtm: MainThreadMarker, commands: CommandSink) -> Value {
    fn distribution(mut values: Vec<f64>) -> Value {
        values.sort_by(f64::total_cmp);
        json!({"samples":values.len(),"median_ms":values[values.len()/2],
            "p95_ms":values[(values.len()*95/100).min(values.len()-1)]})
    }
    let mut menu = menu::Menu::new(mtm, commands, false);
    let mut snapshot = json!({"config":vocal_more_backend::catalog::CONTRACT["defaults"],
        "devices":[{"name":"Synthetic microphone","uid":"fixture-device"}],
        "asr_models":vocal_more_backend::catalog::CONTRACT["asr_models"],"state":"idle"});
    menu.update(&snapshot);
    let mut rebuild = Vec::new();
    let mut status = Vec::new();
    for _ in 0..40 {
        for state in ["starting", "recording", "processing", "idle"] {
            snapshot["state"] = json!(state);
            let start = Instant::now();
            menu.update(&snapshot); // The exact release 0.6.0 state-change path.
            rebuild.push(start.elapsed().as_secs_f64() * 1000.0);
            let start = Instant::now();
            menu.set_status(state); // The revised state-change path.
            status.push(start.elapsed().as_secs_f64() * 1000.0);
        }
    }
    json!({"legacy_menu_rebuild":distribution(rebuild),"status_only":distribution(status)})
}

struct DiagnosticsPanelGuard(Arc<AtomicBool>);

impl DiagnosticsPanelGuard {
    fn acquire(panel_open: &Arc<AtomicBool>) -> Option<Self> {
        panel_open
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .ok()
            .map(|_| Self(Arc::clone(panel_open)))
    }
}

impl Drop for DiagnosticsPanelGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bridge::{BackendDriver, UiEvent};
    use vocal_more_backend::application::Options;

    #[test]
    fn duplicate_export_diagnostics_coalesces_while_panel_open() {
        let directory = tempfile::tempdir().unwrap();
        let (_driver, commands, ui) =
            BackendDriver::start(Options::new(directory.path().into())).unwrap();
        let panel_open = Arc::new(AtomicBool::new(false));
        let mut completion = None;
        let begin = |completion: &mut Option<DiagnosticsCompletion>| {
            begin_diagnostics_export(&panel_open, &commands, |callback| {
                assert!(completion.replace(callback).is_none());
            })
        };
        assert!(begin(&mut completion));
        assert!(!begin(&mut completion));
        assert!(ui.events.is_empty());
        completion.take().unwrap()(1, Some("/tmp/diagnostics.json".into()));
        let UiEvent::Request(request) = ui.events.try_recv().unwrap() else {
            panic!("expected export request");
        };
        assert_eq!(request.method, "export_diagnostics");
        assert_eq!(request.params, json!({"path":"/tmp/diagnostics.json"}));
        assert!(ui.events.is_empty());

        assert!(begin(&mut completion));
        assert!(!begin(&mut completion));
        completion.take().unwrap()(0, Some("/tmp/ignored.json".into()));
        assert!(ui.events.is_empty());
        assert!(begin(&mut completion));
    }

    #[test]
    fn wake_refresh_retries_after_bulk_saturation_without_recovering_the_tap_again() {
        let directory = tempfile::tempdir().unwrap();
        let (_driver, commands, ui) =
            BackendDriver::start(Options::new(directory.path().into())).unwrap();
        while commands.emit("fixture_bulk", json!({})) {}
        assert!(ui.events.is_full());

        let mut recovery = WakeRecovery::default();
        recovery.wake_pending.store(true, Ordering::Release);
        assert!(recovery.take_wake());
        recovery.retry_refresh(&commands);
        assert!(recovery.refresh_environment_pending);
        while ui.events.try_recv().is_ok() {}
        assert!(!recovery.take_wake());

        recovery.retry_refresh(&commands);
        assert!(!recovery.refresh_environment_pending);
        let admitted = std::iter::from_fn(|| ui.events.try_recv().ok())
            .filter(|event| matches!(event, UiEvent::Request(request) if request.method == "refresh_environment"))
            .count();
        assert_eq!(admitted, 1);
        recovery.retry_refresh(&commands);
        assert!(!std::iter::from_fn(|| ui.events.try_recv().ok())
            .any(|event| matches!(event, UiEvent::Request(request) if request.method == "refresh_environment")));
    }

    #[test]
    fn initial_session_flags_detect_both_lock_and_console_switch() {
        for (screen_locked, on_console, inactive) in [
            (Some(true), Some(true), true),
            (None, Some(false), true),
            (None, Some(true), false),
            (None, None, false),
        ] {
            let session = ConsoleSession {
                screen_locked,
                on_console,
            };
            assert_eq!(session.inactive(), inactive);
            assert_eq!(
                session.confirmed_active(),
                on_console == Some(true) && !inactive
            );
        }
    }

    #[test]
    fn status_dirty_does_not_reset_recovery_poll_deadline() {
        let start = Instant::now();
        let mut poll = StatusPoll::new(start);
        let interval = STATUS_POLL_INTERVAL;
        assert!(!poll.recovery_due(start + interval - Duration::from_millis(1)));
        poll.record_status_publish(start + interval - Duration::from_millis(1));
        assert_eq!(
            poll.next_delay(start + interval - Duration::from_millis(1)),
            Duration::from_millis(1)
        );
        assert!(poll.recovery_due(start + interval));
        poll.active_permission_poll = true;
        assert_eq!(poll.interval(), ACTIVE_PERMISSION_POLL_INTERVAL);
    }

    #[test]
    fn effective_excluded_bundle_ids_prefers_uncapped_snapshot_union_over_config() {
        let capped: Vec<String> = (0..256).map(|i| format!("com.example.app{i:03}")).collect();
        let uncapped: Vec<String> = (0..300).map(|i| format!("com.example.app{i:03}")).collect();
        let snapshot = json!({
            "config": {
                "dictionary_learning": {
                    "excluded_bundle_ids": capped
                }
            },
            "effective_excluded_bundle_ids": uncapped
        });
        let effective = effective_excluded_bundle_ids(&snapshot);
        assert_eq!(effective.len(), 300);
        assert!(accessibility::is_excluded_bundle(
            "com.example.app280",
            &effective
        ));

        let fallback_snapshot = json!({
            "config": {
                "dictionary_learning": {
                    "excluded_bundle_ids": ["com.1password.1password"]
                }
            }
        });
        assert_eq!(
            effective_excluded_bundle_ids(&fallback_snapshot),
            vec!["com.1password.1password".to_owned()]
        );
    }
}
