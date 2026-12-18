// SPDX-License-Identifier: GPL-3.0-only
//! Rust-owned AppKit capsule. This is a direct port of the shipping native
//! renderer; it never creates a WebView or enters the application's key window.
mod model;

use crate::bridge::CommandSink;
use anyhow::{Context, Result};
use model::*;
use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2::{
    AnyThread, DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send, sel,
};
use objc2_app_kit::{
    NSAttributedStringNSStringDrawingDeprecated, NSBackingStoreType, NSBitmapImageFileType,
    NSButton, NSColor, NSEvent, NSFont, NSFontAttributeName, NSFontWeightMedium, NSLayoutManager,
    NSPanel, NSScreen, NSScrollView, NSStringDrawingOptions, NSTextAlignment, NSTextContainer,
    NSTextField, NSTextView, NSView, NSWindowCollectionBehavior, NSWindowStyleMask, NSWorkspace,
};
use objc2_core_foundation::{CGPoint, CGRect, CGSize};
use objc2_core_graphics::{CGColor, CGPath};
use objc2_foundation::{
    NSAttributedString, NSDictionary, NSObject, NSObjectProtocol, NSPoint, NSRange, NSRect, NSSize,
    NSString,
};
use objc2_quartz_core::{CALayer, CATransaction};
use serde_json::{Value, json};
use std::{
    cell::Cell,
    path::Path,
    rc::Rc,
    time::{Duration, Instant},
};

struct ActionIvars {
    commands: CommandSink,
    cancel: Rc<Cell<bool>>,
    cancel_count: Cell<u64>,
    finish_count: Cell<u64>,
    copy_result: Cell<bool>,
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements. AppKit invokes actions
    // on the main thread; the main-thread class also confines its Rc ownership.
    #[unsafe(super = NSObject)]
    #[thread_kind = MainThreadOnly]
    #[ivars = ActionIvars]
    struct CapsuleActionTarget;
    unsafe impl NSObjectProtocol for CapsuleActionTarget {}
    impl CapsuleActionTarget {
        #[unsafe(method(cancel:))]
        fn cancel(&self, _sender: Option<&AnyObject>) {
            self.ivars().cancel_count.set(self.ivars().cancel_count.get().saturating_add(1));
            self.ivars().cancel.set(true);
            self.ivars().commands.request("cancel", json!({}));
        }
        #[unsafe(method(finish:))]
        fn finish(&self, sender: Option<&AnyObject>) {
            if self.ivars().copy_result.get() {
                if let Some(button) = sender {
                    let check = NSString::from_str("✓");
                    let _: () = unsafe { msg_send![button, setTitle: &*check] };
                }
                self.ivars().commands.request("platform_copy_last", json!({}));
                return;
            }
            self.ivars().finish_count.set(self.ivars().finish_count.get().saturating_add(1));
            self.ivars().commands.request("finish", json!({}));
        }
    }
);

define_class!(
    // SAFETY: NSPanel is subclassable. This panel owns no delegate or foreign
    // pointer and explicitly refuses becoming the focused/main window.
    #[unsafe(super = NSPanel)]
    #[thread_kind = MainThreadOnly]
    struct CapsulePanel;
    unsafe impl NSObjectProtocol for CapsulePanel {}
    impl CapsulePanel {
        #[unsafe(method(canBecomeKeyWindow))]
        fn can_become_key_window(&self) -> bool { false }
        #[unsafe(method(canBecomeMainWindow))]
        fn can_become_main_window(&self) -> bool { false }
    }
);

struct NoLayerActions;
impl NoLayerActions {
    fn begin() -> Self {
        CATransaction::begin();
        CATransaction::setDisableActions(true);
        Self
    }
}
impl Drop for NoLayerActions {
    fn drop(&mut self) {
        CATransaction::commit();
    }
}

fn rect(frame: Frame) -> NSRect {
    NSRect::new(
        NSPoint::new(frame.x, frame.y),
        NSSize::new(frame.width, frame.height),
    )
}
fn cgrect(frame: Frame) -> CGRect {
    CGRect::new(
        CGPoint::new(frame.x, frame.y),
        CGSize::new(frame.width, frame.height),
    )
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NoticeTone {
    Default,
    Warning,
    Danger,
}

fn configure_layer_rgba(
    view: &NSView,
    r: f64,
    g: f64,
    b: f64,
    a: f64,
    radius: f64,
) -> Retained<CALayer> {
    view.setWantsLayer(true);
    let layer = view.layer().expect("layer-backed view must have a layer");
    layer.setBackgroundColor(Some(&CGColor::new_generic_rgb(r, g, b, a)));
    layer.setCornerRadius(radius);
    layer
}
fn configure_layer(view: &NSView, white: f64, alpha: f64, radius: f64) -> Retained<CALayer> {
    configure_layer_rgba(view, white, white, white, alpha, radius)
}
fn label(mtm: MainThreadMarker) -> Retained<NSTextField> {
    let label = NSTextField::labelWithString(&NSString::from_str(""), mtm);
    label.setFont(Some(&NSFont::systemFontOfSize_weight(12.0, unsafe {
        NSFontWeightMedium
    })));
    label.setTextColor(Some(&NSColor::colorWithWhite_alpha(1.0, 0.82)));
    label.setAlignment(NSTextAlignment::Center);
    label
}
fn timer_label_view(mtm: MainThreadMarker) -> Retained<NSTextField> {
    let label = NSTextField::labelWithString(&NSString::from_str(""), mtm);
    label.setFont(Some(&NSFont::monospacedDigitSystemFontOfSize_weight(
        11.0,
        unsafe { NSFontWeightMedium },
    )));
    label.setTextColor(Some(&NSColor::colorWithWhite_alpha(1.0, 0.58)));
    label.setAlignment(NSTextAlignment::Center);
    label
}

struct Renderer {
    view: Retained<NSView>,
    surface: Retained<NSView>,
    cancel_button: Retained<NSButton>,
    finish_button: Retained<NSButton>,
    recording_label: Retained<NSTextField>,
    timer_label: Retained<NSTextField>,
    thinking_label: Retained<NSTextField>,
    streaming_scroll: Retained<NSScrollView>,
    streaming_label: Retained<NSTextView>,
    progress_track: Retained<NSView>,
    progress_fill: Retained<NSView>,
    waveform: Vec<Retained<CALayer>>,
    _action_target: Retained<CapsuleActionTarget>,
    width: f64,
    height: f64,
    mode: String,
    state: State,
    language: String,
    stage: String,
    streaming_text: String,
    streaming_utf16: usize,
    measurement: Option<(Retained<NSLayoutManager>, Retained<NSTextContainer>)>,
    timer_text: String,
    connection_title: String,
    notice_tone: NoticeTone,
    streaming_advisory: InputAdvisory,
    expanded: bool,
    user_reduce_motion: bool,
    reduce_motion: bool,
    animation: Animation,
    layout: Layout,
    shadow_size: Option<CGSize>,
}

impl Renderer {
    fn new(mtm: MainThreadMarker, commands: CommandSink, cancel: Rc<Cell<bool>>) -> Self {
        let _transaction = NoLayerActions::begin();
        let view = NSView::initWithFrame(
            NSView::alloc(mtm),
            rect(Frame::new(0.0, 0.0, COMPACT_WIDTH, COMPACT_HEIGHT)),
        );
        view.setWantsLayer(true);
        let surface =
            NSView::initWithFrame(NSView::alloc(mtm), rect(Frame::new(0.0, 0.0, 64.0, 36.0)));
        let layer = configure_layer(&surface, 0.0, 1.0, 18.0);
        layer.setBorderWidth(1.0);
        layer.setBorderColor(Some(&CGColor::new_generic_rgb(1.0, 1.0, 1.0, 0.32)));
        layer.setShadowColor(Some(&CGColor::new_generic_rgb(0.0, 0.0, 0.0, 1.0)));
        layer.setShadowOpacity(0.35);
        layer.setShadowRadius(15.0);
        layer.setShadowOffset(CGSize::new(0.0, -8.0));
        view.addSubview(&surface);
        let target = CapsuleActionTarget::alloc(mtm).set_ivars(ActionIvars {
            commands,
            cancel,
            cancel_count: Cell::new(0),
            finish_count: Cell::new(0),
            copy_result: Cell::new(false),
        });
        let target: Retained<CapsuleActionTarget> = unsafe { msg_send![super(target), init] };
        let make_button =
            |title: &str, action, bg: (f64, f64, f64, f64), fg: (f64, f64, f64, f64)| {
                let b = NSButton::initWithFrame(
                    NSButton::alloc(mtm),
                    rect(Frame::new(0.0, 0.0, 26.0, 26.0)),
                );
                b.setTitle(&NSString::from_str(title));
                b.setBordered(false);
                b.setFont(Some(&NSFont::systemFontOfSize_weight(13.0, unsafe {
                    NSFontWeightMedium
                })));
                b.setContentTintColor(Some(&NSColor::colorWithSRGBRed_green_blue_alpha(
                    fg.0, fg.1, fg.2, fg.3,
                )));
                // SAFETY: Retained target outlives buttons, selectors have matching
                // sender signatures, and buttons cannot change the key window.
                unsafe {
                    b.setTarget(Some(&target));
                    b.setAction(Some(action));
                }
                configure_layer_rgba(&b, bg.0, bg.1, bg.2, bg.3, 13.0);
                b
            };
        // Apple system red for cancel, Apple system green for confirm.
        let cancel_button = make_button(
            "×",
            sel!(cancel:),
            (1.0, 0.231, 0.188, 0.24),
            (1.0, 0.42, 0.39, 0.96),
        );
        let finish_button = make_button(
            "✓",
            sel!(finish:),
            (0.204, 0.780, 0.349, 0.24),
            (0.32, 0.88, 0.46, 0.96),
        );
        let recording_label = label(mtm);
        let timer_label = timer_label_view(mtm);
        let thinking_label = label(mtm);
        let streaming_scroll = NSScrollView::initWithFrame(
            NSScrollView::alloc(mtm),
            rect(Frame::new(0.0, 0.0, 336.0, 122.0)),
        );
        streaming_scroll.setDrawsBackground(false);
        streaming_scroll.setHasVerticalScroller(false);
        let streaming_label = NSTextView::initWithFrame(
            NSTextView::alloc(mtm),
            rect(Frame::new(0.0, 0.0, 336.0, 122.0)),
        );
        streaming_label.setEditable(false);
        streaming_label.setSelectable(false);
        streaming_label.setDrawsBackground(false);
        streaming_label.setFont(Some(&NSFont::systemFontOfSize(12.0)));
        streaming_label.setTextColor(Some(&NSColor::colorWithWhite_alpha(1.0, 0.72)));
        streaming_label.setTextContainerInset(NSSize::new(0.0, 0.0));
        // SAFETY: The standard NSTextView owns and retains its text container.
        let container = unsafe { streaming_label.textContainer() }.expect("text container");
        container.setLineFragmentPadding(0.0);
        streaming_label.setVerticallyResizable(true);
        streaming_label.setHorizontallyResizable(false);
        container.setWidthTracksTextView(true);
        streaming_scroll.setDocumentView(Some(&streaming_label));
        let waveform = (0..BAR_COUNT)
            .map(|_| {
                let b = CALayer::layer();
                b.setFrame(cgrect(Frame::new(0.0, 0.0, 2.0, 2.0)));
                b.setBackgroundColor(Some(&CGColor::new_generic_rgb(1.0, 1.0, 1.0, 0.9)));
                b.setCornerRadius(1.0);
                layer.addSublayer(&b);
                b
            })
            .collect();
        let progress_track =
            NSView::initWithFrame(NSView::alloc(mtm), rect(Frame::new(0.0, 0.0, 40.0, 3.0)));
        configure_layer(&progress_track, 1.0, 0.15, 1.5).setMasksToBounds(true);
        let progress_fill =
            NSView::initWithFrame(NSView::alloc(mtm), rect(Frame::new(0.0, 0.0, 0.0, 3.0)));
        configure_layer(&progress_fill, 1.0, 0.7, 1.5);
        progress_track.addSubview(&progress_fill);
        for v in [
            &*cancel_button as &NSView,
            &*finish_button,
            &*recording_label,
            &*timer_label,
            &*thinking_label,
            &*streaming_scroll,
            &*progress_track,
        ] {
            surface.addSubview(v);
        }
        let animation = Animation::default();
        let initial_layout = layout(LayoutInput {
            width: COMPACT_WIDTH,
            height: COMPACT_HEIGHT,
            mode: "pushToTalk",
            state: State::Hidden,
            expanded: false,
            label_width: 0.0,
            timer_width: 0.0,
            thinking_width: 112.0,
            progress: 0.0,
            bar_heights: &animation.heights,
        });
        let mut result = Self {
            view,
            surface,
            cancel_button,
            finish_button,
            recording_label,
            timer_label,
            thinking_label,
            streaming_scroll,
            streaming_label,
            progress_track,
            progress_fill,
            waveform,
            _action_target: target,
            width: COMPACT_WIDTH,
            height: COMPACT_HEIGHT,
            mode: "pushToTalk".into(),
            state: State::Hidden,
            language: "en".into(),
            stage: "transcribing".into(),
            streaming_text: String::new(),
            streaming_utf16: 0,
            measurement: None,
            timer_text: String::new(),
            connection_title: String::new(),
            notice_tone: NoticeTone::Default,
            streaming_advisory: InputAdvisory::None,
            expanded: false,
            user_reduce_motion: false,
            reduce_motion: Self::read_reduce_motion(),
            animation,
            layout: initial_layout,
            shadow_size: None,
        };
        result.surface.setAlphaValue(0.0);
        result.update_labels();
        result.relayout();
        result
    }
    fn read_reduce_motion() -> bool {
        NSWorkspace::sharedWorkspace().accessibilityDisplayShouldReduceMotion()
    }
    fn is_expanded(&self) -> bool {
        self.expanded && !self.streaming_text.trim().is_empty()
    }
    fn update_labels(&self) {
        self.recording_label
            .setStringValue(&NSString::from_str(if is_prompt(&self.mode) {
                translation(&self.language, "prompt")
            } else {
                ""
            }));
        self.thinking_label
            .setStringValue(&NSString::from_str(match self.state {
                State::ConnectionError => &self.connection_title,
                State::Starting => translation(&self.language, "starting"),
                _ => translation(&self.language, &self.stage),
            }));
    }
    fn set_copy_result(&self, copy: bool) {
        self._action_target.ivars().copy_result.set(copy);
        self.finish_button
            .setTitle(&NSString::from_str(if copy { "⧉" } else { "✓" }));
        self.finish_button.setToolTip(if copy {
            Some(if self.language == "zh" {
                objc2_foundation::ns_string!("复制转写")
            } else {
                objc2_foundation::ns_string!("Copy transcript")
            })
        } else {
            None
        });
    }
    fn set_state(&mut self, state: State) {
        if state != State::ConnectionError && self._action_target.ivars().copy_result.get() {
            self.set_copy_result(false);
        }
        if self.state == state {
            return;
        }
        self.state = state;
        let _transaction = NoLayerActions::begin();
        self.surface
            .setAlphaValue(if state == State::Hidden { 0.0 } else { 1.0 });
        if state != State::ConnectionError {
            self.set_streaming_advisory(InputAdvisory::None);
            self.set_text("");
            self.expanded = false;
            self.animation.progress = 0.0;
        }
        if state == State::Recording {
            self.stage = "transcribing".into();
            self.reduce_motion = self.user_reduce_motion || Self::read_reduce_motion();
            self.animation.reset_waveform();
            for b in &self.waveform {
                b.setFrame(cgrect(Frame::new(0.0, 0.0, 2.0, 2.0)));
            }
        }
        self.update_labels();
        self.relayout();
    }
    fn set_timer(&mut self, text: &str) {
        if self.timer_text == text {
            return;
        }
        let needs_layout = timer_width_changed(&self.timer_text, text);
        self.timer_text = text.into();
        self.timer_label.setStringValue(&NSString::from_str(text));
        if needs_layout {
            self.relayout();
        }
    }
    fn set_notice_tone(&mut self, tone: NoticeTone) {
        if self.notice_tone == tone {
            return;
        }
        self.notice_tone = tone;
        if let Some(layer) = self.surface.layer() {
            let color = match tone {
                NoticeTone::Default => CGColor::new_generic_rgb(1.0, 1.0, 1.0, 0.32),
                NoticeTone::Warning => CGColor::new_generic_rgb(1.0, 0.62, 0.04, 0.68),
                NoticeTone::Danger => CGColor::new_generic_rgb(1.0, 0.27, 0.23, 0.68),
            };
            layer.setBorderColor(Some(&color));
        }
    }
    fn set_streaming_advisory(&mut self, advisory: InputAdvisory) {
        if self.streaming_advisory == advisory {
            return;
        }
        self.streaming_advisory = advisory;
        let color = match advisory {
            InputAdvisory::None => NSColor::colorWithWhite_alpha(1.0, 0.72),
            InputAdvisory::NoAudio => {
                NSColor::colorWithSRGBRed_green_blue_alpha(1.0, 0.76, 0.34, 0.88)
            }
            InputAdvisory::WeakAudio => {
                NSColor::colorWithSRGBRed_green_blue_alpha(1.0, 0.88, 0.64, 0.82)
            }
        };
        self.streaming_label.setTextColor(Some(&color));
    }
    fn relayout(&mut self) {
        let _transaction = NoLayerActions::begin();
        let previous_scroll_x = self.streaming_scroll.contentView().bounds().origin.x;
        let timer_width = if self.timer_text.is_empty() {
            0.0
        } else {
            self.timer_label.intrinsicContentSize().width
        };
        self.layout = layout(LayoutInput {
            width: self.width,
            height: self.height,
            mode: &self.mode,
            state: self.state,
            expanded: self.is_expanded(),
            label_width: self.recording_label.intrinsicContentSize().width,
            timer_width,
            thinking_width: self.thinking_label.intrinsicContentSize().width,
            progress: self.animation.progress,
            bar_heights: &self.animation.heights,
        });
        let l = &self.layout;
        self.surface.setFrame(rect(l.surface));
        let size = CGSize::new(l.surface.width, l.surface.height);
        if self.shadow_size != Some(size)
            && let Some(layer) = self.surface.layer()
        {
            let radius = layer.cornerRadius();
            // SAFETY: The null transform requests the untransformed local bounds.
            let path = unsafe {
                CGPath::with_rounded_rect(
                    CGRect::new(CGPoint::ZERO, size),
                    radius,
                    radius,
                    std::ptr::null(),
                )
            };
            layer.setShadowPath(Some(&path));
            self.shadow_size = Some(size);
        }
        self.cancel_button.setHidden(!l.cancel_visible);
        self.finish_button
            .setHidden(!l.finish_visible && !self._action_target.ivars().copy_result.get());
        self.recording_label.setHidden(!l.recording_label_visible);
        self.timer_label.setHidden(!l.timer_visible);
        self.thinking_label.setHidden(!l.thinking_label_visible);
        self.progress_track.setHidden(!l.progress_visible);
        self.streaming_scroll.setHidden(!l.streaming_visible);
        for (i, bar) in self.waveform.iter().enumerate() {
            bar.setHidden(!l.waveform_visible || i >= l.bars.len());
        }
        self.cancel_button.setFrame(rect(l.cancel));
        self.finish_button.setFrame(rect(l.finish));
        self.recording_label.setFrame(rect(l.recording_label));
        self.timer_label.setFrame(rect(l.timer_label));
        for (i, frame) in l.bars.iter().enumerate() {
            let bounds = cgrect(*frame);
            if self.waveform[i].frame() != bounds {
                self.waveform[i].setFrame(bounds);
            }
        }
        self.thinking_label.setFrame(rect(l.thinking_label));
        self.progress_track.setFrame(rect(l.progress_track));
        self.progress_fill.setFrame(rect(l.progress_fill));
        self.streaming_scroll.setFrame(rect(l.streaming));
        self.pin_text_document_width();
        self.preserve_horizontal_scroll(previous_scroll_x);
    }
    fn pin_text_document_width(&self) {
        // The shipping Python executable is linked with macOS SDK 15.5, whose
        // NSTextView keeps this initial document width. SDK 27 auto-shrinks it
        // to the clip width instead, changing wrapping and scrollRangeToVisible.
        // Make that established native presentation explicit across SDKs.
        let minimum = self.streaming_label.minSize();
        self.streaming_label
            .setMinSize(NSSize::new(336.0, minimum.height));
        let frame = self.streaming_label.frame();
        if frame.size.width != 336.0 {
            self.streaming_label
                .setFrameSize(NSSize::new(336.0, frame.size.height));
        }
    }
    fn preserve_horizontal_scroll(&self, previous: f64) {
        // Older AppKit retains the horizontal offset while scrolling a
        // non-editable document to its latest UTF-16 range. New SDK behavior
        // recenters short final lines. Retain the established bounded offset.
        let clip = self.streaming_scroll.contentView();
        let bounds = clip.bounds();
        let x = previous
            .max(bounds.origin.x)
            .min((336.0 - bounds.size.width).max(0.0));
        if x != bounds.origin.x {
            clip.scrollToPoint(NSPoint::new(x, bounds.origin.y));
            self.streaming_scroll.reflectScrolledClipView(&clip);
        }
    }
    fn preferred_height(&self, text: &str, width: f64) -> f64 {
        let visible = NSString::from_str(text);
        let font = self.streaming_label.font().expect("streaming font");
        // SAFETY: The attributes use the system font under its documented key.
        let attributes =
            NSDictionary::from_slices(&[unsafe { NSFontAttributeName }], &[&*font as &AnyObject]);
        let attributed = unsafe { NSAttributedString::new_with_attributes(&visible, &attributes) };
        let bounds = attributed.boundingRectWithSize_options(
            NSSize::new((width - 64.0).max(1.0), 100000.0),
            NSStringDrawingOptions::UsesLineFragmentOrigin
                | NSStringDrawingOptions::UsesFontLeading,
        );
        let manager = unsafe { self.streaming_label.layoutManager() }.expect("layout manager");
        preferred_height(bounds.size.height, manager.defaultLineHeightForFont(&font))
    }
    fn measured_transcript_height(&mut self, width: f64) -> f64 {
        let (manager, container) = self.measurement.get_or_insert_with(|| {
            let manager = NSLayoutManager::new();
            let container = NSTextContainer::initWithContainerSize(
                NSTextContainer::alloc(),
                NSSize::new(width - 64.0, 100000.0),
            );
            container.setLineFragmentPadding(0.0);
            manager.addTextContainer(&container);
            // SAFETY: The NSTextView retains its TextKit 1 storage, and it
            // retains both layout managers for the life of the document.
            unsafe { self.streaming_label.textStorage() }
                .expect("text storage")
                .addLayoutManager(&manager);
            (manager, container)
        });
        let size = NSSize::new(width - 64.0, 100000.0);
        if container.containerSize() != size {
            container.setContainerSize(size);
        }
        let font = self.streaming_label.font().expect("streaming font");
        manager.ensureLayoutForTextContainer(container);
        preferred_height(
            manager.usedRectForTextContainer(container).size.height,
            manager.defaultLineHeightForFont(&font),
        )
    }
    fn set_text(&mut self, text: &str) {
        let was_expanded = self.is_expanded();
        if let Some(scroll_x) = self.replace_text(text) {
            if was_expanded != self.is_expanded() {
                self.relayout();
            }
            self.pin_text_document_width();
            self.scroll_to_latest(scroll_x);
        }
    }

    fn replace_text(&mut self, text: &str) -> Option<f64> {
        if self.streaming_text == text {
            return None;
        }
        let previous_scroll_x = self.streaming_scroll.contentView().bounds().origin.x;
        if let Some(tail) = appended_text(&self.streaming_text, text)
            && let Some(storage) = unsafe { self.streaming_label.textStorage() }
        {
            let tail_text = NSString::from_str(tail);
            storage.replaceCharactersInRange_withString(
                NSRange::new(self.streaming_utf16, 0),
                &tail_text,
            );
            self.streaming_utf16 += tail_text.length();
            self.streaming_text.push_str(tail);
        } else {
            let document = NSString::from_str(text);
            self.streaming_label.setString(&document);
            self.streaming_utf16 = document.length();
            text.clone_into(&mut self.streaming_text);
        }
        Some(previous_scroll_x)
    }
    fn scroll_to_latest(&self, previous_scroll_x: f64) {
        self.streaming_label
            .scrollRangeToVisible(NSRange::new(self.streaming_utf16, 0));
        self.preserve_horizontal_scroll(previous_scroll_x);
    }
    fn set_container(&mut self, width: f64, height: f64, expanded: bool) {
        let size_changed = self.width != width || self.height != height;
        if size_changed {
            self.width = width;
            self.height = height;
            self.view
                .setFrame(rect(Frame::new(0.0, 0.0, width, height)));
        }
        if size_changed || self.expanded != expanded {
            self.expanded = expanded;
            self.relayout();
        }
    }
    fn waveform_tick(&mut self, level: f64, elapsed: f64, scale: f64) {
        self.animation.waveform(
            level,
            elapsed,
            self.layout.bars.len(),
            scale,
            self.reduce_motion,
        );
        if self
            .layout
            .bars
            .iter()
            .zip(&self.animation.heights)
            .all(|(frame, height)| frame.height == *height)
        {
            return;
        }
        let _transaction = NoLayerActions::begin();
        let row_center = if self.is_expanded() {
            self.layout.surface.height - 18.0
        } else {
            18.0
        };
        for (i, bar) in self
            .waveform
            .iter()
            .take(self.layout.bars.len())
            .enumerate()
        {
            let height = self.animation.heights[i];
            let f = bar.frame();
            if f.size.height != height {
                bar.setFrame(cgrect(Frame::new(
                    f.origin.x,
                    row_center - height / 2.0,
                    2.0,
                    height,
                )));
            }
            self.layout.bars[i].height = height;
            self.layout.bars[i].y = row_center - height / 2.0;
        }
    }
    fn progress_tick(&mut self, elapsed: f64) -> bool {
        let active = self.animation.advance_progress(elapsed);
        let _transaction = NoLayerActions::begin();
        self.layout.progress_fill.width = 48.0 * self.animation.progress;
        self.progress_fill.setFrame(rect(self.layout.progress_fill));
        active
    }
}

fn appended_text<'a>(previous: &str, next: &'a str) -> Option<&'a str> {
    next.strip_prefix(previous)
        .filter(|tail| !previous.is_empty() && !tail.is_empty())
}

const DISPLAY_INTERVAL: Duration = Duration::from_nanos(16_666_667);

#[derive(Default)]
struct DisplayFrames {
    deadline: Option<Instant>,
}

impl DisplayFrames {
    fn wake(&mut self, now: Instant) -> bool {
        if self.deadline.is_some() {
            return false;
        }
        self.deadline = Some(now + DISPLAY_INTERVAL);
        true
    }

    fn take_due(&mut self, now: Instant) -> bool {
        self.deadline.take_if(|deadline| *deadline <= now).is_some()
    }

    fn continue_waveform(&mut self, now: Instant, level: f64, heights: &[f64]) {
        // Rendered heights are already quantized to backing pixels. During
        // silent decay each decreases monotonically to the 2pt baseline.
        if level > SILENCE_THRESHOLD || heights.iter().any(|height| *height > 2.0) {
            self.wake(now);
        }
    }
}

enum PendingText {
    Transcript,
    PromptHint,
}

/// All AppKit objects and mutable presentation state are confined to the main
/// thread. The host schedules display frames only while their contents change.
pub struct Capsule {
    mtm: MainThreadMarker,
    panel: Retained<CapsulePanel>,
    renderer: Renderer,
    commands: CommandSink,
    state: State,
    placement: PlacementMode,
    custom_x: Option<f64>,
    custom_y: Option<f64>,
    expected_frame: Option<NSRect>,
    recording_started: Option<Instant>,
    last_timer_second: u64,
    connection_notice: Option<Value>,
    failure_deadline: Option<Instant>,
    hide_deadline: Option<Instant>,
    latest_transcript: String,
    prompt_hint: String,
    latest_audio_level: f64,
    input_monitor: InputLevelMonitor,
    active_input_advisory: InputAdvisory,
    display_frames: DisplayFrames,
    pending_text: Option<PendingText>,
    last_animation_tick: Instant,
    progress_active: bool,
    pending_cancel: Rc<Cell<bool>>,
}

impl Capsule {
    pub fn new(mtm: MainThreadMarker, commands: CommandSink) -> Result<Self> {
        let frame = NSScreen::mainScreen(mtm)
            .map(|s| s.frame())
            .unwrap_or_else(|| NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(1440.0, 900.0)));
        let content = NSRect::new(
            NSPoint::new(
                frame.origin.x + (frame.size.width - COMPACT_WIDTH) / 2.0,
                frame.origin.y + 20.0,
            ),
            NSSize::new(COMPACT_WIDTH, COMPACT_HEIGHT),
        );
        let allocated = CapsulePanel::alloc(mtm).set_ivars(());
        // SAFETY: Matches NSWindow's designated initializer. Rust retains the
        // window, so AppKit's releasedWhenClosed ownership is disabled below.
        let panel: Retained<CapsulePanel> = unsafe {
            msg_send![super(allocated), initWithContentRect: content, styleMask: NSWindowStyleMask::Borderless | NSWindowStyleMask::NonactivatingPanel, backing: NSBackingStoreType::Buffered, defer: false]
        };
        unsafe {
            panel.setReleasedWhenClosed(false);
        }
        panel.setLevel(1000);
        panel.setBackgroundColor(Some(&NSColor::clearColor()));
        panel.setOpaque(false);
        panel.setHasShadow(false);
        panel.setIgnoresMouseEvents(true);
        panel.setMovableByWindowBackground(false);
        panel.setCollectionBehavior(
            NSWindowCollectionBehavior::CanJoinAllSpaces
                | NSWindowCollectionBehavior::FullScreenAuxiliary
                | NSWindowCollectionBehavior::Stationary,
        );
        panel.setHidesOnDeactivate(false);
        let pending_cancel = Rc::new(Cell::new(false));
        let renderer = Renderer::new(mtm, commands.clone(), pending_cancel.clone());
        panel.setContentView(Some(&renderer.view));
        Ok(Self {
            mtm,
            panel,
            renderer,
            commands,
            state: State::Hidden,
            placement: PlacementMode::Bottom,
            custom_x: None,
            custom_y: None,
            expected_frame: None,
            recording_started: None,
            last_timer_second: 0,
            connection_notice: None,
            failure_deadline: None,
            hide_deadline: None,
            latest_transcript: String::new(),
            prompt_hint: String::new(),
            latest_audio_level: 0.0,
            input_monitor: InputLevelMonitor::default(),
            active_input_advisory: InputAdvisory::None,
            display_frames: DisplayFrames::default(),
            pending_text: None,
            last_animation_tick: Instant::now(),
            progress_active: false,
            pending_cancel,
        })
    }
    pub fn set_placement(&mut self, config: &Value) {
        self.placement = PlacementMode::parse(
            config["ui"]["capsule_position"]
                .as_str()
                .unwrap_or("bottom"),
        );
        self.custom_x = config["ui"]["capsule_custom_x"].as_f64();
        self.custom_y = config["ui"]["capsule_custom_y"].as_f64();
        let reduce = config["ui"]["reduce_motion"].as_bool().unwrap_or(false);
        self.renderer.user_reduce_motion = reduce;
        self.renderer.reduce_motion = reduce || Renderer::read_reduce_motion();
    }
    fn active_screen(&self) -> Option<Retained<NSScreen>> {
        let mouse = NSEvent::mouseLocation();
        NSScreen::screens(self.mtm)
            .iter()
            .find(|screen| {
                let f = screen.frame();
                mouse.x >= f.origin.x
                    && mouse.x < f.origin.x + f.size.width
                    && mouse.y >= f.origin.y
                    && mouse.y < f.origin.y + f.size.height
            })
            .or_else(|| NSScreen::mainScreen(self.mtm))
    }
    fn persist_drag_if_moved(&mut self) {
        let Some(expected) = self.expected_frame.take() else {
            return;
        };
        if self.panel.ignoresMouseEvents() {
            return;
        }
        let frame = self.panel.frame();
        // Compare against the last programmatic frame (which tracks resize
        // recentering) so live transcript expansion is never mistaken for a drag.
        let expected_cx = expected.origin.x + expected.size.width / 2.0;
        let current_cx = frame.origin.x + frame.size.width / 2.0;
        let dy = (frame.origin.y - expected.origin.y).abs();
        if (current_cx - expected_cx).abs() <= 8.0 && dy <= 8.0 {
            return;
        }
        let Some(screen) = self.panel.screen().or_else(|| self.active_screen()) else {
            return;
        };
        let visible = screen.visibleFrame();
        // Normalize using compact dimensions anchored at the dragged center/bottom
        // so restoring on the next session places the capsule at the exact spot.
        let compact_x = current_cx - COMPACT_WIDTH / 2.0;
        let compact_y = frame.origin.y;
        let max_x = (visible.size.width - COMPACT_WIDTH).max(1.0);
        let max_y = (visible.size.height - COMPACT_HEIGHT).max(1.0);
        let nx = ((compact_x - visible.origin.x) / max_x).clamp(0.0, 1.0);
        let ny = ((compact_y - visible.origin.y) / max_y).clamp(0.0, 1.0);
        self.placement = PlacementMode::Custom;
        self.custom_x = Some(nx);
        self.custom_y = Some(ny);
        let _ = self.commands.request_checked(
            "sync_form_state",
            json!({
                "state": {
                    "ui": {
                        "capsule_position": "custom",
                        "capsule_custom_x": nx,
                        "capsule_custom_y": ny,
                    }
                }
            }),
        );
    }
    pub fn show(&mut self, mode: &str, prompt_mode: bool, hint: &str) {
        self.present(State::Recording, mode, prompt_mode, hint);
    }
    pub fn show_starting(&mut self, mode: &str, prompt_mode: bool, hint: &str) {
        self.present(State::Starting, mode, prompt_mode, hint);
    }
    /// Keep the panel ordered in place while adopting the backend's mode.
    pub(crate) fn adopt_starting_mode(&mut self, mode: &str, prompt_mode: bool) -> bool {
        if self.state != State::Starting {
            return false;
        }
        self.renderer.mode = display_mode(mode, prompt_mode);
        true
    }
    fn present(&mut self, state: State, mode: &str, prompt_mode: bool, hint: &str) {
        self.connection_notice = None;
        self.failure_deadline = None;
        self.hide_deadline = None;
        self.pending_cancel.set(false);
        self.latest_transcript.clear();
        self.pending_text = None;
        self.prompt_hint = hint.into();
        self.state = state;
        self.renderer.mode = display_mode(mode, prompt_mode);
        self.renderer.set_notice_tone(NoticeTone::Default);
        self.renderer.set_streaming_advisory(InputAdvisory::None);
        self.renderer.set_timer("");
        self.input_monitor.reset();
        self.active_input_advisory = InputAdvisory::None;
        self.recording_started = (state == State::Recording).then(Instant::now);
        self.last_timer_second = 0;
        self.resize(false, "");
        let interactive = state == State::Recording && !is_push_to_talk(&self.renderer.mode);
        self.panel.setIgnoresMouseEvents(!interactive);
        self.panel.setMovableByWindowBackground(interactive);
        if let Some(screen) = self.active_screen() {
            let f = screen.frame();
            let v = screen.visibleFrame();
            let (ox, oy) = compute_origin(
                Frame::new(f.origin.x, f.origin.y, f.size.width, f.size.height),
                Frame::new(v.origin.x, v.origin.y, v.size.width, v.size.height),
                COMPACT_WIDTH,
                COMPACT_HEIGHT,
                self.placement,
                self.custom_x,
                self.custom_y,
            );
            let origin = NSPoint::new(ox, oy);
            self.panel.setFrameOrigin(origin);
            self.expected_frame = Some(self.panel.frame());
        }
        self.renderer.update_labels();
        self.renderer.relayout();
        self.renderer.set_state(state);
        if state == State::Recording {
            self.show_initial_prompt_hint();
        }
        self.panel.orderFront(None);
        self.latest_audio_level = 0.0;
        self.progress_active = false;
        self.restart_frames();
    }
    fn show_initial_prompt_hint(&mut self) {
        if is_prompt(&self.renderer.mode) {
            let hint = if self.prompt_hint.is_empty() {
                local_prompt_hint("", &self.renderer.language)
            } else {
                self.prompt_hint.clone()
            };
            self.update_prompt_hint(&hint);
        }
    }
    /// Switch an already-visible recording capsule to hands-free presentation
    /// without restarting the elapsed timer or wiping partial transcript text.
    pub fn latch_hands_free(&mut self, prompt_mode: bool, hint: &str) {
        if self.adopt_starting_mode("handsFree", prompt_mode) {
            self.prompt_hint = hint.into();
            return;
        }
        if self.state != State::Recording {
            self.show("handsFree", prompt_mode, hint);
            return;
        }
        self.renderer.mode = display_mode("handsFree", prompt_mode);
        if is_prompt(&self.renderer.mode) && self.active_input_advisory != InputAdvisory::None {
            self.active_input_advisory = InputAdvisory::None;
            self.renderer.set_streaming_advisory(InputAdvisory::None);
        }
        self.restart_frames();
        self.panel.setIgnoresMouseEvents(false);
        self.panel.setMovableByWindowBackground(true);
        self.expected_frame = Some(self.panel.frame());
        self.renderer.update_labels();
        self.renderer.relayout();
    }
    pub fn hide(&mut self) {
        if self.failure_deadline.is_some() {
            return;
        }
        self.persist_drag_if_moved();
        self.connection_notice = None;
        self.recording_started = None;
        self.last_timer_second = 0;
        self.active_input_advisory = InputAdvisory::None;
        self.progress_active = false;
        self.state = State::Hidden;
        self.display_frames.deadline = None;
        self.pending_text = None;
        self.renderer.set_timer("");
        self.renderer.set_notice_tone(NoticeTone::Default);
        self.renderer.set_streaming_advisory(InputAdvisory::None);
        self.renderer.set_state(State::Hidden);
        self.panel.setIgnoresMouseEvents(true);
        self.panel.setMovableByWindowBackground(false);
        self.resize(false, "");
        self.hide_deadline = Some(Instant::now() + std::time::Duration::from_secs_f64(HIDE_DELAY));
    }
    /// Explicit host teardown must dismiss a terminal notice immediately even
    /// when ordinary idle/hide events preserve it for the reading deadline.
    pub fn close(&mut self) {
        self.failure_deadline = None;
        self.hide_deadline = None;
        self.connection_notice = None;
        self.expected_frame = None;
        self.recording_started = None;
        self.last_timer_second = 0;
        self.input_monitor.reset();
        self.active_input_advisory = InputAdvisory::None;
        self.progress_active = false;
        self.latest_audio_level = 0.0;
        self.pending_cancel.set(false);
        self.state = State::Hidden;
        self.display_frames.deadline = None;
        self.pending_text = None;
        self.renderer.set_timer("");
        self.renderer.set_notice_tone(NoticeTone::Default);
        self.renderer.set_streaming_advisory(InputAdvisory::None);
        self.renderer.set_state(State::Hidden);
        self.panel.setIgnoresMouseEvents(true);
        self.panel.setMovableByWindowBackground(false);
        self.panel.orderOut(None);
    }
    pub fn update_state(&mut self, state: &str) {
        let next = match state {
            "recording" => State::Recording,
            "processing" => State::Processing,
            "hidden" => State::Hidden,
            _ => return,
        };
        if next == State::Recording && self.state != State::Recording && self.state != State::Hidden
        {
            self.input_monitor.reset();
            self.active_input_advisory = InputAdvisory::None;
            self.renderer.set_streaming_advisory(InputAdvisory::None);
        }
        if next == State::Recording && self.recording_started.is_none() {
            self.recording_started = Some(Instant::now());
            self.last_timer_second = 0;
        }
        if self.failure_deadline.is_some() || self.connection_notice.is_some() {
            if next != State::Hidden {
                self.state = next;
            }
            return;
        }
        if next == State::Hidden {
            self.hide();
            return;
        }
        if self.state == State::Hidden || self.state == next {
            return;
        }
        if next == State::Processing {
            self.persist_drag_if_moved();
            self.recording_started = None;
            self.active_input_advisory = InputAdvisory::None;
            self.renderer.set_streaming_advisory(InputAdvisory::None);
            self.renderer.set_timer("");
        }
        let was_starting = self.state == State::Starting;
        self.state = next;
        self.renderer.set_state(next);
        self.restart_frames();
        if next == State::Processing {
            self.resize(false, "");
            self.progress_active = true;
            self.panel.setIgnoresMouseEvents(true);
            self.panel.setMovableByWindowBackground(false);
        } else if was_starting {
            let ptt = is_push_to_talk(&self.renderer.mode);
            self.panel.setIgnoresMouseEvents(ptt);
            self.panel.setMovableByWindowBackground(!ptt);
            self.show_initial_prompt_hint();
        }
    }
    pub fn set_language(&mut self, language: &str) {
        let language = if language.to_lowercase().starts_with("zh") {
            "zh"
        } else {
            "en"
        };
        if self.renderer.language == language {
            return;
        }
        self.renderer.language = language.into();
        self.renderer.update_labels();
        self.renderer.relayout();
        if let Some(notice) = self.connection_notice.clone() {
            self.present_connection(&notice);
        } else if self.state == State::Recording && is_prompt(&self.renderer.mode) {
            let hint = local_prompt_hint(&self.latest_transcript, &self.renderer.language);
            self.update_prompt_hint(&hint);
        } else if let Some(key) = advisory_hint_key(self.active_input_advisory) {
            let hint = translation(&self.renderer.language, key);
            self.resize(true, hint);
            self.renderer.set_text(hint);
        }
    }
    pub fn set_processing_stage(&mut self, stage: &str) {
        let stage = if stage.is_empty() {
            "transcribing"
        } else {
            stage
        };
        if self.renderer.stage != stage {
            self.renderer.stage = stage.into();
            self.renderer.update_labels();
            self.renderer.relayout();
        }
    }
    fn restart_frames(&mut self) -> bool {
        let now = Instant::now();
        let scheduled = self.display_frames.wake(now);
        if scheduled {
            self.last_animation_tick = now;
        }
        scheduled
    }

    pub fn update_audio_level(&mut self, level: f64) {
        self.queue_audio_level(level);
    }

    pub fn update_audio_level_with_rms(&mut self, level: f64, rms: Option<f64>) {
        self.queue_audio_level_with_rms(level, rms);
    }

    pub(crate) fn queue_audio_level(&mut self, level: f64) -> bool {
        self.queue_audio_level_with_rms(level, Some(level))
    }

    pub(crate) fn queue_audio_level_with_rms(&mut self, level: f64, rms: Option<f64>) -> bool {
        let (visual_level, linear_rms) = resolve_audio_level_sample(level, rms);
        let mut advisory_changed = false;
        if self.state == State::Recording
            && self.connection_notice.is_none()
            && self.failure_deadline.is_none()
        {
            self.input_monitor.observe_level(linear_rms);
            if self.active_input_advisory != InputAdvisory::None {
                let next = self.current_input_advisory(Instant::now());
                if next != self.active_input_advisory {
                    self.apply_input_advisory(next);
                    advisory_changed = true;
                }
            }
        }
        let previous = std::mem::replace(&mut self.latest_audio_level, visual_level);
        let frames = self.state == State::Recording
            && self.connection_notice.is_none()
            && self.failure_deadline.is_none()
            && (previous != visual_level || visual_level > SILENCE_THRESHOLD)
            && self.restart_frames();
        advisory_changed || frames
    }

    pub(crate) fn queue_streaming_text(&mut self, text: &str) -> bool {
        if self.state == State::Recording {
            self.input_monitor.observe_streaming_text(text);
            if !text.trim().is_empty() && self.active_input_advisory != InputAdvisory::None {
                self.active_input_advisory = InputAdvisory::None;
                self.renderer.set_streaming_advisory(InputAdvisory::None);
            }
        }
        if self.latest_transcript == text {
            return false;
        }
        text.clone_into(&mut self.latest_transcript);
        self.pending_text = Some(PendingText::Transcript);
        self.connection_notice.is_none() && self.failure_deadline.is_none() && self.restart_frames()
    }

    pub(crate) fn queue_prompt_hint(&mut self, hint: &str) -> bool {
        hint.clone_into(&mut self.prompt_hint);
        if self.state != State::Recording || !is_prompt(&self.renderer.mode) {
            return false;
        }
        self.pending_text = Some(PendingText::PromptHint);
        self.connection_notice.is_none() && self.failure_deadline.is_none() && self.restart_frames()
    }

    fn flush_streaming_text(&mut self) {
        if matches!(self.state, State::Hidden | State::Starting) {
            return;
        }
        let Some(pending) = self.pending_text.take() else {
            return;
        };
        let prompt = self.state == State::Recording && is_prompt(&self.renderer.mode);
        let text = match pending {
            PendingText::PromptHint if prompt => &self.prompt_hint,
            PendingText::PromptHint => return,
            PendingText::Transcript if prompt => {
                self.prompt_hint =
                    local_prompt_hint(&self.latest_transcript, &self.renderer.language);
                &self.prompt_hint
            }
            PendingText::Transcript => &self.latest_transcript,
        };
        let visible = visible_text(text);
        let expanded = !visible.trim().is_empty();
        let width = if !expanded {
            COMPACT_WIDTH
        } else if self.state == State::Recording {
            RECORDING_WIDTH
        } else {
            NOTICE_WIDTH
        };
        let append_at_cap = self.renderer.width == width
            && self.renderer.height == MAX_HEIGHT
            && appended_text(&self.renderer.streaming_text, &visible).is_some();
        self.renderer.set_streaming_advisory(InputAdvisory::None);
        if let Some(scroll_x) = self.renderer.replace_text(&visible) {
            let height = if !expanded {
                COMPACT_HEIGHT
            } else if append_at_cap {
                MAX_HEIGHT
            } else {
                self.renderer.measured_transcript_height(width)
            };
            self.apply_bounds(width, height, expanded);
            self.renderer.pin_text_document_width();
            self.renderer.scroll_to_latest(scroll_x);
        }
    }

    pub fn update_prompt_hint(&mut self, hint: &str) {
        self.prompt_hint = hint.into();
        if self.state == State::Recording
            && is_prompt(&self.renderer.mode)
            && self.connection_notice.is_none()
            && self.failure_deadline.is_none()
        {
            let visible = visible_text(hint);
            self.resize(!hint.trim().is_empty(), &visible);
            self.renderer.set_text(&visible);
        }
    }
    pub fn update_streaming_text(&mut self, text: &str) {
        self.pending_text = None;
        if self.state == State::Recording {
            self.input_monitor.observe_streaming_text(text);
            if !text.trim().is_empty() && self.active_input_advisory != InputAdvisory::None {
                self.active_input_advisory = InputAdvisory::None;
                self.renderer.set_streaming_advisory(InputAdvisory::None);
            }
        }
        let appended =
            !self.latest_transcript.is_empty() && text.starts_with(&self.latest_transcript);
        if self.latest_transcript != text {
            text.clone_into(&mut self.latest_transcript);
        }
        if self.connection_notice.is_some()
            || self.failure_deadline.is_some()
            || matches!(self.state, State::Hidden | State::Starting)
        {
            return;
        }
        if self.state == State::Recording && is_prompt(&self.renderer.mode) {
            let hint = local_prompt_hint(text, &self.renderer.language);
            self.update_prompt_hint(&hint);
            return;
        }
        let visible = visible_text(text);
        self.resize_text(!text.trim().is_empty(), &visible, appended);
        self.renderer.set_text(&visible);
    }
    pub fn show_failure(&mut self, message: &str) {
        if self.connection_notice.is_some() {
            return;
        }
        self.hide_deadline = None;
        self.progress_active = false;
        self.recording_started = None;
        self.active_input_advisory = InputAdvisory::None;
        self.renderer.set_streaming_advisory(InputAdvisory::None);
        self.renderer.set_timer("");
        self.failure_deadline =
            Some(Instant::now() + std::time::Duration::from_secs_f64(FAILURE_DURATION));
        self.state = State::ConnectionError;
        self.renderer.set_notice_tone(NoticeTone::Danger);
        self.renderer.set_copy_result(false);
        self.renderer.connection_title = translation(&self.renderer.language, "failure").into();
        let display_message = self
            .input_monitor
            .post_stop_diagnostic(message, &self.renderer.language)
            .unwrap_or(message);
        let visible = visible_text(display_message);
        self.resize(!display_message.trim().is_empty(), &visible);
        self.renderer.set_state(State::ConnectionError);
        self.renderer.update_labels();
        self.renderer.set_text(&visible);
        self.renderer.relayout();
        self.panel.setIgnoresMouseEvents(true);
        self.panel.setMovableByWindowBackground(false);
        self.panel.orderFront(None);
    }
    /// Non-blocking amber notice when raw text was delivered but optional
    /// second-stage polishing fell back.
    pub fn show_warning(&mut self, message: &str) {
        if self.connection_notice.is_some() || self.failure_deadline.is_some() {
            return;
        }
        let title = translation(&self.renderer.language, "polish_warning");
        self.warning_notice(title, message, false);
    }

    pub fn show_result_notice(&mut self, title: &str, transcript: &str) {
        self.connection_notice = None;
        self.warning_notice(title, transcript, true);
    }

    fn warning_notice(&mut self, title: &str, message: &str, copy: bool) {
        self.hide_deadline = None;
        self.progress_active = false;
        self.recording_started = None;
        self.active_input_advisory = InputAdvisory::None;
        self.renderer.set_streaming_advisory(InputAdvisory::None);
        self.renderer.set_timer("");
        self.failure_deadline =
            Some(Instant::now() + std::time::Duration::from_secs_f64(WARNING_DURATION));
        self.state = State::ConnectionError;
        self.renderer.set_notice_tone(NoticeTone::Warning);
        self.renderer.connection_title = title.into();
        self.renderer.set_copy_result(copy);
        let visible = visible_text(message);
        self.resize(!message.trim().is_empty(), &visible);
        self.renderer.set_state(State::ConnectionError);
        self.renderer.update_labels();
        self.renderer.set_text(&visible);
        self.renderer.relayout();
        self.panel.setIgnoresMouseEvents(!copy);
        self.panel.setMovableByWindowBackground(false);
        self.panel.orderFront(None);
    }
    pub fn show_connection(&mut self, status: &Value) {
        if self.failure_deadline.is_some() || self.state == State::Hidden {
            return;
        }
        let status = status
            .get("status")
            .filter(|v| v.is_object())
            .unwrap_or(status);
        let phase = status["phase"].as_str().unwrap_or("");
        if phase == "connecting" && status["retry"].as_u64().unwrap_or(0) == 0 {
            return;
        }
        if phase == "ready" {
            if self.connection_notice.take().is_none() {
                return;
            }
            self.renderer.set_state(self.state);
            self.resize(false, "");
            if self.state == State::Recording && is_prompt(&self.renderer.mode) {
                let hint = self.prompt_hint.clone();
                self.update_prompt_hint(&hint);
            } else {
                let text = self.latest_transcript.clone();
                self.update_streaming_text(&text);
            }
            let interactive =
                self.state == State::Recording && !is_push_to_talk(&self.renderer.mode);
            self.panel.setIgnoresMouseEvents(!interactive);
            self.panel.setMovableByWindowBackground(interactive);
            self.progress_active = self.state == State::Processing;
            self.latest_audio_level = 0.0;
            self.restart_frames();
            return;
        }
        self.connection_notice = Some(status.clone());
        self.active_input_advisory = InputAdvisory::None;
        self.renderer.set_streaming_advisory(InputAdvisory::None);
        self.progress_active = false;
        self.present_connection(status);
    }
    fn present_connection(&mut self, status: &Value) {
        let (title, detail) = connection_text(status, &self.renderer.language);
        self.renderer.connection_title = title;
        let visible = visible_text(&detail);
        self.resize(true, &visible);
        self.renderer.set_state(State::ConnectionError);
        self.renderer.update_labels();
        self.renderer.set_text(&visible);
        self.renderer.relayout();
        self.panel.setIgnoresMouseEvents(false);
    }
    fn resize(&mut self, expanded: bool, text: &str) {
        self.resize_text(expanded, text, false);
    }

    fn resize_text(&mut self, expanded: bool, text: &str, appended: bool) {
        let width = if !expanded {
            COMPACT_WIDTH
        } else if self.state == State::Recording
            && self.connection_notice.is_none()
            && self.failure_deadline.is_none()
        {
            RECORDING_WIDTH
        } else {
            NOTICE_WIDTH
        };
        let height = if !expanded {
            COMPACT_HEIGHT
        } else if self.renderer.expanded
            && self.renderer.width == width
            && (self.renderer.streaming_text == text
                || self.renderer.height == MAX_HEIGHT && appended)
        {
            // An unchanged document or an append to a clamped document keeps its height.
            self.renderer.height
        } else {
            self.renderer.preferred_height(text, width)
        };
        self.apply_bounds(width, height, expanded);
    }

    fn apply_bounds(&mut self, width: f64, height: f64, expanded: bool) {
        if self.renderer.width == width
            && self.renderer.height == height
            && self.renderer.expanded == expanded
        {
            return;
        }
        let frame = self.panel.frame();
        let center = frame.origin.x + frame.size.width / 2.0;
        let raw_x = center - width / 2.0;
        let raw_y = if self.placement == PlacementMode::Top {
            frame.origin.y + frame.size.height - height
        } else {
            frame.origin.y
        };
        let (origin_x, origin_y) = if self.placement != PlacementMode::Bottom
            && let Some(screen) = self.panel.screen().or_else(|| self.active_screen())
        {
            let v = screen.visibleFrame();
            clamp_frame_to_visible(
                raw_x,
                raw_y,
                width,
                height,
                Frame::new(v.origin.x, v.origin.y, v.size.width, v.size.height),
            )
        } else {
            (raw_x, raw_y)
        };
        if frame.size.width != width
            || frame.size.height != height
            || (frame.origin.x - origin_x).abs() > 0.5
            || (frame.origin.y - origin_y).abs() > 0.5
        {
            let new_frame =
                NSRect::new(NSPoint::new(origin_x, origin_y), NSSize::new(width, height));
            self.panel.setFrame_display(new_frame, true);
            if self.expected_frame.is_some() {
                self.expected_frame = Some(self.panel.frame());
            }
        }
        self.renderer.set_container(width, height, expanded);
    }
    /// Advance animation and expire notices on the host's main-thread timer.
    pub fn tick(&mut self) {
        let now = Instant::now();
        if self.pending_cancel.replace(false) {
            self.hide();
        }
        if self
            .failure_deadline
            .is_some_and(|deadline| now >= deadline)
        {
            self.failure_deadline = None;
            self.hide();
        }
        if self.hide_deadline.is_some_and(|deadline| now >= deadline) {
            self.panel.orderOut(None);
            self.hide_deadline = None;
        }
        if self.connection_notice.is_some() || self.failure_deadline.is_some() {
            return;
        }
        if let Some(deadline) = self.elapsed_label_deadline()
            && now >= deadline
            && let Some(started) = self.recording_started
        {
            let secs = now.duration_since(started).as_secs();
            self.last_timer_second = secs;
            self.renderer.set_timer(&format_elapsed(secs));
        }
        self.sync_input_advisory(now);
        if !self.display_frames.take_due(now) {
            return;
        }
        self.flush_streaming_text();
        let elapsed = now.duration_since(self.last_animation_tick).as_secs_f64();
        self.last_animation_tick = now;
        if self.state == State::Recording {
            self.renderer.waveform_tick(
                self.latest_audio_level,
                elapsed,
                self.panel.backingScaleFactor(),
            );
            self.display_frames.continue_waveform(
                now,
                self.latest_audio_level,
                &self.renderer.animation.heights[..self.renderer.layout.bars.len()],
            );
            if self.display_frames.deadline.is_none() {
                self.renderer.animation.reset_waveform();
            }
        } else if self.state == State::Processing && self.progress_active {
            self.progress_active = self.renderer.progress_tick(elapsed);
            if self.progress_active {
                self.display_frames.wake(now);
            }
        }
    }
    fn current_input_advisory(&self, now: Instant) -> InputAdvisory {
        if self.state != State::Recording
            || self.connection_notice.is_some()
            || self.failure_deadline.is_some()
            || is_prompt(&self.renderer.mode)
            || !self.latest_transcript.trim().is_empty()
        {
            return InputAdvisory::None;
        }
        let Some(started) = self.recording_started else {
            return InputAdvisory::None;
        };
        self.input_monitor
            .advisory(now.saturating_duration_since(started).as_secs_f64())
    }

    fn apply_input_advisory(&mut self, advisory: InputAdvisory) {
        if self.active_input_advisory == advisory {
            return;
        }
        self.active_input_advisory = advisory;
        self.renderer.set_streaming_advisory(advisory);
        if self.state != State::Recording
            || self.connection_notice.is_some()
            || self.failure_deadline.is_some()
            || is_prompt(&self.renderer.mode)
            || !self.latest_transcript.trim().is_empty()
        {
            return;
        }
        match advisory_hint_key(advisory) {
            Some(key) => {
                let hint = translation(&self.renderer.language, key);
                self.resize(true, hint);
                self.renderer.set_text(hint);
            }
            None => {
                self.resize(false, "");
                self.renderer.set_text("");
            }
        }
    }

    fn sync_input_advisory(&mut self, now: Instant) {
        let next = self.current_input_advisory(now);
        self.apply_input_advisory(next);
    }

    fn advisory_deadline(&self) -> Option<Instant> {
        advisory_deadline_for(
            self.state == State::Recording,
            is_prompt(&self.renderer.mode),
            !self.latest_transcript.trim().is_empty(),
            self.recording_started,
            &self.input_monitor,
            self.active_input_advisory,
        )
    }

    fn elapsed_label_deadline(&self) -> Option<Instant> {
        (self.state == State::Recording
            && matches!(self.renderer.mode.as_str(), "handsFree" | "prompt"))
        .then(|| {
            self.recording_started
                .map(|start| start + Duration::from_secs(self.last_timer_second + 1))
        })
        .flatten()
    }

    pub fn next_tick_delay(&self, now: Instant) -> Option<Duration> {
        let live = self.connection_notice.is_none() && self.failure_deadline.is_none();
        next_tick_delay(
            now,
            self.pending_cancel.get(),
            [
                self.failure_deadline,
                self.hide_deadline,
                live.then_some(self.display_frames.deadline).flatten(),
                live.then(|| self.elapsed_label_deadline()).flatten(),
                live.then(|| self.advisory_deadline()).flatten(),
            ],
        )
    }
    pub fn is_visible(&self) -> bool {
        self.panel.isVisible()
    }
    #[cfg(feature = "ui-test")]
    pub(crate) fn has_presented_frame(&self) -> bool {
        if !self.panel.isVisible() {
            return false;
        }
        self.panel.displayIfNeeded();
        CATransaction::flush();
        crate::platform::screen::window_is_onscreen(self.panel.windowNumber() as i64)
    }

    #[cfg(feature = "ui-test")]
    pub(crate) fn recording_presentation(&self) -> (&str, bool) {
        (&self.renderer.mode, !self.renderer.finish_button.isHidden())
    }
    pub fn is_failure(&self) -> bool {
        self.failure_deadline.is_some()
            || self.connection_notice.as_ref().is_some_and(|v| {
                matches!(v["phase"].as_str(), Some("failed" | "microphone_failed"))
            })
    }
    pub fn current_state(&self) -> &'static str {
        if self.failure_deadline.is_some() {
            "failure"
        } else if self.connection_notice.is_some() {
            "connection_error"
        } else {
            match self.state {
                State::Hidden => "hidden",
                State::Starting => "starting",
                State::Recording => "recording",
                State::Processing => "processing",
                State::ConnectionError => "connection_error",
            }
        }
    }
    /// Export actual AppKit pixels (including its system font rasterization).
    pub fn save_snapshot(&self, path: &Path) -> Result<()> {
        let bounds = self.renderer.view.bounds();
        let bitmap = self
            .renderer
            .view
            .bitmapImageRepForCachingDisplayInRect(bounds)
            .context("capsule bitmap allocation failed")?;
        self.renderer
            .view
            .cacheDisplayInRect_toBitmapImageRep(bounds, &bitmap);
        let properties = NSDictionary::new();
        // SAFETY: Empty properties use AppKit's default PNG encoder settings.
        let data = unsafe {
            bitmap.representationUsingType_properties(NSBitmapImageFileType::PNG, &properties)
        }
        .context("capsule PNG encoding failed")?;
        std::fs::write(path, data.to_vec()).context("write capsule snapshot")
    }
    pub fn snapshot_metadata(&self) -> Value {
        let frame = self.panel.frame();
        let clip = self.renderer.streaming_scroll.contentView().bounds();
        let document = self.renderer.streaming_label.frame();
        json!({ "panel": Frame::new(frame.origin.x, frame.origin.y, frame.size.width, frame.size.height), "state": self.renderer.state, "mode": self.renderer.mode, "language": self.renderer.language, "stage": self.renderer.stage, "surface_alpha": self.renderer.surface.alphaValue(), "ignores_mouse_events": self.panel.ignoresMouseEvents(), "can_become_key": self.panel.canBecomeKeyWindow(), "can_become_main": self.panel.canBecomeMainWindow(), "recording_label": self.renderer.recording_label.stringValue().to_string(), "thinking_label": self.renderer.thinking_label.stringValue().to_string(), "visible_text": self.renderer.streaming_label.string().to_string(), "scroll_x": clip.origin.x, "scroll_y": clip.origin.y, "scroll_width": clip.size.width, "scroll_height": clip.size.height, "document_width": document.size.width, "document_height": document.size.height, "progress": self.renderer.animation.progress, "layout": self.renderer.layout })
    }
    /// Deterministic fixture frames. Normal operation uses tick's monotonic
    /// elapsed time; fixtures can compare equal inputs at an exact timestamp.
    pub fn advance_fixture(&mut self, level: f64, elapsed: f64, reduce_motion: bool) {
        self.renderer.reduce_motion = reduce_motion;
        if self.renderer.state == State::Recording {
            self.renderer
                .waveform_tick(level, elapsed, self.panel.backingScaleFactor());
        } else if self.renderer.state == State::Processing {
            self.renderer.progress_tick(elapsed);
        }
    }
    /// Only used by parity tooling to reproduce the original 24 renderer cases.
    pub fn set_fixture_container(&mut self, width: f64, height: f64, expanded: bool) {
        let frame = self.panel.frame();
        self.panel
            .setFrame_display(NSRect::new(frame.origin, NSSize::new(width, height)), true);
        self.renderer.set_container(width, height, expanded);
    }
    /// Exercise the actual AppKit renderer and export a reproducible fixture
    /// set. No microphone, ASR, paste or model access is requested.
    pub fn export_parity_fixtures(&mut self, directory: &Path) -> Result<Value> {
        std::fs::create_dir_all(directory)?;
        let mut metadata = serde_json::Map::new();
        for language in ["zh", "en"] {
            self.set_language(language);
            for mode in [
                "pushToTalk",
                "handsFree",
                "prompt",
                "promptPushToTalk",
                "command",
                "meeting",
            ] {
                self.show(mode, false, "");
                // Renderer-level fixtures intentionally omit the local coach.
                self.renderer.set_text("");
                for expanded in [false, true] {
                    self.set_fixture_container(
                        if expanded { 360.0 } else { 240.0 },
                        if expanded { 200.0 } else { 80.0 },
                        expanded,
                    );
                    self.renderer.set_text(if expanded {
                        "说明文字 / Explain the task"
                    } else {
                        ""
                    });
                    self.renderer.animation.phase = 0.0;
                    self.renderer.animation.reset_waveform();
                    for _ in 0..20 {
                        self.advance_fixture(0.7, 1.0 / 120.0, false);
                    }
                    self.validate_recording_geometry()?;
                    let name = format!(
                        "{language}-{mode}-{}",
                        if expanded { "expanded" } else { "compact" }
                    );
                    self.capture_fixture(directory, &name, &mut metadata)?;
                }
                self.hide();
                anyhow::ensure!(
                    self.renderer.surface.alphaValue() == 0.0,
                    "hidden surface still visible"
                );
            }
        }
        self.set_language("zh");
        self.show("handsFree", false, "");
        let samples = [
            ("one-line", "再者呢，你看。".to_owned()),
            ("two-lines", "第一行短内容\n第二行短内容".to_owned()),
            ("wrapped", "你看一下现在这个波形，它的长度还是不够长，跟这个窗口的长度不成正比。再者呢，只有几个字的时候就展开了全部窗口。希望窗口可以随着文字增加，逐行展开，并始终保留清楚的波形。".to_owned()),
            ("overflow", format!("{}LATEST END", "长文本😀 English\n".repeat(100))),
        ];
        let mut heights = Vec::new();
        for (name, text) in &samples {
            self.update_streaming_text(text);
            heights.push(self.panel.frame().size.height);
            let last_bar = self.renderer.layout.bars.last().unwrap();
            let span = last_bar.x + last_bar.width - self.renderer.layout.bars[0].x;
            anyhow::ensure!(
                span >= self.renderer.layout.surface.width * 0.70,
                "expanded waveform too short"
            );
            if *name != "overflow" {
                let manager = unsafe { self.renderer.streaming_label.layoutManager() }
                    .context("text layout manager")?;
                let container = unsafe { self.renderer.streaming_label.textContainer() }
                    .context("text container")?;
                manager.ensureLayoutForTextContainer(&container);
                let used = manager.usedRectForTextContainer(&container).size.height;
                anyhow::ensure!(
                    used <= self.renderer.streaming_scroll.contentSize().height + 1.0,
                    "wrapped transcript clipped"
                );
            }
            self.renderer.animation.phase = 0.0;
            self.renderer.animation.reset_waveform();
            for _ in 0..20 {
                self.advance_fixture(0.7, 1.0 / 120.0, false);
            }
            self.capture_fixture(directory, name, &mut metadata)?;
        }
        anyhow::ensure!(
            heights[0] < heights[1]
                && heights[1] < heights[2]
                && heights[2] <= heights[3]
                && heights[3] == 200.0,
            "transcript height progression differs from original"
        );
        let base_y = self.panel.frame().origin.y;
        self.update_streaming_text(&samples[0].1);
        anyhow::ensure!(
            self.panel.frame().size.height == heights[0] && self.panel.frame().origin.y == base_y,
            "correction did not shrink in place"
        );
        self.update_streaming_text("");
        anyhow::ensure!(
            self.panel.frame().size.height == 80.0,
            "empty transcript not compact"
        );
        for mode in ["handsFree", "pushToTalk", "prompt", "promptPushToTalk"] {
            self.show(mode, false, "");
            let retry = json!({"phase":"retrying","error":"连接超时：无法连接 dashscope.aliyuncs.com","retry":3,"delay":4});
            self.show_connection(&retry);
            anyhow::ensure!(
                !self.panel.ignoresMouseEvents()
                    && !self.renderer.cancel_button.isHidden()
                    && self.renderer.finish_button.isHidden(),
                "connection controls differ"
            );
            self.capture_fixture(
                directory,
                &format!("connection-retry-{mode}"),
                &mut metadata,
            )?;
            self.update_state("processing");
            anyhow::ensure!(
                self.renderer.state == State::ConnectionError,
                "notice lost on processing"
            );
            self.show_connection(&json!({"phase":"ready"}));
            anyhow::ensure!(
                self.renderer.state == State::Processing,
                "ready did not restore processing"
            );
            self.show_connection(
                &json!({"phase":"failed","error":"403：没有该模型的访问权限","retry":5}),
            );
            self.update_state("hidden");
            self.show_failure("generic failure");
            anyhow::ensure!(
                self.connection_notice.is_some() && self.failure_deadline.is_none(),
                "terminal connection notice replaced"
            );
            self.capture_fixture(
                directory,
                &format!("connection-failed-{mode}"),
                &mut metadata,
            )?;
            self.hide();
        }
        self.show("handsFree", false, "");
        self.update_state("processing");
        self.show_failure("识别服务返回 403");
        self.update_state("hidden");
        self.show_connection(&json!({"phase":"retrying","retry":3,"delay":4}));
        anyhow::ensure!(
            self.failure_deadline.is_some()
                && self.renderer.thinking_label.stringValue().to_string() == "听写失败",
            "failure not preserved through late idle/connection"
        );
        self.capture_fixture(directory, "failure-notice", &mut metadata)?;
        self.failure_deadline = None;
        self.hide();
        self.show("handsFree", false, "");
        self.update_state("processing");
        self.set_fixture_container(400.0, 200.0, true);
        for stage in [
            "transcribing",
            "polishing",
            "understanding",
            "searching",
            "generating",
            "meeting_transcribing",
            "meeting_summarizing",
        ] {
            self.set_processing_stage(stage);
            anyhow::ensure!(
                self.renderer.thinking_label.intrinsicContentSize().width
                    <= self.renderer.layout.thinking_label.width,
                "processing label clipped"
            );
        }
        self.renderer.set_text(&visible_text(&format!(
            "{}LATEST END",
            "长文本😀 English\n".repeat(600)
        )));
        let clip = self.renderer.streaming_scroll.contentView().bounds();
        let document = self.renderer.streaming_label.frame();
        anyhow::ensure!(
            clip.origin.y > 0.0
                && (clip.origin.y + clip.size.height - document.size.height).abs() < 2.0,
            "long transcript did not scroll to latest output"
        );
        self.capture_fixture(directory, "long-streaming", &mut metadata)?;
        for _ in 0..500 {
            self.advance_fixture(0.0, 1.0 / 120.0, false);
        }
        anyhow::ensure!(
            self.renderer.animation.progress > 0.89 && self.renderer.animation.progress <= 0.9,
            "progress exceeded original asymptote"
        );
        for language in ["zh", "en"] {
            self.set_language(language);
            for stage in [
                "transcribing",
                "polishing",
                "understanding",
                "searching",
                "generating",
                "meeting_transcribing",
                "meeting_summarizing",
            ] {
                self.show("handsFree", false, "");
                self.update_state("processing");
                self.set_processing_stage(stage);
                for _ in 0..20 {
                    self.advance_fixture(0.0, 1.0 / 120.0, false);
                }
                self.capture_fixture(
                    directory,
                    &format!("processing-{language}-{stage}"),
                    &mut metadata,
                )?;
            }
            self.renderer.animation.progress = 0.0;
            for _ in 0..500 {
                self.advance_fixture(0.0, 1.0 / 120.0, false);
            }
            self.capture_fixture(
                directory,
                &format!("progress-asymptote-{language}"),
                &mut metadata,
            )?;
            self.show("handsFree", false, "");
            self.update_streaming_text("说明文字 / Explain the task");
            self.set_fixture_container(360.0, 200.0, true);
            self.renderer.animation.phase = 0.0;
            for _ in 0..20 {
                self.advance_fixture(0.7, 1.0 / 120.0, true);
            }
            self.capture_fixture(
                directory,
                &format!("reduce-motion-{language}"),
                &mut metadata,
            )?;
            for mode in ["pushToTalk", "handsFree"] {
                self.hide();
                self.show(mode, true, "");
                self.capture_fixture(
                    directory,
                    &format!("prompt-coach-{language}-{mode}"),
                    &mut metadata,
                )?;
            }
        }
        self.hide();
        self.show("handsFree", false, "");
        let front_before = NSWorkspace::sharedWorkspace()
            .frontmostApplication()
            .map(|app| app.processIdentifier());
        let cancel_before = self.renderer._action_target.ivars().cancel_count.get();
        let finish_before = self.renderer._action_target.ivars().finish_count.get();
        // SAFETY: Native buttons retain a valid action target with selectors
        // matching the control sender ABI. These intents never start recording.
        unsafe {
            self.renderer.cancel_button.performClick(None);
            self.renderer.finish_button.performClick(None);
        }
        anyhow::ensure!(
            self.renderer._action_target.ivars().cancel_count.get() == cancel_before + 1
                && self.renderer._action_target.ivars().finish_count.get() == finish_before + 1,
            "native button actions did not dispatch"
        );
        anyhow::ensure!(
            !self.panel.canBecomeKeyWindow() && !self.panel.canBecomeMainWindow(),
            "capsule can steal key/main window"
        );
        anyhow::ensure!(
            NSWorkspace::sharedWorkspace()
                .frontmostApplication()
                .map(|app| app.processIdentifier())
                == front_before,
            "native capsule action changed foreground application"
        );
        self.tick();
        anyhow::ensure!(
            self.current_state() == "hidden",
            "cancel did not dismiss capsule"
        );
        self.hide();
        self.show_failure("Shutdown teardown fixture");
        anyhow::ensure!(
            self.panel.isVisible() && self.is_failure(),
            "terminal notice did not appear"
        );
        self.pending_cancel.set(true);
        self.close();
        anyhow::ensure!(
            !self.panel.isVisible()
                && self.next_tick_delay(Instant::now()).is_none()
                && self.current_state() == "hidden",
            "host teardown left a failure panel or timer active"
        );
        let output = Value::Object(metadata);
        std::fs::write(
            directory.join("fixtures.json"),
            serde_json::to_vec_pretty(&output)?,
        )?;
        Ok(
            json!({"checks":"passed", "layout_cases":24, "snapshot_cases":output.as_object().unwrap().len(), "directory":directory}),
        )
    }
    fn validate_recording_geometry(&self) -> Result<()> {
        let l = &self.renderer.layout;
        anyhow::ensure!(
            l.surface.x >= 0.0 && l.surface.x + l.surface.width <= self.renderer.width,
            "capsule outside container"
        );
        if l.recording_label_visible {
            anyhow::ensure!(
                l.recording_label.width
                    >= self.renderer.recording_label.intrinsicContentSize().width,
                "recording label clipped"
            );
        }
        if l.recording_label_visible && l.cancel_visible {
            anyhow::ensure!(
                l.recording_label.x >= l.cancel.x + l.cancel.width + 4.0,
                "recording label touches cancel"
            );
        }
        for bar in &l.bars {
            anyhow::ensure!(
                bar.x >= 0.0 && bar.x + bar.width <= l.surface.width,
                "waveform outside surface"
            );
            if l.finish_visible {
                anyhow::ensure!(
                    bar.x + bar.width <= l.finish.x - 4.0,
                    "waveform touches finish"
                );
            }
        }
        Ok(())
    }
    fn capture_fixture(
        &self,
        directory: &Path,
        name: &str,
        metadata: &mut serde_json::Map<String, Value>,
    ) -> Result<()> {
        self.panel.orderFront(None);
        self.panel.setFrameOrigin(NSPoint::new(50.0, 50.0));
        self.panel.display();
        // AppKit commits backing layers at a run-loop boundary. This bounded
        // fixture-only pump matches the old native checker and owns no timer.
        objc2_foundation::NSRunLoop::mainRunLoop()
            .runUntilDate(&objc2_foundation::NSDate::dateWithTimeIntervalSinceNow(0.1));
        self.save_snapshot(&directory.join(format!("{name}.png")))?;
        metadata.insert(name.into(), self.snapshot_metadata());
        Ok(())
    }
}

impl Drop for Capsule {
    fn drop(&mut self) {
        self.panel.orderOut(None);
        self.panel.setContentView(None);
    }
}

fn next_tick_delay(
    now: Instant,
    pending_cancel: bool,
    deadlines: impl IntoIterator<Item = Option<Instant>>,
) -> Option<Duration> {
    if pending_cancel {
        return Some(Duration::ZERO);
    }
    deadlines
        .into_iter()
        .flatten()
        .map(|deadline| deadline.saturating_duration_since(now))
        .min()
}

fn timer_width_changed(previous: &str, next: &str) -> bool {
    previous.len() != next.len()
}

fn sanitize_audio_level(level: f64) -> f64 {
    if level.is_finite() {
        level.max(0.0)
    } else {
        0.0
    }
}

fn resolve_audio_level_sample(level: f64, rms: Option<f64>) -> (f64, f64) {
    let raw_level = sanitize_audio_level(level);
    let visual_level = if raw_level > SILENCE_THRESHOLD {
        raw_level.min(1.0)
    } else {
        0.0
    };
    let linear_rms = sanitize_audio_level(rms.unwrap_or(level));
    (visual_level, linear_rms)
}

fn advisory_hint_key(advisory: InputAdvisory) -> Option<&'static str> {
    match advisory {
        InputAdvisory::None => None,
        InputAdvisory::NoAudio => Some("no_audio_hint"),
        InputAdvisory::WeakAudio => Some("weak_audio_hint"),
    }
}

fn advisory_deadline_for(
    recording: bool,
    prompt_mode: bool,
    has_transcript: bool,
    started: Option<Instant>,
    monitor: &InputLevelMonitor,
    active: InputAdvisory,
) -> Option<Instant> {
    if !recording || prompt_mode || has_transcript {
        return None;
    }
    let delay = monitor.next_advisory_secs(active)?;
    Some(started? + Duration::from_secs_f64(delay))
}

fn connection_text(status: &Value, language: &str) -> (String, String) {
    if let (Some(title), Some(detail)) = (status["title"].as_str(), status["detail"].as_str()) {
        return (title.into(), detail.into());
    }
    let zh = language == "zh";
    let phase = status["phase"].as_str().unwrap_or("");
    let retry = status["retry"].as_u64().unwrap_or(0);
    let max = status["max_retries"].as_u64().unwrap_or(5);
    let error = status["error"].as_str().unwrap_or("");
    let (title, hint) = if phase == "microphone_failed" {
        match status["recovery"]["busy"].as_bool().or_else(|| status["busy"].as_bool()) {
            Some(true) => (if zh { "麦克风正在恢复" } else { "Microphone recovery pending" }.into(), if zh { "上次音频任务尚未结束，结束后可再次按听写键。若持续无响应，请重启应用。点击 × 关闭。" } else { "Waiting for the previous audio task to finish before retrying. If it stays unresponsive, restart the app. Click × to close." }.into()),
            Some(false) => (if zh { "麦克风可以重试" } else { "Microphone retry available" }.into(), if zh { "上次音频任务已结束，请再次按听写键重试。点击 × 关闭。" } else { "The previous audio task has finished. Press your dictation key to retry. Click × to close." }.into()),
            None => (if zh { "麦克风启动失败" } else { "Microphone startup failed" }.into(), if zh { "处理后请再次按听写键，点击 × 关闭。" } else { "Press your dictation key again when ready. Click × to close." }.into()),
        }
    } else if phase == "failed" {
        (
            if zh {
                "连接失败"
            } else {
                "Connection failed"
            }
            .into(),
            if zh {
                format!("已重试 {retry} 次，点击 × 关闭。")
            } else {
                format!("Stopped after {retry} retries. Click × to close.")
            },
        )
    } else if phase == "retrying" {
        let delay = status["delay"].as_f64().unwrap_or(0.0);
        (
            if zh {
                "连接失败，等待重试"
            } else {
                "Connection failed · retrying"
            }
            .into(),
            if zh {
                format!("{delay} 秒后重试（{retry}/{max}），点击 × 取消。")
            } else {
                format!("Retry {retry}/{max} in {delay}s. Click × to cancel.")
            },
        )
    } else if retry == 0 {
        (
            if zh { "正在连接" } else { "Connecting" }.into(),
            if zh {
                "正在建立听写连接，点击 × 取消。"
            } else {
                "Connecting to dictation. Click × to cancel."
            }
            .into(),
        )
    } else {
        (
            if zh {
                format!("正在重连（{retry}/{max}）")
            } else {
                format!("Reconnecting ({retry}/{max})")
            },
            if zh {
                "点击 × 取消。"
            } else {
                "Click × to cancel."
            }
            .into(),
        )
    };
    (title, format!("{error}\n{hint}").trim().into())
}

fn local_prompt_hint(text: &str, language: &str) -> String {
    // Reuse the exact contract-backed Rust business implementation. This also
    // makes the initial frame and a live interface-language change synchronous.
    vocal_more_backend::coach::assess(text, language)["hint"]
        .as_str()
        .unwrap_or("")
        .into()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn settled_silence_stops_frame_ticks_and_audio_or_text_reschedules() {
        let start = Instant::now();
        let mut frames = DisplayFrames::default();
        let mut animation = Animation::default();
        animation.waveform(0.8, 0.05, 20, 2.0, false);
        assert!(frames.wake(start));
        let mut settle_ticks = 0;
        for step in 1..=120 {
            let now = start + DISPLAY_INTERVAL * step;
            if frames.take_due(now) {
                settle_ticks += 1;
                animation.waveform(0.0, DISPLAY_INTERVAL.as_secs_f64(), 20, 2.0, false);
                frames.continue_waveform(now, 0.0, &animation.heights[..20]);
            }
        }
        assert!(settle_ticks > 1);
        assert!(frames.deadline.is_none());
        let mut settled_ticks = 0;
        for step in 121..=720 {
            let now = start + DISPLAY_INTERVAL * step;
            settled_ticks += usize::from(frames.take_due(now));
        }
        assert!(settled_ticks * 10 <= 600);
        let audio_at = start + DISPLAY_INTERVAL * 721;
        frames.continue_waveform(audio_at, 0.6, &animation.heights[..20]);
        assert_eq!(frames.deadline, Some(audio_at + DISPLAY_INTERVAL));
        assert!(frames.take_due(audio_at + DISPLAY_INTERVAL));
        let text_at = audio_at + DISPLAY_INTERVAL * 2;
        assert!(frames.wake(text_at));
        assert!(!frames.wake(text_at));
        assert!(frames.take_due(text_at + DISPLAY_INTERVAL));
        assert!(frames.deadline.is_none());
    }

    #[test]
    fn incremental_text_delta_preserves_utf8_boundaries_and_falls_back_on_corrections() {
        assert_eq!(appended_text("文本🎙", "文本🎙尾"), Some("尾"));
        assert_eq!(appended_text("文本🎙", "文本🎙"), None);
        assert_eq!(appended_text("文本🎙", "文本"), None);
        assert_eq!(appended_text("文本🎙", "文本🎤尾"), None);
        assert_eq!(appended_text("", "新文本"), None);
    }

    #[test]
    fn static_notices_wake_at_the_deadline() {
        let now = Instant::now();
        let delay = Duration::from_millis(1234);
        assert_eq!(
            next_tick_delay(now, false, [Some(now + delay), None]),
            Some(delay)
        );
        assert_eq!(
            next_tick_delay(now, false, [None, Some(now + delay)]),
            Some(delay)
        );
        assert_eq!(
            next_tick_delay(now + delay, false, [Some(now), None]),
            Some(Duration::ZERO)
        );
        assert_eq!(next_tick_delay(now, false, [None; 2]), None);
        assert_eq!(next_tick_delay(now, true, [None; 2]), Some(Duration::ZERO));
        assert_eq!(
            next_tick_delay(now, false, [Some(now + DISPLAY_INTERVAL)]),
            Some(DISPLAY_INTERVAL)
        );
    }

    #[test]
    fn timer_layout_only_changes_when_digit_count_changes() {
        assert!(timer_width_changed("", &format_elapsed(1)));
        assert!(!timer_width_changed(
            &format_elapsed(58),
            &format_elapsed(59)
        ));
        assert!(!timer_width_changed(
            &format_elapsed(59),
            &format_elapsed(60)
        ));
        assert!(timer_width_changed(
            &format_elapsed(599),
            &format_elapsed(600)
        ));
        assert!(timer_width_changed(&format_elapsed(600), ""));
    }

    #[test]
    fn notices_include_retry_and_localized_recovery_without_network() {
        let (title, detail) = connection_text(
            &json!({"phase":"retrying","error":"timeout","retry":3,"delay":4}),
            "zh",
        );
        assert_eq!(title, "连接失败，等待重试");
        assert_eq!(detail, "timeout\n4 秒后重试（3/5），点击 × 取消。");
        let (title, _) = connection_text(
            &json!({"phase":"microphone_failed","recovery":{"busy":false}}),
            "en",
        );
        assert_eq!(title, "Microphone retry available");
    }

    #[test]
    fn advisory_schedule_wakes_once_per_threshold_and_stops_after_speech_or_text() {
        let started = Instant::now();
        let mut monitor = InputLevelMonitor::default();

        // Dead silence schedules a single wakeup at 2.5s, then stops once NoAudio is shown.
        assert_eq!(
            advisory_deadline_for(
                true,
                false,
                false,
                Some(started),
                &monitor,
                InputAdvisory::None
            ),
            Some(started + Duration::from_secs_f64(NO_AUDIO_DELAY_SECS))
        );
        assert_eq!(
            advisory_deadline_for(
                true,
                false,
                false,
                Some(started),
                &monitor,
                InputAdvisory::NoAudio
            ),
            None
        );

        // Faint room noise moves the single wakeup to 4.0s and stops once WeakAudio is shown.
        monitor.observe_level(0.001);
        assert_eq!(
            advisory_deadline_for(
                true,
                false,
                false,
                Some(started),
                &monitor,
                InputAdvisory::None
            ),
            Some(started + Duration::from_secs_f64(WEAK_AUDIO_DELAY_SECS))
        );
        assert_eq!(
            advisory_deadline_for(
                true,
                false,
                false,
                Some(started),
                &monitor,
                InputAdvisory::WeakAudio
            ),
            None
        );

        // Prompt mode or existing streaming text never schedules an advisory.
        assert_eq!(
            advisory_deadline_for(
                true,
                true,
                false,
                Some(started),
                &monitor,
                InputAdvisory::None
            ),
            None
        );
        assert_eq!(
            advisory_deadline_for(
                true,
                false,
                true,
                Some(started),
                &monitor,
                InputAdvisory::None
            ),
            None
        );
        assert_eq!(
            advisory_deadline_for(
                false,
                false,
                false,
                Some(started),
                &monitor,
                InputAdvisory::None
            ),
            None
        );

        // Whisper speech permanently disables advisory wakeups for the session.
        monitor.observe_level(0.015);
        assert_eq!(
            advisory_deadline_for(
                true,
                false,
                false,
                Some(started),
                &monitor,
                InputAdvisory::None
            ),
            None
        );
        assert_eq!(sanitize_audio_level(f64::NAN), 0.0);
        assert_eq!(sanitize_audio_level(-0.2), 0.0);
        assert_eq!(sanitize_audio_level(0.001), 0.001);
        assert_eq!(advisory_hint_key(InputAdvisory::None), None);
        assert_eq!(
            advisory_hint_key(InputAdvisory::NoAudio),
            Some("no_audio_hint")
        );
        assert_eq!(
            advisory_hint_key(InputAdvisory::WeakAudio),
            Some("weak_audio_hint")
        );
    }

    #[test]
    fn advisory_monitor_uses_linear_rms_independently_of_logarithmic_waveform_level() {
        let started = Instant::now();

        // rms=0.001 (-60 dBFS) maps to waveform_level=0.0, but must trigger WeakAudio at 4.0s
        // instead of NoAudio at 2.5s.
        let level_001 = vocal_more_backend::coach::waveform(0.001, -20.0);
        assert_eq!(level_001, 0.0);
        let (visual, rms) = resolve_audio_level_sample(level_001, Some(0.001));
        assert_eq!(visual, 0.0);
        assert_eq!(rms, 0.001);
        let mut monitor = InputLevelMonitor::default();
        monitor.observe_level(rms);
        assert_eq!(monitor.advisory(2.5), InputAdvisory::None);
        assert_eq!(monitor.advisory(4.0), InputAdvisory::WeakAudio);
        assert_eq!(
            advisory_deadline_for(
                true,
                false,
                false,
                Some(started),
                &monitor,
                InputAdvisory::None
            ),
            Some(started + Duration::from_secs_f64(WEAK_AUDIO_DELAY_SECS))
        );

        // rms=0.002 (-54 dBFS) maps to logarithmic waveform_level ~0.15 (>= SPEECH_RMS),
        // so feeding waveform_level would falsely mark speech_detected and disable WeakAudio.
        let level_002 = vocal_more_backend::coach::waveform(0.002, -20.0);
        assert!((level_002 - 0.15).abs() < 0.01);
        let (visual, rms) = resolve_audio_level_sample(level_002, Some(0.002));
        assert_eq!(visual, level_002);
        assert_eq!(rms, 0.002);
        let mut monitor = InputLevelMonitor::default();
        monitor.observe_level(rms);
        assert_eq!(monitor.advisory(2.5), InputAdvisory::None);
        assert_eq!(monitor.advisory(4.0), InputAdvisory::WeakAudio);
        assert!(
            monitor
                .post_stop_diagnostic("Empty transcription", "en")
                .is_some()
        );

        // True dead silence (level=0.0, rms=0.0) still triggers NoAudio at 2.5s.
        let (visual, rms) = resolve_audio_level_sample(0.0, Some(0.0));
        assert_eq!((visual, rms), (0.0, 0.0));
        let mut dead = InputLevelMonitor::default();
        dead.observe_level(rms);
        assert_eq!(dead.advisory(2.5), InputAdvisory::NoAudio);

        // Quiet whisper (level=0.35, rms=0.015) immediately clears any active advisory.
        let (visual, rms) = resolve_audio_level_sample(0.35, Some(0.015));
        assert_eq!((visual, rms), (0.35, 0.015));
        monitor.observe_level(rms);
        assert_eq!(monitor.advisory(4.0), InputAdvisory::None);
        assert_eq!(
            monitor.post_stop_diagnostic("Empty transcription", "en"),
            None
        );

        // Backward-compatible fallback when rms is omitted uses the supplied level.
        assert_eq!(resolve_audio_level_sample(0.001, None), (0.0, 0.001));
    }
}
