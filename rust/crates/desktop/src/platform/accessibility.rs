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
    collections::{HashMap, HashSet, VecDeque},
    path::{Path, PathBuf},
    ptr,
    sync::{
        Arc, Mutex, OnceLock,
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
const AX_VISIBLE_UI_BUDGET: Duration = Duration::from_millis(220);
const AX_ELECTRON_WAKE_WAIT_STEPS: usize = 6;
const AX_ELECTRON_WAKE_STEP: Duration = Duration::from_millis(20);
const MAX_VISIBLE_UI_NODES: usize = 220;
const MAX_VISIBLE_UI_DEPTH: usize = 18;
const MAX_VISIBLE_UI_ABS_DEPTH: usize = 36;
const MAX_VISIBLE_UI_TEXT_CHARS: usize = 2400;
const MAX_NODE_AX_VALUE_UNITS: isize = 4000;
const MAX_NODE_VISIBLE_RANGE_UNITS: isize = 2000;
const MAX_CURSOR_VISIBLE_RANGE_UNITS: isize = 1200;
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

fn is_known_electron_bundle_id(bundle: &str) -> bool {
    let lower = bundle.trim().to_ascii_lowercase();
    const KNOWN_PREFIXES: [&str; 10] = [
        "com.todesktop.",
        "com.microsoft.vscode",
        "com.electron.",
        "com.t3tools.t3code",
        "dev.t3tools.t3code",
        "com.anthropic.claudefordesktop",
        "md.obsidian",
        "com.tinyspeck.slackmacgap",
        "com.hnc.discord",
        "notion.id",
    ];
    KNOWN_PREFIXES
        .iter()
        .any(|prefix| lower.starts_with(prefix))
}

fn plist_indicates_electron(plist_path: &Path) -> bool {
    let Some(path_str) = plist_path.to_str() else {
        return false;
    };
    if !plist_path.is_file() {
        return false;
    }
    autoreleasepool(|_| unsafe {
        let ns_path = ns(path_str);
        let dict: Option<objc2::rc::Retained<AnyObject>> =
            msg_send![class(c"NSDictionary"), dictionaryWithContentsOfFile: &*ns_path];
        let Some(dict) = dict else {
            return false;
        };
        let principal_key = ns("NSPrincipalClass");
        let principal: Option<objc2::rc::Retained<AnyObject>> =
            msg_send![&*dict, objectForKey: &*principal_key];
        if let Some(principal) = principal
            && ffi::cf_string(objc2::rc::Retained::as_ptr(&principal).cast())
                .is_some_and(|value| value == "AtomApplication")
        {
            return true;
        }
        let asar_key = ns("ElectronAsarIntegrity");
        let asar: Option<objc2::rc::Retained<AnyObject>> =
            msg_send![&*dict, objectForKey: &*asar_key];
        asar.is_some()
    })
}

fn is_electron_or_cef_bundle_path(bundle_path: &Path) -> bool {
    let contents = bundle_path.join("Contents");
    let frameworks = contents.join("Frameworks");
    frameworks.join("Electron Framework.framework").exists()
        || frameworks
            .join("Chromium Embedded Framework.framework")
            .exists()
        || plist_indicates_electron(&contents.join("Info.plist"))
}

fn detect_electron_or_cef(bundle_path: Option<&Path>, bundle: &str) -> bool {
    bundle_path.is_some_and(is_electron_or_cef_bundle_path) || is_known_electron_bundle_id(bundle)
}

fn app_bundle_path(pid: i32) -> Option<PathBuf> {
    if pid <= 0 {
        return None;
    }
    unsafe {
        let app: Option<objc2::rc::Retained<AnyObject>> =
            msg_send![class(c"NSRunningApplication"), runningApplicationWithProcessIdentifier:pid];
        let app = app?;
        let url: Option<objc2::rc::Retained<AnyObject>> = msg_send![&*app, bundleURL];
        let url = url?;
        let path: Option<objc2::rc::Retained<objc2_foundation::NSString>> = msg_send![&*url, path];
        path.map(|value| PathBuf::from(value.to_string()))
    }
}

fn is_electron_or_cef_app(pid: i32, bundle: &str) -> bool {
    static CACHE: OnceLock<Mutex<HashMap<String, bool>>> = OnceLock::new();
    let bundle_path = app_bundle_path(pid);
    let cache_key = bundle_path
        .as_ref()
        .map(|p| p.to_string_lossy().into_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| bundle.trim().to_ascii_lowercase());
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if !cache_key.is_empty()
        && let Ok(guard) = cache.lock()
        && let Some(&cached) = guard.get(&cache_key)
    {
        return cached;
    }
    let detected = detect_electron_or_cef(bundle_path.as_deref(), bundle);
    if !cache_key.is_empty()
        && let Ok(mut guard) = cache.lock()
    {
        if guard.len() >= 128 {
            guard.clear();
        }
        guard.insert(cache_key, detected);
    }
    detected
}

fn ensure_electron_manual_accessibility(
    pid: i32,
    bundle: &str,
    app_el: ffi::Ref,
    deadline: Instant,
) -> bool {
    if pid <= 0 || !is_electron_or_cef_app(pid, bundle) {
        return false;
    }
    static NUDGED_PIDS: OnceLock<Mutex<HashSet<i32>>> = OnceLock::new();
    let set = NUDGED_PIDS.get_or_init(|| Mutex::new(HashSet::new()));
    if let Ok(guard) = set.lock()
        && guard.contains(&pid)
    {
        return false;
    }
    if set_timeout(app_el, deadline).is_err() {
        return false;
    }

    let attr = ns("AXManualAccessibility");
    let err = unsafe {
        ffi::AXUIElementSetAttributeValue(
            app_el,
            objc2::rc::Retained::as_ptr(&attr).cast(),
            ffi::kCFBooleanTrue,
        )
    };
    if err != 0 {
        return false;
    }
    if let Ok(mut guard) = set.lock() {
        if guard.len() >= 64 {
            guard.clear();
        }
        guard.insert(pid);
    }
    true
}

fn page_url_from_ancestors(element: ffi::Ref, deadline: Instant) -> String {
    if let Some(url) = url_or_text_attribute(element, "AXURL", deadline)
        && !url.trim().is_empty()
    {
        return url;
    }
    let mut current = attribute(element, "AXParent", deadline);
    for _ in 0..3 {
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
            "AXWebArea" | "AXGroup" => match web_is_editable() {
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

fn frontmost_app_pid() -> Option<i32> {
    unsafe {
        let workspace: Option<objc2::rc::Retained<AnyObject>> =
            msg_send![class(c"NSWorkspace"), sharedWorkspace];
        let app: Option<objc2::rc::Retained<AnyObject>> =
            workspace.and_then(|ws| msg_send![&*ws, frontmostApplication]);
        let app = app?;
        let pid: i32 = msg_send![&*app, processIdentifier];
        (pid > 0).then_some(pid)
    }
}

struct PhaseBState {
    pid: i32,
    app: ffi::Owned,
    window: Option<ffi::Owned>,
    focused_el: Option<ffi::Owned>,
    just_woke: bool,
    bundle: String,
    app_name: String,
}

struct PhaseAResult {
    snapshot: Value,
    followup: Option<PhaseBState>,
}

fn cursor_context_phase_a(
    deadline: Instant,
    excluded: &[String],
    privacy_only: bool,
) -> PhaseAResult {
    let started = Instant::now();
    let fast_only = |snapshot| PhaseAResult {
        snapshot,
        followup: None,
    };
    if remaining_timeout(deadline, Instant::now()).is_none() {
        return fast_only(Value::Null);
    }
    if !unsafe { ffi::AXIsProcessTrusted() } {
        let snapshot = frontmost_app_identity()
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
        return fast_only(snapshot);
    }
    let Some(system) = (unsafe { ffi::Owned::from_create(ffi::AXUIElementCreateSystemWide()) })
    else {
        return fast_only(Value::Null);
    };
    let Ok(focused_app) = attribute_checked(system.as_ptr(), "AXFocusedApplication", deadline)
    else {
        return fast_only(Value::Null);
    };
    let focused_element = || attribute_checked(system.as_ptr(), "AXFocusedUIElement", deadline);
    let (pid, app_owned, preloaded_element) = if let Some((app, pid)) =
        focused_app.and_then(|app| {
            let pid = element_pid(&app)?;
            Some((app, pid))
        }) {
        (pid, Some(app), None)
    } else {
        let Ok(Some(element)) = focused_element() else {
            return fast_only(Value::Null);
        };
        let Some(pid) = element_pid(&element) else {
            return fast_only(Value::Null);
        };
        let app = unsafe { ffi::Owned::from_create(ffi::AXUIElementCreateApplication(pid)) };
        (pid, app, Some(element))
    };
    let (bundle, app_name) = app_identity(pid);
    let mut followup = None;
    let snapshot = cursor_context_if_allowed(&bundle, &app_name, excluded, || {
        // Wake Electron/CEF manual accessibility BEFORE querying AXFocusedUIElement.
        let just_woke = app_owned.as_ref().is_some_and(|app_el| {
            ensure_electron_manual_accessibility(pid, &bundle, app_el.as_ptr(), deadline)
        });

        let focused_el = match preloaded_element {
            Some(element) => Some(element),
            None => match focused_element() {
                Ok(element) => element,
                // Electron/Chromium frequently returns kAXErrorCannotComplete (-25204)
                // right after waking AXManualAccessibility; degrade to focused_el=None
                // so Phase A still emits app/window metadata and Phase B can retry after
                // the renderer tree hydrates.
                Err(()) if remaining_timeout(deadline, Instant::now()).is_some() => None,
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
        let focused_win = app_owned
            .as_ref()
            .and_then(|app_el| attribute(app_el.as_ptr(), "AXFocusedWindow", deadline));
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
        let snapshot = json!({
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
        });
        followup = app_owned.map(|app| PhaseBState {
            pid,
            app,
            window: focused_win,
            focused_el,
            just_woke,
            bundle: bundle.clone(),
            app_name: app_name.clone(),
        });
        snapshot
    });
    PhaseAResult { snapshot, followup }
}

fn cursor_context_phase_b(
    mut state: PhaseBState,
    mut snapshot: Value,
    current_epoch: &impl Fn() -> bool,
) -> Option<Value> {
    if !current_epoch() || frontmost_app_pid() != Some(state.pid) {
        return None;
    }
    let caret_empty = snapshot["before_cursor"].as_str().unwrap_or("").is_empty()
        && snapshot["selected_text"].as_str().unwrap_or("").is_empty();
    if state.just_woke && caret_empty {
        for _ in 0..AX_ELECTRON_WAKE_WAIT_STEPS {
            if !current_epoch() || frontmost_app_pid() != Some(state.pid) {
                return None;
            }
            thread::sleep(AX_ELECTRON_WAKE_STEP);
        }
        if !current_epoch() || frontmost_app_pid() != Some(state.pid) {
            return None;
        }
    }

    let deadline = Instant::now() + AX_VISIBLE_UI_BUDGET;
    if state.just_woke && caret_empty {
        let refreshed_el = attribute(state.app.as_ptr(), "AXFocusedUIElement", deadline)
            .filter(|el| element_pid(el) == Some(state.pid));
        if let Some(el) = refreshed_el {
            let field = Field::classify(el.as_ptr(), deadline);
            let access = field.access_on(el.as_ptr(), deadline);
            if access.is_blocked() {
                if !current_epoch() || frontmost_app_pid() != Some(state.pid) {
                    return None;
                }
                return Some(json!({
                    "is_secure": true,
                    "app_bundle_id": state.bundle,
                    "app_name": state.app_name,
                }));
            }
            let (field_role, field_subrole, field_kind, single_line) =
                classify_field_metadata(Some(&field), access);
            let capture = match access {
                FieldAccess::Text => cursor_capture(el.as_ptr(), deadline),
                FieldAccess::NonText => non_text_cursor_capture(el.as_ptr(), deadline),
                FieldAccess::Secure => unreachable!("blocked access already returned"),
            };
            snapshot["before_cursor"] = json!(capture.text.before);
            snapshot["after_cursor"] = json!(capture.text.after);
            snapshot["selected_text"] = json!(capture.text.selected);
            snapshot["field_role"] = json!(field_role);
            snapshot["field_subrole"] = json!(field_subrole);
            snapshot["field_kind"] = json!(field_kind);
            snapshot["has_selection"] = json!(capture.has_selection);
            snapshot["selection_length"] = json!(capture.selection_length);
            snapshot["at_document_start"] = json!(capture.at_document_start);
            snapshot["at_document_end"] = json!(capture.at_document_end);
            snapshot["single_line"] = json!(single_line);
            snapshot["range_quality"] = json!(capture.range_quality);
            if snapshot["page_url"].as_str().unwrap_or("").is_empty() {
                let page_url = page_url_from_ancestors(el.as_ptr(), deadline);
                if !page_url.is_empty() {
                    snapshot["page_url"] = json!(page_url);
                }
            }
            state.focused_el = Some(el);
        }
    }

    if state.window.is_none() {
        state.window = attribute(state.app.as_ptr(), "AXFocusedWindow", deadline);
        if let Some(win) = state.window.as_ref() {
            if snapshot["window_title"].as_str().unwrap_or("").is_empty()
                && let Some(title) = text_attribute(win.as_ptr(), "AXTitle", deadline)
            {
                snapshot["window_title"] = json!(title);
            }
            if snapshot["document_path"].as_str().unwrap_or("").is_empty()
                && let Some(doc) = url_or_text_attribute(win.as_ptr(), "AXDocument", deadline)
            {
                snapshot["document_path"] = json!(doc);
            }
        }
    }

    let before = snapshot["before_cursor"].as_str().unwrap_or("").to_owned();
    let after = snapshot["after_cursor"].as_str().unwrap_or("").to_owned();
    let selected = snapshot["selected_text"].as_str().unwrap_or("").to_owned();
    let win_title = snapshot["window_title"].as_str().unwrap_or("").to_owned();
    let excluded_texts = [
        before.as_str(),
        after.as_str(),
        selected.as_str(),
        win_title.as_str(),
    ];

    let visible_text = state
        .window
        .as_ref()
        .map(|win| {
            harvest_visible_ui_text(
                win.as_ptr(),
                state.focused_el.as_ref().map(|el| el.as_ptr()),
                deadline,
                current_epoch,
                &excluded_texts,
            )
        })
        .unwrap_or_default();

    if !current_epoch() || frontmost_app_pid() != Some(state.pid) {
        return None;
    }
    snapshot["visible_text"] = json!(visible_text);
    Some(snapshot)
}

#[derive(Clone, Debug)]
struct VisibleTextBlock {
    rect: Option<ffi::Rect>,
    role: String,
    text: String,
    order: usize,
}

fn is_noise_role(role: &str, abs_depth: usize) -> bool {
    matches!(
        role,
        "AXScrollBar"
            | "AXSplitter"
            | "AXMenuBar"
            | "AXMenu"
            | "AXMenuItem"
            | "AXToolbar"
            | "AXBusyIndicator"
            | "AXProgressIndicator"
            | "AXRuler"
            | "AXGrowArea"
            | "AXSheet"
            | "AXDrawer"
    ) || (abs_depth > 0 && role == "AXWindow")
}

fn is_primary_text_role(role: &str) -> bool {
    matches!(
        role,
        "AXStaticText" | "AXTextArea" | "AXHeading" | "AXLink" | "AXCell" | "AXTextField"
    )
}

fn is_valid_non_zero_rect(r: ffi::Rect) -> bool {
    r.origin.x.is_finite()
        && r.origin.y.is_finite()
        && r.size.width.is_finite()
        && r.size.height.is_finite()
        && r.size.width > 0.0
        && r.size.height > 0.0
}

fn rects_intersect(a: ffi::Rect, b: ffi::Rect) -> bool {
    let a_right = a.origin.x + a.size.width;
    let a_bottom = a.origin.y + a.size.height;
    let b_right = b.origin.x + b.size.width;
    let b_bottom = b.origin.y + b.size.height;
    a.origin.x < b_right && a_right > b.origin.x && a.origin.y < b_bottom && a_bottom > b.origin.y
}

fn horizontal_overlap_ratio(a: ffi::Rect, b: ffi::Rect) -> f64 {
    let left = a.origin.x.max(b.origin.x);
    let right = (a.origin.x + a.size.width).min(b.origin.x + b.size.width);
    let overlap = (right - left).max(0.0);
    let denom = a.size.width.min(b.size.width).max(1.0);
    overlap / denom
}

fn ax_point_slot(raw: Attribute) -> Option<ffi::Point> {
    let raw = raw.ok()?;
    let mut value = ffi::Point::default();
    unsafe {
        (ffi::CFGetTypeID(raw.as_ptr()) == ffi::AXValueGetTypeID()
            && ffi::AXValueGetValue(raw.as_ptr(), 1, (&mut value as *mut ffi::Point).cast()))
        .then_some(value)
    }
}

fn ax_size_slot(raw: Attribute) -> Option<ffi::Size> {
    let raw = raw.ok()?;
    let mut value = ffi::Size::default();
    unsafe {
        (ffi::CFGetTypeID(raw.as_ptr()) == ffi::AXValueGetTypeID()
            && ffi::AXValueGetValue(raw.as_ptr(), 2, (&mut value as *mut ffi::Size).cast()))
        .then_some(value)
    }
}

fn ax_children_from_slot(slot: Attribute) -> Vec<ffi::Owned> {
    let Ok(arr) = slot else {
        return Vec::new();
    };
    let ptr = arr.as_ptr();
    unsafe {
        if ffi::CFGetTypeID(ptr) != ffi::CFArrayGetTypeID() {
            return Vec::new();
        }
        let count = ffi::CFArrayGetCount(ptr);
        if count <= 0 {
            return Vec::new();
        }
        let count = count as usize;
        let mut out = Vec::with_capacity(count.min(60));
        let mut push_idx = |idx: usize| {
            let child = ffi::CFArrayGetValueAtIndex(ptr, idx as isize);
            if !child.is_null()
                && ffi::CFGetTypeID(child) == AXUIElementGetTypeID()
                && let Some(owned) = ffi::Owned::retain(child)
            {
                out.push(owned);
            }
        };
        if count <= 60 {
            for idx in 0..count {
                push_idx(idx);
            }
        } else {
            for idx in 0..20 {
                push_idx(idx);
            }
            for idx in (count - 40)..count {
                push_idx(idx);
            }
        }
        out
    }
}

fn bounded_ax_value_str(element: ffi::Ref, limit: isize, deadline: Instant) -> Option<String> {
    let value = attribute_checked(element, "AXValue", deadline).ok()??;
    let ptr = value.as_ptr();
    unsafe {
        if ffi::CFGetTypeID(ptr) != ffi::CFStringGetTypeID() {
            return None;
        }
        let len = ffi::CFStringGetLength(ptr);
        if len <= 0 || len > limit {
            return None;
        }
        ffi::cf_string(ptr)
    }
}

fn string_for_range_bounded(
    element: ffi::Ref,
    start: isize,
    end: isize,
    max_units: isize,
    deadline: Instant,
) -> Option<String> {
    if start < 0 || end <= start || max_units <= 0 {
        return None;
    }
    let range = ffi::Range {
        location: start,
        length: (end - start).min(max_units),
    };
    let parameter = unsafe {
        ffi::Owned::from_create(ffi::AXValueCreate(
            AX_VALUE_RANGE,
            (&range as *const ffi::Range).cast(),
        ))
    }?;
    let name = ns("AXStringForRange");
    set_timeout(element, deadline).ok()?;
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
    if error != 0 || Instant::now() >= deadline {
        return None;
    }
    let ptr = value?.as_ptr();
    unsafe {
        if ffi::CFGetTypeID(ptr) != ffi::CFStringGetTypeID() {
            return None;
        }
        let total = ffi::CFStringGetLength(ptr);
        if total <= 0 {
            return None;
        }
        let take = total.min(max_units);
        let mut units = vec![0_u16; take as usize];
        ffi::CFStringGetCharacters(
            ptr,
            ffi::Range {
                location: 0,
                length: take,
            },
            units.as_mut_ptr(),
        );
        let decoded = decode_window(&units);
        (!decoded.is_empty()).then_some(decoded)
    }
}

fn visible_character_text(
    element: ffi::Ref,
    max_units: isize,
    deadline: Instant,
) -> Option<String> {
    let range = range_slot(attribute_slot(element, "AXVisibleCharacterRange", deadline)).ok()??;
    if range.location < 0 || range.length <= 0 {
        return None;
    }
    let clamped_len = range.length.min(max_units);
    let end = range.location.checked_add(range.length)?;
    let start = end.saturating_sub(clamped_len);
    string_for_range_bounded(element, start, end, max_units, deadline)
}

fn harvest_visible_ui_text(
    window: ffi::Ref,
    focused_el: Option<ffi::Ref>,
    deadline: Instant,
    current_epoch: &impl Fn() -> bool,
    excluded_texts: &[&str],
) -> String {
    let Some(root) = (unsafe { ffi::Owned::retain(window) }) else {
        return String::new();
    };
    let window_bounds = element_bounds(window, deadline).filter(|r| is_valid_non_zero_rect(*r));
    let focused_bounds = focused_el
        .and_then(|el| element_bounds(el, deadline))
        .filter(|r| is_valid_non_zero_rect(*r));

    let mut queue: VecDeque<(ffi::Owned, usize, usize)> = VecDeque::new();
    queue.push_back((root, 0, 0));

    let mut blocks = Vec::new();
    let mut visited = 0_usize;

    while let Some((node, local_depth, abs_depth)) = queue.pop_front() {
        if visited >= MAX_VISIBLE_UI_NODES
            || remaining_timeout(deadline, Instant::now()).is_none()
            || !current_epoch()
        {
            break;
        }
        visited += 1;

        let Ok(
            [
                role_slot,
                subrole_slot,
                title_slot,
                desc_slot,
                pos_slot,
                size_slot,
                num_chars_slot,
                vis_children_slot,
                children_slot,
            ],
        ) = batch(
            node.as_ptr(),
            [
                "AXRole",
                "AXSubrole",
                "AXTitle",
                "AXDescription",
                "AXPosition",
                "AXSize",
                "AXNumberOfCharacters",
                "AXVisibleChildren",
                "AXChildren",
            ],
            deadline,
        )
        else {
            continue;
        };

        let role = string_slot(role_slot).unwrap_or_default();
        let subrole_needs_recheck = matches!(subrole_slot, Err(SlotError::Null));
        let mut subrole = string_slot(subrole_slot).unwrap_or_default();
        if subrole_needs_recheck
            && matches!(
                role.as_str(),
                "AXTextField"
                    | "AXTextArea"
                    | "AXComboBox"
                    | "AXSearchField"
                    | "AXGroup"
                    | "AXWebArea"
            )
            && let Ok(resolved) = string_slot(attribute_slot(node.as_ptr(), "AXSubrole", deadline))
        {
            subrole = resolved;
        }

        // Strict security pruning: never read value or children of a secure node.
        if is_secure_marker(&role) || is_secure_marker(&subrole) {
            continue;
        }
        if is_noise_role(&role, abs_depth) {
            continue;
        }

        let node_rect = ax_point_slot(pos_slot)
            .zip(ax_size_slot(size_slot))
            .map(|(origin, size)| ffi::Rect { origin, size })
            .filter(|r| is_valid_non_zero_rect(*r));
        if let (Some(wb), Some(nr)) = (window_bounds, node_rect)
            && !rects_intersect(wb, nr)
        {
            continue;
        }

        let vis_children = ax_children_from_slot(vis_children_slot);
        let children = if !vis_children.is_empty() {
            vis_children
        } else {
            ax_children_from_slot(children_slot)
        };
        let has_children = !children.is_empty();

        let next_local_depth = if role == "AXWebArea" {
            0
        } else {
            local_depth + 1
        };
        let next_abs_depth = abs_depth + 1;
        if next_local_depth <= MAX_VISIBLE_UI_DEPTH && next_abs_depth <= MAX_VISIBLE_UI_ABS_DEPTH {
            for child in children {
                if queue.len() + visited >= MAX_VISIBLE_UI_NODES * 2 {
                    break;
                }
                queue.push_back((child, next_local_depth, next_abs_depth));
            }
        }

        if abs_depth == 0 {
            continue;
        }
        if focused_el.is_some_and(|focused| unsafe { ffi::CFEqual(node.as_ptr(), focused) }) {
            continue;
        }

        let title = string_slot(title_slot).unwrap_or_default();
        let desc = string_slot(desc_slot).unwrap_or_default();
        let num_chars = length_slot(num_chars_slot).ok().flatten();

        let text = match role.as_str() {
            "AXTextArea" => if num_chars.is_none_or(|n| n > MAX_NODE_AX_VALUE_UNITS) {
                visible_character_text(node.as_ptr(), MAX_NODE_VISIBLE_RANGE_UNITS, deadline)
                    .or_else(|| {
                        num_chars
                            .is_none()
                            .then(|| {
                                bounded_ax_value_str(
                                    node.as_ptr(),
                                    MAX_NODE_AX_VALUE_UNITS,
                                    deadline,
                                )
                            })
                            .flatten()
                    })
            } else {
                bounded_ax_value_str(node.as_ptr(), MAX_NODE_AX_VALUE_UNITS, deadline)
            }
            .unwrap_or_default(),
            "AXStaticText" | "AXTextField" | "AXComboBox" | "AXSearchField" => {
                let value = if num_chars.is_some_and(|n| n > MAX_NODE_AX_VALUE_UNITS) {
                    visible_character_text(node.as_ptr(), MAX_NODE_VISIBLE_RANGE_UNITS, deadline)
                } else {
                    bounded_ax_value_str(node.as_ptr(), MAX_NODE_AX_VALUE_UNITS, deadline)
                };
                value
                    .filter(|s| !s.trim().is_empty())
                    .or_else(|| (!title.trim().is_empty()).then_some(title))
                    .or_else(|| (!desc.trim().is_empty()).then_some(desc))
                    .unwrap_or_default()
            }
            "AXHeading" | "AXLink" | "AXCell" => {
                if !title.trim().is_empty() {
                    title
                } else if num_chars.is_none_or(|n| n <= MAX_NODE_AX_VALUE_UNITS)
                    && let Some(val) =
                        bounded_ax_value_str(node.as_ptr(), MAX_NODE_AX_VALUE_UNITS, deadline)
                    && !val.trim().is_empty()
                {
                    val
                } else if !desc.trim().is_empty() {
                    desc
                } else {
                    String::new()
                }
            }
            "AXButton" | "AXRadioButton" | "AXTabButton" | "AXCheckBox" | "AXPopUpButton"
            | "AXMenuButton" => {
                if !title.trim().is_empty() {
                    title
                } else {
                    desc
                }
            }
            _ if !has_children => {
                if !title.trim().is_empty() {
                    title
                } else {
                    desc
                }
            }
            _ => String::new(),
        };

        if !text.trim().is_empty() {
            let order = blocks.len();
            blocks.push(VisibleTextBlock {
                rect: node_rect,
                role,
                text,
                order,
            });
        }
    }

    assemble_visible_ui_text(
        blocks,
        window_bounds,
        focused_bounds,
        excluded_texts,
        MAX_VISIBLE_UI_TEXT_CHARS,
    )
}

fn normalize_block_text(raw: &str) -> String {
    let lines: Vec<&str> = raw
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    lines.join("\n")
}

fn tail_chars(text: &str, max_chars: usize) -> String {
    let count = text.chars().count();
    if count <= max_chars {
        return text.to_owned();
    }
    text.chars().skip(count - max_chars).collect()
}

fn head_chars(text: &str, max_chars: usize) -> String {
    text.chars().take(max_chars).collect()
}

fn reading_order_key(block: &VisibleTextBlock) -> (i64, i64, usize) {
    match block.rect {
        Some(r) => (
            (r.origin.y / 4.0).round() as i64,
            r.origin.x.round() as i64,
            block.order,
        ),
        None => (i64::MAX / 2, i64::MAX / 2, block.order),
    }
}

fn assemble_visible_ui_text(
    blocks: Vec<VisibleTextBlock>,
    window_bounds: Option<ffi::Rect>,
    focused_bounds: Option<ffi::Rect>,
    excluded_texts: &[&str],
    max_chars: usize,
) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let excluded_set: HashSet<String> = excluded_texts
        .iter()
        .map(|text| normalize_block_text(text))
        .filter(|text| !text.is_empty())
        .collect();

    let mut tier0 = Vec::new();
    let mut tier1 = Vec::new();
    let mut tier2 = Vec::new();

    for mut block in blocks {
        let normalized = normalize_block_text(&block.text);
        if normalized.chars().count() <= 1 || excluded_set.contains(&normalized) {
            continue;
        }
        block.text = normalized;

        let primary = is_primary_text_role(&block.role);
        let in_left_sidebar = match (block.rect, window_bounds, focused_bounds) {
            (Some(r), Some(win), Some(f))
                if win.size.width >= 600.0
                    && f.origin.x >= win.origin.x + win.size.width * 0.15 =>
            {
                r.origin.x + r.size.width <= f.origin.x + 12.0
            }
            (Some(r), Some(win), None) if win.size.width >= 700.0 => {
                r.origin.x + r.size.width <= win.origin.x + win.size.width * 0.25
            }
            _ => false,
        };

        let is_tier0 = primary
            && !in_left_sidebar
            && match (block.rect, focused_bounds) {
                (Some(r), Some(f)) => {
                    let center_y = r.origin.y + r.size.height * 0.5;
                    r.origin.y < f.origin.y
                        && center_y <= f.origin.y + 8.0
                        && horizontal_overlap_ratio(r, f) >= 0.30
                }
                _ => false,
            };

        if is_tier0 {
            tier0.push(block);
        } else if primary && !in_left_sidebar {
            tier1.push(block);
        } else {
            tier2.push(block);
        }
    }

    // Tier 0: closest to focused_bounds first so trimming preserves the most recent context.
    if let Some(f) = focused_bounds {
        tier0.sort_by(|a, b| {
            let dist = |blk: &VisibleTextBlock| {
                blk.rect
                    .map(|r| (f.origin.y - (r.origin.y + r.size.height)).max(0.0))
                    .unwrap_or(f64::INFINITY)
            };
            dist(a)
                .total_cmp(&dist(b))
                .then_with(|| b.order.cmp(&a.order))
        });
    }
    tier1.sort_by_key(reading_order_key);
    tier2.sort_by_key(reading_order_key);

    let mut seen = HashSet::new();
    let mut remaining = max_chars;
    let mut selected_t0: Vec<VisibleTextBlock> = Vec::new();

    for mut block in tier0 {
        if !seen.insert(block.text.clone()) {
            continue;
        }
        let sep = usize::from(!selected_t0.is_empty());
        let len = block.text.chars().count();
        if sep + len <= remaining {
            remaining -= sep + len;
            selected_t0.push(block);
        } else if selected_t0.is_empty() && remaining > 0 {
            block.text = tail_chars(&block.text, remaining);
            remaining = 0;
            selected_t0.push(block);
            break;
        } else if remaining >= sep + 48 {
            block.text = tail_chars(&block.text, remaining - sep);
            remaining = 0;
            selected_t0.push(block);
            break;
        } else {
            break;
        }
    }

    // Restore natural top-to-bottom reading order for selected Tier 0 blocks.
    selected_t0.sort_by_key(reading_order_key);

    let mut output = String::new();
    for block in selected_t0 {
        if !output.is_empty() {
            output.push('\n');
        }
        output.push_str(&block.text);
    }

    for tier in [tier1, tier2] {
        if remaining == 0 {
            break;
        }
        for block in tier {
            if !seen.insert(block.text.clone()) {
                continue;
            }
            let sep = usize::from(!output.is_empty());
            let len = block.text.chars().count();
            if sep + len <= remaining {
                if sep == 1 {
                    output.push('\n');
                }
                output.push_str(&block.text);
                remaining -= sep + len;
            } else if remaining >= sep + 48 {
                if sep == 1 {
                    output.push('\n');
                }
                output.push_str(&head_chars(&block.text, remaining - sep));
                remaining = 0;
                break;
            } else {
                break;
            }
        }
    }

    output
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
    read_visible: impl FnOnce() -> Option<String>,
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
    let mut text = fill_selected_text(text, range, read_selected);
    if text.before.is_empty()
        && text.after.is_empty()
        && text.selected.is_empty()
        && let Some(visible) = read_visible()
        && !visible.trim().is_empty()
    {
        text = cursor_text_from_value(&visible, None);
        exact = false;
    }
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
        || None,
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
        || visible_character_text(element, MAX_CURSOR_VISIBLE_RANGE_UNITS, deadline),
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
        || visible_character_text(element, MAX_CURSOR_VISIBLE_RANGE_UNITS, deadline),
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
    CaptureContext(Value, Instant, u64),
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
    context_generation: Arc<AtomicU64>,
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
        let context_generation = Arc::new(AtomicU64::new(0));
        let worker_context_gen = context_generation.clone();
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
                                    |ctx_gen| {
                                        worker_context_gen.load(Ordering::Acquire) == ctx_gen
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
            context_generation,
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
        // Preempt any in-flight Phase B visible-UI harvest so post-paste capture
        // does not starve its 150ms submission deadline behind an earlier session.
        self.context_generation.fetch_add(1, Ordering::AcqRel);
        self.submit(Command::Capture(
            id,
            Instant::now() + AX_CAPTURE_BUDGET,
            expected,
        ))
    }

    pub fn capture_context(&self, id: Value) -> Result<()> {
        let ctx_gen = self.context_generation.fetch_add(1, Ordering::AcqRel) + 1;
        self.submit(Command::CaptureContext(
            id,
            Instant::now() + AX_CONTEXT_BUDGET,
            ctx_gen,
        ))
    }

    pub fn retain(&self, id: &str, snapshot: &Value) -> Result<()> {
        self.submit(Command::Retain(id.into(), snapshot.clone()))
    }

    pub fn retain_identity(&self, id: &str, identity: AxIdentity) -> Result<()> {
        self.submit(Command::RetainIdentity(id.into(), identity))
    }

    pub fn observe(&self, id: &str, poll_seq: Option<u64>) -> Result<()> {
        self.context_generation.fetch_add(1, Ordering::AcqRel);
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
        self.context_generation.fetch_add(1, Ordering::AcqRel);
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
    current_context_gen: impl Fn(u64) -> bool,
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
        Command::CaptureContext(request_id, deadline, ctx_gen) => {
            let privacy_only = request_id["privacy_only"] == true;
            let phase_a = cursor_context_phase_a(deadline, excluded, privacy_only);
            if !current_epoch() {
                return;
            }
            let phase_b_allowed = || current_epoch() && current_context_gen(ctx_gen);
            let has_followup = phase_a.followup.is_some() && phase_b_allowed();
            let phase_a_snapshot = if has_followup {
                phase_a.snapshot.clone()
            } else {
                Value::Null
            };
            commands.request(
                "platform_event",
                json!({
                    "method": "platform_cursor_context",
                    "params": {
                        "request_id": request_id,
                        "snapshot": phase_a.snapshot,
                        "phase": "fast",
                        "has_followup": has_followup,
                    }
                }),
            );
            if has_followup
                && let Some(state) = phase_a.followup
                && let Some(enriched) =
                    cursor_context_phase_b(state, phase_a_snapshot, &phase_b_allowed)
                && phase_b_allowed()
            {
                commands.request(
                    "platform_event",
                    json!({
                        "method": "platform_cursor_context",
                        "params": {
                            "request_id": request_id,
                            "snapshot": enriched,
                            "phase": "visible_ui",
                            "has_followup": false,
                        }
                    }),
                );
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

    #[test]
    fn editable_ax_group_is_text_while_secure_ax_group_stays_blocked() {
        let editable_group = Field {
            role: "AXGroup".into(),
            subrole: Err(SlotError::Unsupported),
            identifier: String::new(),
        };
        assert_eq!(editable_group.access(|| Ok(true)), FieldAccess::Text);
        assert_eq!(editable_group.access(|| Ok(false)), FieldAccess::NonText);
        assert_eq!(editable_group.access(|| Err(())), FieldAccess::NonText);

        let secure_group = Field {
            role: "AXGroup".into(),
            subrole: Ok("AXSecureTextField".into()),
            identifier: String::new(),
        };
        assert_eq!(
            secure_group.access(|| panic!("secure check must run before editability")),
            FieldAccess::Secure
        );
    }

    #[test]
    fn cursor_context_falls_back_to_bounded_visible_character_range_when_empty() {
        let capture = read_cursor_context_capture(
            FieldAccess::Text,
            || Some((None, None)),
            |_, _| panic!("window should not run without range/length"),
            |_| None,
            || None,
            || Some("draft in lexical composer".into()),
        )
        .unwrap();
        assert_eq!(capture.text.before, "draft in lexical composer");
        assert!(capture.text.after.is_empty());
        assert!(capture.text.selected.is_empty());
        assert_eq!(capture.range_quality, "inferred");

        // Secure field never invokes visible fallback.
        let blocked = read_cursor_context_capture(
            FieldAccess::Secure,
            || panic!("secure must not read metadata"),
            |_, _| panic!("secure must not read window"),
            |_| panic!("secure must not read AXValue"),
            || panic!("secure must not read selected"),
            || panic!("secure must not read visible fallback"),
        );
        assert!(blocked.is_none());
    }

    #[test]
    fn dynamic_electron_and_cef_detection_excludes_chrome_and_native_apps() {
        let tmp = tempfile::tempdir().unwrap();

        // 1. Electron Framework.framework inside an unknown bundle ID.
        let electron_app = tmp.path().join("CustomElectron.app");
        std::fs::create_dir_all(
            electron_app.join("Contents/Frameworks/Electron Framework.framework"),
        )
        .unwrap();
        assert!(detect_electron_or_cef(
            Some(&electron_app),
            "com.example.unknown"
        ));

        // 2. Chromium Embedded Framework.framework.
        let cef_app = tmp.path().join("CustomCef.app");
        std::fs::create_dir_all(
            cef_app.join("Contents/Frameworks/Chromium Embedded Framework.framework"),
        )
        .unwrap();
        assert!(detect_electron_or_cef(Some(&cef_app), "com.example.cef"));

        // 3. Info.plist with NSPrincipalClass == AtomApplication.
        let atom_app = tmp.path().join("AtomPrincipal.app");
        std::fs::create_dir_all(atom_app.join("Contents")).unwrap();
        std::fs::write(
            atom_app.join("Contents/Info.plist"),
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>NSPrincipalClass</key><string>AtomApplication</string>
</dict></plist>"#,
        )
        .unwrap();
        assert!(detect_electron_or_cef(Some(&atom_app), "com.example.atom"));

        // 4. Info.plist with ElectronAsarIntegrity.
        let asar_app = tmp.path().join("AsarApp.app");
        std::fs::create_dir_all(asar_app.join("Contents")).unwrap();
        std::fs::write(
            asar_app.join("Contents/Info.plist"),
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>ElectronAsarIntegrity</key><dict><key>Resources/app.asar</key><dict/></dict>
</dict></plist>"#,
        )
        .unwrap();
        assert!(detect_electron_or_cef(Some(&asar_app), "com.example.asar"));

        // 5. Upstream Google Chrome (BrowserCrApplication, no Electron/CEF framework) MUST NOT match!
        let chrome_app = tmp.path().join("Google Chrome.app");
        std::fs::create_dir_all(
            chrome_app.join("Contents/Frameworks/Google Chrome Framework.framework"),
        )
        .unwrap();
        std::fs::write(
            chrome_app.join("Contents/Info.plist"),
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>NSPrincipalClass</key><string>BrowserCrApplication</string>
</dict></plist>"#,
        )
        .unwrap();
        assert!(!detect_electron_or_cef(
            Some(&chrome_app),
            "com.google.Chrome"
        ));

        // 6. Native macOS app must not match.
        let notes_app = tmp.path().join("Notes.app");
        std::fs::create_dir_all(notes_app.join("Contents")).unwrap();
        assert!(!detect_electron_or_cef(Some(&notes_app), "com.apple.Notes"));

        // 7. Fallback bundle ID heuristic for unbundled/test processes.
        assert!(detect_electron_or_cef(None, "com.t3tools.t3code"));
        assert!(detect_electron_or_cef(
            None,
            "com.todesktop.230313mzl4w4u92"
        ));
        assert!(detect_electron_or_cef(
            None,
            "com.anthropic.claudefordesktop"
        ));
        assert!(!detect_electron_or_cef(None, "com.google.Chrome"));
        assert!(!detect_electron_or_cef(None, "com.apple.Safari"));
    }

    #[test]
    fn assemble_visible_ui_text_prioritizes_above_composer_reading_order_and_respects_budget() {
        let rect = |x: f64, y: f64, width: f64, height: f64| ffi::Rect {
            origin: ffi::Point { x, y },
            size: ffi::Size { width, height },
        };
        let win = rect(0.0, 0.0, 1400.0, 900.0);
        let composer = rect(300.0, 760.0, 900.0, 90.0);

        let blocks = vec![
            // Sidebar items (left of composer) -> Tier 2.
            VisibleTextBlock {
                rect: Some(rect(16.0, 100.0, 220.0, 28.0)),
                role: "AXStaticText".into(),
                text: "Sidebar thread alpha".into(),
                order: 0,
            },
            VisibleTextBlock {
                rect: Some(rect(16.0, 140.0, 220.0, 28.0)),
                role: "AXStaticText".into(),
                text: "Sidebar thread beta".into(),
                order: 1,
            },
            // 1-char icon noise -> dropped.
            VisibleTextBlock {
                rect: Some(rect(320.0, 700.0, 20.0, 20.0)),
                role: "AXButton".into(),
                text: "+".into(),
                order: 2,
            },
            // Matches focused composer text -> excluded.
            VisibleTextBlock {
                rect: Some(rect(310.0, 770.0, 400.0, 30.0)),
                role: "AXStaticText".into(),
                text: "current draft".into(),
                order: 3,
            },
            // Matches window title -> excluded.
            VisibleTextBlock {
                rect: Some(rect(400.0, 10.0, 300.0, 24.0)),
                role: "AXStaticText".into(),
                text: "T3 Code - vocal-more".into(),
                order: 4,
            },
            // Main pane messages above composer (given out of order to verify top-to-bottom sort).
            VisibleTextBlock {
                rect: Some(rect(320.0, 560.0, 820.0, 80.0)),
                role: "AXStaticText".into(),
                text: "Latest assistant reply right above composer".into(),
                order: 5,
            },
            VisibleTextBlock {
                rect: Some(rect(320.0, 220.0, 820.0, 80.0)),
                role: "AXStaticText".into(),
                text: "Earlier user message near top".into(),
                order: 6,
            },
            // Duplicate of latest reply -> deduped.
            VisibleTextBlock {
                rect: Some(rect(320.0, 560.0, 820.0, 80.0)),
                role: "AXStaticText".into(),
                text: "Latest assistant reply right above composer".into(),
                order: 7,
            },
            // Button in footer -> Tier 2.
            VisibleTextBlock {
                rect: Some(rect(1120.0, 800.0, 60.0, 28.0)),
                role: "AXButton".into(),
                text: "Send".into(),
                order: 8,
            },
        ];

        let assembled = assemble_visible_ui_text(
            blocks,
            Some(win),
            Some(composer),
            &["current draft", "", "", "T3 Code - vocal-more"],
            MAX_VISIBLE_UI_TEXT_CHARS,
        );
        let lines: Vec<&str> = assembled.lines().collect();
        // Tier 0 comes first in top-to-bottom reading order, followed by Tier 2 sidebar/button.
        assert_eq!(
            lines,
            vec![
                "Earlier user message near top",
                "Latest assistant reply right above composer",
                "Sidebar thread alpha",
                "Sidebar thread beta",
                "Send",
            ]
        );

        // Tight budget trims oldest Tier 0 & drops sidebar so text closest to composer survives!
        let mut long_blocks = vec![VisibleTextBlock {
            rect: Some(rect(16.0, 100.0, 220.0, 28.0)),
            role: "AXStaticText".into(),
            text: "SIDEBAR_SHOULD_NOT_WIN".into(),
            order: 0,
        }];
        for idx in 0..10 {
            let y = 60.0 + (idx as f64) * 65.0;
            long_blocks.push(VisibleTextBlock {
                rect: Some(rect(320.0, y, 800.0, 55.0)),
                role: "AXStaticText".into(),
                text: format!("MSG_{idx:02}: {}", "x".repeat(380)),
                order: idx + 1,
            });
        }
        let trimmed = assemble_visible_ui_text(
            long_blocks,
            Some(win),
            Some(composer),
            &[],
            MAX_VISIBLE_UI_TEXT_CHARS,
        );
        assert!(trimmed.chars().count() <= MAX_VISIBLE_UI_TEXT_CHARS);
        assert!(trimmed.contains("MSG_09:"), "closest message must be kept");
        assert!(trimmed.contains("MSG_08:"), "second-closest must be kept");
        assert!(
            !trimmed.contains("SIDEBAR_SHOULD_NOT_WIN"),
            "sidebar must not crowd out Tier 0 conversation"
        );
        // Natural top-to-bottom reading order preserved among retained messages.
        let pos_08 = trimmed.find("MSG_08:").unwrap();
        let pos_09 = trimmed.find("MSG_09:").unwrap();
        assert!(pos_08 < pos_09);
    }
}
