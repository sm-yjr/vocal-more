// SPDX-License-Identifier: GPL-3.0-only
use super::{class, ffi, ns};
use anyhow::{Context, Result, bail};
use base64::{Engine as _, engine::general_purpose::STANDARD};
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
    pub jpeg_base64: String,
    pub fingerprint: Option<[u8; FINGERPRINT_LEN]>,
    pub bundle_id: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ScreenSource {
    Window(u32),
}

pub(crate) type ScreenFingerprint = (ScreenSource, [u8; FINGERPRINT_LEN]);

pub fn has_screen_capture_permission() -> bool {
    unsafe { ffi::CGPreflightScreenCaptureAccess() }
}

/// Captures the active window in isolation. Invoke from a worker because
/// native enumeration and capture have a shared deadline.
pub fn capture_screen(request_permission: bool) -> Result<CapturedFrame> {
    capture_changed_screen(request_permission, None)?.context("未能读取当前屏幕画面")
}

pub fn capture_changed_screen(
    request_permission: bool,
    previous: Option<&[u8; FINGERPRINT_LEN]>,
) -> Result<Option<CapturedFrame>> {
    capture_frame(request_permission, &[], |_, luma| {
        previous.is_some_and(|old| frames_visually_similar(old, luma))
    })
    .map(|frame| frame.map(|(frame, _)| frame))
}

pub(crate) fn capture_context_frame(
    request_permission: bool,
    previous: Option<&ScreenFingerprint>,
    excluded_bundle_ids: &[String],
) -> Result<Option<(CapturedFrame, ScreenSource)>> {
    capture_frame(request_permission, excluded_bundle_ids, |source, luma| {
        previous.is_some_and(|(old_source, old_luma)| {
            *old_source == source && frames_visually_similar(old_luma, luma)
        })
    })
}

fn capture_frame(
    request_permission: bool,
    excluded_bundle_ids: &[String],
    unchanged: impl FnOnce(ScreenSource, &[u8; FINGERPRINT_LEN]) -> bool,
) -> Result<Option<(CapturedFrame, ScreenSource)>> {
    autoreleasepool(|_| unsafe {
        let target = frontmost_window(excluded_bundle_ids);
        if target.is_none() {
            return Ok(None);
        }
        if !has_screen_capture_permission() {
            if request_permission {
                ffi::CGRequestScreenCaptureAccess();
            }
            bail!(
                "Screen Recording permission required (System Settings -> Privacy & Security -> Screen Recording)"
            );
        }
        let target_pid = target.as_ref().map(|w| w.pid);
        let target_bounds = target.as_ref().map(|w| w.bounds);
        let target_bundle_id = target.as_ref().and_then(|w| w.bundle_id.clone());
        let Some((image, source)) = capture_focused(
            target,
            || frontmost_window(excluded_bundle_ids),
            capture_window,
        ) else {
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
        let jpeg = encode_with_focused_roi_fallback(
            image.as_ptr(),
            space.as_ptr(),
            source_width,
            source_height,
            width,
            height,
            target_pid,
            target_bounds,
        )?;
        let length = jpeg_len(&jpeg);
        anyhow::ensure!(length >= 3, "屏幕帧 JPEG 编码失败");
        let bytes = std::slice::from_raw_parts(ffi::CFDataGetBytePtr(jpeg.as_ptr()), length);
        anyhow::ensure!(
            bytes.starts_with(&[0xff, 0xd8, 0xff]),
            "屏幕帧 JPEG 编码失败"
        );
        let jpeg_vec = bytes.to_vec();
        let jpeg_base64 = STANDARD.encode(&jpeg_vec);
        Ok(Some((
            CapturedFrame {
                jpeg: jpeg_vec,
                jpeg_base64,
                fingerprint,
                bundle_id: target_bundle_id,
            },
            source,
        )))
    })
}

fn jpeg_len(data: &ffi::Owned) -> usize {
    unsafe { ffi::CFDataGetLength(data.as_ptr()) as usize }
}

fn compute_focused_roi_rect(
    img_w: usize,
    img_h: usize,
    window_bounds: ffi::Rect,
    focused_bounds: ffi::Rect,
) -> Option<ffi::Rect> {
    if img_w < 1200 && img_h < 800 {
        return None;
    }
    if window_bounds.size.width <= 1.0 || window_bounds.size.height <= 1.0 {
        return None;
    }
    let scale_x = img_w as f64 / window_bounds.size.width;
    let scale_y = img_h as f64 / window_bounds.size.height;
    let rel_x = (focused_bounds.origin.x - window_bounds.origin.x) * scale_x;
    let rel_y = (focused_bounds.origin.y - window_bounds.origin.y) * scale_y;
    let rel_w = focused_bounds.size.width * scale_x;
    let rel_h = focused_bounds.size.height * scale_y;

    let img_wf = img_w as f64;
    let img_hf = img_h as f64;
    if rel_x + rel_w <= 0.0 || rel_y + rel_h <= 0.0 || rel_x >= img_wf || rel_y >= img_hf {
        return None;
    }

    let center_x = (rel_x + rel_w * 0.5).clamp(0.0, img_wf);
    let center_y = (rel_y + rel_h * 0.5).clamp(0.0, img_hf);
    let min_w = 1200.0_f64.min(img_wf);
    let min_h = 800.0_f64.min(img_hf);
    let is_bottom_composer = rel_h < img_hf * 0.30 && center_y > img_hf * 0.62;
    let (target_w, target_h, y) = if is_bottom_composer {
        let target_w = (rel_w + 560.0).clamp(min_w, img_wf);
        let target_h = (img_hf * 0.80).clamp(min_h, img_hf);
        let bottom = (rel_y + rel_h + 40.0).min(img_hf);
        let y = (bottom - target_h).clamp(0.0, (img_hf - target_h).max(0.0));
        (target_w, target_h, y)
    } else {
        let target_w = (rel_w + 480.0).clamp(min_w, img_wf);
        let target_h = (rel_h + 360.0).clamp(min_h, img_hf);
        let y = (center_y - target_h * 0.5).clamp(0.0, (img_hf - target_h).max(0.0));
        (target_w, target_h, y)
    };

    // Skip cropping when the focused ROI already spans >=85% of the window area.
    if target_w * target_h >= img_wf * img_hf * 0.85 {
        return None;
    }

    let x = (center_x - target_w * 0.5).clamp(0.0, (img_wf - target_w).max(0.0));
    Some(ffi::Rect {
        origin: ffi::Point {
            x: x.floor(),
            y: y.floor(),
        },
        size: ffi::Size {
            width: target_w.floor().max(1.0),
            height: target_h.floor().max(1.0),
        },
    })
}

#[allow(clippy::too_many_arguments)]
fn encode_with_focused_roi_fallback(
    image: ffi::Ref,
    space: ffi::Ref,
    source_width: usize,
    source_height: usize,
    width: usize,
    height: usize,
    target_pid: Option<i32>,
    target_bounds: Option<ffi::Rect>,
) -> Result<ffi::Owned> {
    const DEFAULT_QUALITY: f64 = 0.80;
    let first = encode_jpeg(image, space, width, height, 1.0, DEFAULT_QUALITY)?;
    if jpeg_len(&first) <= MAX_JPEG_BYTES {
        return Ok(first);
    }
    drop(first);

    // Full-window capture exceeded 190 KiB: prefer a 1:1 legible crop around
    // the focused editor/chat pane before downscaling the entire window.
    if let (Some(pid), Some(win_bounds)) = (target_pid, target_bounds)
        && let Some(focused_bounds) = super::accessibility::focused_element_bounds(pid)
        && let Some(roi) =
            compute_focused_roi_rect(source_width, source_height, win_bounds, focused_bounds)
        && let Some(cropped) =
            unsafe { ffi::Owned::from_create(ffi::CGImageCreateWithImageInRect(image, roi)) }
    {
        let crop_w = unsafe { ffi::CGImageGetWidth(cropped.as_ptr()) };
        let crop_h = unsafe { ffi::CGImageGetHeight(cropped.as_ptr()) };
        if let Some((cw, ch)) = scaled_dimensions(crop_w, crop_h) {
            for q in [DEFAULT_QUALITY, 0.68] {
                if let Ok(encoded) = encode_jpeg(cropped.as_ptr(), space, cw, ch, 1.0, q)
                    && jpeg_len(&encoded) <= MAX_JPEG_BYTES
                {
                    return Ok(encoded);
                }
            }
        }
    }

    fit_jpeg(|scale, quality| {
        let jpeg = encode_jpeg(image, space, width, height, scale, quality)?;
        let size = jpeg_len(&jpeg);
        Ok((jpeg, size))
    })
}

fn fit_jpeg<T>(mut encode: impl FnMut(f64, f64) -> Result<(T, usize)>) -> Result<T> {
    const DEFAULT_QUALITY: f64 = 0.80;
    let (first, bytes) = encode(1.0, DEFAULT_QUALITY)?;
    if bytes <= MAX_JPEG_BYTES {
        return Ok(first);
    }
    drop(first);
    let ratio = MAX_JPEG_BYTES as f64 / bytes as f64;
    // JPEG size roughly tracks pixel area and changes with quality. Favor
    // resolution slightly so Retina UI and code text remain legible.
    let scale = (0.96 * ratio.powf(0.28)).clamp(0.42, 0.98);
    let quality = (DEFAULT_QUALITY * ratio.powf(0.36)).clamp(0.46, 0.72);
    let (second, bytes) = encode(scale, quality)?;
    if bytes <= MAX_JPEG_BYTES {
        return Ok(second);
    }
    drop(second);
    let fallback_scale = scale * (0.78 * (MAX_JPEG_BYTES as f64 / bytes as f64).sqrt());
    let (fallback, bytes) = encode(fallback_scale, 0.36)?;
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
    focus: impl FnOnce() -> Option<FocusedWindow>,
    capture_window: impl FnOnce(u32) -> Option<T>,
) -> Option<(T, ScreenSource)> {
    let target = target?;
    let image = capture_window(target.id)?;
    // Revalidate focus after the asynchronous capture before using its pixels.
    focus().filter(|window| window.id == target.id)?;
    Some((image, ScreenSource::Window(target.id)))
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

#[derive(Clone)]
struct FocusedWindow {
    id: u32,
    pid: i32,
    bounds: ffi::Rect,
    bundle_id: Option<String>,
}

fn should_skip_window_capture(
    bundle_id: Option<&str>,
    excluded_bundle_ids: &[String],
    is_secure: bool,
) -> bool {
    is_secure
        || bundle_id.is_some_and(|bundle| {
            super::accessibility::is_excluded_bundle(bundle, excluded_bundle_ids)
        })
}

fn frontmost_window(excluded_bundle_ids: &[String]) -> Option<FocusedWindow> {
    let workspace: Option<Retained<AnyObject>> =
        unsafe { msg_send![class(c"NSWorkspace"), sharedWorkspace] };
    let front_app: Option<Retained<AnyObject>> =
        workspace.and_then(|ws| unsafe { msg_send![&*ws, frontmostApplication] });
    let front_app = front_app?;
    let front_pid: i32 = unsafe { msg_send![&*front_app, processIdentifier] };
    let front_pid = external_foreground_pid(front_pid, std::process::id() as i32)?;
    let bundle_id: Option<Retained<objc2_foundation::NSString>> =
        unsafe { msg_send![&*front_app, bundleIdentifier] };
    let bundle_id = bundle_id.map(|value| value.to_string());
    let is_secure = !should_skip_window_capture(bundle_id.as_deref(), excluded_bundle_ids, false)
        && super::accessibility::frontmost_is_secure(front_pid);
    if should_skip_window_capture(bundle_id.as_deref(), excluded_bundle_ids, is_secure) {
        return None;
    }

    let list = unsafe {
        ffi::Owned::from_create(ffi::CGWindowListCopyWindowInfo(
            K_CG_WINDOW_LIST_OPTION_ON_SCREEN_ONLY | K_CG_WINDOW_LIST_EXCLUDE_DESKTOP_ELEMENTS,
            0,
        ))
    }?;
    let front_id = front_window_id_in_list(&list, front_pid);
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
            normal_windows.push(FocusedWindow {
                id,
                pid: front_pid,
                bounds: rect,
                bundle_id: bundle_id.clone(),
            });
        }
    }
    focused_window(front_id, &normal_windows, || {
        super::accessibility::focused_window_bounds(front_pid)
    })
}

fn focused_window(
    front_id: Option<u32>,
    normal_windows: &[FocusedWindow],
    focused_bounds: impl FnOnce() -> Option<ffi::Rect>,
) -> Option<FocusedWindow> {
    let front_id = front_id?;
    // CG supplies the ID. AX bounds can resolve focus when several normal
    // windows are present and the window list shows no ambiguous panel.
    let front = normal_windows
        .iter()
        .find(|window| window.id == front_id)?
        .clone();
    if normal_windows.len() > 1
        && let Some(bounds) = focused_bounds()
        && let Some(focused) = normal_windows
            .iter()
            .find(|window| matching_bounds(window.bounds, bounds))
    {
        return Some(focused.clone());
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
    front_window_id_in_list(&list, pid)
}

fn front_window_id_in_list(list: &ffi::Owned, pid: i32) -> Option<u32> {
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
            // Ignore floating/overlay panels (PiP, popups, tooltips) instead of vetoing
            // normal paste fallback or screen context capture.
            _ => {}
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

fn scaled_dimensions(width: usize, height: usize) -> Option<(usize, usize)> {
    if width == 0 || height == 0 {
        return None;
    }
    let scale = 1.0_f64
        .min(1920.0 / width as f64)
        .min(1200.0 / height as f64);
    Some((
        (width as f64 * scale).round().max(1.0) as usize,
        (height as f64 * scale).round().max(1.0) as usize,
    ))
}

#[cfg(test)]
mod tests {
    #[test]
    fn floating_higher_layer_windows_do_not_veto_normal_windows() {
        let normal = (Some(10), Some(0));
        for layer in [3, 8, 25] {
            let panel = (Some(20), Some(layer));
            assert_eq!(unambiguous_front_window([normal, panel], &[]), Some(10));
            assert_eq!(unambiguous_front_window([panel, normal], &[]), Some(10));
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
        assert_eq!(attempts[0], (1.0, 0.80));
        assert!(
            attempts
                .windows(2)
                .all(|pair| pair[1].0 < pair[0].0 && pair[1].1 < pair[0].1)
        );
    }

    #[test]
    fn bounds_preserve_aspect_without_upscaling() {
        assert_eq!(scaled_dimensions(3840, 2160), Some((1920, 1080)));
        assert_eq!(scaled_dimensions(2560, 1600), Some((1920, 1200)));
        assert_eq!(scaled_dimensions(1200, 1920), Some((750, 1200)));
        assert_eq!(scaled_dimensions(100, 200), Some((100, 200)));
        assert_eq!(scaled_dimensions(0, 200), None);
    }

    #[test]
    fn should_skip_window_capture_enforces_excluded_apps_and_secure_fields() {
        let excluded = vec![" com.1password.1password ".to_owned(), " ".to_owned()];
        assert!(should_skip_window_capture(
            Some("com.1password.1password"),
            &excluded,
            false
        ));
        assert!(should_skip_window_capture(
            Some("Com.1Password.1Password"),
            &excluded,
            false
        ));
        assert!(should_skip_window_capture(
            Some("com.1password.1password"),
            &["Com.1Password.1Password".to_owned()],
            false
        ));
        assert!(should_skip_window_capture(
            Some("com.apple.Notes"),
            &excluded,
            true
        ));
        assert!(should_skip_window_capture(None, &excluded, true));
        assert!(!should_skip_window_capture(
            Some("com.apple.Notes"),
            &excluded,
            false
        ));
        assert!(!should_skip_window_capture(None, &excluded, false));
        assert!(!should_skip_window_capture(Some(" "), &excluded, false));
    }

    #[test]
    fn small_popup_is_captured_by_id() {
        let bounds = rect(2000.0, 100.0, 120.0, 80.0);
        let target = FocusedWindow {
            id: 42,
            pid: 99,
            bounds,
            bundle_id: None,
        };
        assert!(valid_window_bounds(bounds));
        assert_eq!(
            window_capture_dimensions(120.0, 80.0, 2.0),
            Some((240, 160))
        );
        assert_eq!(window_capture_dimensions(0.0, 80.0, 2.0), None);
        assert_eq!(
            capture_focused(Some(target.clone()), || Some(target.clone()), Some),
            Some((42, ScreenSource::Window(42)))
        );
    }

    #[test]
    fn failed_isolated_capture_returns_no_frame() {
        let target = FocusedWindow {
            id: 42,
            pid: 99,
            bounds: rect(0.0, 0.0, 120.0, 80.0),
            bundle_id: None,
        };
        assert_eq!(
            capture_focused(
                Some(target.clone()),
                || Some(target.clone()),
                |id| {
                    assert_eq!(id, target.id);
                    None::<()>
                }
            ),
            None
        );
    }

    #[test]
    fn absent_or_own_foreground_target_skips_capture() {
        for pid in [0, 7] {
            assert_eq!(
                capture_focused(
                    external_foreground_pid(pid, 7).map(|_| FocusedWindow {
                        id: 42,
                        pid: 99,
                        bounds: rect(0.0, 0.0, 120.0, 80.0),
                        bundle_id: None,
                    }),
                    || panic!("no initial target needs no focus recheck"),
                    |_| panic!("no external target may reach window capture"),
                ),
                None::<((), _)>,
            );
        }
    }

    #[test]
    fn focus_change_discards_captured_frame() {
        let target = FocusedWindow {
            id: 42,
            pid: 99,
            bounds: rect(0.0, 0.0, 120.0, 80.0),
            bundle_id: None,
        };
        for focused in [
            None,
            Some(FocusedWindow {
                id: 43,
                ..target.clone()
            }),
        ] {
            assert_eq!(
                capture_focused(Some(target.clone()), || focused.clone(), Some),
                None
            );
        }
    }

    #[test]
    fn post_capture_revalidation_discards_frame_when_secure_or_excluded_gains_focus_mid_capture() {
        let target = FocusedWindow {
            id: 42,
            pid: 99,
            bounds: rect(0.0, 0.0, 120.0, 80.0),
            bundle_id: None,
        };
        let excluded = vec!["com.1password.1password".to_owned()];
        for (bundle_after, secure_after) in [
            (Some("com.apple.Notes"), true),
            (Some("Com.1Password.1Password"), false),
        ] {
            let captured = std::cell::Cell::new(false);
            let revalidated = std::cell::Cell::new(false);
            let result = capture_focused(
                Some(target.clone()),
                || {
                    assert!(
                        captured.get(),
                        "focus recheck must run after window capture"
                    );
                    revalidated.set(true);
                    (!should_skip_window_capture(bundle_after, &excluded, secure_after))
                        .then_some(target.clone())
                },
                |id| {
                    assert_eq!(id, target.id);
                    captured.set(true);
                    Some(vec![0xff_u8, 0xd8, 0xff])
                },
            );
            assert!(captured.get());
            assert!(revalidated.get());
            assert_eq!(result, None);
        }
    }

    #[test]
    fn floating_panel_allows_capturing_normal_window_behind_it() {
        let normal = FocusedWindow {
            id: 42,
            pid: 99,
            bounds: rect(0.0, 0.0, 120.0, 80.0),
            bundle_id: None,
        };
        let front_id = unambiguous_front_window([(Some(43), Some(3)), (Some(42), Some(0))], &[]);
        assert_eq!(front_id, Some(42));
        let target = focused_window(front_id, &[normal], || None);
        assert_eq!(
            capture_focused(target.clone(), || target.clone(), Some),
            Some((42, ScreenSource::Window(42))),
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

    #[test]
    fn focused_roi_crops_large_window_around_active_pane_and_skips_compact_windows() {
        let win = rect(100.0, 50.0, 1600.0, 1000.0);
        let editor = rect(500.0, 200.0, 400.0, 300.0);
        let roi =
            compute_focused_roi_rect(3200, 2000, win, editor).expect("large window should crop");
        assert!(roi.origin.x >= 0.0 && roi.origin.y >= 0.0);
        assert!(roi.origin.x + roi.size.width <= 3200.0);
        assert!(roi.origin.y + roi.size.height <= 2000.0);
        assert!(roi.size.width >= 1200.0 && roi.size.height >= 800.0);
        assert!(roi.size.width * roi.size.height < 3200.0 * 2000.0 * 0.85);

        // Compact window (< 1200x800) skips cropping cleanly.
        assert_eq!(
            compute_focused_roi_rect(
                1000,
                700,
                rect(0.0, 0.0, 500.0, 350.0),
                rect(50.0, 50.0, 200.0, 100.0)
            ),
            None
        );

        // Wide-short (1600x700) and tall-narrow (900x1200) windows must never panic on clamp.
        let wide_short = compute_focused_roi_rect(
            1600,
            700,
            rect(0.0, 0.0, 800.0, 350.0),
            rect(100.0, 50.0, 200.0, 100.0),
        );
        if let Some(r) = wide_short {
            assert!(r.size.width <= 1600.0 && r.size.height <= 700.0);
        }
        let tall_narrow = compute_focused_roi_rect(
            900,
            1200,
            rect(0.0, 0.0, 450.0, 600.0),
            rect(50.0, 100.0, 200.0, 150.0),
        );
        if let Some(r) = tall_narrow {
            assert!(r.size.width <= 900.0 && r.size.height <= 1200.0);
        }
    }

    #[test]
    fn focused_roi_anchors_upward_for_bottom_composer_and_centers_tall_editor() {
        let win = rect(0.0, 0.0, 1600.0, 1000.0);

        // Compact bottom-docked chat composer (e.g. T3 Code / Slack / Claude):
        // rel_h = 180 (< 600), center_y = 1810 (> 1240).
        let composer = rect(350.0, 860.0, 850.0, 90.0);
        let chat_roi = compute_focused_roi_rect(3200, 2000, win, composer)
            .expect("bottom composer should crop upward");
        assert_eq!(chat_roi.size.width, 2260.0);
        assert_eq!(chat_roi.size.height, 1600.0);
        assert_eq!(chat_roi.origin.y, 340.0);
        assert_eq!(chat_roi.origin.y + chat_roi.size.height, 1940.0);
        // Covers both conversation well above the composer and the composer itself.
        assert!(chat_roi.origin.y < 500.0);
        assert!(chat_roi.origin.y + chat_roi.size.height >= 1900.0);

        // Tall editor pane (rel_h = 1000 >= 600) keeps centered behavior.
        let editor = rect(400.0, 250.0, 500.0, 500.0);
        let editor_roi = compute_focused_roi_rect(3200, 2000, win, editor)
            .expect("tall editor should keep centered ROI");
        assert_eq!(editor_roi.size.width, 1480.0);
        assert_eq!(editor_roi.size.height, 1360.0);
        // Centered around center_y = 1000 => y = 1000 - 680 = 320.
        assert_eq!(editor_roi.origin.y, 320.0);

        // Compact top/mid input (center_y = 440 <= 1240) also keeps centered behavior.
        let top_input = rect(500.0, 200.0, 400.0, 40.0);
        let top_roi = compute_focused_roi_rect(3200, 2000, win, top_input)
            .expect("top input should keep centered ROI");
        assert_eq!(top_roi.size.width, 1280.0);
        assert_eq!(top_roi.size.height, 800.0);
        assert_eq!(top_roi.origin.y, 40.0);
    }
}
