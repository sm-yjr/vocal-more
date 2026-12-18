// SPDX-License-Identifier: GPL-3.0-only
//! One owned worker retains the exact AX object across focus changes.
use super::{class, ffi, ns};
use crate::{
    bridge::CommandSink,
    delivery::{Foreground, TargetBinding},
};
use anyhow::{Context, Result, bail};
use objc2::{msg_send, rc::autoreleasepool, runtime::AnyObject};
use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    ptr,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::{self, SyncSender},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

/// Optional correction learning must not dominate result delivery. The budget
/// includes time queued behind an earlier AX operation, not just each IPC call.
pub const AX_CAPTURE_BUDGET: Duration = Duration::from_millis(150);
/// Pre-dictation cursor context runs concurrently with audio/network startup.
pub const AX_CONTEXT_BUDGET: Duration = Duration::from_millis(80);
fn remaining_timeout(deadline: Instant, now: Instant) -> Option<f32> {
    let remaining = deadline.checked_duration_since(now)?;
    (!remaining.is_zero()).then(|| remaining.min(Duration::from_millis(80)).as_secs_f32())
}
struct Snapshot {
    element: ffi::Owned,
    value: Value,
}
const AX_ERROR_ATTRIBUTE_UNSUPPORTED: i32 = -25205;
const AX_ERROR_NOT_IMPLEMENTED: i32 = -25208;
const AX_ERROR_NO_VALUE: i32 = -25212;
const AX_ERROR_PARAMETERIZED_ATTRIBUTE_UNSUPPORTED: i32 = -25213;
const AX_VALUE_RANGE: u32 = 4;
const AX_VALUE_ERROR: u32 = 5;

unsafe extern "C" {
    fn AXUIElementGetTypeID() -> usize;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SlotError {
    Null,
    Unsupported,
    NoValue,
    Ax(i32),
    Invalid,
}

impl SlotError {
    fn from_ax(error: i32) -> Self {
        match error {
            AX_ERROR_ATTRIBUTE_UNSUPPORTED => Self::Unsupported,
            AX_ERROR_NO_VALUE => Self::NoValue,
            _ => Self::Ax(error),
        }
    }
}

type Attribute = Result<ffi::Owned, SlotError>;

fn batch<const N: usize>(
    element: ffi::Ref,
    names: [&str; N],
    deadline: Instant,
) -> Result<[Attribute; N], ()> {
    let strings = names.map(ns);
    let names = strings
        .each_ref()
        .map(|name| objc2::rc::Retained::as_ptr(name).cast());
    // The NSStrings remain alive for the duration of the synchronous call.
    let names = unsafe {
        ffi::Owned::from_create(ffi::CFArrayCreate(
            ptr::null(),
            names.as_ptr(),
            N as isize,
            ptr::null(),
        ))
    }
    .ok_or(())?;
    set_timeout(element, deadline)?;
    let mut out = ptr::null();
    let error = unsafe {
        // Zero options preserves per-attribute errors in the returned array.
        ffi::AXUIElementCopyMultipleAttributeValues(element, names.as_ptr(), 0, &mut out)
    };
    let values = unsafe { ffi::Owned::from_create(out) };
    if error != 0 || Instant::now() >= deadline {
        return Err(());
    }
    decode_batch(values.ok_or(())?.as_ptr())
}

fn decode_batch<const N: usize>(values: ffi::Ref) -> Result<[Attribute; N], ()> {
    if unsafe { ffi::CFArrayGetCount(values) } != N as isize {
        return Err(());
    }
    Ok(std::array::from_fn(|index| unsafe {
        let value = ffi::CFArrayGetValueAtIndex(values, index as isize);
        if value.is_null() {
            return Err(SlotError::Invalid);
        }
        let kind = ffi::CFGetTypeID(value);
        if kind == ffi::CFNullGetTypeID() {
            // A placeholder supplies no error code. It cannot establish that
            // a security attribute is unsupported.
            return Err(SlotError::Null);
        }
        if kind == ffi::AXValueGetTypeID() && ffi::AXValueGetType(value) == AX_VALUE_ERROR {
            let mut error = 0_i32;
            if !ffi::AXValueGetValue(value, AX_VALUE_ERROR, (&mut error as *mut i32).cast()) {
                return Err(SlotError::Invalid);
            }
            return Err(SlotError::from_ax(error));
        }
        ffi::Owned::retain(value).ok_or(SlotError::Invalid)
    }))
}

fn string_slot(value: Attribute) -> Result<String, SlotError> {
    ffi::cf_string(value?.as_ptr()).ok_or(SlotError::Invalid)
}

fn range_slot(value: Attribute) -> Result<Option<ffi::Range>, ()> {
    let Some(value) = optional_metadata(value)? else {
        return Ok(None);
    };
    let mut range = ffi::Range::default();
    if unsafe {
        ffi::CFGetTypeID(value.as_ptr()) == ffi::AXValueGetTypeID()
            && ffi::AXValueGetType(value.as_ptr()) == AX_VALUE_RANGE
            && ffi::AXValueGetValue(
                value.as_ptr(),
                AX_VALUE_RANGE,
                (&mut range as *mut ffi::Range).cast(),
            )
    } {
        Ok(Some(range))
    } else {
        Err(())
    }
}

fn length_slot(value: Attribute) -> Result<Option<isize>, ()> {
    let Some(value) = optional_metadata(value)? else {
        return Ok(None);
    };
    let mut length = 0_isize;
    if unsafe {
        ffi::CFGetTypeID(value.as_ptr()) == ffi::CFNumberGetTypeID()
            && ffi::CFNumberGetValue(value.as_ptr(), 4, (&mut length as *mut isize).cast())
    } && length >= 0
    {
        Ok(Some(length))
    } else {
        Err(())
    }
}

fn optional_metadata(value: Attribute) -> Result<Option<ffi::Owned>, ()> {
    match value {
        Ok(value) => Ok(Some(value)),
        Err(SlotError::Null | SlotError::Unsupported | SlotError::NoValue) => Ok(None),
        Err(_) => Err(()),
    }
}

fn set_timeout(element: ffi::Ref, deadline: Instant) -> Result<(), ()> {
    check_timeout(deadline, |seconds| unsafe {
        ffi::AXUIElementSetMessagingTimeout(element, seconds)
    })
}

fn check_timeout(deadline: Instant, set: impl FnOnce(f32) -> i32) -> Result<(), ()> {
    let seconds = remaining_timeout(deadline, Instant::now()).ok_or(())?;
    (set(seconds) == 0).then_some(()).ok_or(())
}

fn attribute_slot(element: ffi::Ref, name: &str, deadline: Instant) -> Attribute {
    set_timeout(element, deadline).map_err(|()| SlotError::Invalid)?;
    let mut out = ptr::null();
    let error = unsafe {
        ffi::AXUIElementCopyAttributeValue(
            element,
            (&*ns(name) as *const objc2_foundation::NSString).cast(),
            &mut out,
        )
    };
    let value = unsafe { ffi::Owned::from_create(out) };
    if Instant::now() >= deadline {
        return Err(SlotError::Invalid);
    }
    if error != 0 {
        return Err(SlotError::from_ax(error));
    }
    value.ok_or(SlotError::Null)
}

fn attribute_checked(
    element: ffi::Ref,
    name: &str,
    deadline: Instant,
) -> Result<Option<ffi::Owned>, ()> {
    optional_attribute(attribute_slot(element, name, deadline))
}

fn optional_attribute(value: Attribute) -> Result<Option<ffi::Owned>, ()> {
    match value {
        Ok(value) => Ok(Some(value)),
        Err(
            SlotError::Unsupported | SlotError::NoValue | SlotError::Ax(AX_ERROR_NOT_IMPLEMENTED),
        ) => Ok(None),
        Err(_) => Err(()),
    }
}

fn ax_object(value: Option<ffi::Owned>) -> Result<Option<ffi::Owned>, ()> {
    if value.as_ref().is_some_and(|element| unsafe {
        ffi::CFGetTypeID(element.as_ptr()) != AXUIElementGetTypeID()
    }) {
        return Err(());
    }
    Ok(value)
}

fn optional_ax_object_slot(
    value: Attribute,
    element: ffi::Ref,
    name: &str,
    deadline: Instant,
) -> Result<Option<ffi::Owned>, ()> {
    let value = if matches!(value, Err(SlotError::Null)) {
        attribute_slot(element, name, deadline)
    } else {
        value
    };
    ax_object(optional_attribute(value)?)
}

fn attribute(element: ffi::Ref, name: &str, deadline: Instant) -> Option<ffi::Owned> {
    attribute_checked(element, name, deadline).ok().flatten()
}
pub(super) fn focused_window_bounds(pid: i32) -> Option<ffi::Rect> {
    if !unsafe { ffi::AXIsProcessTrusted() } {
        return None;
    }
    let deadline = Instant::now() + Duration::from_millis(60);
    let app = unsafe { ffi::Owned::from_create(ffi::AXUIElementCreateApplication(pid)) }?;
    let window = attribute(app.as_ptr(), "AXFocusedWindow", deadline)?;
    element_bounds(window.as_ptr(), deadline)
}

pub(super) fn focused_element_bounds(pid: i32) -> Option<ffi::Rect> {
    if !unsafe { ffi::AXIsProcessTrusted() } {
        return None;
    }
    let deadline = Instant::now() + Duration::from_millis(30);
    let app = unsafe { ffi::Owned::from_create(ffi::AXUIElementCreateApplication(pid)) }?;
    let element = attribute(app.as_ptr(), "AXFocusedUIElement", deadline)?;
    let rect = element_bounds(element.as_ptr(), deadline)?;
    (rect.size.width >= 20.0 && rect.size.height >= 12.0).then_some(rect)
}

fn element_bounds(element: ffi::Ref, deadline: Instant) -> Option<ffi::Rect> {
    let [position, size] = batch(element, ["AXPosition", "AXSize"], deadline).ok()?;
    fn ax_value<T: Default>(raw: Attribute, kind: u32) -> Option<T> {
        let raw = raw.ok()?;
        let mut value = T::default();
        unsafe {
            (ffi::CFGetTypeID(raw.as_ptr()) == ffi::AXValueGetTypeID()
                && ffi::AXValueGetValue(raw.as_ptr(), kind, (&mut value as *mut T).cast()))
            .then_some(value)
        }
    }
    Some(ffi::Rect {
        origin: ax_value(position, 1)?, // kAXValueCGPointType
        size: ax_value(size, 2)?,       // kAXValueCGSizeType
    })
}

fn url_or_text_attribute(element: ffi::Ref, name: &str, deadline: Instant) -> Option<String> {
    let value = attribute(element, name, deadline)?;
    let ptr = value.as_ptr();
    unsafe {
        if ffi::CFGetTypeID(ptr) == ffi::CFStringGetTypeID() {
            ffi::cf_string(ptr)
        } else if ffi::CFGetTypeID(ptr) == ffi::CFURLGetTypeID() {
            let cf_str = ffi::CFURLGetString(ptr);
            (!cf_str.is_null())
                .then(|| ffi::cf_string(cf_str))
                .flatten()
        } else {
            None
        }
    }
}

fn is_chromium_or_electron_bundle(bundle: &str) -> bool {
    let lower = bundle.trim().to_ascii_lowercase();
    lower.starts_with("com.todesktop.")
        || lower.starts_with("com.microsoft.vscode")
        || lower.starts_with("com.google.chrome")
        || lower.starts_with("com.electron.")
        || matches!(
            lower.as_str(),
            "company.thebrowser.browser"
                | "com.tinyspeck.slackmacgap"
                | "com.hnc.discord"
                | "notion.id"
                | "com.brave.browser"
                | "com.microsoft.edgemac"
        )
}

fn ensure_chromium_manual_accessibility(pid: i32, bundle: &str, app_el: ffi::Ref) {
    if pid <= 0 || !is_chromium_or_electron_bundle(bundle) {
        return;
    }
    static NUDGED_PIDS: std::sync::OnceLock<std::sync::Mutex<std::collections::HashSet<i32>>> =
        std::sync::OnceLock::new();
    let set = NUDGED_PIDS.get_or_init(|| std::sync::Mutex::new(std::collections::HashSet::new()));
    let Ok(mut guard) = set.lock() else {
        return;
    };
    if guard.contains(&pid) {
        return;
    }
    if guard.len() >= 64 {
        guard.clear();
    }
    guard.insert(pid);
    drop(guard);

    let attr = ns("AXManualAccessibility");
    unsafe {
        let _ = ffi::AXUIElementSetAttributeValue(
            app_el,
            objc2::rc::Retained::as_ptr(&attr).cast(),
            ffi::kCFBooleanTrue,
        );
    }
}

fn page_url_from_ancestors(element: ffi::Ref, deadline: Instant) -> String {
    if let Some(url) = url_or_text_attribute(element, "AXURL", deadline)
        && !url.trim().is_empty()
    {
        return url;
    }
    let mut current = attribute(element, "AXParent", deadline);
    for _ in 0..4 {
        let Some(node) = current else {
            break;
        };
        if remaining_timeout(deadline, Instant::now()).is_none() {
            break;
        }
        if let Some(url) = url_or_text_attribute(node.as_ptr(), "AXURL", deadline)
            && !url.trim().is_empty()
        {
            return url;
        }
        current = attribute(node.as_ptr(), "AXParent", deadline);
    }
    String::new()
}

fn text_attribute(element: ffi::Ref, name: &str, deadline: Instant) -> Option<String> {
    attribute(element, name, deadline).and_then(|v| ffi::cf_string(v.as_ptr()))
}
fn ax_boolean(raw: u8) -> bool {
    raw != 0
}

#[test]
fn ax_boolean_accepts_any_nonzero_byte() {
    assert!(ax_boolean(255));
    assert!(!ax_boolean(0));
}

fn is_attribute_settable(element: ffi::Ref, name: &str, deadline: Instant) -> Result<bool, ()> {
    set_timeout(element, deadline)?;
    let mut settable = 0_u8;
    let error = unsafe {
        ffi::AXUIElementIsAttributeSettable(
            element,
            (&*ns(name) as *const objc2_foundation::NSString).cast(),
            &mut settable,
        )
    };
    if Instant::now() >= deadline {
        return Err(());
    }
    match error {
        0 => Ok(ax_boolean(settable)),
        AX_ERROR_ATTRIBUTE_UNSUPPORTED => Ok(false),
        _ => Err(()),
    }
}
fn is_secure_marker(value: &str) -> bool {
    let marker = value.to_ascii_lowercase();
    marker.contains("secure") || marker.contains("password")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FieldAccess {
    Secure,
    Text,
    NonText,
}

impl FieldAccess {
    fn is_blocked(self) -> bool {
        matches!(self, Self::Secure)
    }

    fn read_text<T>(self, read: impl FnOnce() -> T) -> Option<T> {
        (self == Self::Text).then(read)
    }

    fn bind<E>(self, foreground: Foreground<E>, element_ref: E) -> TargetBinding<E> {
        match self {
            Self::Secure => {
                TargetBinding::Blocked("The focused control is a password or secure field")
            }
            Self::Text => TargetBinding::AxTextElement {
                foreground,
                element_ref,
            },
            Self::NonText => TargetBinding::PidAndWindow(foreground),
        }
    }
}

struct Field {
    role: String,
    subrole: Result<String, SlotError>,
    identifier: String,
}

impl Field {
    fn classify(element: ffi::Ref, deadline: Instant) -> Self {
        Self::from_batch(
            |names| batch(element, names, deadline),
            // A batch placeholder can omit the actual per-attribute error.
            || attribute_slot(element, "AXSubrole", deadline),
        )
    }

    fn from_batch(
        read: impl FnOnce([&str; 3]) -> Result<[Attribute; 3], ()>,
        read_subrole: impl FnOnce() -> Attribute,
    ) -> Self {
        let [role, subrole, identifier] = read(["AXRole", "AXSubrole", "AXIdentifier"])
            .unwrap_or_else(|()| std::array::from_fn(|_| Err(SlotError::Invalid)));
        let subrole = if matches!(subrole, Err(SlotError::Null)) {
            read_subrole()
        } else {
            subrole
        };
        Self {
            role: string_slot(role).unwrap_or_default(),
            subrole: string_slot(subrole),
            identifier: string_slot(identifier).unwrap_or_default(),
        }
    }

    fn is_secure(&self) -> bool {
        is_secure_marker(&self.role)
            || self
                .subrole
                .as_ref()
                .is_ok_and(|value| is_secure_marker(value))
    }

    fn access(&self, web_is_editable: impl FnOnce() -> Result<bool, ()>) -> FieldAccess {
        if self.is_secure() {
            return FieldAccess::Secure;
        }
        match self.role.as_str() {
            "AXTextField" | "AXTextArea" | "AXComboBox" | "AXSearchField" => FieldAccess::Text,
            "AXWebArea" => match web_is_editable() {
                Ok(true) => FieldAccess::Text,
                _ => FieldAccess::NonText,
            },
            _ => FieldAccess::NonText,
        }
    }

    fn access_on(&self, element: ffi::Ref, deadline: Instant) -> FieldAccess {
        self.access(|| {
            if is_attribute_settable(element, "AXValue", deadline)? {
                Ok(true)
            } else {
                is_attribute_settable(element, "AXSelectedText", deadline)
            }
        })
    }
}

fn app_focus(app_ref: ffi::Ref, deadline: Instant) -> (Option<ffi::Owned>, Option<ffi::Owned>) {
    if let Ok([window, element]) =
        batch(app_ref, ["AXFocusedWindow", "AXFocusedUIElement"], deadline)
    {
        let ax_focused_window =
            optional_ax_object_slot(window, app_ref, "AXFocusedWindow", deadline)
                .ok()
                .flatten();
        let focused_element =
            optional_ax_object_slot(element, app_ref, "AXFocusedUIElement", deadline)
                .ok()
                .flatten();
        return (ax_focused_window, focused_element);
    }
    // Never let an unrelated AXFocusedWindow failure prevent inspecting AXFocusedUIElement
    // for an explicit password/secure field.
    let focused_element = optional_ax_object_slot(
        attribute_slot(app_ref, "AXFocusedUIElement", deadline),
        app_ref,
        "AXFocusedUIElement",
        deadline,
    )
    .ok()
    .flatten();
    (None, focused_element)
}

pub(crate) fn frontmost_is_secure(pid: i32) -> bool {
    if pid <= 0 || !unsafe { ffi::AXIsProcessTrusted() } {
        return false;
    }
    let deadline = Instant::now() + Duration::from_millis(50);
    let Some(app) = (unsafe { ffi::Owned::from_create(ffi::AXUIElementCreateApplication(pid)) })
    else {
        return false;
    };
    let Some(element) = optional_ax_object_slot(
        attribute_slot(app.as_ptr(), "AXFocusedUIElement", deadline),
        app.as_ptr(),
        "AXFocusedUIElement",
        deadline,
    )
    .ok()
    .flatten() else {
        return false;
    };
    Field::classify(element.as_ptr(), deadline).is_secure()
}

fn should_fast_path_own_sandbox(
    pid: i32,
    self_pid: i32,
    ax_trusted: bool,
    own_sandbox_focused: bool,
) -> bool {
    ax_trusted && own_sandbox_focused && pid > 0 && pid == self_pid
}

pub(super) fn classify_target(
    pid: i32,
    fallback_window: impl FnOnce() -> Option<u32>,
    deadline: Instant,
    own_sandbox_focused: bool,
) -> TargetBinding<ffi::Owned> {
    if !unsafe { ffi::AXIsProcessTrusted() } {
        return TargetBinding::Blocked("Accessibility permission is required");
    }
    if should_fast_path_own_sandbox(pid, std::process::id() as i32, true, own_sandbox_focused) {
        return TargetBinding::PidAndWindow(Foreground::cg(pid, fallback_window().unwrap_or(0)));
    }
    let Some(app) = (unsafe { ffi::Owned::from_create(ffi::AXUIElementCreateApplication(pid)) })
    else {
        return TargetBinding::PidAndWindow(Foreground::cg(pid, fallback_window().unwrap_or(0)));
    };
    let app_ref = app.as_ptr();
    let (ax_focused_window, focused_element) = app_focus(app_ref, deadline);
    let foreground = if let Some(window) = ax_focused_window {
        Foreground::ax(pid, window)
    } else {
        Foreground::cg(pid, fallback_window().unwrap_or(0))
    };
    if let Some(element) = focused_element {
        Field::classify(element.as_ptr(), deadline)
            .access_on(element.as_ptr(), deadline)
            .bind(foreground, element)
    } else {
        TargetBinding::PidAndWindow(foreground)
    }
}

fn full_value(
    element: ffi::Ref,
    units: Option<isize>,
    limit: isize,
    deadline: Instant,
) -> Option<String> {
    bounded_read(units, limit, || {
        let value = attribute_checked(element, "AXValue", deadline).ok()??;
        let ptr = value.as_ptr();
        // The field can grow between IPC calls. Check again before decoding.
        (unsafe {
            ffi::CFGetTypeID(ptr) == ffi::CFStringGetTypeID()
                && ffi::CFStringGetLength(ptr) <= limit
        })
        .then(|| ffi::cf_string(ptr))
        .flatten()
    })
}

fn bounded_read<T>(
    units: Option<isize>,
    limit: isize,
    read: impl FnOnce() -> Option<T>,
) -> Option<T> {
    (0..=limit).contains(&units?).then(read).flatten()
}

fn element_pid(element: &ffi::Owned) -> Option<i32> {
    let mut pid = 0;
    (unsafe { ffi::AXUIElementGetPid(element.as_ptr(), &mut pid) } == 0 && pid > 0).then_some(pid)
}

fn app_identity(pid: i32) -> (String, String) {
    unsafe {
        let app: Option<objc2::rc::Retained<AnyObject>> =
            msg_send![class(c"NSRunningApplication"), runningApplicationWithProcessIdentifier:pid];
        app.map(|app| {
            let bundle: Option<objc2::rc::Retained<objc2_foundation::NSString>> =
                msg_send![&*app, bundleIdentifier];
            let name: Option<objc2::rc::Retained<objc2_foundation::NSString>> =
                msg_send![&*app, localizedName];
            (
                bundle.map(|v| v.to_string()).unwrap_or_default(),
                name.map(|v| v.to_string()).unwrap_or_default(),
            )
        })
        .unwrap_or_default()
    }
}

pub(super) fn is_excluded_bundle(bundle: &str, excluded: &[String]) -> bool {
    let bundle = bundle.trim();
    !bundle.is_empty()
        && excluded
            .iter()
            .any(|id| id.trim().eq_ignore_ascii_case(bundle))
}

fn observation_if_allowed<T>(
    bundle: &str,
    excluded: &[String],
    read: impl FnOnce() -> Option<T>,
) -> Option<T> {
    (!is_excluded_bundle(bundle, excluded)).then(read).flatten()
}

fn snapshot(
    element: ffi::Owned,
    expected: Option<&Value>,
    deadline: Instant,
    excluded: &[String],
) -> Option<Snapshot> {
    remaining_timeout(deadline, Instant::now())?;
    let pid = element_pid(&element)?;
    if expected.is_some_and(|v| v["pid"] != pid) {
        return None;
    }
    let (bundle, name) = expected
        .and_then(|expected| {
            let bundle = expected["app_bundle_id"].as_str()?;
            (!bundle.trim().is_empty()).then(|| {
                (
                    bundle.to_owned(),
                    expected["app_name"].as_str().unwrap_or_default().to_owned(),
                )
            })
        })
        .unwrap_or_else(|| app_identity(pid));
    observation_if_allowed(&bundle, excluded, || {
        let field = Field::classify(element.as_ptr(), deadline);
        let access = field.access_on(element.as_ptr(), deadline);
        if access == FieldAccess::NonText {
            return None;
        }
        let target_id = format!("{pid}:{}:{}", field.identifier, unsafe {
            ffi::CFHash(element.as_ptr())
        });
        if expected.is_some_and(|v| v["target_id"] != target_id) {
            return None;
        }
        let (value, range) = if access.is_blocked() {
            (String::new(), None)
        } else {
            access.read_text(|| {
                let element = element.as_ptr();
                // Edit learning needs the full before/after value for its diff.
                let [length, range] = batch(
                    element,
                    ["AXNumberOfCharacters", "AXSelectedTextRange"],
                    deadline,
                )
                .ok()?;
                let value = full_value(element, length_slot(length).ok()?, 8000, deadline)?;
                let range = range_slot(range)
                    .ok()
                    .flatten()
                    .and_then(|range| utf16_range(&value, range.location, range.length));
                Some((value, range))
            })??
        };
        if Instant::now() >= deadline {
            return None;
        }
        Some(Snapshot {
            element,
            value: json!({"target_id":target_id,"pid":pid,"value":value,"role":field.role,"subrole":field.subrole.unwrap_or_default(),
            "app_bundle_id":bundle,"app_name":name,"is_secure":access.is_blocked(),
            "selection_start":range.map(|v|v.0),"selection_length":range.map(|v|v.1)}),
        })
    })
}
// The worker only compares this retained proxy with CFEqual. AX messaging
// and timeout changes use its own newly fetched proxy.
#[derive(Clone)]
pub(crate) struct AxIdentity(ffi::Owned);
// SAFETY: Retain/release and identity comparison of a Core Foundation proxy
// can cross threads. This wrapper exposes no AX messaging or mutation.
unsafe impl Send for AxIdentity {}

impl AxIdentity {
    pub(crate) fn new(element: &ffi::Owned) -> Self {
        Self(element.clone())
    }

    pub(crate) fn same_identity(&self, other: &Self) -> bool {
        same_element(&self.0, &other.0)
    }
}

fn focused(
    deadline: Instant,
    expected: Option<&AxIdentity>,
    excluded: &[String],
) -> Option<Snapshot> {
    if !unsafe { ffi::AXIsProcessTrusted() } {
        return None;
    }
    let system = unsafe { ffi::Owned::from_create(ffi::AXUIElementCreateSystemWide()) }?;
    let element = attribute(system.as_ptr(), "AXFocusedUIElement", deadline)?;
    if expected.is_some_and(|expected| !same_element(&element, &expected.0)) {
        return None;
    }
    snapshot(element, None, deadline, excluded)
}
fn cursor_context_if_allowed(
    bundle: &str,
    app_name: &str,
    excluded: &[String],
    read: impl FnOnce() -> Value,
) -> Value {
    if is_excluded_bundle(bundle, excluded) {
        return json!({
            "is_secure": false,
            "excluded": true,
            "app_bundle_id": bundle,
            "app_name": app_name,
        });
    }
    read()
}

fn frontmost_app_identity() -> Option<(String, String)> {
    unsafe {
        let workspace: Option<objc2::rc::Retained<AnyObject>> =
            msg_send![class(c"NSWorkspace"), sharedWorkspace];
        let app: Option<objc2::rc::Retained<AnyObject>> =
            workspace.and_then(|ws| msg_send![&*ws, frontmostApplication]);
        let app = app?;
        let pid: i32 = msg_send![&*app, processIdentifier];
        if pid <= 0 || pid == std::process::id() as i32 {
            return None;
        }
        let bundle: Option<objc2::rc::Retained<objc2_foundation::NSString>> =
            msg_send![&*app, bundleIdentifier];
        let name: Option<objc2::rc::Retained<objc2_foundation::NSString>> =
            msg_send![&*app, localizedName];
        Some((
            bundle.map(|v| v.to_string()).unwrap_or_default(),
            name.map(|v| v.to_string()).unwrap_or_default(),
        ))
    }
}

fn cursor_context_snapshot(deadline: Instant, excluded: &[String], privacy_only: bool) -> Value {
    let started = Instant::now();
    if remaining_timeout(deadline, Instant::now()).is_none() {
        return Value::Null;
    }
    if !unsafe { ffi::AXIsProcessTrusted() } {
        return frontmost_app_identity()
            .filter(|(bundle, _)| !bundle.trim().is_empty())
            .map(|(bundle, app_name)| {
                let is_excluded = is_excluded_bundle(&bundle, excluded);
                json!({
                    "is_secure": false,
                    "excluded": is_excluded,
                    "app_bundle_id": bundle,
                    "app_name": app_name,
                })
            })
            .unwrap_or(Value::Null);
    }
    let Some(system) = (unsafe { ffi::Owned::from_create(ffi::AXUIElementCreateSystemWide()) })
    else {
        return Value::Null;
    };
    let Ok(focused_app) = attribute_checked(system.as_ptr(), "AXFocusedApplication", deadline)
    else {
        return Value::Null;
    };
    let focused_element = || attribute_checked(system.as_ptr(), "AXFocusedUIElement", deadline);
    let (pid, preloaded_element) = if let Some(pid) = focused_app.as_ref().and_then(element_pid) {
        (pid, None)
    } else {
        let Ok(Some(element)) = focused_element() else {
            return Value::Null;
        };
        let Some(pid) = element_pid(&element) else {
            return Value::Null;
        };
        (pid, Some(element))
    };
    let (bundle, app_name) = app_identity(pid);
    cursor_context_if_allowed(&bundle, &app_name, excluded, || {
        let focused_el = match preloaded_element {
            Some(element) => Some(element),
            None => match focused_element() {
                Ok(element) => element,
                Err(()) => return Value::Null,
            },
        };
        // Focus can move between the application and element queries.
        if focused_el
            .as_ref()
            .is_some_and(|el| element_pid(el) != Some(pid))
        {
            return Value::Null;
        }
        if privacy_only {
            let is_secure = focused_el
                .as_ref()
                .is_some_and(|el| Field::classify(el.as_ptr(), deadline).is_secure());
            return json!({
                "is_secure": is_secure,
                "excluded": false,
                "app_bundle_id": bundle,
                "app_name": app_name,
            });
        }
        let classified = focused_el
            .as_ref()
            .map(|el| Field::classify(el.as_ptr(), deadline));
        let access = match (&focused_el, &classified) {
            (Some(el), Some(field)) => field.access_on(el.as_ptr(), deadline),
            _ => FieldAccess::NonText,
        };
        if access.is_blocked() {
            return json!({
                "is_secure": true,
                "app_bundle_id": bundle,
                "app_name": app_name
            });
        }

        let (field_role, field_subrole, field_kind, single_line) =
            classify_field_metadata(classified.as_ref(), access);
        let capture = focused_el
            .as_ref()
            .map(|element| match access {
                FieldAccess::Text => cursor_capture(element.as_ptr(), deadline),
                FieldAccess::NonText => non_text_cursor_capture(element.as_ptr(), deadline),
                FieldAccess::Secure => unreachable!("blocked access already returned"),
            })
            .unwrap_or_else(|| CursorCapture::non_text(CursorText::default()));
        let fallback_app = if focused_app.is_none() {
            unsafe { ffi::Owned::from_create(ffi::AXUIElementCreateApplication(pid)) }
        } else {
            None
        };
        let app_ref = focused_app.as_ref().or(fallback_app.as_ref());
        if let Some(app_el) = app_ref {
            ensure_chromium_manual_accessibility(pid, &bundle, app_el.as_ptr());
        }
        let focused_win =
            app_ref.and_then(|app_el| attribute(app_el.as_ptr(), "AXFocusedWindow", deadline));
        let window_title = focused_win
            .as_ref()
            .and_then(|win| text_attribute(win.as_ptr(), "AXTitle", deadline))
            .unwrap_or_default();
        let capture_elapsed_ms = started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64;
        let document_path = focused_win
            .as_ref()
            .and_then(|win| url_or_text_attribute(win.as_ptr(), "AXDocument", deadline))
            .unwrap_or_default();
        let page_url = focused_el
            .as_ref()
            .map(|el| page_url_from_ancestors(el.as_ptr(), deadline))
            .unwrap_or_default();
        json!({
            "is_secure": false,
            "app_bundle_id": bundle,
            "app_name": app_name,
            "window_title": window_title,
            "document_path": document_path,
            "page_url": page_url,
            "before_cursor": capture.text.before,
            "after_cursor": capture.text.after,
            "selected_text": capture.text.selected,
            "field_role": field_role,
            "field_subrole": field_subrole,
            "field_kind": field_kind,
            "has_selection": capture.has_selection,
            "selection_length": capture.selection_length,
            "at_document_start": capture.at_document_start,
            "at_document_end": capture.at_document_end,
            "single_line": single_line,
            "range_quality": capture.range_quality,
            "capture_elapsed_ms": capture_elapsed_ms,
        })
    })
}

fn classify_field_metadata(
    field: Option<&Field>,
    access: FieldAccess,
) -> (String, String, &'static str, bool) {
    let Some(field) = field else {
        return (String::new(), String::new(), "non_text", false);
    };
    let role = field.role.as_str();
    let subrole = field.subrole.as_deref().unwrap_or("");
    let id_lower = field.identifier.to_ascii_lowercase();
    let field_kind = if role == "AXSearchField"
        || subrole.eq_ignore_ascii_case("AXSearchField")
        || id_lower.contains("search")
    {
        "search"
    } else if role == "AXTextArea" {
        "editor"
    } else if role == "AXTextField" || role == "AXComboBox" {
        "input"
    } else if role == "AXWebArea" {
        if access == FieldAccess::Text {
            "web_editor"
        } else {
            "web_readonly"
        }
    } else if access == FieldAccess::Text {
        "input"
    } else {
        "non_text"
    };
    let single_line =
        matches!(role, "AXTextField" | "AXSearchField" | "AXComboBox") || field_kind == "search";
    (role.to_owned(), subrole.to_owned(), field_kind, single_line)
}

const CONTEXT_WINDOW: usize = 300;
const SELECTED_LIMIT: usize = 200;

#[derive(Debug, Default, PartialEq, Eq)]
struct CursorText {
    before: String,
    after: String,
    selected: String,
}

#[derive(Debug, PartialEq, Eq)]
struct CursorCapture {
    text: CursorText,
    has_selection: bool,
    selection_length: usize,
    at_document_start: bool,
    at_document_end: bool,
    range_quality: &'static str,
}

impl CursorCapture {
    fn non_text(text: CursorText) -> Self {
        let selection_length = text.selected.chars().count();
        Self {
            has_selection: selection_length > 0,
            selection_length,
            at_document_start: false,
            at_document_end: false,
            range_quality: "non_text",
            text,
        }
    }
}

fn decode_selected_prefix(units: &[u16]) -> Option<String> {
    let text: String = decode_window(units).chars().take(SELECTED_LIMIT).collect();
    (!text.is_empty()).then_some(text)
}

fn selected_text_from_cf_string(ptr: ffi::Ref) -> Option<String> {
    if ptr.is_null() {
        return None;
    }
    unsafe {
        if ffi::CFGetTypeID(ptr) != ffi::CFStringGetTypeID() {
            return None;
        }
        let total = ffi::CFStringGetLength(ptr);
        if total <= 0 {
            return None;
        }
        let take = total.min((2 * SELECTED_LIMIT) as isize);
        let mut units = vec![0_u16; take as usize];
        ffi::CFStringGetCharacters(
            ptr,
            ffi::Range {
                location: 0,
                length: take,
            },
            units.as_mut_ptr(),
        );
        decode_selected_prefix(&units)
    }
}

fn selected_text_attribute(element: ffi::Ref, deadline: Instant) -> Option<String> {
    if let Some(value) = attribute(element, "AXSelectedText", deadline)
        && let Some(text) = selected_text_from_cf_string(value.as_ptr())
    {
        return Some(text);
    }
    // WebKit / Safari / Chromium / Notion / Lark fallback via AXSelectedTextMarkerRange.
    let marker_range = attribute(element, "AXSelectedTextMarkerRange", deadline)?;
    set_timeout(element, deadline).ok()?;
    let name = ns("AXStringForTextMarkerRange");
    let mut out = ptr::null();
    let error = unsafe {
        ffi::AXUIElementCopyParameterizedAttributeValue(
            element,
            objc2::rc::Retained::as_ptr(&name).cast(),
            marker_range.as_ptr(),
            &mut out,
        )
    };
    let value = unsafe { ffi::Owned::from_create(out) };
    if error != 0 || Instant::now() >= deadline {
        return None;
    }
    value.and_then(|v| selected_text_from_cf_string(v.as_ptr()))
}

fn fill_selected_text(
    mut text: CursorText,
    range: Option<ffi::Range>,
    read_selected: impl FnOnce() -> Option<String>,
) -> CursorText {
    if text.selected.is_empty()
        && range.is_none_or(|r| r.length > 0)
        && let Some(selected) = read_selected()
    {
        text.selected = selected.chars().take(SELECTED_LIMIT).collect();
    }
    text
}

fn cursor_metadata(
    element: ffi::Ref,
    deadline: Instant,
) -> Option<(Option<ffi::Range>, Option<isize>)> {
    let [range, length] = batch(
        element,
        ["AXSelectedTextRange", "AXNumberOfCharacters"],
        deadline,
    )
    .ok()?;
    Some((range_slot(range).ok()?, length_slot(length).ok()?))
}

fn read_cursor_context_capture(
    access: FieldAccess,
    read_metadata: impl FnOnce() -> Option<(Option<ffi::Range>, Option<isize>)>,
    read_window: impl FnOnce(ffi::Range, isize) -> Result<Option<CursorText>, ()>,
    read_full_value: impl FnOnce(Option<isize>) -> Option<String>,
    read_selected: impl FnOnce() -> Option<String>,
) -> Option<CursorCapture> {
    if access.is_blocked() {
        return None;
    }
    let metadata = read_metadata();
    let range = metadata.and_then(|(range, _)| range);
    let length = metadata.and_then(|(_, length)| length);
    let mut text = None;
    let mut exact = false;
    if let Some((range, length)) = range.zip(length) {
        match read_window(range, length) {
            Ok(Some(window)) => {
                text = Some(window);
                exact = access == FieldAccess::Text;
            }
            Ok(None) => {}
            Err(()) => text = Some(CursorText::default()),
        }
    }
    let text = match text {
        Some(text) => text,
        None if access == FieldAccess::Text && metadata.is_some() => read_full_value(length)
            .map(|value| {
                exact = range.is_some();
                cursor_text_from_value(&value, range)
            })
            .unwrap_or_default(),
        None => CursorText::default(),
    };
    let text = fill_selected_text(text, range, read_selected);
    let selection_length = if let Some(r) = range {
        usize::try_from(r.length).unwrap_or(0)
    } else {
        text.selected.chars().count()
    };
    let has_selection = selection_length > 0 || !text.selected.is_empty();
    let (at_document_start, at_document_end) = match (range, length) {
        (Some(r), Some(len)) if exact => (
            r.location == 0 && r.length == 0,
            r.location.saturating_add(r.length) >= len,
        ),
        _ => (
            exact && text.before.is_empty() && !has_selection,
            exact && text.after.is_empty(),
        ),
    };
    let range_quality = if access != FieldAccess::Text {
        "non_text"
    } else if exact {
        "exact"
    } else {
        "inferred"
    };
    Some(CursorCapture {
        text,
        has_selection,
        selection_length,
        at_document_start,
        at_document_end,
        range_quality,
    })
}

#[cfg(test)]
fn read_cursor_context_text(
    access: FieldAccess,
    read_metadata: impl FnOnce() -> Option<(Option<ffi::Range>, Option<isize>)>,
    read_window: impl FnOnce(ffi::Range, isize) -> Result<Option<CursorText>, ()>,
    read_full_value: impl FnOnce(Option<isize>) -> Option<String>,
    read_selected: impl FnOnce() -> Option<String>,
) -> Option<CursorText> {
    read_cursor_context_capture(
        access,
        read_metadata,
        read_window,
        read_full_value,
        read_selected,
    )
    .map(|capture| capture.text)
}

fn cursor_capture(element: ffi::Ref, deadline: Instant) -> CursorCapture {
    read_cursor_context_capture(
        FieldAccess::Text,
        || cursor_metadata(element, deadline),
        |range, length| cursor_window(element, range, length, deadline),
        |length| full_value(element, length, 32_000, deadline),
        || selected_text_attribute(element, deadline),
    )
    .unwrap_or_else(|| CursorCapture::non_text(CursorText::default()))
}

fn non_text_cursor_capture(element: ffi::Ref, deadline: Instant) -> CursorCapture {
    read_cursor_context_capture(
        FieldAccess::NonText,
        || cursor_metadata(element, deadline),
        |range, length| cursor_window(element, range, length, deadline),
        |_| unreachable!("non-text cursor context never reads AXValue"),
        || selected_text_attribute(element, deadline),
    )
    .unwrap_or_else(|| CursorCapture::non_text(CursorText::default()))
}

fn cursor_text_from_value(value: &str, range: Option<ffi::Range>) -> CursorText {
    let (start, end) = if let Some(range) = range {
        let Some((start, len)) = utf16_range(value, range.location, range.length) else {
            return CursorText::default();
        };
        (
            value
                .char_indices()
                .nth(start)
                .map_or(value.len(), |(i, _)| i),
            value
                .char_indices()
                .nth(start + len)
                .map_or(value.len(), |(i, _)| i),
        )
    } else {
        (value.len(), value.len())
    };
    let before = &value[..start];
    let left = before
        .char_indices()
        .rev()
        .nth(CONTEXT_WINDOW - 1)
        .map_or(0, |(i, _)| i);
    CursorText {
        before: before[left..].into(),
        after: value[end..].chars().take(CONTEXT_WINDOW).collect(),
        selected: value[start..end].chars().take(SELECTED_LIMIT).collect(),
    }
}

fn cursor_window(
    element: ffi::Ref,
    range: ffi::Range,
    length: isize,
    deadline: Instant,
) -> Result<Option<CursorText>, ()> {
    let start = range.location;
    let end = start
        .checked_add(range.length)
        .filter(|&end| start >= 0 && start <= end && end <= length)
        .ok_or(())?;
    let left = (start - CONTEXT_WINDOW as isize).max(0);
    let right = end.saturating_add(CONTEXT_WINDOW as isize).min(length);
    // 400 UTF-16 units can contain 200 supplementary-plane characters.
    let selection_prefix = start.saturating_add((2 * SELECTED_LIMIT) as isize).min(end);
    let split = selection_prefix < end;
    let first_end = if split { selection_prefix } else { right };
    let Some(first) = string_for_range(element, left, first_end, deadline)? else {
        return Ok(None);
    };
    let start = (start - left) as usize;
    let selection_end = (selection_prefix - left) as usize;
    if !utf16_boundary(&first, start) || (!split && !utf16_boundary(&first, selection_end)) {
        return Err(());
    }
    let after = if split {
        let Some(after) = string_for_range(element, end, right, deadline)? else {
            return Ok(None);
        };
        decode_window(&after)
    } else {
        decode_window(&first[selection_end..])
    };
    Ok(Some(CursorText {
        before: decode_window(&first[..start]),
        selected: decode_window(&first[start..selection_end])
            .chars()
            .take(SELECTED_LIMIT)
            .collect(),
        after,
    }))
}

fn utf16_boundary(units: &[u16], index: usize) -> bool {
    index == 0 || index == units.len() || !(0xDC00..=0xDFFF).contains(&units[index])
}

fn decode_window(mut units: &[u16]) -> String {
    // The outer edges of a bounded AX range can bisect a surrogate pair.
    if units
        .first()
        .is_some_and(|unit| (0xDC00..=0xDFFF).contains(unit))
    {
        units = &units[1..];
    }
    if units
        .last()
        .is_some_and(|unit| (0xD800..=0xDBFF).contains(unit))
    {
        units = &units[..units.len() - 1];
    }
    String::from_utf16_lossy(units)
}

fn string_for_range(
    element: ffi::Ref,
    start: isize,
    end: isize,
    deadline: Instant,
) -> Result<Option<Vec<u16>>, ()> {
    if start == end {
        return Ok(Some(Vec::new()));
    }
    let range = ffi::Range {
        location: start,
        length: end - start,
    };
    let parameter = unsafe {
        ffi::Owned::from_create(ffi::AXValueCreate(
            AX_VALUE_RANGE,
            (&range as *const ffi::Range).cast(),
        ))
    }
    .ok_or(())?;
    let name = ns("AXStringForRange");
    set_timeout(element, deadline)?;
    let mut out = ptr::null();
    let error = unsafe {
        ffi::AXUIElementCopyParameterizedAttributeValue(
            element,
            objc2::rc::Retained::as_ptr(&name).cast(),
            parameter.as_ptr(),
            &mut out,
        )
    };
    let value = unsafe { ffi::Owned::from_create(out) };
    if Instant::now() >= deadline {
        return Err(());
    }
    match error {
        0 => {
            let Some(value) = value else {
                return Ok(None);
            };
            let value = value.as_ptr();
            unsafe {
                if ffi::CFGetTypeID(value) != ffi::CFStringGetTypeID()
                    || ffi::CFStringGetLength(value) != range.length
                {
                    // Length mismatch (e.g. virtualized buffer, CRLF normalization, or IME preedit)
                    // should allow falling back to bounded AXValue rather than aborting empty.
                    return Ok(None);
                }
                let mut units = vec![0; range.length as usize];
                ffi::CFStringGetCharacters(
                    value,
                    ffi::Range {
                        location: 0,
                        length: range.length,
                    },
                    units.as_mut_ptr(),
                );
                Ok(Some(units))
            }
        }
        AX_ERROR_PARAMETERIZED_ATTRIBUTE_UNSUPPORTED
        | AX_ERROR_ATTRIBUTE_UNSUPPORTED
        | AX_ERROR_NO_VALUE => Ok(None),
        _ => Err(()),
    }
}

pub fn utf16_range(text: &str, start: isize, length: isize) -> Option<(usize, usize)> {
    let start = usize::try_from(start).ok()?;
    let end = start.checked_add(usize::try_from(length).ok()?)?;
    let mut units = 0;
    let mut chars = 0;
    let mut first = None;
    let mut last = None;
    for character in text.chars() {
        if units == start {
            first = Some(chars);
        }
        if units == end {
            last = Some(chars);
        }
        units += character.len_utf16();
        chars += 1;
    }
    if units == start {
        first = Some(chars);
    }
    if units == end {
        last = Some(chars);
    }
    Some((first?, last?.checked_sub(first?)?))
}

const AX_LEASE_CAPACITY: usize = 32;
const AX_SNAPSHOT_LEASE: Duration = Duration::from_secs(2);
const AX_OBSERVATION_LEASE: Duration = Duration::from_secs(30);

struct Lease<T> {
    id: String,
    value: T,
    expires: Instant,
}

struct Leases<T>(VecDeque<Lease<T>>);
impl<T> Leases<T> {
    fn insert(&mut self, id: String, value: T, expires: Instant) {
        self.take(&id);
        if self.0.len() == AX_LEASE_CAPACITY {
            self.0.pop_front();
        }
        self.0.push_back(Lease { id, value, expires });
    }

    fn take(&mut self, id: &str) -> Option<T> {
        let index = self.0.iter().position(|lease| lease.id == id)?;
        self.0.remove(index).map(|lease| lease.value)
    }

    fn get(&self, id: &str) -> Option<&T> {
        self.0
            .iter()
            .find(|lease| lease.id == id)
            .map(|lease| &lease.value)
    }

    fn expire(&mut self, now: Instant) {
        self.0.retain(|lease| lease.expires > now);
    }
}

// No observation id is an empty string. It identifies the unclaimed snapshot
// inside the same capacity budget as the retained observations.
const PENDING_SNAPSHOT: &str = "";

enum LeasedTarget {
    Snapshot(Snapshot),
    IdentityOnly(AxIdentity),
}

enum Command {
    Capture(Value, Instant, Option<AxIdentity>),
    CaptureContext(Value, Instant),
    Retain(String, Value),
    RetainIdentity(String, AxIdentity),
    Poll(String, Option<u64>),
    End(String),
    Invalidate,
}

pub struct AccessibilityWorker {
    sender: Option<SyncSender<(u64, Command)>>,
    closed: Arc<AtomicBool>,
    lease_epoch: Arc<AtomicU64>,
    excluded_bundles: Arc<Mutex<Vec<String>>>,
    worker: Option<JoinHandle<()>>,
    exited: mpsc::Receiver<()>,
}

impl AccessibilityWorker {
    pub fn new(commands: CommandSink) -> Result<Self> {
        let (sender, receiver) = mpsc::sync_channel::<(u64, Command)>(16);
        let closed = Arc::new(AtomicBool::new(false));
        let stopping = closed.clone();
        let lease_epoch = Arc::new(AtomicU64::new(0));
        let worker_epoch = lease_epoch.clone();
        let excluded_bundles = Arc::new(Mutex::new(Vec::new()));
        let worker_excluded = excluded_bundles.clone();
        let (exit, exited) = mpsc::channel();
        let worker = thread::Builder::new()
            .name("vocal-more-accessibility".into())
            .spawn(move || {
                let _exit = exit;
                let mut leases = Leases(VecDeque::new());
                let mut epoch = 0;
                while !stopping.load(Ordering::Acquire) {
                    let current = worker_epoch.load(Ordering::Acquire);
                    if epoch != current {
                        leases.0.clear();
                        epoch = current;
                    }
                    let now = Instant::now();
                    leases.expire(now);
                    let command = match leases.0.iter().map(|lease| lease.expires).min() {
                        Some(at) => receiver.recv_timeout(at.saturating_duration_since(now)),
                        None => receiver
                            .recv()
                            .map_err(|_| mpsc::RecvTimeoutError::Disconnected),
                    };
                    match command {
                        Ok((submitted, command))
                            if submitted == epoch
                                && worker_epoch.load(Ordering::Acquire) == epoch
                                && !stopping.load(Ordering::Acquire) =>
                        {
                            autoreleasepool(|_| {
                                let excluded = worker_excluded.lock().unwrap().clone();
                                handle_ax_command(
                                    &commands,
                                    &mut leases,
                                    command,
                                    &excluded,
                                    || {
                                        worker_epoch.load(Ordering::Acquire) == epoch
                                            && !stopping.load(Ordering::Acquire)
                                    },
                                )
                            });
                        }
                        Err(mpsc::RecvTimeoutError::Disconnected) => break,
                        _ => {}
                    }
                }
            })
            .context("could not start the accessibility worker")?;
        Ok(Self {
            sender: Some(sender),
            closed,
            lease_epoch,
            excluded_bundles,
            worker: Some(worker),
            exited,
        })
    }

    pub fn set_excluded_bundle_ids(&self, ids: Vec<String>) {
        *self.excluded_bundles.lock().unwrap() = ids;
    }

    fn submit(&self, command: Command) -> Result<()> {
        if self.closed.load(Ordering::Acquire) {
            bail!("平台读取服务已关闭");
        }
        let epoch = self.lease_epoch.load(Ordering::Acquire);
        self.sender
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("平台读取服务已关闭"))?
            .try_send((epoch, command))
            .map_err(|_| anyhow::anyhow!("系统操作繁忙，请稍后再试"))
    }

    pub fn capture(&self, id: Value, expected: Option<AxIdentity>) -> Result<()> {
        self.submit(Command::Capture(
            id,
            Instant::now() + AX_CAPTURE_BUDGET,
            expected,
        ))
    }

    pub fn capture_context(&self, id: Value) -> Result<()> {
        self.submit(Command::CaptureContext(
            id,
            Instant::now() + AX_CONTEXT_BUDGET,
        ))
    }

    pub fn retain(&self, id: &str, snapshot: &Value) -> Result<()> {
        self.submit(Command::Retain(id.into(), snapshot.clone()))
    }

    pub fn retain_identity(&self, id: &str, identity: AxIdentity) -> Result<()> {
        self.submit(Command::RetainIdentity(id.into(), identity))
    }

    pub fn observe(&self, id: &str, poll_seq: Option<u64>) -> Result<()> {
        self.submit(Command::Poll(id.into(), poll_seq))
    }

    pub fn end(&self, id: &str) -> Result<()> {
        self.submit(Command::End(id.into())).or_else(|_| {
            // A saturated work queue must not keep an ended handle alive.
            self.invalidate();
            Ok(())
        })
    }

    pub fn invalidate(&self) {
        self.lease_epoch.fetch_add(1, Ordering::AcqRel);
        // A full queue already guarantees a wake, and old commands carry the
        // revoked epoch. In-flight IPC is discarded at its bounded return.
        let _ = self.submit(Command::Invalidate);
    }
}

fn handle_ax_command(
    commands: &CommandSink,
    leases: &mut Leases<LeasedTarget>,
    command: Command,
    excluded: &[String],
    current_epoch: impl Fn() -> bool,
) {
    match command {
        Command::Capture(request_id, deadline, expected) => {
            let _span = vocal_more_core::diagnostics::Span::new(
                vocal_more_core::diagnostics::Stage::AxCapture,
            );
            leases.take(PENDING_SNAPSHOT);
            let captured = focused(deadline, expected.as_ref(), excluded);
            if current_epoch() {
                let value = captured
                    .as_ref()
                    .map(|s| s.value.clone())
                    .unwrap_or(Value::Null);
                if let Some(captured) = captured {
                    leases.insert(
                        PENDING_SNAPSHOT.into(),
                        LeasedTarget::Snapshot(captured),
                        Instant::now() + AX_SNAPSHOT_LEASE,
                    );
                }
                commands.request("platform_event", json!({"method":"platform_focused_snapshot","params":{"request_id":request_id,"snapshot":value}}));
            }
        }
        Command::CaptureContext(request_id, deadline) => {
            let privacy_only = request_id["privacy_only"] == true;
            let value = cursor_context_snapshot(deadline, excluded, privacy_only);
            if current_epoch() {
                commands.request("platform_event", json!({"method":"platform_cursor_context","params":{"request_id":request_id,"snapshot":value}}));
            }
        }
        Command::Retain(id, value) => {
            if let Some(LeasedTarget::Snapshot(snapshot)) = leases.take(PENDING_SNAPSHOT)
                && snapshot.value == value
            {
                leases.insert(
                    id,
                    LeasedTarget::Snapshot(snapshot),
                    Instant::now() + AX_OBSERVATION_LEASE,
                );
            }
        }
        Command::RetainIdentity(id, identity) => {
            leases.insert(
                id,
                LeasedTarget::IdentityOnly(identity),
                Instant::now() + AX_OBSERVATION_LEASE,
            );
        }
        Command::Poll(id, poll_seq) => {
            let deadline = Instant::now() + AX_CAPTURE_BUDGET;
            let (focused_val, retained_val, focused_matches_target) = match leases.get(&id) {
                Some(LeasedTarget::IdentityOnly(expected)) => {
                    let expected = expected.clone();
                    let current = focused(deadline, None, excluded);
                    let matched = current.as_ref().is_some_and(|now| {
                        same_element(&now.element, &expected.0) && now.value["is_secure"] != true
                    });
                    if matched {
                        let current = current.unwrap();
                        let value = current.value.clone();
                        leases.insert(
                            id.clone(),
                            LeasedTarget::Snapshot(current),
                            Instant::now() + AX_OBSERVATION_LEASE,
                        );
                        (Some(value), None, true)
                    } else {
                        leases.take(&id);
                        (current.map(|s| s.value), None, false)
                    }
                }
                Some(LeasedTarget::Snapshot(original)) => {
                    let current = focused(deadline, None, excluded);
                    let same = current
                        .as_ref()
                        .is_some_and(|now| same_element(&now.element, &original.element));
                    let final_read = if same {
                        None
                    } else {
                        snapshot(
                            original.element.clone(),
                            Some(&original.value),
                            deadline,
                            excluded,
                        )
                    };
                    (current.map(|s| s.value), final_read.map(|s| s.value), same)
                }
                None => (None, None, false),
            };
            if current_epoch() {
                commands.request(
                    "poll_observation",
                    json!({
                        "observation_id": id,
                        "poll_seq": poll_seq,
                        "focused": focused_val,
                        "retained": retained_val,
                        "focused_matches_target": focused_matches_target,
                    }),
                );
            }
        }
        Command::End(id) => {
            leases.take(&id);
        }
        Command::Invalidate => {}
    }
}

pub(super) fn same_element(a: &ffi::Owned, b: &ffi::Owned) -> bool {
    unsafe { ffi::CFEqual(a.as_ptr(), b.as_ptr()) }
}

impl Drop for AccessibilityWorker {
    fn drop(&mut self) {
        self.closed.store(true, Ordering::Release);
        self.sender.take();
        if let Some(worker) = self.worker.take()
            && self.exited.recv_timeout(Duration::from_millis(250))
                != Err(mpsc::RecvTimeoutError::Timeout)
        {
            let _ = worker.join();
        }
        // A stalled AX client keeps the worker's retained elements alive.
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn excluded_bundle_comparison_is_trimmed_and_case_insensitive() {
        let excluded = [" com.example.private ".into(), " ".into()];
        assert!(is_excluded_bundle(" com.example.private", &excluded));
        assert!(is_excluded_bundle("com.example.Private", &excluded));
        assert!(is_excluded_bundle(
            "Com.1Password.1Password",
            &["com.1password.1password".into()]
        ));
        assert!(is_excluded_bundle(
            "com.1password.1password",
            &["Com.1Password.1Password".into()]
        ));
        assert!(!is_excluded_bundle("com.example.private.helper", &excluded));
        assert!(!is_excluded_bundle(" ", &excluded));
    }

    #[test]
    fn excluded_cursor_context_skips_ax_text_and_window_title() {
        let bundle = "Com.1Password.1Password";
        let result = cursor_context_if_allowed(
            bundle,
            "1Password",
            &["com.1password.1password".into()],
            || panic!("excluded cursor context reached its AX read"),
        );
        assert_eq!(
            result,
            json!({"is_secure": false, "excluded": true, "app_bundle_id": bundle, "app_name": "1Password"})
        );
        assert_eq!(
            cursor_context_if_allowed(bundle, "1Password", &[], || json!("allowed")),
            json!("allowed")
        );
    }

    #[test]
    fn excluded_observation_skips_ax_value_and_selection() {
        let bundle = "com.example.private";
        assert_eq!(
            observation_if_allowed::<()>(bundle, &[bundle.into()], || {
                panic!("excluded observation reached its AX read")
            }),
            None
        );
        assert_eq!(observation_if_allowed(bundle, &[], || Some(42)), Some(42));
    }

    fn ax_error(error: i32) -> ffi::Owned {
        unsafe {
            ffi::Owned::from_create(ffi::AXValueCreate(
                AX_VALUE_ERROR,
                (&error as *const i32).cast(),
            ))
        }
        .unwrap()
    }

    fn text_slot(text: &str) -> Attribute {
        let text = ns(text);
        unsafe { ffi::Owned::retain(objc2::rc::Retained::as_ptr(&text).cast()) }
            .ok_or(SlotError::Invalid)
    }

    #[test]
    fn batch_distinguishes_empty_success_unsupported_no_value_ipc_error_and_placeholder() {
        let empty = ns("");
        let unsupported = ax_error(AX_ERROR_ATTRIBUTE_UNSUPPORTED);
        let no_value = ax_error(AX_ERROR_NO_VALUE);
        let cannot_complete = ax_error(-25204);
        let null: objc2::rc::Retained<AnyObject> = unsafe { msg_send![class(c"NSNull"), null] };
        let slots = [
            objc2::rc::Retained::as_ptr(&empty).cast(),
            unsupported.as_ptr(),
            no_value.as_ptr(),
            cannot_complete.as_ptr(),
            objc2::rc::Retained::as_ptr(&null).cast(),
        ];
        let values = unsafe {
            ffi::Owned::from_create(ffi::CFArrayCreate(
                ptr::null(),
                slots.as_ptr(),
                slots.len() as isize,
                ptr::null(),
            ))
        }
        .unwrap();
        let [empty, unsupported, no_value, failed, null] = decode_batch(values.as_ptr()).unwrap();
        assert_eq!(string_slot(empty), Ok(String::new()));
        assert!(matches!(unsupported, Err(SlotError::Unsupported)));
        assert!(matches!(no_value, Err(SlotError::NoValue)));
        assert!(matches!(failed, Err(SlotError::Ax(-25204))));
        assert!(matches!(null, Err(SlotError::Null)));
    }

    #[test]
    fn explicit_secure_controls_block_reads_and_paste_while_unreadable_controls_fail_open() {
        let check_blocked = |role, subrole, editable| {
            let field = Field::from_batch(
                |names| {
                    assert_eq!(names, ["AXRole", "AXSubrole", "AXIdentifier"]);
                    Ok([text_slot(role), subrole, Err(SlotError::Unsupported)])
                },
                || Err(SlotError::Null),
            );
            let access = field.access(|| editable);
            assert_eq!(access, FieldAccess::Secure);
            assert!(access.is_blocked());
            assert!(matches!(
                access.bind(Foreground::cg(10, 1), ()),
                TargetBinding::Blocked("The focused control is a password or secure field")
            ));
            assert_eq!(
                access.read_text(|| panic!("unexpected AXValue read")),
                None::<()>
            );
        };
        for role in ["AXSecureTextField", "AXPasswordField"] {
            check_blocked(role, Err(SlotError::Unsupported), Ok(true));
        }
        for role in ["AXTextField", "AXTextArea", "AXWebArea", "AXGroup"] {
            for subrole in [text_slot("AXSecureTextField"), text_slot("AXPasswordField")] {
                check_blocked(role, subrole, Ok(true));
            }
        }
        // Unreadable/missing roles or subroles fail open to allow paste in terminals,
        // Electron apps, and custom canvases without blocking normal dictation.
        for role in ["", " "] {
            let field = Field::from_batch(
                |_| {
                    Ok([
                        text_slot(role),
                        Err(SlotError::Unsupported),
                        Err(SlotError::Unsupported),
                    ])
                },
                || Err(SlotError::Null),
            );
            let access = field.access(|| Ok(true));
            assert_eq!(access, FieldAccess::NonText);
            assert!(!access.is_blocked());
            assert!(matches!(
                access.bind(Foreground::cg(10, 1), ()),
                TargetBinding::PidAndWindow(_)
            ));
        }
        for role in ["AXTextField", "AXTextArea"] {
            for subrole in [
                Err(SlotError::Ax(-25204)),
                Err(SlotError::Null),
                Err(SlotError::Invalid),
            ] {
                let field = Field::from_batch(
                    |_| Ok([text_slot(role), subrole, Err(SlotError::Unsupported)]),
                    || Err(SlotError::Null),
                );
                let access = field.access(|| Ok(true));
                assert_eq!(access, FieldAccess::Text);
                assert!(!access.is_blocked());
            }
        }
        let non_editable_web = Field::from_batch(
            |_| {
                Ok([
                    text_slot("AXWebArea"),
                    Err(SlotError::NoValue),
                    Err(SlotError::Unsupported),
                ])
            },
            || Err(SlotError::Null),
        );
        assert_eq!(non_editable_web.access(|| Err(())), FieldAccess::NonText);
    }

    #[test]
    fn normal_text_roles_allow_empty_or_absent_subroles() {
        for role in [
            "AXTextField",
            "AXTextArea",
            "AXComboBox",
            "AXSearchField",
            "AXWebArea",
        ] {
            for subrole in [
                Err(SlotError::NoValue),
                Err(SlotError::Unsupported),
                text_slot(""),
                text_slot("AXStandardText"),
            ] {
                let field = Field::from_batch(
                    |_| Ok([text_slot(role), subrole, Err(SlotError::Unsupported)]),
                    || panic!("only a null subrole should be re-read"),
                );
                let access = field.access(|| {
                    assert_eq!(role, "AXWebArea");
                    Ok(true)
                });
                assert_eq!(access, FieldAccess::Text, "{role}: {:?}", field.subrole);
                assert!(matches!(
                    access.bind(Foreground::cg(10, 1), 7),
                    TargetBinding::AxTextElement { element_ref: 7, .. }
                ));
            }
        }
    }

    #[test]
    fn null_subrole_is_resolved_by_one_single_attribute_read() {
        let editor = Field::from_batch(
            |_| {
                Ok([
                    text_slot("AXTextArea"),
                    Err(SlotError::Null),
                    Err(SlotError::Unsupported),
                ])
            },
            || Err(SlotError::NoValue),
        );
        assert_eq!(editor.subrole, Err(SlotError::NoValue));
        assert_eq!(editor.access(|| unreachable!()), FieldAccess::Text);
    }

    #[test]
    fn non_text_controls_keep_window_only_binding() {
        for role in ["AXGroup", "AXWebArea"] {
            let non_text = Field {
                role: role.into(),
                subrole: Err(SlotError::Unsupported),
                identifier: String::new(),
            };
            assert!(matches!(
                non_text
                    .access(|| Ok(false))
                    .bind(Foreground::cg(10, 1), ()),
                TargetBinding::PidAndWindow(_)
            ));
            assert_eq!(
                non_text
                    .access(|| Ok(false))
                    .read_text(|| panic!("unexpected AXValue read")),
                None::<()>
            );
        }
    }

    #[test]
    fn length_metadata_prevents_unknown_or_oversized_ax_value_reads() {
        for units in [None, Some(8001), Some(-1)] {
            assert_eq!(
                bounded_read(units, 8000, || panic!("unexpected AXValue read")),
                None::<()>
            );
        }
        assert_eq!(
            bounded_read(Some(8000), 8000, || Some("bounded")),
            Some("bounded")
        );
    }

    #[test]
    fn timeout_error_prevents_ax_requests() {
        let deadline = Instant::now() + AX_CAPTURE_BUDGET;
        let failed = check_timeout(deadline, |_| -25202).map(|()| panic!("unexpected AX read"));
        assert_eq!(failed, Err(()));
        assert_eq!(check_timeout(deadline, |_| 0), Ok(()));
    }

    #[test]
    fn retaining_handles_evicts_at_capacity_and_releases_on_end_expiry_and_invalidation() {
        struct Retained<'a>(&'a std::cell::Cell<usize>);
        impl Drop for Retained<'_> {
            fn drop(&mut self) {
                self.0.set(self.0.get() + 1);
            }
        }
        let now = Instant::now();
        let drops = std::cell::Cell::new(0);
        let mut leases = Leases(VecDeque::new());
        for n in 0..=AX_LEASE_CAPACITY {
            leases.insert(n.to_string(), Retained(&drops), now + AX_SNAPSHOT_LEASE);
        }
        assert_eq!(drops.get(), 1);
        assert!(leases.get("0").is_none());
        drop(leases.take("1"));
        assert_eq!(drops.get(), 2);
        leases.expire(now + AX_SNAPSHOT_LEASE);
        assert!(leases.0.is_empty());
        assert_eq!(drops.get(), AX_LEASE_CAPACITY + 1);
        for _ in 0..2 {
            // cancel and resync share the same invalidation.
            leases.insert(
                PENDING_SNAPSHOT.into(),
                Retained(&drops),
                now + AX_SNAPSHOT_LEASE,
            );
            leases.0.clear();
            assert!(leases.get(PENDING_SNAPSHOT).is_none());
        }
        assert_eq!(drops.get(), AX_LEASE_CAPACITY + 3);
    }

    #[test]
    fn cursor_fallback_slices_unicode_on_utf8_boundaries() {
        let text = cursor_text_from_value(
            "前a🦀中b后",
            Some(ffi::Range {
                location: 2,
                length: 2,
            }),
        );
        assert_eq!(text.before, "前a");
        assert_eq!(text.selected, "🦀");
        assert_eq!(text.after, "中b后");
        assert_eq!(decode_window(&[0xdd80, 0x0061, 0xd83e]), "a");
    }

    #[test]
    fn queued_capture_uses_one_total_deadline_and_bounded_ipc() {
        let now = Instant::now();
        let deadline = now + AX_CAPTURE_BUDGET;
        assert_eq!(remaining_timeout(deadline, now), Some(0.08));
        assert_eq!(
            remaining_timeout(deadline, now + Duration::from_millis(140)),
            Some(0.01)
        );
        assert_eq!(remaining_timeout(deadline, deadline), None);
        assert_eq!(
            remaining_timeout(deadline, deadline + Duration::from_millis(1)),
            None
        );
    }
    #[test]
    fn ax_utf16_offsets_keep_scalar_indices_and_reject_split_surrogate() {
        assert_eq!(utf16_range("a🦀中b", 1, 2), Some((1, 1)));
        assert_eq!(utf16_range("a🦀中b", 3, 1), Some((2, 1)));
        assert_eq!(utf16_range("a🦀中b", 2, 1), None);
        assert_eq!(utf16_range("a🦀中b", 0, 9), None);
        assert_eq!(utf16_range("", 0, 0), Some((0, 0)));
    }

    #[test]
    fn selected_text_fallback_reads_only_when_missing_and_truncates_safely() {
        // Missing selection on range == None fills selected.
        let filled = fill_selected_text(CursorText::default(), None, || Some("chosen".into()));
        assert_eq!(filled.selected, "chosen");

        // Missing selection on range.length > 0 fills selected.
        let filled = fill_selected_text(
            CursorText::default(),
            Some(ffi::Range {
                location: 10,
                length: 6,
            }),
            || Some("chosen".into()),
        );
        assert_eq!(filled.selected, "chosen");

        // Caret with range.length == 0 skips extra AXSelectedText read.
        let skipped = fill_selected_text(
            CursorText::default(),
            Some(ffi::Range {
                location: 10,
                length: 0,
            }),
            || panic!("unexpected AXSelectedText read for empty selection"),
        );
        assert!(skipped.selected.is_empty());

        // Already-captured selected text is never overwritten.
        let preserved = fill_selected_text(
            CursorText {
                before: "pre".into(),
                after: "post".into(),
                selected: "existing".into(),
            },
            Some(ffi::Range {
                location: 3,
                length: 8,
            }),
            || panic!("unexpected AXSelectedText read when selected already present"),
        );
        assert_eq!(preserved.selected, "existing");

        // Bounded CFString prefix read truncates huge selections and respects surrogate pairs.
        let empty = ns("");
        assert_eq!(
            selected_text_from_cf_string(objc2::rc::Retained::as_ptr(&empty).cast()),
            None
        );
        let null: objc2::rc::Retained<AnyObject> = unsafe { msg_send![class(c"NSNull"), null] };
        assert_eq!(
            selected_text_from_cf_string(objc2::rc::Retained::as_ptr(&null).cast()),
            None
        );

        let huge_ascii = ns(&"a".repeat(100_000));
        assert_eq!(
            selected_text_from_cf_string(objc2::rc::Retained::as_ptr(&huge_ascii).cast()),
            Some("a".repeat(SELECTED_LIMIT))
        );

        let huge_emoji = ns(&"🦀".repeat(250));
        assert_eq!(
            selected_text_from_cf_string(objc2::rc::Retained::as_ptr(&huge_emoji).cast()),
            Some("🦀".repeat(SELECTED_LIMIT))
        );

        // 1 ASCII + 250 emoji => 400th UTF-16 unit bisects the 200th emoji surrogate pair.
        let split_surrogate = ns(&format!("x{}", "🦀".repeat(250)));
        let decoded =
            selected_text_from_cf_string(objc2::rc::Retained::as_ptr(&split_surrogate).cast())
                .unwrap();
        assert_eq!(decoded, format!("x{}", "🦀".repeat(SELECTED_LIMIT - 1)));
        assert!(!decoded.contains('\u{FFFD}'));
    }

    #[test]
    fn non_text_cursor_context_uses_bounded_window_and_selected_fallback_without_ax_value_while_secure_stays_blocked()
     {
        // Secure fields never execute any metadata, window, AXValue, or AXSelectedText reads.
        let secure = read_cursor_context_text(
            FieldAccess::Secure,
            || panic!("secure field must not read metadata"),
            |_, _| panic!("secure field must not read cursor window"),
            |_| panic!("secure field must not read AXValue"),
            || panic!("secure field must not read AXSelectedText"),
        );
        assert_eq!(secure, None);

        // NonText contenteditable (e.g. Electron AXGroup/AXWebArea) uses bounded cursor_window
        // and never touches AXValue.
        let contenteditable = read_cursor_context_text(
            FieldAccess::NonText,
            || {
                Some((
                    Some(ffi::Range {
                        location: 5,
                        length: 4,
                    }),
                    Some(20),
                ))
            },
            |_, _| {
                Ok(Some(CursorText {
                    before: "hello".into(),
                    selected: "text".into(),
                    after: "world".into(),
                }))
            },
            |_| panic!("NonText must never read AXValue"),
            || panic!("AXSelectedText not needed when window captured selection"),
        );
        assert_eq!(
            contenteditable,
            Some(CursorText {
                before: "hello".into(),
                selected: "text".into(),
                after: "world".into(),
            })
        );

        // NonText read-only browser / PDF / terminal falls back to AXSelectedText without AXValue.
        let readonly_selection = read_cursor_context_text(
            FieldAccess::NonText,
            || Some((None, None)),
            |_, _| panic!("window should not run without range/length"),
            |_| panic!("NonText must never read AXValue"),
            || Some("selected from pdf".into()),
        );
        assert_eq!(
            readonly_selection,
            Some(CursorText {
                before: String::new(),
                after: String::new(),
                selected: "selected from pdf".into(),
            })
        );

        // NonText with range.length == 0 and unsupported window skips both AXValue and AXSelectedText.
        let non_text_caret = read_cursor_context_text(
            FieldAccess::NonText,
            || {
                Some((
                    Some(ffi::Range {
                        location: 3,
                        length: 0,
                    }),
                    Some(10),
                ))
            },
            |_, _| Ok(None),
            |_| panic!("NonText must never read AXValue"),
            || panic!("empty selection must skip AXSelectedText"),
        );
        assert_eq!(non_text_caret, Some(CursorText::default()));

        // Text field >32k chars (window unsupported + full_value skipped) still gets AXSelectedText
        // when selection length > 0.
        let large_file_selection = read_cursor_context_text(
            FieldAccess::Text,
            || {
                Some((
                    Some(ffi::Range {
                        location: 40_000,
                        length: 12,
                    }),
                    Some(50_000),
                ))
            },
            |_, _| Ok(None),
            |units| {
                bounded_read(units, 32_000, || {
                    panic!("oversized file must not read AXValue")
                })
            },
            || Some("large selection".into()),
        );
        assert_eq!(
            large_file_selection,
            Some(CursorText {
                before: String::new(),
                after: String::new(),
                selected: "large selection".into(),
            })
        );
    }

    #[test]
    fn own_sandbox_fast_path_requires_trust_own_pid_and_focused_flag() {
        let self_pid = 4242;
        assert!(should_fast_path_own_sandbox(self_pid, self_pid, true, true));
        assert!(!should_fast_path_own_sandbox(
            self_pid, self_pid, false, true
        ));
        assert!(!should_fast_path_own_sandbox(
            self_pid, self_pid, true, false
        ));
        assert!(!should_fast_path_own_sandbox(9999, self_pid, true, true));
        assert!(!should_fast_path_own_sandbox(0, 0, true, true));
    }
}
