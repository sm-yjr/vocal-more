// SPDX-License-Identifier: GPL-3.0-only
//! One owned worker retains the exact AX object across focus changes.
use super::{class, ffi, ns};
use crate::bridge::CommandSink;
use anyhow::{Result, bail};
use objc2::{msg_send, rc::autoreleasepool, runtime::AnyObject};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    ptr,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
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
    (!remaining.is_zero()).then(|| remaining.min(Duration::from_millis(40)).as_secs_f32())
}
struct Snapshot {
    element: ffi::Owned,
    value: Value,
}
const AX_ERROR_ATTRIBUTE_UNSUPPORTED: i32 = -25205;
const AX_ERROR_NO_VALUE: i32 = -25212;
const AX_ERROR_PARAMETERIZED_ATTRIBUTE_UNSUPPORTED: i32 = -25213;
const AX_VALUE_RANGE: u32 = 4;
const AX_VALUE_ERROR: u32 = 5;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SlotError {
    Null,
    Failed,
}

type Attribute = Result<Option<ffi::Owned>, SlotError>;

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
    let timeout = remaining_timeout(deadline, Instant::now()).ok_or(())?;
    let mut out = ptr::null();
    let error = unsafe {
        ffi::AXUIElementSetMessagingTimeout(element, timeout);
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
            return Err(SlotError::Failed);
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
                return Err(SlotError::Failed);
            }
            return match error {
                AX_ERROR_ATTRIBUTE_UNSUPPORTED | AX_ERROR_NO_VALUE => Ok(None),
                _ => Err(SlotError::Failed),
            };
        }
        Ok(ffi::Owned::retain(value))
    }))
}

fn string_slot(value: Attribute) -> Result<Option<String>, ()> {
    value
        .map_err(|_| ())?
        .map(|value| ffi::cf_string(value.as_ptr()).ok_or(()))
        .transpose()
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
        Ok(value) => Ok(value),
        Err(SlotError::Null) => Ok(None),
        Err(SlotError::Failed) => Err(()),
    }
}

fn attribute_checked(
    element: ffi::Ref,
    name: &str,
    deadline: Instant,
) -> Result<Option<ffi::Owned>, ()> {
    let timeout = remaining_timeout(deadline, Instant::now()).ok_or(())?;
    unsafe {
        ffi::AXUIElementSetMessagingTimeout(element, timeout);
    }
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
        return Err(());
    }
    if error == 0 {
        Ok(value)
    } else if error == AX_ERROR_ATTRIBUTE_UNSUPPORTED || error == AX_ERROR_NO_VALUE {
        Ok(None)
    } else {
        Err(())
    }
}
fn attribute(element: ffi::Ref, name: &str, deadline: Instant) -> Option<ffi::Owned> {
    attribute_checked(element, name, deadline).ok().flatten()
}
fn text_attribute(element: ffi::Ref, name: &str, deadline: Instant) -> Option<String> {
    attribute(element, name, deadline).and_then(|v| ffi::cf_string(v.as_ptr()))
}
fn is_attribute_settable(element: ffi::Ref, name: &str, deadline: Instant) -> bool {
    let Some(timeout) = remaining_timeout(deadline, Instant::now()) else {
        return false;
    };
    unsafe {
        ffi::AXUIElementSetMessagingTimeout(element, timeout);
    }
    let mut settable = false;
    let error = unsafe {
        ffi::AXUIElementIsAttributeSettable(
            element,
            (&*ns(name) as *const objc2_foundation::NSString).cast(),
            &mut settable,
        )
    };
    error == 0 && settable && Instant::now() < deadline
}
fn is_secure_field(
    role: &Result<Option<String>, ()>,
    subrole: &Result<Option<String>, ()>,
) -> bool {
    let Ok(Some(role)) = role else {
        return true;
    };
    let Ok(subrole) = subrole else {
        return true;
    };
    let marker = format!("{} {}", role, subrole.as_deref().unwrap_or("")).to_lowercase();
    marker.contains("secure") || marker.contains("password")
}
struct Field {
    role: String,
    subrole: String,
    identifier: String,
    secure: bool,
}
impl Field {
    fn classify(element: ffi::Ref, deadline: Instant) -> Self {
        Self::from_batch(
            |names| batch(element, names, deadline),
            || {
                // Some apps return CFNull for an unsupported subrole. Obtain
                // an explicit single-attribute result before allowing text.
                attribute_checked(element, "AXSubrole", deadline).map_err(|()| SlotError::Failed)
            },
        )
    }

    fn from_batch(
        read: impl FnOnce([&str; 3]) -> Result<[Attribute; 3], ()>,
        read_subrole: impl FnOnce() -> Attribute,
    ) -> Self {
        let [role, subrole, identifier] = read(["AXRole", "AXSubrole", "AXIdentifier"])
            .unwrap_or_else(|()| std::array::from_fn(|_| Err(SlotError::Failed)));
        let role = string_slot(role);
        let subrole = string_slot(match subrole {
            Err(SlotError::Null) => read_subrole(),
            other => other,
        });
        let secure = is_secure_field(&role, &subrole);
        Self {
            role: role.ok().flatten().unwrap_or_default(),
            subrole: subrole.ok().flatten().unwrap_or_default(),
            identifier: string_slot(identifier).ok().flatten().unwrap_or_default(),
            secure,
        }
    }

    fn is_text_field(&self) -> bool {
        matches!(
            self.role.as_str(),
            "AXTextField" | "AXTextArea" | "AXComboBox" | "AXSearchField" | "AXWebArea"
        )
    }

    fn read_text<T>(&self, read: impl FnOnce() -> T) -> Option<T> {
        (!self.secure && self.is_text_field()).then(read)
    }
}

fn snapshot(element: ffi::Owned, expected: Option<&Value>, deadline: Instant) -> Option<Snapshot> {
    remaining_timeout(deadline, Instant::now())?;
    let mut pid = 0;
    if unsafe { ffi::AXUIElementGetPid(element.as_ptr(), &mut pid) } != 0 {
        return None;
    }
    let field = Field::classify(element.as_ptr(), deadline);
    if !field.is_text_field() {
        return None;
    }
    let target_id = format!("{pid}:{}:{}", field.identifier, unsafe {
        ffi::CFHash(element.as_ptr())
    });
    if expected.is_some_and(|v| v["target_id"] != target_id || v["pid"] != pid) {
        return None;
    }
    let (value, range) = if field.secure {
        (String::new(), None)
    } else {
        field.read_text(|| {
            let element = element.as_ptr();
            if field.role == "AXWebArea"
                && !is_attribute_settable(element, "AXValue", deadline)
                && !is_attribute_settable(element, "AXSelectedText", deadline)
            {
                return None;
            }
            // Edit learning needs the full before/after value for its diff.
            let [value, range] =
                batch(element, ["AXValue", "AXSelectedTextRange"], deadline).ok()?;
            let value = string_slot(value).ok()??;
            if value.chars().take(8001).count() > 8000 {
                return None;
            }
            let range = range_slot(range)
                .ok()
                .flatten()
                .and_then(|range| utf16_range(&value, range.location, range.length));
            Some((value, range))
        })??
    };
    let (bundle, name) = if let Some(expected) = expected {
        (
            expected["app_bundle_id"]
                .as_str()
                .unwrap_or_default()
                .to_owned(),
            expected["app_name"].as_str().unwrap_or_default().to_owned(),
        )
    } else {
        unsafe {
            let app: Option<objc2::rc::Retained<AnyObject>> = msg_send![class(c"NSRunningApplication"),runningApplicationWithProcessIdentifier:pid];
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
    };
    if Instant::now() >= deadline {
        return None;
    }
    Some(Snapshot {
        element,
        value: json!({"target_id":target_id,"pid":pid,"value":value,"role":field.role,"subrole":field.subrole,
        "app_bundle_id":bundle,"app_name":name,"is_secure":field.secure,
        "selection_start":range.map(|v|v.0),"selection_length":range.map(|v|v.1)}),
    })
}
fn focused(deadline: Instant) -> Option<Snapshot> {
    if !unsafe { ffi::AXIsProcessTrusted() } {
        return None;
    }
    let system = unsafe { ffi::Owned::from_create(ffi::AXUIElementCreateSystemWide()) }?;
    snapshot(
        attribute(system.as_ptr(), "AXFocusedUIElement", deadline)?,
        None,
        deadline,
    )
}
fn cursor_context_snapshot(deadline: Instant) -> Value {
    if !unsafe { ffi::AXIsProcessTrusted() }
        || remaining_timeout(deadline, Instant::now()).is_none()
    {
        return Value::Null;
    }
    let Some(system) = (unsafe { ffi::Owned::from_create(ffi::AXUIElementCreateSystemWide()) })
    else {
        return Value::Null;
    };
    let focused_app = attribute(system.as_ptr(), "AXFocusedApplication", deadline);
    let mut pid = 0;
    if let Some(app_el) = &focused_app {
        let _ = unsafe { ffi::AXUIElementGetPid(app_el.as_ptr(), &mut pid) };
    }
    let focused_el = attribute(system.as_ptr(), "AXFocusedUIElement", deadline);
    if pid == 0
        && let Some(el) = &focused_el
    {
        let _ = unsafe { ffi::AXUIElementGetPid(el.as_ptr(), &mut pid) };
    }
    if pid == 0 {
        return Value::Null;
    }
    let (bundle, app_name) = unsafe {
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
    };
    let field = focused_el
        .as_ref()
        .map(|el| Field::classify(el.as_ptr(), deadline));
    if field.as_ref().is_some_and(|field| field.secure) {
        return json!({
            "is_secure": true,
            "app_bundle_id": bundle,
            "app_name": app_name
        });
    }

    let text = focused_el
        .as_ref()
        .zip(field.as_ref())
        .and_then(|(element, field)| field.read_text(|| cursor_text(element.as_ptr(), deadline)))
        .unwrap_or_default();
    let window_title = focused_app
        .as_ref()
        .and_then(|app_el| attribute(app_el.as_ptr(), "AXFocusedWindow", deadline))
        .and_then(|win| text_attribute(win.as_ptr(), "AXTitle", deadline))
        .unwrap_or_default();
    json!({
        "is_secure": false,
        "app_bundle_id": bundle,
        "app_name": app_name,
        "window_title": window_title,
        "before_cursor": text.before,
        "after_cursor": text.after,
        "selected_text": text.selected,
    })
}

const CONTEXT_WINDOW: usize = 300;
const SELECTED_LIMIT: usize = 200;

#[derive(Default)]
struct CursorText {
    before: String,
    after: String,
    selected: String,
}

fn cursor_text(element: ffi::Ref, deadline: Instant) -> CursorText {
    let Ok([range, length]) = batch(
        element,
        ["AXSelectedTextRange", "AXNumberOfCharacters"],
        deadline,
    ) else {
        return CursorText::default();
    };
    let Ok(range) = range_slot(range) else {
        return CursorText::default();
    };
    if let Some(range) = range {
        match length_slot(length).and_then(|length| {
            length.map_or(Ok(None), |length| {
                cursor_window(element, range, length, deadline)
            })
        }) {
            Ok(Some(text)) => return text,
            Ok(None) => {}
            Err(()) => return CursorText::default(),
        }
    }
    text_attribute(element, "AXValue", deadline)
        .filter(|value| value.chars().take(32_001).count() <= 32_000)
        .map(|value| cursor_text_from_value(&value, range))
        .unwrap_or_default()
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
    let timeout = remaining_timeout(deadline, Instant::now()).ok_or(())?;
    let mut out = ptr::null();
    let error = unsafe {
        ffi::AXUIElementSetMessagingTimeout(element, timeout);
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
            let value = value.ok_or(())?;
            let value = value.as_ptr();
            unsafe {
                if ffi::CFGetTypeID(value) != ffi::CFStringGetTypeID()
                    || ffi::CFStringGetLength(value) != range.length
                {
                    return Err(());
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

enum Command {
    Capture(Value, Instant),
    CaptureContext(Value, Instant),
    Retain(String, Value),
    Poll(String, Option<u64>),
    End(String),
}
pub struct AccessibilityWorker {
    sender: Option<SyncSender<Command>>,
    closed: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
    exited: mpsc::Receiver<()>,
}
impl AccessibilityWorker {
    pub fn new(commands: CommandSink) -> Self {
        let (sender, receiver) = mpsc::sync_channel(16);
        let closed = Arc::new(AtomicBool::new(false));
        let stopping = closed.clone();
        let (exit, exited) = mpsc::channel();
        let worker=thread::Builder::new().name("vocal-more-accessibility".into()).spawn(move || {
            let _exit = exit;
            let mut pending:HashMap<String,Snapshot>=HashMap::new(); let mut retained:HashMap<String,Snapshot>=HashMap::new();
            while let Ok(command)=receiver.recv() {
                if stopping.load(Ordering::Acquire) {break;}
                autoreleasepool(|_|match command {
                    Command::Capture(request_id,deadline)=>{
                        let _span=vocal_more_core::diagnostics::Span::new(vocal_more_core::diagnostics::Stage::AxCapture);
                        let captured=focused(deadline);let value=captured.as_ref().map(|s|s.value.clone()).unwrap_or(Value::Null);
                        if let Some(captured)=captured {pending.clear();pending.insert(captured.value["target_id"].as_str().unwrap_or_default().into(),captured);}
                        if !stopping.load(Ordering::Acquire) {commands.request("platform_event",json!({"method":"platform_focused_snapshot","params":{"request_id":request_id,"snapshot":value}}));}
                    },
                    Command::CaptureContext(request_id,deadline)=>{
                        let value=cursor_context_snapshot(deadline);
                        if !stopping.load(Ordering::Acquire) {commands.request("platform_event",json!({"method":"platform_cursor_context","params":{"request_id":request_id,"snapshot":value}}));}
                    },
                    Command::Retain(id,value)=>{if let Some(snapshot)=pending.remove(value["target_id"].as_str().unwrap_or_default()) && snapshot.value["pid"]==value["pid"] {retained.insert(id,snapshot);}},
                    Command::Poll(id, poll_seq)=>{
                        let deadline=Instant::now()+AX_CAPTURE_BUDGET;
                        let current=focused(deadline);let original=retained.get(&id);
                        let same=current.as_ref().zip(original).is_some_and(|(a,b)|a.value["target_id"]==b.value["target_id"]&&a.value["pid"]==b.value["pid"]);
                        let final_read=if same {None} else {original.and_then(|old|snapshot(old.element.clone(),Some(&old.value),deadline))};
                        if !stopping.load(Ordering::Acquire) {commands.request("poll_observation",json!({"observation_id":id,"poll_seq":poll_seq,"focused":current.map(|v|v.value),"retained":final_read.map(|v|v.value)}));}
                    },
                    // Ending the previous observation can arrive between a new
                    // capture and its prepare RPC response. Do not discard that
                    // pending target before the new observation retains it.
                    Command::End(id)=>{retained.remove(&id);},
                });
            }
        }).expect("create accessibility worker");
        Self {
            sender: Some(sender),
            closed,
            worker: Some(worker),
            exited,
        }
    }
    fn submit(&self, command: Command) -> Result<()> {
        if self.closed.load(Ordering::Acquire) {
            bail!("平台读取服务已关闭");
        }
        self.sender
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("平台读取服务已关闭"))?
            .try_send(command)
            .map_err(|_| anyhow::anyhow!("系统操作繁忙，请稍后再试"))
    }
    pub fn capture(&self, id: Value) -> Result<()> {
        self.submit(Command::Capture(id, Instant::now() + AX_CAPTURE_BUDGET))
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
    pub fn observe(&self, id: &str, poll_seq: Option<u64>) -> Result<()> {
        self.submit(Command::Poll(id.into(), poll_seq))
    }
    pub fn end(&self, id: &str) -> Result<()> {
        self.submit(Command::End(id.into()))
    }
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
    fn ax_error(error: i32) -> ffi::Owned {
        unsafe {
            ffi::Owned::from_create(ffi::AXValueCreate(
                AX_VALUE_ERROR,
                (&error as *const i32).cast(),
            ))
        }
        .unwrap()
    }

    #[test]
    fn batch_decodes_text_unsupported_ipc_error_and_cf_null_separately() {
        let role = ns("AXTextArea");
        let unsupported = ax_error(AX_ERROR_ATTRIBUTE_UNSUPPORTED);
        let cannot_complete = ax_error(-25204);
        let null: objc2::rc::Retained<AnyObject> = unsafe { msg_send![class(c"NSNull"), null] };
        let slots = [
            objc2::rc::Retained::as_ptr(&role).cast(),
            unsupported.as_ptr(),
            cannot_complete.as_ptr(),
            objc2::rc::Retained::as_ptr(&null).cast(),
        ];
        let values = unsafe {
            ffi::Owned::from_create(ffi::CFArrayCreate(
                ptr::null(),
                slots.as_ptr(),
                4,
                ptr::null(),
            ))
        }
        .unwrap();
        let [role, unsupported, failed, null] = decode_batch(values.as_ptr()).unwrap();
        assert_eq!(string_slot(role), Ok(Some("AXTextArea".into())));
        assert_eq!(string_slot(unsupported), Ok(None));
        assert!(matches!(failed, Err(SlotError::Failed)));
        assert!(matches!(null, Err(SlotError::Null)));
    }

    #[test]
    fn secure_field_and_unclassified_subrole_never_request_ax_value() {
        for subrole in [Some("AXSecureTextField"), None] {
            let requests = std::cell::RefCell::new(Vec::new());
            let field = Field::from_batch(
                |names| {
                    requests.borrow_mut().extend(names.map(str::to_owned));
                    let role = ns("AXTextField");
                    let subrole = subrole.map(ns);
                    Ok([
                        Ok(unsafe {
                            ffi::Owned::retain(objc2::rc::Retained::as_ptr(&role).cast())
                        }),
                        subrole.as_ref().map_or(Err(SlotError::Failed), |subrole| {
                            Ok(unsafe {
                                ffi::Owned::retain(objc2::rc::Retained::as_ptr(subrole).cast())
                            })
                        }),
                        Ok(None),
                    ])
                },
                || panic!("explicit subrole error must fail closed"),
            );
            assert!(field.secure);
            field.read_text(|| requests.borrow_mut().push("AXValue".into()));
            assert_eq!(
                requests.into_inner(),
                ["AXRole", "AXSubrole", "AXIdentifier"]
            );
        }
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
        assert_eq!(remaining_timeout(deadline, now), Some(0.04));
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
    fn cursor_security_allows_plain_text_areas_without_subrole_and_fails_closed_on_secure_or_ipc_error()
     {
        assert!(!is_secure_field(&Ok(Some("AXTextArea".into())), &Ok(None)));
        assert!(!is_secure_field(&Ok(Some("AXWebArea".into())), &Ok(None)));
        assert!(is_secure_field(
            &Ok(Some("AXTextField".into())),
            &Ok(Some("AXSecureTextField".into()))
        ));
        assert!(is_secure_field(
            &Ok(Some("AXSecureTextField".into())),
            &Ok(None)
        ));
        assert!(is_secure_field(&Ok(Some("AXTextField".into())), &Err(())));
        assert!(is_secure_field(&Err(()), &Ok(None)));
    }
}
