// SPDX-License-Identifier: GPL-3.0-only
use super::{class, ffi, ns};
use anyhow::{Context, Result, bail};
use objc2::{
    msg_send,
    rc::{Retained, autoreleasepool},
    runtime::{AnyClass, AnyObject},
};
use objc2_core_foundation::{CFRetained, CGRect};
use objc2_core_graphics::CGImage;
use objc2_foundation::NSArray;
use std::{
    ptr,
    sync::{OnceLock, mpsc},
    time::{Duration, Instant},
};

pub use vocal_more_core::runtime::MAX_SCREEN_JPEG_BYTES as MAX_JPEG_BYTES;
const FINGERPRINT_DIM: usize = 16;
pub const FINGERPRINT_LEN: usize = FINGERPRINT_DIM * FINGERPRINT_DIM;

const K_CG_WINDOW_LIST_OPTION_ON_SCREEN_ONLY: u32 = 1 << 0;
const K_CG_WINDOW_LIST_EXCLUDE_DESKTOP_ELEMENTS: u32 = 1 << 4;
const K_CF_NUMBER_SINT64_TYPE: isize = 4;

#[derive(Clone, Debug)]
pub struct CapturedFrame {
    pub jpeg: Vec<u8>,
    pub fingerprint: Option<[u8; FINGERPRINT_LEN]>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ScreenSource {
    Window(u32),
    WindowCrop(u32),
}

pub(crate) type ScreenFingerprint = (ScreenSource, [u8; FINGERPRINT_LEN]);

/// Captures the active window at the target size. If the window can't be
/// isolated, try the CoreGraphics crop on its containing display. Invoke
/// from a worker: native enumeration and capture have a shared deadline.
pub fn capture_screen(request_permission: bool) -> Result<CapturedFrame> {
    capture_changed_screen(request_permission, None)?.context("未能读取当前屏幕画面")
}

pub fn capture_changed_screen(
    request_permission: bool,
    previous: Option<&[u8; FINGERPRINT_LEN]>,
) -> Result<Option<CapturedFrame>> {
    capture_frame(request_permission, |_, luma| {
        previous.is_some_and(|old| frames_visually_similar(old, luma))
    })
    .map(|frame| frame.map(|(frame, _)| frame))
}

pub(crate) fn capture_context_frame(
    request_permission: bool,
    previous: Option<&ScreenFingerprint>,
) -> Result<Option<(CapturedFrame, ScreenSource)>> {
    capture_frame(request_permission, |source, luma| {
        previous.is_some_and(|(old_source, old_luma)| {
            *old_source == source && frames_visually_similar(old_luma, luma)
        })
    })
}

fn capture_frame(
    request_permission: bool,
    unchanged: impl FnOnce(ScreenSource, &[u8; FINGERPRINT_LEN]) -> bool,
) -> Result<Option<(CapturedFrame, ScreenSource)>> {
    autoreleasepool(|_| unsafe {
        let target = frontmost_window();
        if target.is_none() {
            return Ok(None);
        }
        if !ffi::CGPreflightScreenCaptureAccess() {
            if request_permission {
                ffi::CGRequestScreenCaptureAccess();
            }
            bail!(
                "需要屏幕录制权限；请在系统设置 → 隐私与安全性 → 屏幕录制中允许 Vocal More，然后重试"
            );
        }
        let Some((image, source)) =
            capture_focused(target, frontmost_window, capture_window, |bounds| {
                capture_cropped_display(bounds)
            })
        else {
            return Ok(None);
        };
        let source_width = ffi::CGImageGetWidth(image.as_ptr());
        let source_height = ffi::CGImageGetHeight(image.as_ptr());
        let (width, height) =
            scaled_dimensions(source_width, source_height).context("屏幕截图尺寸无效")?;
        let space = ffi::Owned::from_create(ffi::CGColorSpaceCreateDeviceRGB())
            .context("无法创建屏幕色彩空间")?;
        let fingerprint = compute_fingerprint(image.as_ptr(), space.as_ptr());
        if fingerprint
            .as_ref()
            .is_some_and(|luma| unchanged(source, luma))
        {
            return Ok(None);
        }
        let jpeg = fit_jpeg(|scale, quality| {
            let jpeg = encode_jpeg(
                image.as_ptr(),
                space.as_ptr(),
                width,
                height,
                scale,
                quality,
            )?;
            let size = jpeg_len(&jpeg);
            Ok((jpeg, size))
        })?;
        let length = jpeg_len(&jpeg);
        anyhow::ensure!(length >= 3, "屏幕帧 JPEG 编码失败");
        let bytes = std::slice::from_raw_parts(ffi::CFDataGetBytePtr(jpeg.as_ptr()), length);
        anyhow::ensure!(
            bytes.starts_with(&[0xff, 0xd8, 0xff]),
            "屏幕帧 JPEG 编码失败"
        );
        Ok(Some((
            CapturedFrame {
                jpeg: bytes.to_vec(),
                fingerprint,
            },
            source,
        )))
    })
}

fn jpeg_len(data: &ffi::Owned) -> usize {
    unsafe { ffi::CFDataGetLength(data.as_ptr()) as usize }
}

fn fit_jpeg<T>(mut encode: impl FnMut(f64, f64) -> Result<(T, usize)>) -> Result<T> {
    const DEFAULT_QUALITY: f64 = 0.76;
    let (first, bytes) = encode(1.0, DEFAULT_QUALITY)?;
    if bytes <= MAX_JPEG_BYTES {
        return Ok(first);
    }
    drop(first);
    let ratio = MAX_JPEG_BYTES as f64 / bytes as f64;
    // JPEG size roughly tracks pixel area and changes with quality. Share
    // the reduction between them, with headroom for high-detail screens.
    let scale = (0.94 * ratio.powf(0.35)).clamp(0.30, 0.95);
    let quality = (DEFAULT_QUALITY * ratio.powf(0.30)).clamp(0.42, 0.72);
    let (second, bytes) = encode(scale, quality)?;
    if bytes <= MAX_JPEG_BYTES {
        return Ok(second);
    }
    drop(second);
    let fallback_scale = scale * (0.75 * (MAX_JPEG_BYTES as f64 / bytes as f64).sqrt());
    let (fallback, bytes) = encode(fallback_scale, 0.34)?;
    anyhow::ensure!(
        bytes <= MAX_JPEG_BYTES,
        "屏幕内容过于复杂，无法压缩到模型的 190 KiB 限制"
    );
    Ok(fallback)
}

fn encode_jpeg(
    image: ffi::Ref,
    space: ffi::Ref,
    width: usize,
    height: usize,
    scale: f64,
    quality: f64,
) -> Result<ffi::Owned> {
    let w = (width as f64 * scale).round().max(1.0) as usize;
    let h = (height as f64 * scale).round().max(1.0) as usize;
    unsafe {
        let scaled = if w == ffi::CGImageGetWidth(image) && h == ffi::CGImageGetHeight(image) {
            ffi::Owned::retain(image).context("无法读取截图")?
        } else {
            let context = ffi::Owned::from_create(ffi::CGBitmapContextCreate(
                ptr::null_mut(),
                w,
                h,
                8,
                w * 4,
                space,
                1,
            ))
            .context("无法创建屏幕图像缓冲区")?;
            ffi::CGContextSetInterpolationQuality(context.as_ptr(), 3);
            ffi::CGContextDrawImage(
                context.as_ptr(),
                ffi::Rect {
                    origin: ffi::Point { x: 0.0, y: 0.0 },
                    size: ffi::Size {
                        width: w as f64,
                        height: h as f64,
                    },
                },
                image,
            );
            ffi::Owned::from_create(ffi::CGBitmapContextCreateImage(context.as_ptr()))
                .context("无法缩放屏幕图像")?
        };
        let data = ffi::Owned::from_create(ffi::CFDataCreateMutable(ptr::null(), 0))
            .context("无法创建 JPEG 缓冲区")?;
        let destination = ffi::Owned::from_create(ffi::CGImageDestinationCreateWithData(
            data.as_ptr(),
            (&*ns("public.jpeg") as *const objc2_foundation::NSString).cast(),
            1,
            ptr::null(),
        ))
        .context("无法创建 JPEG 编码器")?;
        let number: Retained<AnyObject> = msg_send![class(c"NSNumber"),numberWithDouble:quality];
        let key = ffi::kCGImageDestinationLossyCompressionQuality;
        let value = Retained::as_ptr(&number).cast();
        let properties = ffi::Owned::from_create(ffi::CFDictionaryCreate(
            ptr::null(),
            &key,
            &value,
            1,
            ffi::kCFTypeDictionaryKeyCallBacks.as_ptr().cast(),
            ffi::kCFTypeDictionaryValueCallBacks.as_ptr().cast(),
        ))
        .context("无法创建 JPEG 参数")?;
        ffi::CGImageDestinationAddImage(destination.as_ptr(), scaled.as_ptr(), properties.as_ptr());
        anyhow::ensure!(
            ffi::CGImageDestinationFinalize(destination.as_ptr()),
            "屏幕帧 JPEG 编码失败"
        );
        Ok(data)
    }
}

/// Returns true when two 16x16 luma fingerprints are visually nearly identical
/// (e.g. static screen or a blinking cursor), so periodic uploads can be skipped.
fn frames_visually_similar(a: &[u8; FINGERPRINT_LEN], b: &[u8; FINGERPRINT_LEN]) -> bool {
    let mut total_diff = 0_u32;
    let mut changed_cells = 0_usize;
    for (&lhs, &rhs) in a.iter().zip(b.iter()) {
        let diff = lhs.abs_diff(rhs);
        total_diff += diff as u32;
        if diff >= 12 {
            changed_cells += 1;
        }
    }
    let mean_diff = total_diff as f64 / FINGERPRINT_LEN as f64;
    mean_diff < 3.0 && changed_cells <= 4
}

unsafe fn compute_fingerprint(image: ffi::Ref, space: ffi::Ref) -> Option<[u8; FINGERPRINT_LEN]> {
    let mut rgba = [0u8; FINGERPRINT_DIM * FINGERPRINT_DIM * 4];
    let ctx = unsafe {
        ffi::Owned::from_create(ffi::CGBitmapContextCreate(
            rgba.as_mut_ptr().cast(),
            FINGERPRINT_DIM,
            FINGERPRINT_DIM,
            8,
            FINGERPRINT_DIM * 4,
            space,
            1, // kCGImageAlphaPremultipliedLast
        ))
    }?;
    unsafe {
        ffi::CGContextSetInterpolationQuality(ctx.as_ptr(), 1);
        ffi::CGContextDrawImage(
            ctx.as_ptr(),
            ffi::Rect {
                origin: ffi::Point { x: 0.0, y: 0.0 },
                size: ffi::Size {
                    width: FINGERPRINT_DIM as f64,
                    height: FINGERPRINT_DIM as f64,
                },
            },
            image,
        );
    }
    drop(ctx);
    let mut luma = [0u8; FINGERPRINT_LEN];
    for (idx, px) in rgba.as_chunks::<4>().0.iter().enumerate() {
        // Rec. 601 integer luma approximation
        let y = ((77 * px[0] as u32) + (150 * px[1] as u32) + (29 * px[2] as u32)) >> 8;
        luma[idx] = y as u8;
    }
    Some(luma)
}

fn capture_focused<T>(
    target: Option<FocusedWindow>,
    mut focus: impl FnMut() -> Option<FocusedWindow>,
    capture_window: impl FnOnce(u32) -> Option<T>,
    capture_crop: impl FnOnce(ffi::Rect) -> Option<T>,
) -> Option<(T, ScreenSource)> {
    let target = target?;
    let image = capture_window(target.id);
    // Enumeration and capture are asynchronous. Validate the target again
    // before using its pixels or cropping the current visible window bounds.
    let current = focus().filter(|window| window.id == target.id)?;
    if let Some(image) = image {
        return Some((image, ScreenSource::Window(target.id)));
    }
    let image = capture_crop(current.bounds)?;
    // A composited crop is only valid for the same, unmoved focused window.
    let after = focus()?;
    (after.id == current.id && after.bounds == current.bounds)
        .then_some((image, ScreenSource::WindowCrop(current.id)))
}

// Keep the framework resident: ScreenCaptureKit can invoke a copied block
// after our deadline. Only the worker waits, and both native stages share it.
fn capture_window(id: u32) -> Option<ffi::Owned> {
    static AVAILABLE: OnceLock<bool> = OnceLock::new();
    if !AVAILABLE.get_or_init(|| unsafe {
        !ffi::dlopen(
            c"/System/Library/Frameworks/ScreenCaptureKit.framework/ScreenCaptureKit".as_ptr(),
            1, // RTLD_LAZY
        )
        .is_null()
    }) {
        return None;
    }
    let content_class = AnyClass::get(c"SCShareableContent")?;
    let screenshot_class = AnyClass::get(c"SCScreenshotManager")?;
    let filter_class = AnyClass::get(c"SCContentFilter")?;
    let config_class = AnyClass::get(c"SCStreamConfiguration")?;
    let deadline = Instant::now() + Duration::from_secs(2);
    let (sender, receiver) = mpsc::sync_channel(1);
    let listed = block2::RcBlock::new(move |content: *mut AnyObject, _: *mut AnyObject| {
        let window = (|| {
            if content.is_null() || Instant::now() >= deadline {
                return None;
            }
            let windows: Retained<NSArray<AnyObject>> = unsafe { msg_send![&*content, windows] };
            windows.iter().find(|window| unsafe {
                let window_id: u32 = msg_send![&**window, windowID];
                window_id == id
            })
        })();
        let Some(window) = window else {
            let _ = sender.try_send(None);
            return;
        };
        unsafe {
            let frame: CGRect = msg_send![&*window, frame];
            let filter: objc2::rc::Allocated<AnyObject> = msg_send![filter_class, alloc];
            let filter: Option<Retained<AnyObject>> =
                msg_send![filter, initWithDesktopIndependentWindow: &*window];
            let Some(filter) = filter else {
                let _ = sender.try_send(None);
                return;
            };
            let scale: f32 = msg_send![&*filter, pointPixelScale];
            let Some((width, height)) =
                window_capture_dimensions(frame.size.width, frame.size.height, scale)
            else {
                let _ = sender.try_send(None);
                return;
            };
            let config: Retained<AnyObject> = msg_send![config_class, new];
            let _: () = msg_send![&*config, setWidth: width];
            let _: () = msg_send![&*config, setHeight: height];
            let _: () = msg_send![&*config, setShowsCursor: false];
            let _: () = msg_send![&*config, setIgnoreShadowsSingleWindow: true];
            let sender = sender.clone();
            let captured = block2::RcBlock::new(move |image: *mut CGImage, _: *mut AnyObject| {
                let image = ptr::NonNull::new(image).map(|image| CFRetained::retain(image));
                let _ = sender.try_send(image);
            });
            let _: () = msg_send![screenshot_class, captureImageWithFilter: &*filter,
                configuration: &*config, completionHandler: &*captured];
        }
    });
    unsafe {
        let _: () = msg_send![content_class, getShareableContentExcludingDesktopWindows: true,
            onScreenWindowsOnly: true, completionHandler: &*listed];
    }
    let image = receiver
        .recv_timeout(deadline.saturating_duration_since(Instant::now()))
        .ok()??;
    unsafe { ffi::Owned::retain(CFRetained::as_ptr(&image).as_ptr().cast()) }
}

unsafe fn capture_cropped_display(bounds: ffi::Rect) -> Option<ffi::Owned> {
    let mut display_ids = [0u32; 8];
    let mut count = 0u32;
    let err = unsafe {
        ffi::CGGetDisplaysWithRect(
            bounds,
            display_ids.len() as u32,
            display_ids.as_mut_ptr(),
            &mut count,
        )
    };
    if err != 0 {
        return None;
    }
    let displays: Vec<_> = display_ids
        .iter()
        .take(count as usize)
        .map(|&id| (id, unsafe { ffi::CGDisplayBounds(id) }))
        .collect();
    let (display_id, crop) = select_capture_region(bounds, &displays)?;
    unsafe { ffi::Owned::from_create(ffi::CGDisplayCreateImageForRect(display_id, crop)) }
}

#[derive(Clone, Copy)]
struct FocusedWindow {
    id: u32,
    bounds: ffi::Rect,
}

fn frontmost_window() -> Option<FocusedWindow> {
    let workspace: Option<Retained<AnyObject>> =
        unsafe { msg_send![class(c"NSWorkspace"), sharedWorkspace] };
    let front_app: Option<Retained<AnyObject>> =
        workspace.and_then(|ws| unsafe { msg_send![&*ws, frontmostApplication] });
    let front_pid: i32 = front_app
        .map(|app| unsafe { msg_send![&*app, processIdentifier] })
        .unwrap_or(0);
    let front_pid = external_foreground_pid(front_pid, std::process::id() as i32)?;

    let list = unsafe {
        ffi::Owned::from_create(ffi::CGWindowListCopyWindowInfo(
            K_CG_WINDOW_LIST_OPTION_ON_SCREEN_ONLY | K_CG_WINDOW_LIST_EXCLUDE_DESKTOP_ELEMENTS,
            0,
        ))
    }?;
    let count = unsafe { ffi::CFArrayGetCount(list.as_ptr()) };
    let pid_key = ns("kCGWindowOwnerPID");
    let layer_key = ns("kCGWindowLayer");
    let bounds_key = ns("kCGWindowBounds");

    let number_key = ns("kCGWindowNumber");
    let mut normal_windows = Vec::new();
    for idx in 0..count {
        let dict = unsafe { ffi::CFArrayGetValueAtIndex(list.as_ptr(), idx) };
        if dict.is_null() {
            continue;
        }
        let layer = unsafe {
            dict_i64(
                dict,
                (&*layer_key as *const objc2_foundation::NSString).cast(),
            )
        }
        .unwrap_or(-1);
        if layer != 0 {
            continue;
        }
        let pid = unsafe {
            dict_i64(
                dict,
                (&*pid_key as *const objc2_foundation::NSString).cast(),
            )
        }
        .unwrap_or(0) as i32;
        if pid != front_pid {
            continue;
        }
        let bounds_dict = unsafe {
            ffi::CFDictionaryGetValue(
                dict,
                (&*bounds_key as *const objc2_foundation::NSString).cast(),
            )
        };
        if bounds_dict.is_null() {
            continue;
        }
        let mut rect = ffi::Rect {
            origin: ffi::Point { x: 0.0, y: 0.0 },
            size: ffi::Size {
                width: 0.0,
                height: 0.0,
            },
        };
        if !unsafe { ffi::CGRectMakeWithDictionaryRepresentation(bounds_dict, &mut rect) } {
            continue;
        }
        let id = unsafe {
            dict_i64(
                dict,
                (&*number_key as *const objc2_foundation::NSString).cast(),
            )
        }
        .and_then(|number| u32::try_from(number).ok())
        .filter(|id| *id != 0);
        if let Some(id) = id
            && valid_window_bounds(rect)
        {
            normal_windows.push(FocusedWindow { id, bounds: rect });
        }
    }
    // CG supplies the window ID without a private AX SPI. Resolve an
    // ambiguous stacking order with the app's actual focused AX window.
    let front = *normal_windows.first()?;
    if normal_windows.len() > 1
        && let Some(bounds) = super::accessibility::focused_window_bounds(front_pid)
        && let Some(focused) = normal_windows
            .into_iter()
            .find(|window| matching_bounds(window.bounds, bounds))
    {
        return Some(focused);
    }
    Some(front)
}

fn external_foreground_pid(pid: i32, own_pid: i32) -> Option<i32> {
    (pid > 0 && pid != own_pid).then_some(pid)
}

fn valid_window_bounds(bounds: ffi::Rect) -> bool {
    bounds.origin.x.is_finite()
        && bounds.origin.y.is_finite()
        && positive_dimension(bounds.size.width)
        && positive_dimension(bounds.size.height)
}

fn positive_dimension(value: f64) -> bool {
    value.is_finite() && value > 0.0
}

fn window_capture_dimensions(width: f64, height: f64, scale: f32) -> Option<(usize, usize)> {
    if !positive_dimension(width) || !positive_dimension(height) {
        return None;
    }
    let scale = f64::from(scale.max(1.0));
    scaled_dimensions(
        (width * scale).round().max(1.0) as usize,
        (height * scale).round().max(1.0) as usize,
    )
}

fn matching_bounds(window: ffi::Rect, focused: ffi::Rect) -> bool {
    [
        window.origin.x - focused.origin.x,
        window.origin.y - focused.origin.y,
        window.size.width - focused.size.width,
        window.size.height - focused.size.height,
    ]
    .into_iter()
    .all(|difference| difference.abs() <= 2.0)
}

/// The WindowServer reports stacking order, not which window accepts keys.
pub(super) fn front_window_id(pid: i32) -> Option<u32> {
    let list = unsafe {
        ffi::Owned::from_create(ffi::CGWindowListCopyWindowInfo(
            K_CG_WINDOW_LIST_OPTION_ON_SCREEN_ONLY | K_CG_WINDOW_LIST_EXCLUDE_DESKTOP_ELEMENTS,
            0,
        ))
    }?;
    let owner = ns("kCGWindowOwnerPID");
    let layer = ns("kCGWindowLayer");
    let number = ns("kCGWindowNumber");
    let key =
        |string: &objc2_foundation::NSString| (string as *const objc2_foundation::NSString).cast();
    let overlays = if i32::try_from(std::process::id()).ok() == Some(pid) {
        own_non_key_windows()
    } else {
        Vec::new()
    };
    let windows = (0..unsafe { ffi::CFArrayGetCount(list.as_ptr()) }).filter_map(|index| unsafe {
        let window = ffi::CFArrayGetValueAtIndex(list.as_ptr(), index);
        if window.is_null() || dict_i64(window, key(&owner)) != Some(i64::from(pid)) {
            return None;
        }
        let id = dict_i64(window, key(&number))
            .and_then(|number| u32::try_from(number).ok())
            .filter(|id| *id != 0);
        Some((id, dict_i64(window, key(&layer))))
    });
    unambiguous_front_window(windows, &overlays)
}

fn own_non_key_windows() -> Vec<u32> {
    let app: Retained<AnyObject> = unsafe { msg_send![class(c"NSApplication"), sharedApplication] };
    let windows: Retained<objc2_foundation::NSArray<AnyObject>> =
        unsafe { msg_send![&*app, windows] };
    windows
        .iter()
        .filter_map(|window| {
            let can_become_key: bool = unsafe { msg_send![&*window, canBecomeKeyWindow] };
            let is_key: bool = unsafe { msg_send![&*window, isKeyWindow] };
            if can_become_key || is_key {
                return None;
            }
            let number: isize = unsafe { msg_send![&*window, windowNumber] };
            u32::try_from(number).ok()
        })
        .collect()
}

fn unambiguous_front_window(
    windows: impl IntoIterator<Item = (Option<u32>, Option<i64>)>,
    overlays: &[u32],
) -> Option<u32> {
    let mut front = None;
    for (id, layer) in windows {
        if id.is_some_and(|id| overlays.contains(&id)) {
            continue;
        }
        match layer? {
            layer if layer < 0 => {}
            0 => {
                let id = id?;
                front.get_or_insert(id);
            }
            // A floating or status-level panel can become key without moving normal windows.
            _ => return None,
        }
    }
    front
}

#[cfg(feature = "ui-test")]
pub(crate) fn window_is_onscreen(window_number: i64) -> bool {
    let Some(list) = (unsafe {
        ffi::Owned::from_create(ffi::CGWindowListCopyWindowInfo(
            K_CG_WINDOW_LIST_OPTION_ON_SCREEN_ONLY,
            0,
        ))
    }) else {
        return false;
    };
    let window_key = ns("kCGWindowNumber");
    let pid_key = ns("kCGWindowOwnerPID");
    let pid = i64::from(std::process::id());
    (0..unsafe { ffi::CFArrayGetCount(list.as_ptr()) }).any(|idx| unsafe {
        let entry = ffi::CFArrayGetValueAtIndex(list.as_ptr(), idx);
        !entry.is_null()
            && dict_i64(
                entry,
                (&*window_key as *const objc2_foundation::NSString).cast(),
            ) == Some(window_number)
            && dict_i64(
                entry,
                (&*pid_key as *const objc2_foundation::NSString).cast(),
            ) == Some(pid)
    })
}

unsafe fn dict_i64(dict: ffi::Ref, key: ffi::Ref) -> Option<i64> {
    let raw = unsafe { ffi::CFDictionaryGetValue(dict, key) };
    if raw.is_null() || unsafe { ffi::CFGetTypeID(raw) != ffi::CFNumberGetTypeID() } {
        return None;
    }
    let mut out = 0_i64;
    if unsafe { ffi::CFNumberGetValue(raw, K_CF_NUMBER_SINT64_TYPE, (&mut out as *mut i64).cast()) }
    {
        Some(out)
    } else {
        None
    }
}

fn rect_intersection(a: ffi::Rect, b: ffi::Rect) -> Option<ffi::Rect> {
    let x1 = a.origin.x.max(b.origin.x);
    let y1 = a.origin.y.max(b.origin.y);
    let x2 = (a.origin.x + a.size.width).min(b.origin.x + b.size.width);
    let y2 = (a.origin.y + a.size.height).min(b.origin.y + b.size.height);
    let width = x2 - x1;
    let height = y2 - y1;
    (width > 0.0 && height > 0.0).then_some(ffi::Rect {
        origin: ffi::Point { x: x1, y: y1 },
        size: ffi::Size { width, height },
    })
}

/// Chooses the visible portion of the window on the display with the largest
/// intersection. Convert the intersection to display-local coordinates.
fn select_capture_region(
    window: ffi::Rect,
    displays: &[(u32, ffi::Rect)],
) -> Option<(u32, ffi::Rect)> {
    let (display_id, bounds, inter, _) = displays
        .iter()
        .filter_map(|&(id, bounds)| {
            let inter = rect_intersection(window, bounds)?;
            let area = inter.size.width * inter.size.height;
            Some((id, bounds, inter, area))
        })
        .max_by(|a, b| a.3.total_cmp(&b.3))?;
    let local = ffi::Rect {
        origin: ffi::Point {
            x: inter.origin.x - bounds.origin.x,
            y: inter.origin.y - bounds.origin.y,
        },
        size: inter.size,
    };
    Some((display_id, local))
}

fn scaled_dimensions(width: usize, height: usize) -> Option<(usize, usize)> {
    if width == 0 || height == 0 {
        return None;
    }
    let scale = 1.0_f64
        .min(1280.0 / width as f64)
        .min(720.0 / height as f64);
    Some((
        (width as f64 * scale).round().max(1.0) as usize,
        (height as f64 * scale).round().max(1.0) as usize,
    ))
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_higher_layer_window_blocks_the_same_pid_even_behind_the_candidate() {
        let normal = (Some(10), Some(0));
        for layer in [3, 8, 25] {
            let panel = (Some(20), Some(layer));
            assert_eq!(unambiguous_front_window([normal, panel], &[]), None);
            assert_eq!(unambiguous_front_window([panel, normal], &[]), None);
            assert_eq!(unambiguous_front_window([panel], &[]), None);
            assert_eq!(unambiguous_front_window([panel, normal], &[20]), Some(10));
        }
        assert_eq!(unambiguous_front_window([normal, (None, None)], &[]), None);
        assert_eq!(
            unambiguous_front_window([normal, (Some(11), Some(0))], &[]),
            Some(10)
        );
    }

    #[test]
    fn desktop_layers_below_zero_do_not_veto_normal_windows() {
        let normal = (Some(10), Some(0));
        let desktop = (Some(20), Some(-1));
        assert_eq!(unambiguous_front_window([normal, desktop], &[]), Some(10));
        assert_eq!(unambiguous_front_window([desktop, normal], &[]), Some(10));
    }

    use super::*;

    fn rect(x: f64, y: f64, width: f64, height: f64) -> ffi::Rect {
        ffi::Rect {
            origin: ffi::Point { x, y },
            size: ffi::Size { width, height },
        }
    }

    #[test]
    fn oversized_prediction_uses_one_smaller_fallback() {
        let mut attempts = Vec::new();
        let result = fit_jpeg(|scale, quality| {
            attempts.push((scale, quality));
            let bytes =
                [MAX_JPEG_BYTES * 2, MAX_JPEG_BYTES + 1, MAX_JPEG_BYTES][attempts.len() - 1];
            Ok((attempts.len(), bytes))
        })
        .unwrap();
        assert_eq!(result, 3);
        assert_eq!(attempts[0], (1.0, 0.76));
        assert!(
            attempts
                .windows(2)
                .all(|pair| pair[1].0 < pair[0].0 && pair[1].1 < pair[0].1)
        );
    }

    #[test]
    fn bounds_preserve_aspect_without_upscaling() {
        assert_eq!(scaled_dimensions(3840, 2160), Some((1280, 720)));
        assert_eq!(scaled_dimensions(100, 200), Some((100, 200)));
        assert_eq!(scaled_dimensions(0, 200), None);
        assert_eq!(scaled_dimensions(1200, 1920), Some((450, 720)));
    }

    #[test]
    fn selects_secondary_display_and_local_crop_for_active_window() {
        let displays = [
            (1, rect(0.0, 0.0, 1920.0, 1080.0)),
            (2, rect(1920.0, 0.0, 2560.0, 1440.0)),
        ];
        // Window sits mostly on the secondary display (id = 2)
        let (display, crop) =
            select_capture_region(rect(2100.0, 100.0, 1200.0, 900.0), &displays).unwrap();
        assert_eq!(display, 2);
        assert!((crop.origin.x - 180.0).abs() < 0.01);
        assert!((crop.origin.y - 100.0).abs() < 0.01);
        assert!((crop.size.width - 1200.0).abs() < 0.01);
        assert!((crop.size.height - 900.0).abs() < 0.01);
    }

    #[test]
    fn small_popup_is_captured_by_id_or_as_a_window_crop() {
        let bounds = rect(2000.0, 100.0, 120.0, 80.0);
        let target = FocusedWindow { id: 42, bounds };
        assert!(valid_window_bounds(bounds));
        assert_eq!(
            window_capture_dimensions(120.0, 80.0, 2.0),
            Some((240, 160))
        );
        assert_eq!(window_capture_dimensions(0.0, 80.0, 2.0), None);
        assert_eq!(
            capture_focused(
                Some(target),
                || Some(target),
                Some,
                |_| panic!("a successful isolated capture needs no crop"),
            ),
            Some((42, ScreenSource::Window(42))),
        );

        let displays = [
            (1, rect(0.0, 0.0, 1920.0, 1080.0)),
            (2, rect(1920.0, 0.0, 2560.0, 1440.0)),
        ];
        assert_eq!(
            capture_focused(
                Some(target),
                || Some(target),
                |_| None,
                |bounds| select_capture_region(bounds, &displays),
            ),
            Some((
                (2, rect(80.0, 100.0, 120.0, 80.0)),
                ScreenSource::WindowCrop(42)
            )),
        );
    }

    #[test]
    fn absent_or_own_foreground_target_skips_both_capture_paths() {
        for pid in [0, 7] {
            assert_eq!(
                capture_focused(
                    external_foreground_pid(pid, 7).map(|_| FocusedWindow {
                        id: 42,
                        bounds: rect(0.0, 0.0, 120.0, 80.0),
                    }),
                    || panic!("no initial target needs no focus recheck"),
                    |_| panic!("no external target may not reach window capture"),
                    |_| panic!("no external target may not reach display capture"),
                ),
                None::<((), _)>,
            );
        }
    }

    #[test]
    fn disappeared_target_or_failed_crop_skips_frame() {
        let target = FocusedWindow {
            id: 42,
            bounds: rect(0.0, 0.0, 120.0, 80.0),
        };
        assert_eq!(
            capture_focused(
                Some(target),
                || None,
                |_| Some(()),
                |_| panic!("a disappeared target may not reach display capture"),
            ),
            None
        );
        assert_eq!(
            capture_focused(
                Some(target),
                || Some(target),
                |_| None,
                |bounds| select_capture_region(bounds, &[])
            ),
            None
        );
        let moved = FocusedWindow {
            bounds: rect(160.0, 0.0, 120.0, 80.0),
            ..target
        };
        let mut focus = [Some(target), Some(moved)].into_iter();
        assert_eq!(
            capture_focused(
                Some(target),
                || focus.next().unwrap(),
                |_| None,
                |_| Some(())
            ),
            None
        );
    }

    #[test]
    fn frame_similarity_skips_static_and_blinking_cursor_but_detects_real_change() {
        let base = [100u8; FINGERPRINT_LEN];
        assert!(frames_visually_similar(&base, &base));

        let mut cursor_blink = base;
        cursor_blink[42] = 180;
        cursor_blink[43] = 150;
        assert!(frames_visually_similar(&base, &cursor_blink));

        let mut scrolled = base;
        for cell in &mut scrolled[..20] {
            *cell = 160;
        }
        assert!(!frames_visually_similar(&base, &scrolled));
    }
}
