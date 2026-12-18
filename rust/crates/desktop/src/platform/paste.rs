// SPDX-License-Identifier: GPL-3.0-only
use super::{accessibility, class, ffi, ns, screen};
use crate::{
    bridge::CommandSink,
    delivery::{PasteTransport, TargetBinding},
};
use anyhow::{Context, Result, ensure};
use objc2::{
    msg_send,
    rc::{Retained, autoreleasepool},
    runtime::AnyObject,
};
use objc2_foundation::{NSArray, NSData, NSString};
#[cfg(any(test, feature = "ui-test"))]
use std::rc::Rc;
use std::{
    ptr,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

pub const OWN_EVENT_TAG: i64 = 0x564d52555354;
const CLIPBOARD_BUDGET: usize = 4 * 1024 * 1024;
const GRACE: Duration = Duration::from_millis(600);
const OWNER_POLL: Duration = Duration::from_millis(50);
const SNAPSHOT_TIME_BUDGET: Duration = Duration::from_millis(40);
const RETRY_DELAY: Duration = Duration::ZERO;
const RETRIES: u8 = 2;
const TARGET_BUDGET: Duration = Duration::from_millis(40);
// Pasteboard.h defines kPasteboardClipboard as a CFSTR, not a symbol.
const GENERAL_PASTEBOARD: &str = "com.apple.pasteboard.clipboard";
const PASTEBOARD_MODIFIED: u32 = 1 << 0;
const FLAVOR_SYSTEM_TRANSLATED: u32 = 1 << 8;
const FLAVOR_PROMISED: u32 = 1 << 9;
const BAD_PASTEBOARD_FLAVOR_ERR: i32 = -25133;

pub(crate) type PasteTarget = TargetBinding<ffi::Owned>;

pub(crate) struct PasteResult {
    pub pasted: bool,
    pub target_identity: Option<accessibility::AxIdentity>,
}

impl PasteResult {
    pub(crate) fn skipped() -> Self {
        Self {
            pasted: false,
            target_identity: None,
        }
    }
}

fn foreground_app() -> Option<Retained<AnyObject>> {
    let workspace: Retained<AnyObject> =
        unsafe { msg_send![class(c"NSWorkspace"), sharedWorkspace] };
    unsafe { msg_send![&*workspace, frontmostApplication] }
}

fn foreground_pid() -> Option<i32> {
    let app = foreground_app()?;
    Some(unsafe { msg_send![&*app, processIdentifier] })
}

fn current_target(own_sandbox_focused: bool) -> TargetBinding<ffi::Owned> {
    let Some(pid) = foreground_pid() else {
        return TargetBinding::Blocked("Could not verify the foreground application");
    };
    let target = accessibility::classify_target(
        pid,
        || screen::front_window_id(pid),
        Instant::now() + TARGET_BUDGET,
        own_sandbox_focused,
    );
    if foreground_pid() != Some(pid) {
        return TargetBinding::Blocked("Paste target changed");
    }
    target
}

pub(crate) fn capture_target_with_sandbox(own_sandbox_focused: bool) -> PasteTarget {
    current_target(own_sandbox_focused)
}

fn use_global_transport(pid: i32) -> bool {
    // The PID-post API returns void. Compatibility is selected before issuing
    // any events, never as a retry after an uncertain directed post.
    let Ok(list) = std::env::var("VOCAL_MORE_GLOBAL_PASTE_BUNDLE_IDS") else {
        return false;
    };
    let app: Option<Retained<AnyObject>> = unsafe {
        msg_send![class(c"NSRunningApplication"), runningApplicationWithProcessIdentifier: pid]
    };
    let bundle: Option<Retained<NSString>> =
        app.and_then(|app| unsafe { msg_send![&*app, bundleIdentifier] });
    bundle.is_some_and(|bundle| {
        let bundle = bundle.to_string();
        list.split(',').any(|candidate| candidate.trim() == bundle)
    })
}

struct Grace {
    until: Instant,
    change_count: isize,
    original: Option<BoardItems>,
    expected: Option<String>,
    retries: u8,
}

#[derive(Default)]
pub struct Clipboard {
    grace: Option<Grace>,
    failed: bool,
    pending: Option<PendingPaste>,
    wake: Option<async_channel::Sender<()>>,
    sandbox_focused: Arc<AtomicBool>,
    #[cfg(any(test, feature = "ui-test"))]
    fixture_read: Option<Rc<dyn Fn(String)>>,
    #[cfg(feature = "ui-test")]
    fixture_board: Option<Retained<AnyObject>>,
}

struct PasteOptions {
    restore: bool,
    native_fast: bool,
    session: (u64, u64),
    target: PasteTarget,
}

struct PendingWrite {
    original: Option<BoardItems>,
    text: String,
    count: isize,
    restore: bool,
}

struct PendingPaste {
    write: PendingWrite,
    post: PastePost,
    commands: CommandSink,
    session: (u64, u64),
    target: PasteTarget,
    at: Instant,
    admitted: Instant,
}

enum PastePost {
    Quartz(PasteEvents),
    #[cfg(any(test, feature = "ui-test"))]
    Fixture,
}

struct PasteEvents {
    down: ffi::Owned,
    up: ffi::Owned,
    modifiers: Option<(ffi::Owned, ffi::Owned)>,
}

impl PasteEvents {
    fn new(fast: bool) -> Result<Self> {
        let source = unsafe { ffi::Owned::from_create(ffi::CGEventSourceCreate(1)) }
            .context("无法创建系统键盘事件源")?;
        let key = |key, down, flags| {
            let event = unsafe {
                ffi::Owned::from_create(ffi::CGEventCreateKeyboardEvent(source.as_ptr(), key, down))
            }
            .context("无法创建粘贴按键")?;
            unsafe {
                ffi::CGEventSetIntegerValueField(event.as_ptr(), 42, OWN_EVENT_TAG);
                ffi::CGEventSetFlags(event.as_ptr(), flags);
            }
            Ok::<_, anyhow::Error>(event)
        };
        let down = key(9, true, 0x100000)?;
        let up = key(9, false, 0x100000)?;
        let modifiers = if fast {
            None
        } else {
            Some((key(55, true, 0x100000)?, key(55, false, 0)?))
        };
        Ok(Self {
            down,
            up,
            modifiers,
        })
    }

    fn post(self, transport: PasteTransport) {
        let modifiers = self.modifiers.as_ref();
        for event in modifiers
            .map(|(down, _)| down)
            .into_iter()
            .chain([&self.down, &self.up])
            .chain(modifiers.map(|(_, up)| up))
        {
            unsafe {
                match transport {
                    PasteTransport::Directed(pid) => ffi::CGEventPostToPid(pid, event.as_ptr()),
                    PasteTransport::Global => ffi::CGEventPost(0, event.as_ptr()),
                }
            }
        }
    }
}

#[derive(Debug)]
struct ClaimedWriteFailed(isize);
impl std::fmt::Display for ClaimedWriteFailed {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("无法写入系统剪贴板")
    }
}
impl std::error::Error for ClaimedWriteFailed {}

type Representation = (Retained<NSString>, Retained<NSData>);
type BoardItems = Vec<Vec<Representation>>;

trait Pasteboard {
    fn change_count(&self) -> isize;
    fn snapshot(&self) -> Result<(isize, BoardItems)>;
    fn owns(&self, count: isize, expected: Option<&str>) -> bool;
    #[cfg(any(test, feature = "ui-test"))]
    fn read_text(&self) -> Option<String>;
    fn copy(&mut self, text: &str, expected: isize) -> Result<isize>;
    fn restore(&mut self, count: isize, snapshot: &BoardItems) -> Result<()>;
}

struct SystemPasteboard(Retained<AnyObject>, Retained<NSString>);
impl Pasteboard for SystemPasteboard {
    fn change_count(&self) -> isize {
        unsafe { msg_send![&*self.0, changeCount] }
    }

    fn snapshot(&self) -> Result<(isize, BoardItems)> {
        let count = self.change_count();
        let deadline = Instant::now() + SNAPSHOT_TIME_BUDGET;
        let native = open_native_clipboard(&self.1)?;
        let items: Option<Retained<NSArray<AnyObject>>> =
            unsafe { msg_send![&*self.0, pasteboardItems] };
        let snapshot = read_after_preflight(
            items,
            |items| {
                preflight_native_clipboard(&native, items, deadline)?;
                ensure!(
                    count == self.change_count(),
                    "Clipboard changed while it was being checked"
                );
                Ok(())
            },
            |items| snapshot_items(items.iter(), deadline, Instant::now),
        )?;
        ensure!(
            count == self.change_count(),
            "Clipboard changed while it was being read"
        );
        Ok((count, snapshot))
    }

    fn owns(&self, count: isize, expected: Option<&str>) -> bool {
        if self.change_count() != count {
            return false;
        }
        let same = if let Some(expected) = expected {
            let text: Option<Retained<NSString>> =
                unsafe { msg_send![&*self.0, stringForType: &*ns("public.utf8-plain-text")] };
            text.is_some_and(|text| text == ns(expected))
        } else {
            let items: Option<Retained<NSArray<AnyObject>>> =
                unsafe { msg_send![&*self.0, pasteboardItems] };
            items.is_some_and(|items| items.count() == 0)
        };
        same && self.change_count() == count
    }

    #[cfg(any(test, feature = "ui-test"))]
    fn read_text(&self) -> Option<String> {
        let text: Option<Retained<NSString>> =
            unsafe { msg_send![&*self.0, stringForType: &*ns("public.utf8-plain-text")] };
        text.map(|text| text.to_string())
    }

    fn copy(&mut self, text: &str, expected: isize) -> Result<isize> {
        write_text(&self.0, text, Some(expected))
    }

    fn restore(&mut self, count: isize, snapshot: &BoardItems) -> Result<()> {
        if self.change_count() != count {
            return Ok(());
        }
        let items = NSArray::from_retained_slice(&stage_items(snapshot)?);
        if self.change_count() != count {
            return Ok(());
        }
        let claim: isize = unsafe { msg_send![&*self.0, clearContents] };
        if !snapshot.is_empty() && self.change_count() == claim {
            let ok: bool = unsafe { msg_send![&*self.0, writeObjects: &*items] };
            if !ok {
                return Err(ClaimedWriteFailed(claim).into());
            }
        }
        Ok(())
    }
}

fn read_after_preflight<T, R>(
    items: Option<T>,
    check: impl FnOnce(&T) -> Result<()>,
    read: impl FnOnce(T) -> Result<R>,
) -> Result<R> {
    let items = items.context("Could not enumerate clipboard items")?;
    check(&items)?;
    read(items)
}

fn open_native_clipboard(name: &NSString) -> Result<ffi::Owned> {
    let mut out = ptr::null();
    let status = unsafe { ffi::PasteboardCreate((name as *const NSString).cast(), &mut out) };
    let board = unsafe { ffi::Owned::from_create(out) };
    ensure!(status == 0, "Could not inspect native clipboard flavors");
    let board = board.context("Could not open the native clipboard")?;
    unsafe { ffi::PasteboardSynchronize(board.as_ptr()) };
    Ok(board)
}

fn preflight_native_clipboard(
    board: &ffi::Owned,
    items: &NSArray<AnyObject>,
    deadline: Instant,
) -> Result<()> {
    let board = board.as_ptr();
    let mut count = 0;
    let status = unsafe { ffi::PasteboardGetItemCount(board, &mut count) };
    ensure!(
        status == 0 && count as usize == items.count(),
        "Could not verify clipboard items"
    );

    for (index, item) in items.iter().enumerate() {
        let mut id = ptr::null_mut();
        let index = isize::try_from(index + 1)?;
        let status = unsafe { ffi::PasteboardGetItemIdentifier(board, index, &mut id) };
        ensure!(status == 0, "Could not verify a clipboard item identifier");

        let mut out = ptr::null();
        let status = unsafe { ffi::PasteboardCopyItemFlavors(board, id, &mut out) };
        let flavors = unsafe { ffi::Owned::from_create(out) };
        ensure!(status == 0, "Could not enumerate native clipboard flavors");
        let flavors = flavors.context("Could not read native clipboard flavor metadata")?;
        let flavors = flavors.as_ptr();
        let flavor_count = unsafe { ffi::CFArrayGetCount(flavors) };
        ensure!(
            flavor_count > 0,
            "Could not verify clipboard flavor metadata"
        );

        // Check every advertised flavor, including any absent from Cocoa's
        // list, before reading bytes from any item.
        for slot in 0..flavor_count {
            let flavor = unsafe { ffi::CFArrayGetValueAtIndex(flavors, slot) };
            verify_eager_flavor(native_flavor_flags(board, id, flavor, deadline, false))?;
        }
        let types: Option<Retained<NSArray<NSString>>> = unsafe { msg_send![&*item, types] };
        let types = types.context("Could not enumerate Cocoa clipboard types")?;
        for ty in &*types {
            verify_eager_flavor(native_flavor_flags(
                board,
                id,
                Retained::as_ptr(&ty).cast(),
                deadline,
                true,
            ))?;
        }
    }

    ensure!(
        unsafe { ffi::PasteboardSynchronize(board) } & PASTEBOARD_MODIFIED == 0,
        "Clipboard changed while its flavors were being checked"
    );
    Ok(())
}

fn native_flavor_flags(
    board: ffi::Ref,
    id: ffi::MutRef,
    flavor: ffi::Ref,
    deadline: Instant,
    allow_cocoa_alias: bool,
) -> Result<u32> {
    ensure!(
        Instant::now() < deadline,
        "Clipboard flavor preflight timed out"
    );
    let name = ffi::cf_string(flavor).context("Missing native clipboard flavor")?;
    ensure!(
        !is_file_promise(&name),
        "The clipboard contains a file promise"
    );
    let mut flags = 0;
    let status = unsafe { ffi::PasteboardGetItemFlavorFlags(board, id, flavor, &mut flags) };
    if allow_cocoa_alias && status == BAD_PASTEBOARD_FLAVOR_ERR {
        return Ok(0);
    }
    ensure!(
        status == 0,
        "Could not verify native clipboard flavor flags"
    );
    Ok(flags)
}

fn verify_eager_flavor(flags: Result<u32>) -> Result<()> {
    let flags = flags?;
    // macOS Translation Services attaches kPasteboardFlavorSystemTranslated |
    // kPasteboardFlavorPromised to automatic format conversions (e.g. UTF-16
    // or converted image formats) of eager items; only reject genuine
    // app-supplied promises.
    let app_promised = flags & FLAVOR_PROMISED != 0 && flags & FLAVOR_SYSTEM_TRANSLATED == 0;
    ensure!(
        !app_promised,
        "The clipboard contains a promised representation"
    );
    Ok(())
}

fn snapshot_items(
    items: impl IntoIterator<Item = Retained<AnyObject>>,
    deadline: Instant,
    now: impl Fn() -> Instant,
) -> Result<BoardItems> {
    let mut snapshot = Vec::new();
    let mut budget = CLIPBOARD_BUDGET;
    for item in items {
        charge(&mut budget, std::mem::size_of::<Vec<Representation>>())?;
        let types: Option<Retained<NSArray<NSString>>> = unsafe { msg_send![&*item, types] };
        let types = types.context("Could not read clipboard representations")?;
        ensure!(types.count() != 0, "Could not preserve a clipboard item");
        let mut representations = Vec::new();
        for ty in &*types {
            let representation = autoreleasepool(|_| {
                ensure!(now() < deadline, "The clipboard took too long to read");
                ensure!(
                    ty.len() <= budget,
                    "Clipboard exceeds the 4 MiB backup budget"
                );
                let type_name = ty.to_string();
                charge(
                    &mut budget,
                    type_name.len() + std::mem::size_of::<Representation>(),
                )?;
                ensure!(
                    !is_file_promise(&type_name),
                    "The clipboard contains a file promise"
                );
                let data: Option<Retained<NSData>> =
                    unsafe { msg_send![&*item, dataForType: &*ty] };
                let data = data.context("A clipboard representation could not be materialized")?;
                // AppKit exposes the size after fetching a representation.
                // Enforce the byte budget before including it in the snapshot.
                charge(&mut budget, data.len())?;
                Ok::<_, anyhow::Error>((ty, data))
            })?;
            representations.push(representation);
        }
        snapshot.push(representations);
    }
    ensure!(now() < deadline, "The clipboard took too long to read");
    Ok(snapshot)
}

fn stage_items(snapshot: &BoardItems) -> Result<Vec<Retained<AnyObject>>> {
    snapshot
        .iter()
        .map(|representations| {
            let item: Retained<AnyObject> = unsafe { msg_send![class(c"NSPasteboardItem"), new] };
            for (ty, data) in representations {
                let ok: bool = unsafe { msg_send![&*item, setData: &**data, forType: &**ty] };
                ensure!(ok, "Could not stage a clipboard representation");
            }
            Ok(item)
        })
        .collect()
}

fn charge(remaining: &mut usize, bytes: usize) -> Result<()> {
    *remaining = remaining
        .checked_sub(bytes)
        .context("Clipboard exceeds the 16 MiB backup budget")?;
    Ok(())
}

fn is_file_promise(ty: &str) -> bool {
    matches!(
        ty,
        "com.apple.pasteboard.promised-file-url"
            | "com.apple.pasteboard.promised-file-content-type"
            | "com.apple.NSFilePromiseItemMetaData"
            | "NSFilesPromisePboardType"
            // Dynamic UTI of the legacy AppKit promise type.
            | "dyn.ah62d4rv4gu8yc6durvwwa3xmrvw1gkdusm1044pxqyuha2pxsvw0e55bsmwca7d3sbwu"
    )
}

fn pasteboard() -> Result<Retained<AnyObject>> {
    let board: Option<Retained<AnyObject>> =
        unsafe { msg_send![class(c"NSPasteboard"), generalPasteboard] };
    board.context("The system clipboard is unavailable")
}

pub fn copy(text: &str) -> Result<()> {
    let board = pasteboard()?;
    write_text(&board, text, None).map(|_| ())
}

fn write_text(board: &AnyObject, text: &str, expected: Option<isize>) -> Result<isize> {
    unsafe {
        let text = ns(text);
        let ty = ns("public.utf8-plain-text");
        if let Some(expected) = expected {
            let before: isize = msg_send![board, changeCount];
            ensure!(
                before == expected,
                "Clipboard changed before it could be replaced"
            );
        }
        // Do not adopt a later writer's change count as our own.
        let claim: isize = msg_send![board, clearContents];
        let actual: isize = msg_send![board, changeCount];
        ensure!(
            claim == actual,
            "Clipboard changed while it was being written"
        );
        let ok: bool = msg_send![board, setString: &*text, forType: &*ty];
        if !ok {
            return Err(ClaimedWriteFailed(claim).into());
        }
        let actual: isize = msg_send![board, changeCount];
        ensure!(
            claim == actual,
            "Clipboard changed while it was being written"
        );
        Ok(claim)
    }
}

impl Clipboard {
    pub fn set_wake(&mut self, wake: async_channel::Sender<()>) {
        self.wake = Some(wake);
    }

    pub fn set_sandbox_focused(&mut self, sandbox_focused: Arc<AtomicBool>) {
        self.sandbox_focused = sandbox_focused;
    }

    fn wake(&self) {
        if let Some(wake) = &self.wake {
            let _ = wake.try_send(());
        }
    }

    #[cfg(feature = "ui-test")]
    pub(super) fn set_fixture_recipient(&mut self, on_read: impl Fn(String) + 'static) {
        let board: Retained<AnyObject> =
            unsafe { msg_send![class(c"NSPasteboard"), pasteboardWithUniqueName] };
        write_text(&board, "Vocal More fixture clipboard", None)
            .expect("initialize fixture clipboard");
        self.fixture_board = Some(board);
        self.fixture_read = Some(Rc::new(on_read));
    }

    fn delivery_board(&self) -> Result<SystemPasteboard> {
        #[cfg(feature = "ui-test")]
        if let Some(board) = &self.fixture_board {
            let name: Option<Retained<NSString>> = unsafe { msg_send![&**board, name] };
            return Ok(SystemPasteboard(
                board.clone(),
                name.context("Missing clipboard name")?,
            ));
        }
        Ok(SystemPasteboard(pasteboard()?, ns(GENERAL_PASTEBOARD)))
    }

    pub fn next_tick_delay(&self) -> Option<Duration> {
        let now = Instant::now();
        self.grace
            .iter()
            .map(|entry| entry.until.saturating_duration_since(now).min(OWNER_POLL))
            .chain(
                self.pending
                    .iter()
                    .map(|entry| entry.at.saturating_duration_since(now)),
            )
            .min()
    }

    pub(crate) fn paste(
        &mut self,
        commands: &CommandSink,
        text: &str,
        restore: bool,
        native_fast: bool,
        session: (u64, u64),
        target: PasteTarget,
    ) -> Result<PasteResult> {
        if !commands.can_paste(session.0, session.1) {
            return Ok(PasteResult::skipped());
        }
        self.paste_on(
            &mut self.delivery_board()?,
            commands,
            text,
            PasteOptions {
                restore,
                native_fast,
                session,
                target,
            },
        )
    }

    fn paste_on(
        &mut self,
        board: &mut impl Pasteboard,
        commands: &CommandSink,
        text: &str,
        options: PasteOptions,
    ) -> Result<PasteResult> {
        let PasteOptions {
            restore,
            native_fast,
            session,
            target,
        } = options;
        let allowed = || commands.can_paste(session.0, session.1);
        self.tick_grace(board, Instant::now());
        ensure!(
            !self.is_delivering(),
            "Previous paste is still posting to the target application"
        );
        if !allowed() {
            return Ok(PasteResult::skipped());
        }
        // Fast-reject an already-blocked target before touching the clipboard.
        #[cfg(any(test, feature = "ui-test"))]
        let fixture_mode = self.fixture_read.is_some();
        #[cfg(not(any(test, feature = "ui-test")))]
        let fixture_mode = false;
        if !fixture_mode && let TargetBinding::Blocked(reason) = &target {
            anyhow::bail!("{reason}");
        }
        // Keep any active restore grace entry untouched until the new clipboard write
        // actually succeeds. When Vocal More still owns the pasteboard, pass its verified
        // change_count to board.copy() so any concurrent external copy rejects cleanly
        // instead of overwriting new user data, and carry forward the true original snapshot.
        let carried_count = self.grace.as_ref().and_then(|prev| {
            board
                .owns(prev.change_count, prev.expected.as_deref())
                .then_some(prev.change_count)
        });
        let post = self.make_post(native_fast)?;
        let Some(write) = self.begin_with_carried(board, text, restore, carried_count, allowed)?
        else {
            return Ok(PasteResult::skipped());
        };
        let admitted = Instant::now();
        let entry = PendingPaste {
            write,
            post,
            commands: commands.clone(),
            session,
            target,
            at: admitted + RETRY_DELAY,
            admitted,
        };
        if native_fast || RETRY_DELAY.is_zero() {
            self.post_verified(board, entry)
        } else {
            self.pending = Some(entry);
            self.wake();
            Ok(PasteResult {
                pasted: true,
                target_identity: None,
            })
        }
    }

    fn make_post(&self, native_fast: bool) -> Result<PastePost> {
        #[cfg(any(test, feature = "ui-test"))]
        if self.fixture_read.is_some() {
            return Ok(PastePost::Fixture);
        }
        PasteEvents::new(native_fast).map(PastePost::Quartz)
    }

    fn transport(
        &self,
        target: &PasteTarget,
    ) -> Result<(PasteTransport, Option<accessibility::AxIdentity>)> {
        #[cfg(any(test, feature = "ui-test"))]
        if self.fixture_read.is_some() {
            return Ok((PasteTransport::Directed(0), None));
        }
        ensure!(
            unsafe { ffi::CGPreflightPostEventAccess() },
            "Permission to post paste events is unavailable"
        );
        let own_sandbox_focused = self.sandbox_focused.load(Ordering::Acquire);
        let mut actual_identity = None;
        let transport = target
            .transport(
                || {
                    let live = current_target(own_sandbox_focused);
                    if let TargetBinding::AxTextElement { element_ref, .. } = &live {
                        actual_identity = Some(accessibility::AxIdentity::new(element_ref));
                    }
                    live
                },
                accessibility::same_element,
                use_global_transport,
            )
            .map_err(anyhow::Error::msg)?;
        Ok((transport, actual_identity))
    }

    fn post_pending(
        &mut self,
        board: &mut impl Pasteboard,
        entry: PendingPaste,
    ) -> Result<PasteResult> {
        self.post_verified(board, entry)
    }

    fn post_verified(
        &mut self,
        board: &mut impl Pasteboard,
        entry: PendingPaste,
    ) -> Result<PasteResult> {
        let allowed = || entry.commands.can_paste(entry.session.0, entry.session.1);
        if !allowed() || !board.owns(entry.write.count, Some(&entry.write.text)) {
            self.rollback(
                board,
                entry.write.original,
                entry.write.count,
                Some(entry.write.text),
            )?;
            return Ok(PasteResult::skipped());
        }
        if !allowed() || board.change_count() != entry.write.count {
            self.rollback(
                board,
                entry.write.original,
                entry.write.count,
                Some(entry.write.text),
            )?;
            return Ok(PasteResult::skipped());
        }
        // Perform the single live foreground-PID and explicit-password check immediately
        // before posting Cmd+V so focus cannot shift during clipboard ownership checks.
        let (transport, target_identity) = match self.transport(&entry.target) {
            Ok(resolved) => resolved,
            Err(error) => {
                self.rollback(
                    board,
                    entry.write.original,
                    entry.write.count,
                    Some(entry.write.text),
                )?;
                return Err(error);
            }
        };
        let span = vocal_more_core::diagnostics::Span::new(
            vocal_more_core::diagnostics::Stage::NativePastePost,
        );
        match entry.post {
            PastePost::Quartz(events) => {
                events.post(transport);
                drop(span);
            }
            #[cfg(any(test, feature = "ui-test"))]
            PastePost::Fixture => {
                drop(span);
                if let Some(text) = board.read_text()
                    && let Some(recipient) = &self.fixture_read
                {
                    recipient(text);
                }
            }
        }
        self.posted(entry.write, Instant::now());
        Ok(PasteResult {
            pasted: true,
            target_identity,
        })
    }

    fn posted(&mut self, write: PendingWrite, now: Instant) {
        self.arm(Grace {
            until: now + GRACE,
            change_count: write.count,
            original: write.restore.then_some(write.original).flatten(),
            expected: write.restore.then_some(write.text),
            retries: 0,
        });
    }

    fn arm(&mut self, grace: Grace) {
        self.grace = Some(grace);
        self.wake();
    }

    pub fn is_delivering(&self) -> bool {
        self.pending.is_some()
    }

    pub(crate) fn poll_delivery(&mut self) -> Result<Option<PasteResult>> {
        if self.pending.as_ref().is_none_or(|entry| {
            entry.at > Instant::now() && entry.commands.can_paste(entry.session.0, entry.session.1)
        }) {
            return Ok(None);
        }
        let entry = self.pending.take().expect("pending delivery");
        vocal_more_core::diagnostics::record(
            vocal_more_core::diagnostics::Stage::NativePasteWait,
            entry.admitted.elapsed(),
        );
        self.post_pending(&mut self.delivery_board()?, entry)
            .map(Some)
    }

    pub fn cancel_delivery(&mut self) -> Result<()> {
        if let Some(entry) = self.pending.take() {
            self.rollback(
                &mut self.delivery_board()?,
                entry.write.original,
                entry.write.count,
                Some(entry.write.text),
            )?;
        }
        Ok(())
    }

    #[cfg(test)]
    fn begin(
        &mut self,
        board: &mut impl Pasteboard,
        text: &str,
        restore: bool,
        allowed: impl Fn() -> bool,
    ) -> Result<Option<PendingWrite>> {
        self.begin_with_carried(board, text, restore, None, allowed)
    }

    fn begin_with_carried(
        &mut self,
        board: &mut impl Pasteboard,
        text: &str,
        restore: bool,
        carried_count: Option<isize>,
        allowed: impl Fn() -> bool,
    ) -> Result<Option<PendingWrite>> {
        if !allowed() || (carried_count.is_none() && self.is_pending()) {
            return Ok(None);
        }
        let carrying = restore && carried_count.is_some();
        let (prior, original, effective_restore) = if carrying {
            (carried_count.unwrap(), None, true)
        } else if restore {
            // Best-effort clipboard restore: a promised Finder file or >4 MiB
            // image skips restore rather than aborting the user's dictation paste.
            match board.snapshot() {
                Ok((prior, original)) => (prior, Some(original), true),
                Err(_) => (board.change_count(), None, false),
            }
        } else {
            (board.change_count(), None, false)
        };
        if !allowed() || (effective_restore && board.change_count() != prior) {
            return Ok(None);
        }
        match board.copy(text, prior) {
            Ok(count) => {
                let original = if carrying {
                    self.grace.take().and_then(|prev| prev.original)
                } else {
                    if carried_count.is_some() {
                        self.grace = None;
                    }
                    original
                };
                let should_restore = effective_restore && original.is_some();
                Ok(Some(PendingWrite {
                    original,
                    text: text.into(),
                    count,
                    restore: should_restore,
                }))
            }
            Err(error) => {
                if let Some(failure) = error.downcast_ref::<ClaimedWriteFailed>() {
                    let rollback_original = if carrying {
                        self.grace.take().and_then(|prev| prev.original)
                    } else {
                        original
                    };
                    self.rollback(board, rollback_original, failure.0, None)?;
                }
                Err(error)
            }
        }
    }

    pub fn is_pending(&self) -> bool {
        self.grace.is_some()
    }

    pub fn mark_failed(&mut self) {
        self.failed = true;
    }

    pub fn failed(&self) -> bool {
        self.failed
    }

    fn rollback(
        &mut self,
        board: &mut impl Pasteboard,
        original: Option<BoardItems>,
        count: isize,
        expected: Option<String>,
    ) -> Result<()> {
        let Some(original) = original else {
            return Ok(());
        };
        if !board.owns(count, expected.as_deref()) {
            return Ok(());
        }
        if let Err(error) = board.restore(count, &original) {
            self.arm(Grace {
                until: Instant::now() + RETRY_DELAY,
                change_count: error
                    .downcast_ref::<ClaimedWriteFailed>()
                    .map_or(count, |error| error.0),
                original: Some(original),
                expected: if error.is::<ClaimedWriteFailed>() {
                    None
                } else {
                    expected
                },
                retries: 0,
            });
            return Err(error);
        }
        Ok(())
    }

    fn tick_grace(&mut self, board: &mut impl Pasteboard, now: Instant) {
        let Some(grace) = self.grace.as_ref() else {
            return;
        };
        if board.change_count() != grace.change_count {
            self.grace = None;
            return;
        }
        if now < grace.until {
            return;
        }
        let mut grace = self.grace.take().expect("clipboard grace");
        if let Some(original) = &grace.original
            && board.owns(grace.change_count, grace.expected.as_deref())
            && let Err(error) = board.restore(grace.change_count, original)
        {
            if grace.retries < RETRIES {
                grace.retries += 1;
                grace.until = now + RETRY_DELAY;
                if let Some(error) = error.downcast_ref::<ClaimedWriteFailed>() {
                    grace.change_count = error.0;
                    grace.expected = None;
                }
                self.arm(grace);
            } else {
                self.failed = true;
            }
        }
    }

    pub fn tick(&mut self) {
        if self.is_pending() {
            match self.delivery_board() {
                Ok(mut board) => self.tick_grace(&mut board, Instant::now()),
                Err(_) => {
                    self.grace = None;
                    self.failed = true;
                }
            }
        }
    }

    /// Immediately restores the original clipboard during app shutdown if Vocal More
    /// still owns the pasteboard, preventing clipboard loss when quitting within GRACE.
    pub fn flush_restore_now(&mut self) {
        let Some(grace) = self.grace.take() else {
            return;
        };
        let Some(original) = grace.original else {
            return;
        };
        if let Ok(mut board) = self.delivery_board()
            && board.owns(grace.change_count, grace.expected.as_deref())
        {
            let _ = board.restore(grace.change_count, &original);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[derive(Default)]
    struct MemoryBoard {
        count: isize,
        contents: Vec<Retained<AnyObject>>,
        restore_failures: u8,
        forbid_snapshot: bool,
    }

    impl Pasteboard for MemoryBoard {
        fn change_count(&self) -> isize {
            self.count
        }
        fn snapshot(&self) -> Result<(isize, BoardItems)> {
            assert!(!self.forbid_snapshot, "unexpected clipboard snapshot");
            let now = Instant::now();
            Ok((
                self.count,
                snapshot_items(
                    self.contents.iter().cloned(),
                    now + SNAPSHOT_TIME_BUDGET,
                    || now,
                )?,
            ))
        }
        fn owns(&self, count: isize, expected: Option<&str>) -> bool {
            self.count == count
                && match expected {
                    Some(text) => self.read_text().as_deref() == Some(text),
                    None => self.contents.is_empty(),
                }
        }
        fn read_text(&self) -> Option<String> {
            let item = self.contents.first()?;
            let text: Option<Retained<NSData>> =
                unsafe { msg_send![&**item, dataForType: &*ns("public.utf8-plain-text")] };
            String::from_utf8(text?.to_vec()).ok()
        }
        fn copy(&mut self, text: &str, expected: isize) -> Result<isize> {
            ensure!(self.count == expected);
            self.write(text)?;
            Ok(self.count)
        }
        fn restore(&mut self, count: isize, original: &BoardItems) -> Result<()> {
            if self.count == count {
                self.count += 1;
                if self.restore_failures > 0 {
                    self.restore_failures -= 1;
                    self.contents.clear();
                    return Err(ClaimedWriteFailed(self.count).into());
                }
                self.contents = stage_items(original)?;
            }
            Ok(())
        }
    }

    impl MemoryBoard {
        fn write(&mut self, text: &str) -> Result<()> {
            self.contents =
                stage_items(&vec![item(&[("public.utf8-plain-text", text.as_bytes())])])?;
            self.count += 1;
            Ok(())
        }
    }

    fn item(types: &[(&str, &[u8])]) -> Vec<Representation> {
        types
            .iter()
            .map(|(ty, data)| (ns(ty), NSData::with_bytes(data)))
            .collect()
    }

    #[test]
    fn failed_clipboard_enumeration_cannot_become_an_empty_backup() {
        let missing: Result<BoardItems> = read_after_preflight(
            None::<usize>,
            |_| panic!("clipboard enumeration failed"),
            |_| panic!("read must not produce a backup"),
        );
        assert!(missing.is_err());
        let empty = read_after_preflight(
            Some(0),
            |count| {
                assert_eq!(*count, 0);
                Ok(())
            },
            Ok,
        );
        assert_eq!(empty.unwrap(), 0);
    }

    #[test]
    fn promised_flavor_in_any_item_aborts_before_the_first_data_read() {
        assert!(verify_eager_flavor(Ok(FLAVOR_SYSTEM_TRANSLATED | FLAVOR_PROMISED)).is_ok());
        for flags in [
            vec![Ok(0), Ok(FLAVOR_PROMISED | 8)],
            vec![Ok(0), Err(anyhow::anyhow!("flavor status unavailable"))],
        ] {
            let backup = read_after_preflight(
                Some([["public.png"], ["com.example.lazy-image"]]),
                |_| flags.into_iter().try_for_each(verify_eager_flavor),
                |_| -> Result<BoardItems> {
                    panic!("dataForType called before all flags were verified")
                },
            );
            assert!(backup.is_err());
        }
    }

    #[test]
    fn rich_clipboard_round_trip_preserves_order_items_and_raw_data() -> Result<()> {
        autoreleasepool(|_| {
            let mut board = MemoryBoard::default();
            let original = vec![
                item(&[
                    ("public.png", b"\x89PNG\r\n"),
                    ("public.rtf", b"{\\rtf1 Hello}"),
                    ("public.html", b"<b>Hello</b>"),
                ]),
                item(&[
                    ("public.file-url", b"file:///tmp/test"),
                    ("com.example.custom-uti", b"\x00\xFF"),
                ]),
            ];
            board.restore(board.change_count(), &original)?;
            let mut clipboard = Clipboard::default();
            let write = clipboard
                .begin(&mut board, "transcript", true, || true)?
                .unwrap();
            let posted_at = Instant::now();
            clipboard.posted(write, posted_at);
            assert!(
                clipboard
                    .begin(&mut board, "second", true, || true)?
                    .is_none()
            );
            clipboard.tick_grace(&mut board, posted_at + GRACE);
            assert_eq!(board.snapshot()?.1, original);
            Ok(())
        })
    }

    #[test]
    fn over_budget_or_promised_data_falls_back_to_best_effort_paste_without_restore() -> Result<()>
    {
        autoreleasepool(|_| {
            let data = vec![0x42; CLIPBOARD_BUDGET + 1];
            for (ty, payload) in [
                ("public.png", data.as_slice()),
                (
                    "com.apple.pasteboard.promised-file-url",
                    b"file:///tmp/not-yet" as &[u8],
                ),
            ] {
                let mut board = MemoryBoard::default();
                board.restore(board.change_count(), &vec![item(&[(ty, payload)])])?;
                let mut clipboard = Clipboard::default();
                let write = clipboard
                    .begin(&mut board, "dictated text", true, || true)?
                    .expect("best-effort paste should proceed when snapshot exceeds budget");
                assert!(write.original.is_none());
                assert!(!write.restore);
                assert!(board.owns(write.count, Some("dictated text")));
            }
            Ok(())
        })
    }

    #[test]
    fn no_restore_skips_snapshot_and_leaves_clipboard_untouched_on_rollback() -> Result<()> {
        autoreleasepool(|_| {
            let mut board = MemoryBoard {
                forbid_snapshot: true,
                ..MemoryBoard::default()
            };
            board.write("old clipboard")?;
            let mut clipboard = Clipboard::default();
            let write = clipboard
                .begin(&mut board, "transcript", false, || true)?
                .unwrap();
            assert!(write.original.is_none());
            assert!(board.owns(write.count, Some("transcript")));
            clipboard.rollback(&mut board, write.original, write.count, Some(write.text))?;
            assert!(board.owns(write.count, Some("transcript")));
            assert!(!clipboard.is_pending());
            Ok(())
        })
    }

    #[test]
    fn new_paste_waits_until_grace_even_when_restore_is_disabled() -> Result<()> {
        autoreleasepool(|_| {
            let mut board = MemoryBoard::default();
            let mut clipboard = Clipboard::default();
            let (wake, scheduler) = async_channel::bounded(1);
            clipboard.set_wake(wake);
            let start = Instant::now();
            let write = clipboard
                .begin(&mut board, "first", false, || true)?
                .unwrap();
            let posted = start + Duration::from_millis(50);
            clipboard.posted(write, posted);
            assert_eq!(scheduler.try_recv(), Ok(()));
            assert!(clipboard.next_tick_delay().unwrap() <= OWNER_POLL);
            clipboard.tick_grace(&mut board, posted + GRACE - Duration::from_millis(1));
            assert!(
                clipboard
                    .begin(&mut board, "too early", false, || true)?
                    .is_none()
            );
            assert!(board.owns(board.change_count(), Some("first")));
            clipboard.tick_grace(&mut board, posted + GRACE);
            assert!(!clipboard.is_pending());
            assert!(
                clipboard
                    .begin(&mut board, "next", true, || true)?
                    .is_some()
            );
            Ok(())
        })
    }

    #[test]
    fn compatibility_cancellation_restores_before_any_post() -> Result<()> {
        autoreleasepool(|_| {
            let data = tempfile::tempdir()?;
            let (_driver, commands, _ui) = crate::bridge::BackendDriver::start(
                vocal_more_backend::application::Options::new(data.path().into()),
            )?;
            let mut board = MemoryBoard::default();
            board.write("original")?;
            let (wake, _scheduler) = async_channel::bounded(1);
            let mut clipboard = Clipboard::default();
            clipboard.set_wake(wake);
            clipboard.fixture_read = Some(Rc::new(|_| panic!("cancelled keyboard post")));
            commands.request("cancel", serde_json::json!({}));
            assert!(
                !clipboard
                    .paste_on(
                        &mut board,
                        &commands,
                        "unposted",
                        PasteOptions {
                            restore: true,
                            native_fast: false,
                            session: (0, 0),
                            target: TargetBinding::Blocked("keyboard post substituted by fixture"),
                        }
                    )?
                    .pasted
            );
            assert!(!clipboard.is_delivering());
            assert_eq!(board.read_text().as_deref(), Some("original"));
            Ok(())
        })
    }

    #[test]
    fn back_to_back_paste_supersedes_lingering_grace_timer_immediately() -> Result<()> {
        autoreleasepool(|_| {
            let data = tempfile::tempdir()?;
            let (_driver, commands, _ui) = crate::bridge::BackendDriver::start(
                vocal_more_backend::application::Options::new(data.path().into()),
            )?;
            let mut board = MemoryBoard::default();
            board.write("original")?;
            let (wake, _scheduler) = async_channel::bounded(4);
            let mut clipboard = Clipboard::default();
            clipboard.set_wake(wake);
            clipboard.fixture_read = Some(Rc::new(|_| {}));
            assert!(
                clipboard
                    .paste_on(
                        &mut board,
                        &commands,
                        "first utterance",
                        PasteOptions {
                            restore: true,
                            native_fast: true,
                            session: (0, 0),
                            target: TargetBinding::PidAndWindow(crate::delivery::Foreground::cg(
                                10, 1
                            )),
                        }
                    )?
                    .pasted
            );
            assert!(clipboard.is_pending());
            // Immediately trigger a second dictation paste while the first grace timer is active.
            assert!(
                clipboard
                    .paste_on(
                        &mut board,
                        &commands,
                        "second utterance",
                        PasteOptions {
                            restore: true,
                            native_fast: true,
                            session: (0, 0),
                            target: TargetBinding::PidAndWindow(crate::delivery::Foreground::cg(
                                10, 1
                            )),
                        }
                    )?
                    .pasted
            );
            assert_eq!(board.read_text().as_deref(), Some("second utterance"));
            // When the second paste's grace timer expires, the user's TRUE original
            // clipboard ("original") is restored rather than "first utterance".
            clipboard.tick_grace(&mut board, Instant::now() + GRACE + Duration::from_secs(1));
            assert_eq!(board.read_text().as_deref(), Some("original"));
            Ok(())
        })
    }

    #[test]
    fn restore_retry_never_takes_a_later_owner_and_is_bounded() -> Result<()> {
        autoreleasepool(|_| {
            for external in [true, false] {
                let mut board = MemoryBoard::default();
                board.write("original")?;
                let mut clipboard = Clipboard::default();
                let (wake, scheduler) = async_channel::bounded(1);
                clipboard.set_wake(wake);
                let write = clipboard
                    .begin(&mut board, "pasted", true, || true)?
                    .unwrap();
                let now = Instant::now();
                clipboard.posted(write, now);
                assert_eq!(scheduler.try_recv(), Ok(()));
                board.restore_failures = RETRIES + 1;
                clipboard.tick_grace(&mut board, now + GRACE);
                assert_eq!(scheduler.try_recv(), Ok(()));
                if external {
                    board.write("new owner")?;
                }
                for retry in 1..=u32::from(RETRIES) {
                    clipboard.tick_grace(&mut board, now + GRACE + RETRY_DELAY * retry);
                }
                assert!(!clipboard.is_pending());
                assert_eq!(clipboard.failed(), !external);
                if external {
                    assert_eq!(board.read_text().as_deref(), Some("new owner"));
                }
            }
            Ok(())
        })
    }

    #[test]
    fn fast_path_wakes_the_scheduler_and_external_owner_ends_grace() -> Result<()> {
        autoreleasepool(|_| {
            let data = tempfile::tempdir()?;
            let (_driver, commands, _ui) = crate::bridge::BackendDriver::start(
                vocal_more_backend::application::Options::new(data.path().into()),
            )?;
            let (wake, scheduler) = async_channel::bounded(1);
            let mut clipboard = Clipboard::default();
            clipboard.set_wake(wake);
            let called = Rc::new(Cell::new(false));
            let received = called.clone();
            clipboard.fixture_read = Some(Rc::new(move |text| {
                assert_eq!(text, "fixture");
                received.set(true);
            }));
            let target = TargetBinding::Blocked("keyboard post substituted by fixture");
            let mut board = MemoryBoard::default();
            assert!(
                clipboard
                    .paste_on(
                        &mut board,
                        &commands,
                        "fixture",
                        PasteOptions {
                            restore: true,
                            native_fast: true,
                            session: (0, 0),
                            target,
                        }
                    )?
                    .pasted
            );
            assert!(called.get());
            assert_eq!(scheduler.try_recv(), Ok(()));
            assert!(clipboard.is_pending());
            board.write("external")?;
            let external = board.change_count();
            clipboard.tick_grace(&mut board, Instant::now());
            assert!(!clipboard.is_pending());
            assert!(board.owns(external, Some("external")));
            Ok(())
        })
    }
}
