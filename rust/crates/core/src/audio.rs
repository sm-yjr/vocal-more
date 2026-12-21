// SPDX-License-Identifier: GPL-3.0-only
//! File/native sources run on ordinary threads, never a Tokio worker.
mod worker;

use crate::runtime::Input;
use anyhow::{Context, Result, bail, ensure};
use bytes::Bytes;
use libloading::Library;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    ffi::{CString, c_char, c_void},
    path::{Path, PathBuf},
    ptr::NonNull,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::{sync::mpsc, time::Instant};
use tokio_util::sync::CancellationToken;

#[derive(Clone, Default, Debug, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Source {
    #[default]
    Stream,
    Wav {
        path: PathBuf,
        #[serde(default = "yes")]
        paced: bool,
    },
    Native {
        #[serde(default)]
        dsp: Dsp,
    },
    ConfiguredNative {
        #[serde(default)]
        dsp: Dsp,
        #[serde(default)]
        device: DeviceOptions,
    },
}
impl Source {
    pub fn is_native(&self) -> bool {
        matches!(self, Self::Native { .. } | Self::ConfiguredNative { .. })
    }
    pub fn native_dsp(&self) -> Option<&Dsp> {
        match self {
            Self::Native { dsp } | Self::ConfiguredNative { dsp, .. } => Some(dsp),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct DeviceOptions {
    pub voice_processing: bool,
    pub input_device: Option<String>,
    pub capture_channels: u32,
    pub block_frames: u32,
}
impl Default for DeviceOptions {
    fn default() -> Self {
        Self {
            voice_processing: false,
            input_device: None,
            capture_channels: 1,
            block_frames: crate::BLOCK_FRAMES as u32,
        }
    }
}
impl DeviceOptions {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            (1..=3).contains(&self.capture_channels),
            "capture channels must be 1..3"
        );
        ensure!(
            (128..=8192).contains(&self.block_frames),
            "block frames must be 128..8192"
        );
        ensure!(
            self.input_device
                .as_ref()
                .is_none_or(|d| d.len() <= 4096 && !d.contains('\0')),
            "invalid input device"
        );
        Ok(())
    }
}
fn yes() -> bool {
    true
}

fn default_noise_gate_threshold_db() -> f32 {
    -38.0
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Dsp {
    pub automatic_gain: bool,
    pub gain: f32,
    pub highpass_enabled: bool,
    pub highpass_hz: f32,
    pub soft_limiter: bool,
    #[serde(default)]
    pub noise_gate_enabled: bool,
    #[serde(default = "default_noise_gate_threshold_db")]
    pub noise_gate_threshold_db: f32,
}
impl Default for Dsp {
    fn default() -> Self {
        Self {
            automatic_gain: false,
            gain: 4.0,
            highpass_enabled: true,
            highpass_hz: 50.0,
            soft_limiter: true,
            noise_gate_enabled: false,
            noise_gate_threshold_db: default_noise_gate_threshold_db(),
        }
    }
}
impl Dsp {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.gain.is_finite() && (0.501..=50.0).contains(&self.gain),
            "gain must be finite and between 0.501 and 50"
        );
        ensure!(
            self.highpass_hz.is_finite() && (50.0..=500.0).contains(&self.highpass_hz),
            "high-pass frequency must be between 50 and 500 Hz"
        );
        ensure!(
            self.noise_gate_threshold_db.is_finite()
                && (-65.0..=-15.0).contains(&self.noise_gate_threshold_db),
            "noise gate threshold must be finite and between -65 and -15 dBFS"
        );
        Ok(())
    }
}

type Create = unsafe extern "C" fn(
    i32,
    u32,
    u32,
    bool,
    f32,
    bool,
    f32,
    bool,
    *mut c_char,
    usize,
) -> *mut c_void;
type Lifecycle = unsafe extern "C" fn(*mut c_void, *mut c_char, usize) -> i32;
type CreateConfigured = unsafe extern "C" fn(
    i32,
    u32,
    u32,
    bool,
    f32,
    bool,
    f32,
    bool,
    bool,
    *const c_char,
    u32,
    *mut c_char,
    usize,
) -> *mut c_void;
type ListDevices = unsafe extern "C" fn(*mut c_char, usize) -> i32;
type Authorization = unsafe extern "C" fn() -> i32;
type MicrophoneModes = unsafe extern "C" fn(*mut c_char, usize, *mut c_char, usize) -> i32;
type Transliterate = unsafe extern "C" fn(*const c_char, *mut c_char, usize) -> i32;
type SetDsp = unsafe extern "C" fn(*mut c_void, f32, bool, f32, bool);
type SetNoiseGate = unsafe extern "C" fn(*mut c_void, bool, f32);
type Read = unsafe extern "C" fn(
    *mut c_void,
    *mut i16,
    u32,
    *mut u32,
    *mut f32,
    u32,
    *mut c_char,
    usize,
) -> i32;
type Destroy = unsafe extern "C" fn(*mut c_void);
type Counter = unsafe extern "C" fn(*mut c_void) -> u64;
type FaultCode = unsafe extern "C" fn(*mut c_void) -> i32;
type BeginDrain = unsafe extern "C" fn(*mut c_void, i32) -> i32;
type FinishDrain = unsafe extern "C" fn(*mut c_void, i32, *mut u32) -> i32;
type FrameStats = unsafe extern "C" fn(*const c_void, *mut NativeFrameStats) -> i32;
type EnterStandby = unsafe extern "C" fn(*mut c_void, u32, *mut c_char, usize) -> i32;
type PromoteStandby = unsafe extern "C" fn(*mut c_void, bool, *mut c_char, usize) -> i32;
type ReleaseStandby = unsafe extern "C" fn(*mut c_void, *mut u32) -> i32;
type StandbyHealthy = unsafe extern "C" fn(*const c_void) -> bool;
type PrerollFrames = unsafe extern "C" fn(*const c_void) -> u64;
const VM_AUDIO_CLEANUP_ALL: u32 = 0x0f;
// ABI 2 reserves codes 3 through 5 for tap, engine, and voice-processing cleanup.
const VM_AUDIO_CLEANUP_FAULT_CODES: std::ops::RangeInclusive<i32> = 3..=5;
const VM_AUDIO_ROUTE_FAULT_CODES: std::ops::RangeInclusive<i32> = 6..=7;
const VM_AUDIO_FAULT_CONFIG_CHANGE: i32 = 7;

#[derive(Clone, Copy, Default, Serialize)]
#[repr(C)]
struct NativeFrameStats {
    accepted_frames: u64,
    drained_frames: u64,
    discarded_frames: u64,
    rejected_tap_frames: u64,
}

impl NativeFrameStats {
    fn has_pcm(self) -> bool {
        self.accepted_frames != 0 || self.drained_frames != 0
    }
}

struct NativePcmClock {
    last_stats: NativeFrameStats,
    produced_at: Instant,
}

impl NativePcmClock {
    fn sample(&mut self, wake: &SessionWake, stats: Option<NativeFrameStats>, read_data: bool) {
        let advanced = if let Some(stats) = stats {
            // Accepted frames count tap production. Drained frames track reads
            // and only serve as a fallback when tap counters are unavailable.
            let advanced = stats.accepted_frames > self.last_stats.accepted_frames
                || (stats.accepted_frames == 0
                    && self.last_stats.accepted_frames == 0
                    && stats.drained_frames > self.last_stats.drained_frames);
            self.last_stats = stats;
            advanced
        } else {
            read_data && self.last_stats.accepted_frames == 0
        };
        if advanced {
            self.produced_at = Instant::now();
            wake.record_pcm_at(self.produced_at);
        }
    }
}

#[derive(Clone, Copy)]
struct WakeApi {
    create: unsafe extern "C" fn(*mut c_void) -> *mut c_void,
    signal: Destroy,
    destroy: Destroy,
    tap_age_ns: Option<unsafe extern "C" fn(*const c_void) -> u64>,
}

struct WakeToken {
    raw: NonNull<c_void>,
    api: WakeApi,
}

// SAFETY: the token owns its notification independently of the stream.
// The ABI permits signal on another thread; the slot serializes signal/drop.
unsafe impl Send for WakeToken {}

impl Drop for WakeToken {
    fn drop(&mut self) {
        unsafe { (self.api.destroy)(self.raw.as_ptr()) };
    }
}

#[derive(Clone, Default)]
pub(crate) struct SessionWake(Arc<SourceState>);

#[derive(Default)]
struct SourceState {
    wake: Mutex<Option<WakeToken>>,
    deadline_exceeded: AtomicBool,
    stop_admitted_at: OnceLock<Instant>,
    last_producer_pcm_at: Mutex<Option<Instant>>,
}

impl SessionWake {
    pub(crate) fn signal(&self) {
        if let Some(wake) = self.0.wake.lock().unwrap().as_ref() {
            unsafe { (wake.api.signal)(wake.raw.as_ptr()) };
        }
    }

    pub(crate) fn record_stop_admitted(&self, at: Instant) {
        let _ = self.0.stop_admitted_at.set(at);
    }

    pub(crate) fn mark_deadline_exceeded(&self) {
        self.0.deadline_exceeded.store(true, Ordering::Release);
    }

    fn deadline_exceeded(&self) -> bool {
        self.0.deadline_exceeded.load(Ordering::Acquire)
    }

    pub(crate) fn last_producer_pcm_at(&self) -> Option<Instant> {
        if let Some(wake) = self.0.wake.lock().unwrap().as_ref()
            && let Some(tap_age_ns) = wake.api.tap_age_ns
        {
            // The token owns the session clock across all native teardown.
            let age = unsafe { tap_age_ns(wake.raw.as_ptr()) };
            return (age != u64::MAX)
                .then(|| Instant::now().checked_sub(Duration::from_nanos(age)))
                .flatten();
        }
        *self.0.last_producer_pcm_at.lock().unwrap()
    }

    pub(crate) fn record_pcm_at(&self, produced_at: Instant) {
        *self.0.last_producer_pcm_at.lock().unwrap() = Some(produced_at);
    }

    fn attach(&self, handle: &Handle<'_>) {
        let token = handle.symbols.wake.and_then(|api| {
            NonNull::new(unsafe { (api.create)(handle.raw) }).map(|raw| WakeToken { raw, api })
        });
        *self.0.wake.lock().unwrap() = token;
    }
}

#[derive(Default)]
struct Controls {
    dsp: Option<Dsp>,
    wake: Option<SessionWake>,
}

#[derive(Clone, Copy, Default)]
struct NativeObservation {
    dropped: u64,
    faults: u64,
    source_rate: Option<f64>,
    agc: Option<bool>,
    first_tap: Option<u64>,
    first_pcm: Option<u64>,
    frame_stats: Option<NativeFrameStats>,
    fault_code: Option<i32>,
    preroll_frames: Option<u64>,
}

#[derive(Clone, Copy)]
struct ActiveDiagnostics {
    voice_processing: bool,
    automatic_gain: bool,
    warm_reused: bool,
    standby_promoted: bool,
    native_start_ms: f64,
}

#[derive(Clone, Copy)]
struct SessionDiagnostics {
    phase: &'static str,
    active: Option<ActiveDiagnostics>,
    observation: Option<NativeObservation>,
    discontinuity_flags: u32,
}

impl SessionDiagnostics {
    fn value(self) -> Value {
        let mut value = json!({"phase": self.phase});
        if let Some(active) = self.active {
            value = json!({
                "phase": self.phase,
                "start_verified": true,
                "voice_processing_enabled_observed": active.voice_processing,
                "diagnostics_fresh": true,
                "native_backend": "objective_cpp",
                "warm_reused": active.warm_reused,
                "standby_promoted": active.standby_promoted,
                "startup_timing_ms": {"native_start": active.native_start_ms},
                "gain_control_verified": !active.voice_processing ||
                    self.observation.and_then(|o| o.agc) == Some(active.automatic_gain),
                "requested_gain_mode": if active.automatic_gain { "automatic" } else { "manual" },
            });
        }
        value["discontinuity_flags"] = json!(self.discontinuity_flags);
        if let Some(observation) = self.observation {
            value["queue_dropped_blocks"] = json!(observation.dropped);
            value["runtime_fault_count"] = json!(observation.faults);
            value["runtime_fault_code"] = json!(observation.fault_code);
            if let Some(frame_stats) = observation.frame_stats {
                value["frame_stats"] = json!(frame_stats);
            }
            if let Some(preroll) = observation.preroll_frames {
                value["preroll_frames"] = json!(preroll);
            }
            if let Some(rate) = observation.source_rate {
                value["source_sample_rate_hz"] = json!(rate);
            }
            if let Some(agc) = observation.agc {
                value["agc_enabled_observed"] = json!(agc);
            }
            if let Some(ns) = observation.first_tap {
                value["startup_timing_ms"]["first_tap"] = json!(ns as f64 / 1_000_000.0);
            }
            if let Some(ns) = observation.first_pcm {
                value["startup_timing_ms"]["first_pcm"] = json!(ns as f64 / 1_000_000.0);
                value["first_pcm_observed"] = json!(ns > 0);
            }
        }
        value
    }
}

#[derive(Clone, Copy, Default)]
struct NativeDiagnostics {
    current: Option<SessionDiagnostics>,
    last: Option<SessionDiagnostics>,
    warm_prepared: Option<bool>,
    standby_state: Option<&'static str>,
    standby_reason: Option<&'static str>,
}

impl NativeDiagnostics {
    fn value(self) -> Value {
        let mut value = self
            .current
            .map_or_else(|| json!({}), SessionDiagnostics::value);
        if self.current.is_some() {
            value["last_session"] = self.last.map_or(Value::Null, SessionDiagnostics::value);
        }
        if let Some(warm) = self.warm_prepared {
            value["warm_prepared"] = json!(warm);
        }
        if let Some(standby) = self.standby_state {
            value["standby_state"] = json!(standby);
        }
        if let Some(reason) = self.standby_reason {
            value["standby_reason"] = json!(reason);
        }
        value
    }
}

struct NativeSymbols {
    // ABI destroy can intentionally retain a handle if callbacks cannot stop.
    // Pin its code for the process lifetime, including after Host is dropped.
    _library: &'static Library,
    create: Create,
    create_configured: Option<CreateConfigured>,
    list_devices: Option<ListDevices>,
    authorization: Option<Authorization>,
    microphone_modes: Option<MicrophoneModes>,
    transliterate: Option<Transliterate>,
    set_dsp: Option<SetDsp>,
    set_noise_gate: Option<SetNoiseGate>,
    controls: Mutex<Controls>,
    diagnostics: Mutex<NativeDiagnostics>,
    route_epoch: Option<unsafe extern "C" fn() -> u64>,
    route_matches: Option<unsafe extern "C" fn(*mut c_void) -> bool>,
    wake: Option<WakeApi>,
    enable_pcm_rms: Option<Destroy>,
    source_rate: Option<unsafe extern "C" fn(*mut c_void) -> f64>,
    agc: Option<unsafe extern "C" fn(*mut c_void) -> bool>,
    first_tap: Option<Counter>,
    first_pcm: Option<Counter>,
    prepare: Option<Lifecycle>,
    resume: Option<Lifecycle>,
    enable_two_phase: Option<Destroy>,
    begin_drain: Option<BeginDrain>,
    finish_drain: Option<FinishDrain>,
    frame_stats: Option<FrameStats>,
    enter_standby: Option<EnterStandby>,
    promote_standby: Option<PromoteStandby>,
    release_standby: Option<ReleaseStandby>,
    standby_healthy: Option<StandbyHealthy>,
    preroll_frames: Option<PrerollFrames>,
    start: Lifecycle,
    stop: Lifecycle,
    read: Read,
    destroy: Destroy,
    dropped: Counter,
    faults: Counter,
    fault_code: Option<FaultCode>,
    take_discontinuity: Option<unsafe extern "C" fn(*mut c_void) -> u32>,
    busy: AtomicBool,
    quarantined: AtomicBool,
    path: PathBuf,
}

#[derive(Clone)]
pub struct NativeAudio(Arc<InProcess>);

impl NativeAudio {
    /// Load only a caller-selected build of the project's native C ABI library.
    pub fn load(path: impl AsRef<Path>) -> Result<Self> {
        let symbols = NativeSymbols::load(path.as_ref())?;
        let worker = worker::Worker::new(symbols.clone())?;
        Ok(Self(Arc::new(InProcess { symbols, worker })))
    }

    /// Admit preparation of a stopped graph. An explicit capture request starts the tap.
    pub fn prepare_idle(&self, source: &Source) -> Result<bool> {
        if self.busy() || self.quarantined() || !self.0.can_prepare()? {
            return Ok(false);
        }
        let (dsp, device) = match source {
            Source::Native { dsp } => (dsp.clone(), None),
            Source::ConfiguredNative { dsp, device } => {
                device.validate()?;
                (dsp.clone(), Some(device.clone()))
            }
            _ => return Ok(false),
        };
        dsp.validate()?;
        self.0.worker.prepare(dsp, device)
    }

    /// Admit lightweight CoreAudio HAL burst standby with an in-memory pre-roll
    /// ring buffer for eligible non-Bluetooth low-latency routes.
    pub fn enter_standby(&self, source: &Source, preroll_ms: u32) -> Result<bool> {
        if self.quarantined() || !self.0.can_prepare()? || !self.0.symbols.supports_standby() {
            return Ok(false);
        }
        let Source::ConfiguredNative { dsp, device } = source else {
            return Ok(false);
        };
        dsp.validate()?;
        device.validate()?;
        if device.voice_processing {
            return Ok(false);
        }
        self.0
            .worker
            .enter_standby(dsp.clone(), device.clone(), preroll_ms.clamp(50, 500))
    }

    /// Physically stop and release any idle hot-standby audio stream (e.g. on
    /// sleep, screen lock, idle expiry, or user opt-out), wiping the RAM pre-roll buffer.
    pub fn release_standby(&self) -> Result<()> {
        self.0.worker.release_standby()
    }

    pub fn diagnostics(&self) -> Value {
        self.0.symbols.diagnostic_value()
    }
    pub fn busy(&self) -> bool {
        self.0.symbols.busy.load(Ordering::Acquire)
    }
    pub fn preview_dsp(&self, dsp: Dsp) -> Result<()> {
        dsp.validate()?;
        self.0.symbols.preview(dsp)
    }
    pub fn list_devices(&self) -> Result<Value> {
        self.0.symbols.devices()
    }
    pub fn microphone_authorization(&self) -> Result<i32> {
        self.0.symbols.authorization()
    }
    pub fn microphone_modes(&self) -> (Option<String>, Option<String>) {
        self.0.symbols.microphone_modes()
    }
    pub fn transliterate(&self, text: &str) -> Option<String> {
        if text.is_ascii() {
            return Some(text.to_owned());
        }
        if text.len() > 4096 {
            return None;
        }
        transliterate(self.0.symbols.transliterate?, text)
    }
    pub fn quarantined(&self) -> bool {
        self.0.symbols.quarantined.load(Ordering::Acquire)
    }
    pub fn path(&self) -> &Path {
        &self.0.symbols.path
    }
    /// Release any idle standby or warm graph on shutdown.
    pub fn shutdown(&self) {
        let _ = self.0.worker.release_standby();
    }

    /// Start a single-owner continuous native capture stream (used by Always-On mode).
    /// Reuses the exact same `NativeLease`, two-phase drain, and route-discontinuity
    /// machinery as manual dictation capture.
    pub fn start_continuous_capture(
        &self,
        source: &Source,
        startup_deadline: Instant,
    ) -> Result<ContinuousCapture> {
        let (dsp, device) = match source {
            Source::Native { dsp } => (dsp.clone(), None),
            Source::ConfiguredNative { dsp, device } => {
                device.validate()?;
                (dsp.clone(), Some(device.clone()))
            }
            _ => bail!("continuous native capture requires a native audio source"),
        };
        dsp.validate()?;
        ensure!(
            !self.quarantined(),
            "native cleanup failed; restart host before capturing again"
        );
        ensure!(!self.busy(), "native audio capture or cleanup is already active");
        let stop = CancellationToken::new();
        let cancel = CancellationToken::new();
        let wake = SessionWake::default();
        let (raw_tx, mut raw_rx) = mpsc::channel(crate::AUDIO_QUEUE_BLOCKS);
        let (event_tx, event_rx) = mpsc::channel(crate::AUDIO_QUEUE_BLOCKS);
        self.0.capture(
            worker::Capture {
                wake: wake.clone(),
                dsp,
                device,
                include_preroll: false,
                stop: stop.clone(),
                cancel: cancel.clone(),
                startup_deadline,
            },
            raw_tx,
        )?;
        tokio::spawn(async move {
            while let Some(input) = raw_rx.recv().await {
                let event = match input {
                    Input::Ready => CaptureEvent::Ready,
                    Input::Pcm {
                        bytes,
                        rms,
                        produced_at,
                    } => {
                        let rms = rms.unwrap_or_else(|| {
                            let samples = bytes
                                .as_chunks::<2>()
                                .0
                                .iter()
                                .map(|pair| i16::from_le_bytes(*pair));
                            pcm_rms(samples)
                        });
                        CaptureEvent::Pcm {
                            bytes,
                            rms,
                            produced_at,
                        }
                    }
                    Input::Discontinuity => CaptureEvent::Discontinuity,
                    Input::Finish => CaptureEvent::End,
                    Input::Fault(message) => CaptureEvent::Fault(message),
                };
                if event_tx.send(event).await.is_err() {
                    break;
                }
            }
        });
        Ok(ContinuousCapture {
            stop,
            cancel,
            wake,
            rx: event_rx,
        })
    }
}

/// Events emitted by a continuous capture stream (native or synthetic).
#[derive(Clone, Debug)]
pub enum CaptureEvent {
    Ready,
    Pcm {
        bytes: Bytes,
        rms: f64,
        produced_at: Instant,
    },
    Discontinuity,
    End,
    Fault(String),
}

/// Handle to a running continuous native capture session. Dropping cancels capture.
pub struct ContinuousCapture {
    stop: CancellationToken,
    cancel: CancellationToken,
    wake: SessionWake,
    rx: mpsc::Receiver<CaptureEvent>,
}

impl ContinuousCapture {
    pub async fn recv(&mut self) -> Option<CaptureEvent> {
        self.rx.recv().await
    }

    /// Request graceful two-phase drain and hardware release.
    pub fn stop(&self) {
        self.stop.cancel();
        self.wake.signal();
    }

    /// Request immediate cancellation and hardware release.
    pub fn cancel(&self) {
        self.cancel.cancel();
        self.stop.cancel();
        self.wake.signal();
    }
}

impl Drop for ContinuousCapture {
    fn drop(&mut self) {
        if !self.stop.is_cancelled() {
            self.cancel();
        }
    }
}

struct InProcess {
    symbols: Arc<NativeSymbols>,
    worker: worker::Worker,
}

impl InProcess {
    fn can_prepare(&self) -> Result<bool> {
        Ok(self.symbols.supports_reuse() && self.symbols.authorization()? == 3)
    }

    fn capture(&self, request: worker::Capture, tx: mpsc::Sender<Input>) -> Result<()> {
        let lease = self.symbols.claim(request.wake.clone())?;
        self.worker.capture(request, lease, tx)
    }
}

impl NativeSymbols {
    fn load(path: &Path) -> Result<Arc<Self>> {
        let path = std::fs::canonicalize(path).context("native audio library not found")?;
        // SAFETY: the explicit library path is trusted application code. ABI is
        // checked before use; all opaque handles stay on their owning thread.
        unsafe {
            let library = Library::new(&path).context("load native audio library")?;
            let version =
                *library.get::<unsafe extern "C" fn() -> u32>(b"vm_audio_abi_version\0")?;
            ensure!(
                version() == 2,
                "unsupported native audio ABI; rebuild from native/audio"
            );
            Ok(Arc::new(NativeSymbols {
                create: *library.get(b"vm_audio_create\0")?,
                create_configured: library
                    .get::<CreateConfigured>(b"vm_audio_create_configured\0")
                    .ok()
                    .map(|v| *v),
                list_devices: library
                    .get::<ListDevices>(b"vm_audio_list_devices\0")
                    .ok()
                    .map(|v| *v),
                authorization: library
                    .get::<Authorization>(b"vm_audio_microphone_authorization\0")
                    .ok()
                    .map(|v| *v),
                microphone_modes: library
                    .get::<MicrophoneModes>(b"vm_audio_microphone_modes\0")
                    .ok()
                    .map(|v| *v),
                transliterate: library
                    .get::<Transliterate>(b"vm_platform_transliterate\0")
                    .ok()
                    .map(|v| *v),
                set_dsp: library
                    .get::<SetDsp>(b"vm_audio_set_dsp\0")
                    .ok()
                    .map(|v| *v),
                set_noise_gate: library
                    .get::<SetNoiseGate>(b"vm_audio_set_noise_gate\0")
                    .ok()
                    .map(|v| *v),
                controls: Mutex::default(),
                diagnostics: Mutex::default(),
                route_epoch: library.get(b"vm_audio_route_epoch\0").ok().map(|v| *v),
                route_matches: library.get(b"vm_audio_route_matches\0").ok().map(|v| *v),
                wake: (|| {
                    Some(WakeApi {
                        create: *library.get(b"vm_audio_wake_create\0").ok()?,
                        signal: *library.get(b"vm_audio_wake_signal\0").ok()?,
                        destroy: *library.get(b"vm_audio_wake_destroy\0").ok()?,
                        tap_age_ns: library.get(b"vm_audio_wake_tap_age_ns\0").ok().map(|v| *v),
                    })
                })(),
                enable_pcm_rms: library.get(b"vm_audio_enable_pcm_rms\0").ok().map(|v| *v),
                source_rate: library
                    .get::<unsafe extern "C" fn(*mut c_void) -> f64>(
                        b"vm_audio_source_sample_rate\0",
                    )
                    .ok()
                    .map(|v| *v),
                agc: library
                    .get::<unsafe extern "C" fn(*mut c_void) -> bool>(b"vm_audio_agc_enabled\0")
                    .ok()
                    .map(|v| *v),
                first_tap: library
                    .get::<Counter>(b"vm_audio_first_tap_latency_ns\0")
                    .ok()
                    .map(|v| *v),
                first_pcm: library
                    .get::<Counter>(b"vm_audio_first_pcm_latency_ns\0")
                    .ok()
                    .map(|v| *v),
                prepare: library
                    .get::<Lifecycle>(b"vm_audio_prepare\0")
                    .ok()
                    .map(|v| *v),
                resume: library
                    .get::<Lifecycle>(b"vm_audio_resume\0")
                    .ok()
                    .map(|v| *v),
                enable_two_phase: library.get(b"vm_audio_enable_two_phase\0").ok().map(|v| *v),
                begin_drain: library.get(b"vm_audio_begin_drain\0").ok().map(|v| *v),
                finish_drain: library.get(b"vm_audio_finish_drain\0").ok().map(|v| *v),
                frame_stats: library.get(b"vm_audio_frame_stats\0").ok().map(|v| *v),
                enter_standby: library.get(b"vm_audio_enter_standby\0").ok().map(|v| *v),
                promote_standby: library.get(b"vm_audio_promote_standby\0").ok().map(|v| *v),
                release_standby: library.get(b"vm_audio_release_standby\0").ok().map(|v| *v),
                standby_healthy: library.get(b"vm_audio_standby_healthy\0").ok().map(|v| *v),
                preroll_frames: library.get(b"vm_audio_preroll_frames\0").ok().map(|v| *v),
                start: *library.get(b"vm_audio_start\0")?,
                stop: *library.get(b"vm_audio_stop\0")?,
                read: *library.get(b"vm_audio_read\0")?,
                destroy: *library.get(b"vm_audio_destroy\0")?,
                dropped: *library.get(b"vm_audio_dropped_blocks\0")?,
                faults: *library.get(b"vm_audio_runtime_fault_count\0")?,
                fault_code: library
                    .get(b"vm_audio_runtime_fault_code\0")
                    .ok()
                    .map(|v| *v),
                take_discontinuity: library
                    .get(b"vm_audio_take_discontinuity\0")
                    .ok()
                    .map(|v| *v),
                _library: Box::leak(Box::new(library)),
                busy: AtomicBool::new(false),
                quarantined: AtomicBool::new(false),
                path,
            }))
        }
    }

    fn diagnostic_value(&self) -> Value {
        let snapshot = *self.diagnostics.lock().unwrap();
        let mut value = snapshot.value();
        let (preferred, active) = self.microphone_modes();
        if let Some(preferred) = preferred.as_deref() {
            value["preferred_microphone_mode"] = json!(preferred);
            if let Some(last) = value.get_mut("last_session").and_then(Value::as_object_mut) {
                last.insert("preferred_microphone_mode".into(), json!(preferred));
            }
        }
        if let Some(active) = active.as_deref() {
            value["active_microphone_mode"] = json!(active);
            if let Some(last) = value.get_mut("last_session").and_then(Value::as_object_mut) {
                last.insert("active_microphone_mode".into(), json!(active));
            }
        }
        value
    }

    fn microphone_modes(&self) -> (Option<String>, Option<String>) {
        let Some(call) = self.microphone_modes else {
            return (None, None);
        };
        let mut preferred = [0u8; 64];
        let mut active = [0u8; 64];
        // SAFETY: writable buffers remain valid for the synchronous read-only call
        // and the native function does not open any audio device or stream.
        let status = unsafe {
            call(
                preferred.as_mut_ptr().cast(),
                preferred.len(),
                active.as_mut_ptr().cast(),
                active.len(),
            )
        };
        if status != 0 {
            return (None, None);
        }
        let parse = |buf: &[u8]| {
            let end = buf.iter().position(|b| *b == 0)?;
            let label = std::str::from_utf8(&buf[..end]).ok()?.trim();
            (!label.is_empty()).then(|| label.to_owned())
        };
        (parse(&preferred), parse(&active))
    }

    fn preview(&self, dsp: Dsp) -> Result<()> {
        ensure!(self.set_dsp.is_some(), "native DSP extension unavailable");
        let mut controls = self.controls.lock().unwrap();
        controls.dsp = Some(dsp);
        if let Some(wake) = &controls.wake {
            wake.signal();
        }
        Ok(())
    }

    fn authorization(&self) -> Result<i32> {
        let call = self
            .authorization
            .context("native permission extension unavailable")?;
        read_authorization(call)
    }
}

fn read_authorization(call: Authorization) -> Result<i32> {
    // SAFETY: the read-only TCC status call does not contact HAL or open a stream.
    let status = unsafe { call() };
    ensure!(
        (0..=3).contains(&status),
        "cannot query microphone permission"
    );
    Ok(status)
}

fn transliterate(call: Transliterate, text: &str) -> Option<String> {
    let input = CString::new(text).ok()?;
    let mut stack = [0u8; 512];
    // The native ABI uses the same failure code for insufficient capacity
    // and transform errors, so retry once with the original capacity.
    let transform = |output: &mut [u8]| {
        // SAFETY: input and the writable output buffer live through the call.
        (unsafe { call(input.as_ptr(), output.as_mut_ptr().cast(), output.len()) } == 0)
            .then(|| output.iter().position(|b| *b == 0))
            .flatten()
    };
    if let Some(end) = transform(&mut stack) {
        return std::str::from_utf8(&stack[..end]).ok().map(str::to_owned);
    }
    let mut output = vec![0u8; 32 * 1024];
    let end = transform(&mut output)?;
    output.truncate(end);
    String::from_utf8(output).ok()
}
impl NativeSymbols {
    fn claim(self: &Arc<Self>, wake: SessionWake) -> Result<NativeLease> {
        self.busy
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .map_err(|_| {
                anyhow::anyhow!("previous native audio call or cleanup is still in flight")
            })?;
        *self.controls.lock().unwrap() = Controls {
            dsp: None,
            wake: Some(wake),
        };
        Ok(NativeLease(self.clone()))
    }

    fn supports_reuse(&self) -> bool {
        self.prepare.is_some()
            && self.resume.is_some()
            && self.begin_drain.is_some()
            && self.finish_drain.is_some()
    }

    fn supports_standby(&self) -> bool {
        self.enter_standby.is_some()
            && self.promote_standby.is_some()
            && self.release_standby.is_some()
            && self.standby_healthy.is_some()
            && self.begin_drain.is_some()
            && self.finish_drain.is_some()
            && self.set_dsp.is_some()
    }
    fn devices(&self) -> Result<Value> {
        let call = self
            .list_devices
            .context("native device extension unavailable; rebuild library")?;
        let mut buffer = vec![0u8; 256 * 1024];
        // SAFETY: writable buffer is valid for the synchronous ABI call.
        ensure!(
            unsafe { call(buffer.as_mut_ptr().cast(), buffer.len()) } == 0,
            "cannot list input devices"
        );
        let end = buffer
            .iter()
            .position(|b| *b == 0)
            .context("invalid device response")?;
        Ok(serde_json::from_slice(&buffer[..end])?)
    }
    fn begin_session(&self) {
        let mut state = self.diagnostics.lock().unwrap();
        state.current = Some(SessionDiagnostics {
            phase: "starting",
            active: None,
            observation: None,
            discontinuity_flags: 0,
        });
        state.warm_prepared = None;
    }

    fn set_warm(&self, warm: bool) {
        self.diagnostics.lock().unwrap().warm_prepared = Some(warm);
    }

    fn set_standby(&self, state: &'static str, reason: Option<&'static str>) {
        let mut diagnostics = self.diagnostics.lock().unwrap();
        diagnostics.standby_state = Some(state);
        diagnostics.standby_reason = reason;
    }

    fn read_frame_stats(&self, raw: *mut c_void) -> Option<NativeFrameStats> {
        self.frame_stats.and_then(|read| {
            let mut stats = NativeFrameStats::default();
            // SAFETY: the live handle belongs to this native owner.
            (unsafe { read(raw, &mut stats) } == 0).then_some(stats)
        })
    }

    fn snapshot(&self, raw: *mut c_void) -> NativeObservation {
        // SAFETY: the native owner calls this while the handle is alive.
        unsafe {
            NativeObservation {
                dropped: (self.dropped)(raw),
                faults: (self.faults)(raw),
                source_rate: self.source_rate.map(|read| read(raw)),
                agc: self.agc.map(|read| read(raw)),
                first_tap: self.first_tap.map(|read| read(raw)),
                first_pcm: self.first_pcm.map(|read| read(raw)),
                frame_stats: self.read_frame_stats(raw),
                fault_code: self.fault_code.map(|read| read(raw)),
                preroll_frames: self.preroll_frames.map(|read| read(raw)),
            }
        }
    }

    fn finish_session(&self, success: bool, observation: Option<NativeObservation>) {
        let mut state = self.diagnostics.lock().unwrap();
        if let Some(mut current) = state.current
            && matches!(current.phase, "active" | "starting")
        {
            current.observation = observation;
            if !success {
                current.phase = "failed";
            }
            state.last = Some(current);
            if success {
                current.phase = "inactive";
            }
            state.current = Some(current);
        }
    }
}
struct NativeLease(Arc<NativeSymbols>);
impl Drop for NativeLease {
    fn drop(&mut self) {
        let controls = std::mem::take(&mut *self.0.controls.lock().unwrap());
        if let Some(wake) = controls.wake {
            wake.0.wake.lock().unwrap().take();
        }
        if !self.0.quarantined.load(Ordering::Acquire) {
            self.0.busy.store(false, Ordering::Release);
        }
    }
}
enum TerminalCleanup {
    Pending,
    Verified,
    Failed,
}

struct Handle<'a> {
    raw: *mut c_void,
    symbols: &'a NativeSymbols,
    session_success: Option<bool>,
    terminal_cleanup: TerminalCleanup,
}
impl Handle<'_> {
    fn take_discontinuity(&self) -> bool {
        let flags = self
            .symbols
            .take_discontinuity
            .map_or(0, |take| unsafe { take(self.raw) });
        if flags != 0
            && let Some(current) = &mut self.symbols.diagnostics.lock().unwrap().current
        {
            current.discontinuity_flags |= flags;
        }
        flags != 0
    }

    fn stop_legacy(&self) -> Result<()> {
        // Legacy stop can return zero after recording a cleanup fault.
        // SAFETY: the stream and its counters are owned by this thread.
        let (code, before, after, fault_code) = unsafe {
            let before = (self.symbols.faults)(self.raw);
            let code = (self.symbols.stop)(self.raw, std::ptr::null_mut(), 0);
            let after = (self.symbols.faults)(self.raw);
            let fault_code = self.symbols.fault_code.map(|read| read(self.raw));
            (code, before, after, fault_code)
        };
        let cleanup_fault =
            fault_code.is_some_and(|code| VM_AUDIO_CLEANUP_FAULT_CODES.contains(&code));
        ensure!(
            code == 0 && after <= before && !cleanup_fault,
            "native audio legacy stop failed (status {code}, runtime faults {before} -> {after}, fault code {fault_code:?})"
        );
        Ok(())
    }

    fn finish_drain(&self, finish: FinishDrain, keep_warm: bool) -> Result<()> {
        let mut flags = 0;
        // SAFETY: the owner thread serializes lifecycle and PCM reads.
        let code = unsafe { finish(self.raw, i32::from(keep_warm), &mut flags) };
        if code == 0 && flags == VM_AUDIO_CLEANUP_ALL {
            return Ok(());
        }
        let failure =
            format!("native audio finish drain failed (status {code}, cleanup flags {flags:#04x})");
        // Older drain implementations could reject a cold abort before
        // touching the live graph. Issue a stop for safety and keep the
        // failed checked cleanup as the terminal result.
        if !keep_warm
            && flags == 0
            && let Err(error) = self.stop_legacy()
        {
            bail!("{failure}. Safety fallback: {error}");
        }
        bail!(failure);
    }

    fn close_cold(&mut self, finish: Option<FinishDrain>) -> Result<()> {
        match self.terminal_cleanup {
            TerminalCleanup::Verified => return Ok(()),
            TerminalCleanup::Failed => bail!("native audio terminal cleanup already failed"),
            TerminalCleanup::Pending => {}
        }
        let result = if let Some(finish) = finish {
            self.finish_drain(finish, false)
        } else {
            self.stop_legacy()
        };
        self.terminal_cleanup = if result.is_ok() {
            TerminalCleanup::Verified
        } else {
            TerminalCleanup::Failed
        };
        result
    }

    fn release_standby(&mut self) -> Result<()> {
        match self.terminal_cleanup {
            TerminalCleanup::Verified => return Ok(()),
            TerminalCleanup::Failed => bail!("native audio standby cleanup already failed"),
            TerminalCleanup::Pending => {}
        }
        let result = if let Some(release) = self.symbols.release_standby {
            let mut flags = 0;
            // SAFETY: the owner thread serializes all lifecycle calls.
            let code = unsafe { release(self.raw, &mut flags) };
            if code == 0 && flags == VM_AUDIO_CLEANUP_ALL {
                Ok(())
            } else {
                Err(anyhow::anyhow!(
                    "native audio standby release failed (status {code}, cleanup flags {flags:#04x})"
                ))
            }
        } else {
            self.close_cold(self.symbols.finish_drain)
        };
        self.terminal_cleanup = if result.is_ok() {
            TerminalCleanup::Verified
        } else {
            TerminalCleanup::Failed
        };
        result
    }
}
impl Drop for Handle<'_> {
    fn drop(&mut self) {
        // SAFETY: only this thread touches the handle. Prove callbacks stopped
        // before calling the void destroy ABI; otherwise keep the lease busy
        // and its code pinned until process exit, avoiding another active graph.
        if matches!(self.terminal_cleanup, TerminalCleanup::Pending) {
            let _ = self.close_cold(self.symbols.finish_drain);
        }
        let stopped = matches!(self.terminal_cleanup, TerminalCleanup::Verified);
        if let Some(success) = self.session_success {
            self.symbols
                .finish_session(success && stopped, Some(self.symbols.snapshot(self.raw)));
        }
        if stopped {
            unsafe { (self.symbols.destroy)(self.raw) }
        } else {
            self.symbols.quarantined.store(true, Ordering::Release);
            self.symbols.busy.store(true, Ordering::Release);
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn spawn(
    source: Source,
    include_preroll: bool,
    tx: mpsc::Sender<Input>,
    stop: CancellationToken,
    cancel: CancellationToken,
    native: Option<NativeAudio>,
    wake: SessionWake,
    startup_deadline: Instant,
) -> Result<()> {
    match source {
        Source::Stream => {}
        Source::Wav { path, paced } => {
            let runtime = tokio::runtime::Handle::current();
            std::thread::Builder::new()
                .name("vocal-more-wav-source".into())
                .spawn(move || {
                    let result = replay(&path, paced, &tx, &stop, &cancel, &runtime);
                    if let Err(error) = result {
                        let _ = tx.blocking_send(Input::Fault(error.to_string()));
                    }
                })?;
        }
        source @ (Source::Native { .. } | Source::ConfiguredNative { .. }) => {
            let (dsp, device) = match source {
                Source::Native { dsp } => (dsp, None),
                Source::ConfiguredNative { dsp, device } => {
                    device.validate()?;
                    (dsp, Some(device))
                }
                _ => unreachable!(),
            };
            dsp.validate()?;
            let native = native.context("native input requires --native-library")?;
            native.0.capture(
                worker::Capture {
                    wake,
                    dsp,
                    device,
                    include_preroll,
                    stop,
                    cancel,
                    startup_deadline,
                },
                tx,
            )?;
        }
    }
    Ok(())
}

fn replay(
    path: &Path,
    paced: bool,
    tx: &mpsc::Sender<Input>,
    stop: &CancellationToken,
    cancel: &CancellationToken,
    runtime: &tokio::runtime::Handle,
) -> Result<()> {
    let mut reader = hound::WavReader::open(path).context("open WAV input")?;
    let spec = reader.spec();
    ensure!(
        spec.channels == 1
            && spec.sample_rate == crate::SAMPLE_RATE
            && spec.bits_per_sample == 16
            && spec.sample_format == hound::SampleFormat::Int,
        "WAV input must be 16 kHz mono PCM16; resample explicitly before replay"
    );
    tx.blocking_send(Input::Ready).context("session closed")?;
    let mut samples = reader.samples::<i16>();
    loop {
        if cancel.is_cancelled() {
            return Ok(());
        }
        if stop.is_cancelled() {
            break;
        }
        let mut pcm = Vec::with_capacity(crate::BLOCK_BYTES);
        for _ in 0..crate::BLOCK_FRAMES {
            match samples.next() {
                Some(sample) => pcm.extend_from_slice(&sample?.to_le_bytes()),
                None => break,
            }
        }
        if pcm.is_empty() {
            break;
        }
        let duration = Duration::from_secs_f64(pcm.len() as f64 / (crate::SAMPLE_RATE * 2) as f64);
        tx.blocking_send(Input::Pcm {
            bytes: Bytes::from(pcm),
            rms: None,
            produced_at: Instant::now(),
        })
        .context("session closed")?;
        if paced {
            runtime.block_on(async {
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => {},
                    _ = stop.cancelled() => {},
                    _ = tokio::time::sleep(duration) => {},
                }
            });
        }
    }
    tx.blocking_send(Input::Finish).context("session closed")?;
    Ok(())
}

fn create_handle<'a>(
    symbols: &'a NativeSymbols,
    dsp: &Dsp,
    device: Option<&DeviceOptions>,
) -> Result<Handle<'a>> {
    let mut error = [0 as c_char; 512];
    let device_name = device
        .and_then(|d| d.input_device.as_ref())
        .map(|d| CString::new(d.as_bytes()))
        .transpose()?;
    // SAFETY: every pointer points into storage valid for the synchronous call;
    // the returned opaque handle is used/destroyed on this same ordinary thread.
    let raw = unsafe {
        if let Some(device) = device {
            let create = symbols
                .create_configured
                .context("configured native capture extension unavailable")?;
            create(
                crate::SAMPLE_RATE as i32,
                device.block_frames,
                32,
                dsp.automatic_gain,
                dsp.gain,
                dsp.highpass_enabled,
                dsp.highpass_hz,
                dsp.soft_limiter,
                device.voice_processing,
                device_name
                    .as_ref()
                    .map_or(std::ptr::null(), |n| n.as_ptr()),
                device.capture_channels,
                error.as_mut_ptr(),
                error.len(),
            )
        } else {
            (symbols.create)(
                crate::SAMPLE_RATE as i32,
                crate::BLOCK_FRAMES as u32,
                32,
                dsp.automatic_gain,
                dsp.gain,
                dsp.highpass_enabled,
                dsp.highpass_hz,
                dsp.soft_limiter,
                error.as_mut_ptr(),
                error.len(),
            )
        }
    };
    ensure!(!raw.is_null(), "native audio create failed");
    if let Some(enable) = symbols.enable_pcm_rms {
        unsafe { enable(raw) };
    }
    if let Some(set_gate) = symbols.set_noise_gate {
        unsafe { set_gate(raw, dsp.noise_gate_enabled, dsp.noise_gate_threshold_db) };
    }
    Ok(Handle {
        raw,
        symbols,
        session_success: None,
        terminal_cleanup: TerminalCleanup::Pending,
    })
}

pub(crate) fn pcm_rms(samples: impl ExactSizeIterator<Item = i16>) -> f64 {
    let frames = samples.len().max(1);
    let energy = samples
        .map(|sample| (f64::from(sample) / 32768.0).powi(2))
        .sum::<f64>();
    (energy / frames as f64).sqrt()
}

fn native_pcm_chunks(
    samples: &[i16],
    read_rms: Option<f32>,
    produced_at: Instant,
) -> impl Iterator<Item = Input> + '_ {
    let complete_read_rms = read_rms
        .filter(|rms| samples.len() <= crate::BLOCK_FRAMES && (0.0..=1.0).contains(rms))
        .map(f64::from);
    samples.chunks(crate::BLOCK_FRAMES).map(move |chunk| {
        let rms = complete_read_rms.unwrap_or_else(|| pcm_rms(chunk.iter().copied()));
        #[cfg(target_endian = "little")]
        let bytes = {
            // SAFETY: i16 has no padding, and its initialized bytes remain
            // borrowed only until copied into the owned PCM chunk.
            let bytes = unsafe {
                std::slice::from_raw_parts(chunk.as_ptr().cast(), std::mem::size_of_val(chunk))
            };
            Bytes::copy_from_slice(bytes)
        };
        #[cfg(target_endian = "big")]
        let bytes = Bytes::from(
            chunk
                .iter()
                .flat_map(|sample| sample.to_le_bytes())
                .collect::<Vec<_>>(),
        );
        Input::Pcm {
            bytes,
            rms: Some(rms),
            produced_at,
        }
    })
}

enum CaptureStart {
    Cold,
    WarmResume,
    StandbyPromote { include_preroll: bool },
}

enum CaptureEnd {
    Closed,
    Warm,
    RetryRoute,
}

fn capture(
    handle: &mut Handle<'_>,
    request: &worker::Capture,
    mode: CaptureStart,
    emit: &mut impl FnMut(Input) -> bool,
) -> Result<CaptureEnd> {
    let worker::Capture {
        dsp,
        device,
        stop,
        cancel,
        wake,
        ..
    } = request;
    let device = device.as_ref();
    let symbols = handle.symbols;
    let mut error = [0 as c_char; 512];
    if cancel.is_cancelled() {
        return Ok(CaptureEnd::Closed);
    }
    ensure!(
        Instant::now() < request.startup_deadline,
        "audio source startup deadline exceeded"
    );
    let two_phase = symbols.begin_drain.zip(symbols.finish_drain);
    if two_phase.is_some()
        && let Some(enable) = symbols.enable_two_phase
    {
        unsafe { enable(handle.raw) };
    }
    let standby_promoted = matches!(mode, CaptureStart::StandbyPromote { .. });
    let warm_reused = matches!(mode, CaptureStart::WarmResume);
    let started = std::time::Instant::now();
    let code = unsafe {
        match mode {
            CaptureStart::StandbyPromote { include_preroll } => {
                if let Some(update) = symbols.set_dsp {
                    update(
                        handle.raw,
                        dsp.gain,
                        dsp.highpass_enabled,
                        dsp.highpass_hz,
                        dsp.soft_limiter,
                    );
                }
                if let Some(set_gate) = symbols.set_noise_gate {
                    set_gate(
                        handle.raw,
                        dsp.noise_gate_enabled,
                        dsp.noise_gate_threshold_db,
                    );
                }
                symbols.promote_standby.unwrap()(
                    handle.raw,
                    include_preroll,
                    error.as_mut_ptr(),
                    error.len(),
                )
            }
            CaptureStart::WarmResume => {
                symbols.resume.unwrap()(handle.raw, error.as_mut_ptr(), error.len())
            }
            CaptureStart::Cold => (symbols.start)(handle.raw, error.as_mut_ptr(), error.len()),
        }
    };
    if code == 0 && standby_promoted {
        symbols.set_standby("promoted", Some("promoted"));
    }
    let mut discontinuity_reported = false;
    let mut report_discontinuity = |observed, sink: &mut dyn FnMut(Input) -> bool| {
        if observed && !discontinuity_reported {
            discontinuity_reported = true;
            sink(Input::Discontinuity);
        }
    };
    let failed_start = code != 0;
    let initial_stats = symbols.read_frame_stats(handle.raw);
    let mut route_changed = handle.take_discontinuity();
    if failed_start {
        route_changed |= symbols
            .fault_code
            .is_some_and(|read| unsafe { VM_AUDIO_ROUTE_FAULT_CODES.contains(&read(handle.raw)) });
        if (route_changed || standby_promoted)
            && initial_stats.is_some_and(|stats| !stats.has_pcm())
        {
            return Ok(CaptureEnd::RetryRoute);
        }
        if route_changed && initial_stats.is_none() {
            bail!("native audio start failed during a route change; frame counters unavailable");
        }
        ensure!(
            initial_stats.is_some_and(NativeFrameStats::has_pcm),
            "native audio start failed; check microphone permission and default input"
        );
        // The failed start already closed admission. Read the queued prefix
        // through END before closing the handle or reporting failure.
        report_discontinuity(route_changed, emit);
    }
    if cancel.is_cancelled() {
        return Ok(CaptureEnd::Closed);
    }
    ensure!(
        failed_start || Instant::now() < request.startup_deadline,
        "audio source startup deadline exceeded"
    );
    wake.attach(handle);
    let mut clock = NativePcmClock {
        last_stats: NativeFrameStats::default(),
        produced_at: started.into(),
    };
    clock.sample(wake, initial_stats, false);
    let active = ActiveDiagnostics {
        voice_processing: device.is_none_or(|d| d.voice_processing),
        automatic_gain: dsp.automatic_gain,
        warm_reused,
        standby_promoted,
        native_start_ms: started.elapsed().as_secs_f64() * 1000.0,
    };
    let observation = symbols.snapshot(handle.raw);
    {
        let mut diagnostics = symbols.diagnostics.lock().unwrap();
        diagnostics.current = Some(SessionDiagnostics {
            phase: "active",
            discontinuity_flags: diagnostics
                .current
                .map_or(0, |current| current.discontinuity_flags),
            active: Some(active),
            observation: Some(observation),
        });
    }
    if !failed_start && !emit(Input::Ready) {
        ensure!(cancel.is_cancelled(), "session closed");
        return Ok(CaptureEnd::Closed);
    }
    let mut stopping = failed_start;
    let mut drain = None;
    let mut dsp_changed = false;
    let mut first_pcm = true;
    let capacity = device.map_or(crate::BLOCK_FRAMES, |d| d.block_frames as usize);
    let mut read_buf = vec![0i16; capacity];
    loop {
        if cancel.is_cancelled() {
            return Ok(CaptureEnd::Closed);
        }
        route_changed |= handle.take_discontinuity();
        report_discontinuity(
            route_changed && (!first_pcm || clock.last_stats.has_pcm()),
            emit,
        );
        let pending_dsp = symbols.controls.lock().unwrap().dsp.take();
        if let Some(dsp) = pending_dsp
            && let Some(update) = symbols.set_dsp
        {
            dsp_changed = true;
            // SAFETY: this is the same thread that owns and destroys the handle.
            unsafe {
                update(
                    handle.raw,
                    dsp.gain,
                    dsp.highpass_enabled,
                    dsp.highpass_hz,
                    dsp.soft_limiter,
                );
                if let Some(set_gate) = symbols.set_noise_gate {
                    set_gate(
                        handle.raw,
                        dsp.noise_gate_enabled,
                        dsp.noise_gate_threshold_db,
                    );
                }
            };
        }
        if (stop.is_cancelled() || route_changed) && !stopping {
            if let Some((begin, finish)) = two_phase {
                // Promoted HAL standby always runs full 4-bit physical cleanup
                // on drain, then re-arms standby as a fresh idle operation.
                let keep_warm =
                    !standby_promoted && symbols.supports_reuse() && !dsp_changed && !route_changed;
                ensure!(
                    unsafe { begin(handle.raw, i32::from(keep_warm)) } == 0,
                    "native audio begin drain failed"
                );
                drain = Some((finish, keep_warm));
            } else {
                handle.close_cold(None)?;
            }
            stopping = true;
        }
        let mut frames = 0u32;
        let mut rms = f32::NAN;
        let code = unsafe {
            (symbols.read)(
                handle.raw,
                read_buf.as_mut_ptr(),
                read_buf.len() as u32,
                &mut frames,
                &mut rms,
                50,
                error.as_mut_ptr(),
                error.len(),
            )
        };
        clock.sample(wake, symbols.read_frame_stats(handle.raw), code == 1);
        route_changed |= handle.take_discontinuity();
        report_discontinuity(
            route_changed && (!first_pcm || clock.last_stats.has_pcm()),
            emit,
        );
        match code {
            0 => continue,
            1 => {
                let frames = frames as usize;
                ensure!(
                    frames > 0 && frames <= capacity,
                    "native audio returned invalid frame count"
                );
                if cancel.is_cancelled() {
                    return Ok(CaptureEnd::Closed);
                }
                if first_pcm {
                    crate::diagnostics::record(
                        crate::diagnostics::Stage::NativeSample,
                        started.elapsed(),
                    );
                    let observation = symbols.snapshot(handle.raw);
                    if let Some(current) = &mut symbols.diagnostics.lock().unwrap().current {
                        current.observation = Some(observation);
                    }
                    first_pcm = false;
                    report_discontinuity(route_changed, emit);
                }
                let read_rms = symbols.enable_pcm_rms.is_some().then_some(rms);
                for chunk in native_pcm_chunks(&read_buf[..frames], read_rms, clock.produced_at) {
                    if !emit(chunk) {
                        ensure!(cancel.is_cancelled(), "session closed");
                        return Ok(CaptureEnd::Closed);
                    }
                }
            }
            2 => break,
            _ => bail!("native audio read failed"),
        }
    }
    if failed_start {
        handle.close_cold(symbols.finish_drain)?;
        bail!("native audio start failed after admitting PCM");
    }
    // The wake can overtake PCM already in the native ring. Only retry if
    // draining the invalidated graph proves there was no PCM to preserve.
    if route_changed && first_pcm && !stop.is_cancelled() {
        ensure!(
            symbols
                .read_frame_stats(handle.raw)
                .is_some_and(|stats| !stats.has_pcm()),
            "native audio route changed without readable PCM or proof of zero admitted frames"
        );
        return Ok(CaptureEnd::RetryRoute);
    }
    let warm_finished = if let Some((finish, keep_warm)) = drain {
        if keep_warm && !route_changed {
            handle.finish_drain(finish, true)?;
        } else {
            handle.close_cold(Some(finish))?;
        }
        keep_warm && !route_changed
    } else {
        false
    };
    route_changed |= handle.take_discontinuity();
    report_discontinuity(
        route_changed && (!first_pcm || clock.last_stats.has_pcm()),
        emit,
    );
    let drops = unsafe { (symbols.dropped)(handle.raw) };
    let faults = unsafe { (symbols.faults)(handle.raw) };
    let drained_route_fault = route_changed
        && faults == 1
        && symbols
            .fault_code
            .is_some_and(|read| unsafe { read(handle.raw) == VM_AUDIO_FAULT_CONFIG_CHANGE });
    ensure!(
        drops == 0 && (faults == 0 || drained_route_fault),
        "native audio reported {drops} dropped blocks and {faults} runtime faults"
    );
    Ok(if warm_finished && !dsp_changed && !route_changed {
        CaptureEnd::Warm
    } else {
        CaptureEnd::Closed
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_pcm_chunks_attach_rms_and_copy_only_the_read_samples() {
        let mut read_buf = [8192; crate::BLOCK_FRAMES * 2 + 1];
        read_buf[crate::BLOCK_FRAMES..].fill(-4096);
        let produced_at = Instant::now();
        let complete = native_pcm_chunks(&read_buf[..17], Some(0.5), produced_at)
            .next()
            .unwrap();
        let chunks: Vec<_> = native_pcm_chunks(&read_buf, Some(0.5), produced_at).collect();
        let legacy = native_pcm_chunks(&read_buf[..17], None, produced_at)
            .next()
            .unwrap();
        let invalid = native_pcm_chunks(&read_buf[..17], Some(f32::NAN), produced_at)
            .next()
            .unwrap();
        read_buf.fill(0);

        let check = |chunk, frames, sample: i16, rms| {
            let Input::Pcm {
                bytes,
                rms: measured_rms,
                produced_at: at,
            } = chunk
            else {
                panic!("expected PCM");
            };
            assert_eq!(at, produced_at);
            assert_eq!(measured_rms, Some(rms));
            assert_eq!(bytes.len(), frames * 2);
            assert!(
                bytes
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .all(|pair| *pair == sample.to_le_bytes())
            );
        };
        check(complete, 17, 8192, 0.5);
        check(legacy, 17, 8192, 0.25);
        check(invalid, 17, 8192, 0.25);
        assert_eq!(chunks.len(), 3);
        for (chunk, (frames, sample, rms)) in chunks.into_iter().zip([
            (crate::BLOCK_FRAMES, 8192, 0.25),
            (crate::BLOCK_FRAMES, -4096, 0.125),
            (1, -4096, 0.125),
        ]) {
            check(chunk, frames, sample, rms);
        }
    }

    #[test]
    fn dsp_noise_gate_defaults_serde_and_validation() {
        let default = Dsp::default();
        assert!(!default.noise_gate_enabled);
        assert_eq!(default.noise_gate_threshold_db, -38.0);
        default.validate().unwrap();

        let legacy: Dsp = serde_json::from_value(json!({
            "automatic_gain": false,
            "gain": 2.0,
            "highpass_enabled": true,
            "highpass_hz": 120.0,
            "soft_limiter": true
        }))
        .unwrap();
        assert!(!legacy.noise_gate_enabled);
        assert_eq!(legacy.noise_gate_threshold_db, -38.0);
        legacy.validate().unwrap();

        for valid in [-65.0, -38.0, -15.0] {
            let dsp = Dsp {
                noise_gate_enabled: true,
                noise_gate_threshold_db: valid,
                ..Dsp::default()
            };
            dsp.validate().unwrap();
        }
        for invalid in [-65.1, -14.9, f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            let dsp = Dsp {
                noise_gate_enabled: true,
                noise_gate_threshold_db: invalid,
                ..Dsp::default()
            };
            assert!(dsp.validate().is_err(), "expected {invalid} to fail");
        }
    }
}
