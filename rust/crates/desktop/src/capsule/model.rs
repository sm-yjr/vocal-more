// SPDX-License-Identifier: GPL-3.0-only
//! Point geometry and time integration shared by the native renderer and its
//! parity fixtures. Constants deliberately match the shipping AppKit capsule.
use serde::Serialize;

pub const COMPACT_WIDTH: f64 = 240.0;
pub const COMPACT_HEIGHT: f64 = 80.0;
pub const RECORDING_WIDTH: f64 = 360.0;
pub const NOTICE_WIDTH: f64 = 400.0;
pub const MAX_HEIGHT: f64 = 200.0;
pub const BAR_COUNT: usize = 80;
pub const COMPACT_BAR_COUNT: usize = 10;
pub const SILENCE_THRESHOLD: f64 = 0.005;
pub const DEAD_SILENCE_RMS: f64 = 0.00015;
pub const SPEECH_RMS: f64 = SILENCE_THRESHOLD;
pub const NO_AUDIO_DELAY_SECS: f64 = 2.5;
pub const WEAK_AUDIO_DELAY_SECS: f64 = 4.0;
pub const HIDE_DELAY: f64 = 0.25;
pub const FAILURE_DURATION: f64 = 4.0;
pub const WARNING_DURATION: f64 = 5.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlacementMode {
    Bottom,
    Top,
    Custom,
}

impl PlacementMode {
    pub fn parse(value: &str) -> Self {
        match value {
            "top" => Self::Top,
            "custom" => Self::Custom,
            _ => Self::Bottom,
        }
    }
}

/// Compute screen origin for the capsule given screen bounds, visible bounds
/// (excluding menu bar / dock), panel size, and user placement preference.
pub fn compute_origin(
    screen: Frame,
    visible: Frame,
    width: f64,
    height: f64,
    mode: PlacementMode,
    custom_x: Option<f64>,
    custom_y: Option<f64>,
) -> (f64, f64) {
    match mode {
        PlacementMode::Bottom => (screen.x + (screen.width - width) / 2.0, screen.y + 20.0),
        PlacementMode::Top => (
            visible.x + (visible.width - width) / 2.0,
            (visible.y + visible.height - height - 16.0).max(visible.y + 8.0),
        ),
        PlacementMode::Custom => {
            let max_x = (visible.width - width).max(0.0);
            let max_y = (visible.height - height).max(0.0);
            let nx = custom_x.unwrap_or(0.5).clamp(0.0, 1.0);
            let ny = custom_y.unwrap_or(0.04).clamp(0.0, 1.0);
            (visible.x + nx * max_x, visible.y + ny * max_y)
        }
    }
}

/// Clamp a frame origin so expanded transcripts never clip off screen edges,
/// including secondary displays with nonzero origins.
pub fn clamp_frame_to_visible(
    origin_x: f64,
    origin_y: f64,
    width: f64,
    height: f64,
    visible: Frame,
) -> (f64, f64) {
    let min_x = visible.x;
    let max_x = (visible.x + visible.width - width).max(min_x);
    let min_y = visible.y;
    let max_y = (visible.y + visible.height - height).max(min_y);
    (origin_x.clamp(min_x, max_x), origin_y.clamp(min_y, max_y))
}

pub fn format_elapsed(seconds: u64) -> String {
    format!("{}:{:02}", seconds / 60, seconds % 60)
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
pub struct Frame {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

impl Frame {
    pub fn new(x: f64, y: f64, width: f64, height: f64) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }
    #[cfg(test)]
    pub fn max_x(self) -> f64 {
        self.x + self.width
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    Hidden,
    Starting,
    Recording,
    Processing,
    ConnectionError,
}

#[derive(Clone, Debug, Serialize)]
pub struct Layout {
    pub surface: Frame,
    pub cancel: Frame,
    pub finish: Frame,
    pub recording_label: Frame,
    pub timer_label: Frame,
    pub thinking_label: Frame,
    pub progress_track: Frame,
    pub progress_fill: Frame,
    pub streaming: Frame,
    pub bars: Vec<Frame>,
    pub cancel_visible: bool,
    pub finish_visible: bool,
    pub recording_label_visible: bool,
    pub timer_visible: bool,
    pub thinking_label_visible: bool,
    pub progress_visible: bool,
    pub streaming_visible: bool,
    pub waveform_visible: bool,
}

pub struct LayoutInput<'a> {
    pub width: f64,
    pub height: f64,
    pub mode: &'a str,
    pub state: State,
    pub expanded: bool,
    pub label_width: f64,
    pub timer_width: f64,
    pub thinking_width: f64,
    pub progress: f64,
    pub bar_heights: &'a [f64; BAR_COUNT],
}

pub fn display_mode(mode: &str, prompt: bool) -> String {
    match (mode, prompt) {
        ("pushToTalk", true) => "promptPushToTalk",
        ("handsFree", true) => "prompt",
        _ => mode,
    }
    .into()
}

pub fn is_prompt(mode: &str) -> bool {
    matches!(mode, "prompt" | "promptPushToTalk")
}
pub fn is_push_to_talk(mode: &str) -> bool {
    matches!(mode, "pushToTalk" | "promptPushToTalk")
}

pub fn visible_text(text: &str) -> std::borrow::Cow<'_, str> {
    // The bound counts Unicode scalar values, not UTF-8 or UTF-16 units.
    match text.char_indices().rev().nth(4000) {
        Some((index, preceding)) => format!("…{}", &text[index + preceding.len_utf8()..]).into(),
        None => text.into(),
    }
}

pub fn preferred_height(measured_text_height: f64, line_height: f64) -> f64 {
    (measured_text_height.ceil().max(line_height).min(122.0) + 54.0 + 24.0)
        .ceil()
        .min(MAX_HEIGHT)
}

pub fn translation<'a>(language: &str, key: &'a str) -> &'a str {
    match (language, key) {
        ("zh", "prompt") => "提示词",
        ("zh", "starting") => "正在启动…",
        ("zh", "transcribing") => "识别中",
        ("zh", "polishing") => "润色中",
        ("zh", "understanding") => "理解中",
        ("zh", "searching") => "搜索中",
        ("zh", "generating") => "生成中",
        ("zh", "failure") => "听写失败",
        ("zh", "polish_warning") => "润色未完成 · 保留原文",
        ("zh", "no_audio_hint") => "未检测到声音 · 请检查静音或麦克风",
        ("zh", "weak_audio_hint") => "声音很轻 · 请靠近麦克风或检查设备",
        (_, "prompt") => "Prompt",
        (_, "starting") => "Starting…",
        (_, "transcribing") => "Transcribing",
        (_, "polishing") => "Polishing",
        (_, "understanding") => "Understanding",
        (_, "searching") => "Searching",
        (_, "generating") => "Generating",
        (_, "failure") => "Dictation failed",
        (_, "polish_warning") => "Polish failed · Original kept",
        (_, "no_audio_hint") => "No audio · Check mic mute or device",
        (_, "weak_audio_hint") => "Very quiet · Move closer or check mic",
        _ => key,
    }
}

pub fn layout(input: LayoutInput<'_>) -> Layout {
    let LayoutInput {
        width,
        height,
        mode,
        state,
        expanded,
        label_width,
        timer_width,
        thinking_width,
        progress,
        bar_heights,
    } = input;
    let recording = state == State::Recording;
    let starting = state == State::Starting;
    let processing = state == State::Processing;
    let connection = state == State::ConnectionError;
    let label_visible = recording && is_prompt(mode);
    let buttons_visible = recording && matches!(mode, "handsFree" | "prompt");
    let timer_visible = buttons_visible && timer_width > 0.0;
    let label_width = if label_visible {
        label_width.ceil()
    } else {
        0.0
    };
    let timer_width = if timer_visible {
        timer_width.ceil()
    } else {
        0.0
    };
    let timer_gap = if timer_width > 0.0 { 6.0 } else { 0.0 };
    let thinking_width = thinking_width.ceil().max(112.0);
    let mut compact_width: f64 = match mode {
        "pushToTalk" => 64.0,
        "handsFree" => {
            126.0
                + if timer_visible {
                    timer_width + timer_gap
                } else {
                    0.0
                }
        }
        "prompt" => {
            178.0
                + if timer_visible {
                    timer_width + timer_gap
                } else {
                    0.0
                }
        }
        "promptPushToTalk" => 112.0,
        _ => 126.0,
    };
    if processing {
        compact_width = compact_width
            .max(184.0)
            .max(thinking_width + 8.0 + 48.0 + 24.0);
    }
    if starting {
        compact_width = thinking_width + 24.0;
    }
    if label_visible {
        compact_width = compact_width.max(
            label_width
                + 8.0
                + 38.0
                + timer_width
                + timer_gap
                + if mode == "prompt" { 86.0 } else { 24.0 },
        );
    }
    let surface_width = if expanded {
        width - 40.0
    } else {
        compact_width.min(width - 16.0)
    };
    let surface_height = if expanded { height - 24.0 } else { 36.0 };
    let row_center = if expanded {
        surface_height - 18.0
    } else {
        18.0
    };
    let bar_count = if expanded {
        let inset = if buttons_visible { 44.0 } else { 12.0 };
        let space = surface_width
            - 2.0 * inset
            - label_width
            - if label_width > 0.0 { 8.0 } else { 0.0 }
            - timer_width
            - timer_gap;
        (((space + 2.0) / 4.0).floor() as usize).clamp(COMPACT_BAR_COUNT, BAR_COUNT)
    } else {
        COMPACT_BAR_COUNT
    };
    let bars_width = bar_count as f64 * 4.0 - 2.0;
    let label_gap = if label_width > 0.0 { 8.0 } else { 0.0 };
    let group_width = label_width + label_gap + bars_width + timer_gap + timer_width;
    let group_x = (surface_width - group_width) / 2.0;
    let bars_x = group_x + label_width + label_gap;
    let timer_x = bars_x + bars_width + timer_gap;
    let processing_width = thinking_width + if processing { 8.0 + 48.0 } else { 0.0 };
    let processing_x = (surface_width - processing_width) / 2.0;
    // Larger 26x26pt hit-friendly targets while remaining centered inside the 36pt pill.
    Layout {
        surface: Frame::new(
            (width - surface_width) / 2.0,
            12.0,
            surface_width,
            surface_height,
        ),
        cancel: Frame::new(7.0, row_center - 13.0, 26.0, 26.0),
        finish: Frame::new(surface_width - 33.0, row_center - 13.0, 26.0, 26.0),
        recording_label: Frame::new(group_x, row_center - 9.0, label_width, 18.0),
        timer_label: Frame::new(timer_x, row_center - 8.0, timer_width, 16.0),
        thinking_label: Frame::new(processing_x, row_center - 9.0, thinking_width, 18.0),
        progress_track: Frame::new(
            processing_x + thinking_width + 8.0,
            row_center - 1.5,
            48.0,
            3.0,
        ),
        progress_fill: Frame::new(0.0, 0.0, 48.0 * progress, 3.0),
        streaming: Frame::new(
            12.0,
            12.0,
            surface_width - 24.0,
            (surface_height - 54.0).max(1.0),
        ),
        bars: (0..bar_count)
            .map(|i| {
                Frame::new(
                    bars_x + i as f64 * 4.0,
                    row_center - bar_heights[i] / 2.0,
                    2.0,
                    bar_heights[i],
                )
            })
            .collect(),
        cancel_visible: buttons_visible || connection,
        finish_visible: buttons_visible && !connection,
        recording_label_visible: label_visible,
        timer_visible,
        thinking_label_visible: starting || processing || connection,
        progress_visible: processing,
        streaming_visible: expanded,
        waveform_visible: recording,
    }
}

#[derive(Clone, Debug)]
pub struct Animation {
    pub phase: f64,
    pub levels: [f64; BAR_COUNT],
    pub heights: [f64; BAR_COUNT],
    pub progress: f64,
}

impl Default for Animation {
    fn default() -> Self {
        Self {
            phase: 0.0,
            levels: [0.0; BAR_COUNT],
            heights: [2.0; BAR_COUNT],
            progress: 0.0,
        }
    }
}

impl Animation {
    pub fn reset_waveform(&mut self) {
        self.levels.fill(0.0);
        self.heights.fill(2.0);
    }
    pub fn waveform(
        &mut self,
        level: f64,
        elapsed: f64,
        count: usize,
        scale: f64,
        reduce_motion: bool,
    ) {
        let elapsed = elapsed.clamp(1.0 / 120.0, 0.05);
        let level = if level <= SILENCE_THRESHOLD {
            0.0
        } else {
            level.clamp(0.0, 1.0)
        };
        if !reduce_motion {
            self.phase += 8.64 * elapsed;
        }
        let center = (count - 1) as f64 / 2.0;
        for i in 0..BAR_COUNT {
            if i >= count {
                self.levels[i] = 0.0;
                continue;
            }
            let distance = (i as f64 - center).abs() / center;
            let movement = 0.86
                + if reduce_motion {
                    0.0
                } else {
                    0.14 * (self.phase + i as f64 * 0.83).sin()
                };
            let target = (level * (-3.5 * distance * distance).exp() * movement).min(1.0);
            let tau = if target > self.levels[i] { 0.045 } else { 0.18 };
            self.levels[i] += (target - self.levels[i]) * (1.0 - (-elapsed / tau).exp());
            // Ties-to-even is Python round's backing-pixel behavior.
            self.heights[i] = ((2.0 + self.levels[i] * 18.0) * scale).round_ties_even() / scale;
        }
    }
    pub fn advance_progress(&mut self, elapsed: f64) -> bool {
        let elapsed = elapsed.clamp(1.0 / 120.0, 0.05);
        self.progress += (0.9 - self.progress) * (1.0 - (-elapsed / 0.464).exp());
        0.9 - self.progress > 0.001
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InputAdvisory {
    None,
    NoAudio,
    WeakAudio,
}

#[derive(Clone, Debug, Default)]
pub struct InputLevelMonitor {
    peak_rms: f64,
    saw_any_signal: bool,
    speech_detected: bool,
}

impl InputLevelMonitor {
    pub fn reset(&mut self) {
        self.peak_rms = 0.0;
        self.saw_any_signal = false;
        self.speech_detected = false;
    }

    pub fn observe_level(&mut self, rms: f64) {
        if !rms.is_finite() || rms <= 0.0 {
            return;
        }
        if rms > self.peak_rms {
            self.peak_rms = rms;
        }
        if rms >= DEAD_SILENCE_RMS {
            self.saw_any_signal = true;
        }
        if rms >= SPEECH_RMS {
            self.speech_detected = true;
        }
    }

    pub fn observe_streaming_text(&mut self, text: &str) {
        if !text.trim().is_empty() {
            self.speech_detected = true;
        }
    }

    pub fn advisory(&self, recording_elapsed_secs: f64) -> InputAdvisory {
        if self.speech_detected || !recording_elapsed_secs.is_finite() {
            return InputAdvisory::None;
        }
        if !self.saw_any_signal && recording_elapsed_secs >= NO_AUDIO_DELAY_SECS {
            InputAdvisory::NoAudio
        } else if self.saw_any_signal && recording_elapsed_secs >= WEAK_AUDIO_DELAY_SECS {
            InputAdvisory::WeakAudio
        } else {
            InputAdvisory::None
        }
    }

    pub fn next_advisory_secs(&self, active: InputAdvisory) -> Option<f64> {
        if self.speech_detected {
            return None;
        }
        if !self.saw_any_signal {
            (active != InputAdvisory::NoAudio).then_some(NO_AUDIO_DELAY_SECS)
        } else {
            (active != InputAdvisory::WeakAudio).then_some(WEAK_AUDIO_DELAY_SECS)
        }
    }

    pub fn post_stop_diagnostic(&self, raw_error: &str, language: &str) -> Option<&'static str> {
        if self.speech_detected {
            return None;
        }
        let lower = raw_error.to_ascii_lowercase();
        if !lower.contains("empty transcription") && !lower.contains("no clear speech detected") {
            return None;
        }
        let zh = language
            .as_bytes()
            .get(..2)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"zh"));
        Some(match (self.saw_any_signal, zh) {
            (false, true) => "未检测到声音 · 请检查麦克风静音或输入设备",
            (false, false) => "No audio detected · Check mic mute or input device",
            (true, true) => "声音过弱 · 请靠近麦克风或检查输入设备",
            (true, false) => "Audio too quiet · Move closer or check input device",
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn starting_shows_a_label_without_recording_controls() {
        let l = layout(LayoutInput {
            width: COMPACT_WIDTH,
            height: COMPACT_HEIGHT,
            mode: "handsFree",
            state: State::Starting,
            expanded: false,
            label_width: 0.0,
            timer_width: 28.0,
            thinking_width: 112.0,
            progress: 0.0,
            bar_heights: &[2.0; BAR_COUNT],
        });
        assert_eq!(translation("en", "starting"), "Starting…");
        assert_eq!(translation("zh", "starting"), "正在启动…");
        assert!(l.thinking_label_visible);
        assert!(l.thinking_label.x >= 0.0 && l.thinking_label.max_x() <= l.surface.width);
        assert!(!l.waveform_visible && !l.timer_visible && !l.finish_visible);
    }

    #[test]
    fn all_recording_modes_keep_controls_labels_and_bars_inside_surface() {
        let heights = [2.0; BAR_COUNT];
        for mode in [
            "pushToTalk",
            "handsFree",
            "prompt",
            "promptPushToTalk",
            "command",
            "meeting",
        ] {
            for label in [24.0, 42.0] {
                for expanded in [false, true] {
                    let l = layout(LayoutInput {
                        width: if expanded { 360.0 } else { 240.0 },
                        height: if expanded { 200.0 } else { 80.0 },
                        mode,
                        state: State::Recording,
                        expanded,
                        label_width: label,
                        timer_width: if matches!(mode, "handsFree" | "prompt") {
                            28.0
                        } else {
                            0.0
                        },
                        thinking_width: 90.0,
                        progress: 0.0,
                        bar_heights: &heights,
                    });
                    assert!(l.surface.x >= 0.0);
                    for b in &l.bars {
                        assert!(b.x >= 0.0 && b.max_x() <= l.surface.width);
                        if l.finish_visible {
                            assert!(b.max_x() <= l.finish.x - 4.0);
                        }
                    }
                    if l.timer_visible && l.finish_visible {
                        assert!(l.timer_label.max_x() <= l.finish.x - 4.0);
                    }
                    if l.cancel_visible && l.recording_label_visible {
                        assert!(l.recording_label.x >= l.cancel.max_x() + 4.0);
                    }
                }
            }
        }
    }
    #[test]
    fn placement_modes_compute_bounded_screen_origins() {
        let screen = Frame::new(0.0, 0.0, 1440.0, 900.0);
        let visible = Frame::new(0.0, 40.0, 1440.0, 835.0);
        assert_eq!(
            compute_origin(
                screen,
                visible,
                240.0,
                80.0,
                PlacementMode::Bottom,
                None,
                None
            ),
            (600.0, 20.0)
        );
        assert_eq!(
            compute_origin(screen, visible, 240.0, 80.0, PlacementMode::Top, None, None),
            (600.0, 779.0)
        );
        let (cx, cy) = compute_origin(
            screen,
            visible,
            240.0,
            80.0,
            PlacementMode::Custom,
            Some(0.25),
            Some(0.5),
        );
        assert_eq!((cx, cy), (300.0, 417.5));
        // Secondary display with nonzero origin & partial/absent custom coordinates.
        let secondary = Frame::new(1440.0, 120.0, 1920.0, 1080.0);
        assert_eq!(
            compute_origin(
                secondary,
                secondary,
                240.0,
                80.0,
                PlacementMode::Custom,
                None,
                Some(0.5)
            ),
            (1440.0 + 840.0, 120.0 + 500.0)
        );
        assert_eq!(
            clamp_frame_to_visible(3200.0, 1180.0, 360.0, 200.0, secondary),
            (1440.0 + 1920.0 - 360.0, 120.0 + 1080.0 - 200.0)
        );
        assert_eq!(
            clamp_frame_to_visible(1400.0, 80.0, 360.0, 200.0, secondary),
            (1440.0, 120.0)
        );
        assert_eq!(format_elapsed(0), "0:00");
        assert_eq!(format_elapsed(75), "1:15");
    }
    #[test]
    fn elapsed_integration_is_frame_rate_independent_for_progress_and_reduced_motion() {
        let mut a = Animation::default();
        let mut b = a.clone();
        for _ in 0..60 {
            a.waveform(0.7, 1.0 / 60.0, 10, 2.0, true);
            a.advance_progress(1.0 / 60.0);
        }
        for _ in 0..120 {
            b.waveform(0.7, 1.0 / 120.0, 10, 2.0, true);
            b.advance_progress(1.0 / 120.0);
        }
        for i in 0..10 {
            assert!((a.levels[i] - b.levels[i]).abs() < 1e-12);
        }
        assert!((a.progress - b.progress).abs() < 1e-12);
        assert_eq!(a.phase, 0.0);
    }
    #[test]
    fn silence_decays_to_two_backing_pixels_and_progress_never_claims_complete() {
        let mut a = Animation::default();
        a.waveform(1.0, 0.05, 80, 2.0, false);
        for _ in 0..500 {
            a.waveform(0.005, 1.0 / 60.0, 80, 2.0, false);
            a.advance_progress(1.0 / 60.0);
        }
        assert_eq!(a.heights, [2.0; BAR_COUNT]);
        assert!(a.progress > 0.89 && a.progress <= 0.9);
        assert!(!a.advance_progress(1.0 / 60.0));
    }
    #[test]
    fn text_bound_preserves_unicode_and_latest_output() {
        let text = format!("{}LATEST END", "😀中".repeat(3000));
        let v = visible_text(&text);
        assert_eq!(v.chars().count(), 4001);
        assert!(v.starts_with('…'));
        assert!(v.ends_with("LATEST END"));
        assert_eq!(preferred_height(13.3, 14.0), 92.0);
        assert_eq!(preferred_height(9999.0, 14.0), 200.0);
    }

    #[test]
    fn dead_silence_triggers_no_audio_after_threshold_only() {
        let mut monitor = InputLevelMonitor::default();
        monitor.observe_level(0.0);
        monitor.observe_level(DEAD_SILENCE_RMS * 0.5);
        monitor.observe_level(f64::NAN);
        monitor.observe_level(-0.1);
        assert_eq!(monitor.advisory(0.0), InputAdvisory::None);
        assert_eq!(monitor.advisory(2.49), InputAdvisory::None);
        assert_eq!(monitor.advisory(2.5), InputAdvisory::NoAudio);
        assert_eq!(monitor.advisory(5.0), InputAdvisory::NoAudio);
        assert_eq!(
            translation("zh", "no_audio_hint"),
            "未检测到声音 · 请检查静音或麦克风"
        );
        assert_eq!(
            translation("en", "no_audio_hint"),
            "No audio · Check mic mute or device"
        );
    }

    #[test]
    fn faint_room_noise_triggers_weak_audio_after_four_seconds() {
        for faint_rms in [0.001, 0.002] {
            let mut monitor = InputLevelMonitor::default();
            monitor.observe_level(faint_rms);
            assert_eq!(monitor.advisory(2.5), InputAdvisory::None);
            assert_eq!(monitor.advisory(3.99), InputAdvisory::None);
            assert_eq!(monitor.advisory(4.0), InputAdvisory::WeakAudio);
        }
        assert_eq!(
            translation("zh", "weak_audio_hint"),
            "声音很轻 · 请靠近麦克风或检查设备"
        );
        assert_eq!(
            translation("en", "weak_audio_hint"),
            "Very quiet · Move closer or check mic"
        );
    }

    #[test]
    fn whisper_speech_clears_advisory_permanently_for_session() {
        let mut no_audio = InputLevelMonitor::default();
        assert_eq!(no_audio.advisory(3.0), InputAdvisory::NoAudio);
        no_audio.observe_level(0.015);
        assert_eq!(no_audio.advisory(3.0), InputAdvisory::None);
        no_audio.observe_level(0.0);
        assert_eq!(no_audio.advisory(13.0), InputAdvisory::None);
        assert_eq!(no_audio.next_advisory_secs(InputAdvisory::None), None);

        let mut weak = InputLevelMonitor::default();
        weak.observe_level(0.001);
        assert_eq!(weak.advisory(4.5), InputAdvisory::WeakAudio);
        weak.observe_level(0.015);
        assert_eq!(weak.advisory(4.5), InputAdvisory::None);
        weak.observe_level(0.0);
        assert_eq!(weak.advisory(14.5), InputAdvisory::None);

        weak.reset();
        assert_eq!(weak.advisory(2.5), InputAdvisory::NoAudio);
    }

    #[test]
    fn streaming_text_clears_active_advisory_immediately() {
        let mut monitor = InputLevelMonitor::default();
        assert_eq!(monitor.advisory(3.0), InputAdvisory::NoAudio);
        monitor.observe_streaming_text("   ");
        assert_eq!(monitor.advisory(3.0), InputAdvisory::NoAudio);
        monitor.observe_streaming_text("低声测试");
        assert_eq!(monitor.advisory(3.0), InputAdvisory::None);
        assert_eq!(monitor.advisory(15.0), InputAdvisory::None);
    }

    #[test]
    fn post_stop_diagnostic_only_upgrades_empty_or_no_speech_when_silent() {
        let silent = InputLevelMonitor::default();
        assert_eq!(
            silent.post_stop_diagnostic("Empty transcription", "zh"),
            Some("未检测到声音 · 请检查麦克风静音或输入设备")
        );
        assert_eq!(
            silent.post_stop_diagnostic("EMPTY TRANSCRIPTION for missing recording audio", "en"),
            Some("No audio detected · Check mic mute or input device")
        );
        assert_eq!(
            silent.post_stop_diagnostic("No clear speech detected", "en"),
            Some("No audio detected · Check mic mute or input device")
        );
        assert_eq!(silent.post_stop_diagnostic("识别服务返回 403", "zh"), None);
        assert_eq!(
            silent.post_stop_diagnostic("Connection timed out", "en"),
            None
        );

        let mut faint = InputLevelMonitor::default();
        faint.observe_level(0.001);
        assert_eq!(
            faint.post_stop_diagnostic("no clear speech detected", "zh"),
            Some("声音过弱 · 请靠近麦克风或检查输入设备")
        );
        assert_eq!(
            faint.post_stop_diagnostic("Empty transcription", "en"),
            Some("Audio too quiet · Move closer or check input device")
        );
        assert_eq!(faint.post_stop_diagnostic("API key invalid", "en"), None);

        let mut spoken = InputLevelMonitor::default();
        spoken.observe_level(0.015);
        assert_eq!(
            spoken.post_stop_diagnostic("Empty transcription", "en"),
            None
        );
        assert_eq!(
            spoken.post_stop_diagnostic("No clear speech detected", "zh"),
            None
        );
    }
}
