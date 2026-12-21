// SPDX-License-Identifier: GPL-3.0-only
use crate::{
    audio::{self, NativeAudio, SessionWake, Source},
    protocol::{self, RealtimeConfig, Transcript},
    recording::{
        ArchiveOptions, ArchiveProgress, ArchiveWriter, CommittedSegment, Recording,
        RecordingRecovery, RecordingStore,
    },
};
use anyhow::{Context, Result, bail, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use bytes::Bytes;
use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use std::{
    borrow::Cow,
    collections::BTreeMap,
    ops::Range,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::{
    sync::{OwnedSemaphorePermit, Semaphore, broadcast, mpsc, watch},
    task::JoinHandle,
    time::{Instant, timeout, timeout_at},
};
use tokio_tungstenite::tungstenite::Message;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

pub const SPEECH_RMS_THRESHOLD: f64 = 0.008;
pub const ARCHIVE_RECOVERY_FAILURE: &str = "Segmented ASR failed";

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const SEND_TIMEOUT: Duration = Duration::from_secs(10);
pub const FINISH_OPERATION_BUDGET: Duration = Duration::from_secs(120);
const SOURCE_START_TIMEOUT: Duration = Duration::from_secs(3);
const STOP_DRAIN_BUDGET: Duration = Duration::from_millis(500);
const EXTERNAL_QUEUE_SEND_BUDGET: Duration = Duration::from_millis(500);
const EXTERNAL_FINISH_BUDGET: Duration = Duration::from_secs(1);
const ASR_CANCELLATION_GRACE: Duration = Duration::from_millis(500);
// At 16 kHz, mono PCM16: at most 6.4 seconds, with a separate
// message cap for small blocks. Permits follow PCM through the runner.
const NETWORK_PCM_DURATION_MS: usize = 6_400;
const NETWORK_PCM_BYTES: usize = crate::SAMPLE_RATE as usize * 2 * NETWORK_PCM_DURATION_MS / 1_000;
const ARCHIVE_STALL_NOTICE: Duration = Duration::from_secs(5);

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    #[default]
    Idle,
    Starting,
    Recording,
    Finishing,
    Committing,
    Completed,
    Cancelled,
    Failed,
}
impl Phase {
    pub fn terminal(&self) -> bool {
        matches!(
            self,
            Self::Completed | Self::Cancelled | Self::Failed | Self::Idle
        )
    }
}

#[derive(Clone, Default, Debug, Serialize, Deserialize)]
pub struct StartupTiming {
    pub source_ready_ms: Option<f64>,
    pub first_pcm_ms: Option<f64>,
    pub asr_ready_ms: Option<f64>,
}

#[derive(Clone, Default, Debug, Serialize, Deserialize)]
pub struct Status {
    pub generation: u64,
    pub phase: Phase,
    pub recording_id: Option<Uuid>,
    /// In-process sealed/terminal handoff; omitted from RPC status frames.
    #[serde(skip)]
    pub recording: Option<Arc<Recording>>,
    /// Compatibility count: archived during capture, sealed at terminal handoff.
    pub pcm_bytes: u64,
    #[serde(default)]
    pub observed_pcm_bytes: u64,
    #[serde(default)]
    pub archived_pcm_bytes: u64,
    #[serde(default)]
    pub sealed_pcm_bytes: u64,
    pub input_queue_high_watermark: usize,
    pub asr_queue_high_watermark: usize,
    pub asr_ready: bool,
    #[serde(default)]
    pub startup_timing_ms: StartupTiming,
    pub native_busy: bool,
    pub native_quarantined: bool,
    #[serde(default)]
    pub audio_discontinuity: bool,
    pub transcript: String,
    pub partial_text: String,
    pub raw_transcript: String,
    pub audio_rms: f64,
    #[serde(skip)]
    pub last_speech_at: Option<std::time::Instant>,
    pub usage: serde_json::Value,
    pub error: Option<String>,
    /// Capture or sealing failed, making the audio unsuitable for automatic fallback.
    pub archive_error: Option<String>,
}

#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct StartRequest {
    #[serde(default)]
    pub source: Source,
    #[serde(default)]
    pub asr: Option<RealtimeConfig>,
}

pub(crate) enum Input {
    Ready,
    Pcm {
        bytes: Bytes,
        rms: Option<f64>,
        produced_at: Instant,
    },
    Discontinuity,
    Finish,
    Fault(String),
}
pub const MAX_SCREEN_JPEG_BYTES: usize = 190 * 1024;

#[derive(Clone, Debug)]
pub struct ScreenImage(ScreenImageData);

#[derive(Clone, Debug)]
enum ScreenImageData {
    Jpeg(Bytes),
    Base64(Arc<str>),
}

impl ScreenImage {
    pub fn from_jpeg(jpeg: Bytes) -> Result<Self> {
        ensure!(
            jpeg.len() <= MAX_SCREEN_JPEG_BYTES && jpeg.starts_with(&[0xff, 0xd8, 0xff]),
            "screen frame must be a JPEG no larger than 190 KiB"
        );
        Ok(Self(ScreenImageData::Jpeg(jpeg)))
    }

    pub fn from_base64(encoded: &str) -> Result<Self> {
        let bytes = encoded.as_bytes();
        ensure!(
            bytes.starts_with(b"/9j/"),
            "screen frame must have a JPEG header"
        );
        ensure!(
            bytes.len().is_multiple_of(4),
            "invalid screen frame Base64 length"
        );
        let padding = if bytes.ends_with(b"==") {
            2
        } else {
            usize::from(bytes.ends_with(b"="))
        };
        let decoded_len = bytes.len() / 4 * 3 - padding;
        ensure!(
            decoded_len <= MAX_SCREEN_JPEG_BYTES,
            "screen frame exceeds 190 KiB"
        );
        Ok(Self(ScreenImageData::Base64(Arc::from(encoded))))
    }

    pub fn base64(&self) -> Cow<'_, str> {
        match &self.0 {
            ScreenImageData::Base64(encoded) => Cow::Borrowed(encoded),
            ScreenImageData::Jpeg(jpeg) => Cow::Owned(STANDARD.encode(jpeg)),
        }
    }
}

impl TryFrom<Bytes> for ScreenImage {
    type Error = anyhow::Error;

    fn try_from(jpeg: Bytes) -> Result<Self> {
        Self::from_jpeg(jpeg)
    }
}

pub enum NetworkInput {
    Pcm(Bytes),
    Image(ScreenImage),
    Context(serde_json::Value),
    Finish,
}

struct QueuedPcm {
    bytes: Bytes,
    _budget: OwnedSemaphorePermit,
}

impl AsRef<[u8]> for QueuedPcm {
    fn as_ref(&self) -> &[u8] {
        &self.bytes
    }
}

/// Bounded PCM FIFO; visual and context updates have separate mailboxes.
pub struct PcmSender {
    tx: mpsc::Sender<NetworkInput>,
    budget: Arc<Semaphore>,
}

impl PcmSender {
    pub fn channel() -> (Self, mpsc::Receiver<NetworkInput>) {
        let (tx, rx) = mpsc::channel(crate::AUDIO_QUEUE_BLOCKS);
        (
            Self {
                tx,
                budget: Arc::new(Semaphore::new(NETWORK_PCM_BYTES)),
            },
            rx,
        )
    }

    pub fn try_send(&self, bytes: Bytes) -> Result<()> {
        let budget = self
            .budget
            .clone()
            .try_acquire_many_owned(bytes.len().try_into()?)
            .context("ASR queue full; recording stopped with recoverable audio")?;
        self.tx
            .try_send(NetworkInput::Pcm(Bytes::from_owner(QueuedPcm {
                bytes,
                _budget: budget,
            })))
            .map_err(|error| match error {
                mpsc::error::TrySendError::Full(_) => {
                    anyhow::anyhow!("ASR queue full; recording stopped with recoverable audio")
                }
                mpsc::error::TrySendError::Closed(_) => anyhow::anyhow!("ASR channel closed"),
            })
    }

    async fn send(&self, bytes: Bytes) -> Result<()> {
        let budget = self
            .budget
            .clone()
            .acquire_many_owned(bytes.len().try_into()?)
            .await?;
        self.tx
            .send(NetworkInput::Pcm(Bytes::from_owner(QueuedPcm {
                bytes,
                _budget: budget,
            })))
            .await
            .context("ASR closed; recording stopped with recoverable audio")
    }

    pub fn is_closed(&self) -> bool {
        self.tx.is_closed()
    }

    pub fn try_finish(&self) -> Result<()> {
        self.tx
            .try_send(NetworkInput::Finish)
            .context("ASR finish queue full or closed")
    }
}

/// Independent latest-wins input slots for realtime transports.
#[derive(Clone)]
pub struct NetworkUpdateSender {
    image: watch::Sender<Option<ScreenImage>>,
    context: watch::Sender<Option<Arc<serde_json::Value>>>,
}

#[derive(Clone)]
pub struct NetworkUpdates {
    image: watch::Receiver<Option<ScreenImage>>,
    context: watch::Receiver<Option<Arc<serde_json::Value>>>,
}

impl NetworkUpdateSender {
    pub fn channel() -> (Self, NetworkUpdates) {
        let (image, image_rx) = watch::channel(None);
        let (context, context_rx) = watch::channel(None);
        (
            Self { image, context },
            NetworkUpdates {
                image: image_rx,
                context: context_rx,
            },
        )
    }

    pub fn image(&self, image: ScreenImage) {
        self.image.send_replace(Some(image));
    }

    pub fn clear_image(&self) {
        self.image.send_replace(None);
    }

    pub fn context(&self, context: Arc<serde_json::Value>) {
        self.context.send_replace(Some(context));
    }
}

impl NetworkUpdates {
    pub fn take_image(&mut self) -> Option<ScreenImage> {
        let latest = self.image.borrow_and_update();
        if latest.has_changed() {
            latest.clone()
        } else {
            None
        }
    }

    pub fn take_context(&mut self) -> Option<Arc<serde_json::Value>> {
        let latest = self.context.borrow_and_update();
        if latest.has_changed() {
            latest.clone()
        } else {
            None
        }
    }

    pub async fn changed(&self) {
        let mut image = self.image.clone();
        let mut context = self.context.clone();
        tokio::select! {
            _ = async { if image.changed().await.is_err() { std::future::pending::<()>().await; } } => {},
            _ = async { if context.changed().await.is_err() { std::future::pending::<()>().await; } } => {},
        }
    }
}

/// The sealed archive remains available until the runner returns.
#[derive(Clone)]
pub struct NetworkFinish {
    pub path: std::path::PathBuf,
    pub deadline: Instant,
}

/// An application transport plugs into the same bounded capture/archive owner.
/// The core does not depend on provider SDKs or application configuration.
pub type ExternalAsrRunner = Box<
    dyn FnOnce(
            mpsc::Receiver<NetworkInput>,
            CancellationToken,
            NetworkReporter,
        ) -> futures_util::future::BoxFuture<'static, Result<String>>
        + Send,
>;

pub struct ExternalAsr {
    pub model: String,
    pub audio_limit_bytes: Option<u64>,
    pub run: ExternalAsrRunner,
}

#[derive(Clone)]
pub struct NetworkReporter {
    started_at: Instant,
    ready: Arc<AtomicBool>,
    active_epoch: Arc<AtomicUsize>,
    epoch: usize,
    state: watch::Sender<Status>,
    finish_budget: Arc<Mutex<Duration>>,
    finish: watch::Receiver<Option<NetworkFinish>>,
    owns_archive_recovery: Arc<AtomicBool>,
    committed_segments: Arc<Mutex<BTreeMap<u64, CommittedSegment>>>,
    updates: NetworkUpdates,
    partial: watch::Sender<Arc<str>>,
}

impl NetworkReporter {
    /// Transports with their own response deadlines can allow longer normal
    /// completion. Cancellation and archive sealing have independent budgets.
    pub fn set_finish_budget(&self, budget: Duration) {
        *self.finish_budget.lock().unwrap() = budget.min(FINISH_OPERATION_BUDGET);
    }

    pub fn ready(&self) {
        if self.ready.swap(true, Ordering::AcqRel) {
            return;
        }
        let mut first_ready = None;
        self.state.send_modify(|s| {
            s.asr_ready = true;
            if s.startup_timing_ms.asr_ready_ms.is_none() {
                let elapsed = self.started_at.elapsed();
                s.startup_timing_ms.asr_ready_ms = Some(elapsed.as_secs_f64() * 1000.0);
                first_ready = Some(elapsed);
            }
        });
        if let Some(elapsed) = first_ready {
            crate::diagnostics::record(crate::diagnostics::Stage::AsrReady, elapsed);
        }
    }
    pub fn segment(&self, epoch: usize) -> Self {
        self.active_epoch.store(epoch, Ordering::Release);
        Self {
            started_at: self.started_at,
            ready: self.ready.clone(),
            active_epoch: self.active_epoch.clone(),
            epoch,
            state: self.state.clone(),
            finish_budget: self.finish_budget.clone(),
            finish: self.finish.clone(),
            owns_archive_recovery: self.owns_archive_recovery.clone(),
            committed_segments: self.committed_segments.clone(),
            updates: self.updates.clone(),
            partial: self.partial.clone(),
        }
    }
    pub fn updates(&self) -> NetworkUpdates {
        self.updates.clone()
    }

    /// The transport can recover exact ranges from the sealed archive. A
    /// timeout or queue fault must not start a second whole-archive recovery.
    pub fn own_archive_recovery(&self) {
        self.owns_archive_recovery.store(true, Ordering::Release);
    }

    pub fn commit_segment(&self, pcm: Range<u64>, text: &str) {
        if !pcm.is_empty() && !text.trim().is_empty() {
            self.committed_segments.lock().unwrap().insert(
                pcm.start,
                CommittedSegment {
                    pcm,
                    text: text.to_owned(),
                },
            );
        }
    }

    pub fn try_finish(&self) -> Option<NetworkFinish> {
        self.finish.borrow().clone()
    }

    pub async fn wait_finish(&self) -> Option<NetworkFinish> {
        let mut rx = self.finish.clone();
        if let Some(value) = rx.borrow().clone() {
            return Some(value);
        }
        rx.wait_for(Option::is_some)
            .await
            .ok()
            .and_then(|guard| guard.clone())
    }

    fn publishes_text(&self) -> bool {
        self.active_epoch.load(Ordering::Acquire) == self.epoch
    }
    pub fn partial(&self, text: &str) {
        if self.publishes_text() && text.len() <= 256 * 1024 {
            self.state.send_if_modified(|s| {
                if !self.publishes_text() || s.partial_text == text {
                    return false;
                }
                s.partial_text = text.into();
                self.partial.send_replace(Arc::from(text));
                true
            });
        }
    }
    pub fn transcript(&self, text: &str) {
        if self.publishes_text() && text.len() <= 256 * 1024 {
            self.state.send_if_modified(|s| {
                if !self.publishes_text() || s.raw_transcript == text {
                    return false;
                }
                s.raw_transcript = text.into();
                true
            });
        }
    }
    pub fn usage(&self, usage: serde_json::Value) {
        self.usage_ref(&usage);
    }

    pub fn usage_ref(&self, usage: &serde_json::Value) {
        if self.publishes_text() {
            self.state.send_if_modified(|s| {
                if !self.publishes_text() || &s.usage == usage {
                    return false;
                }
                s.usage.clone_from(usage);
                true
            });
        }
    }
}

pub struct CaptureUpdates {
    status: watch::Receiver<Status>,
    partial: watch::Receiver<Arc<str>>,
}

impl CaptureUpdates {
    pub fn snapshot(&mut self) -> (Status, Option<Arc<str>>) {
        let status = self.status.borrow_and_update();
        let partial = self
            .partial
            .has_changed()
            .unwrap_or(false)
            .then(|| self.partial.borrow_and_update().clone());
        let progress = if status.phase.terminal() {
            status.clone()
        } else {
            Status {
                generation: status.generation,
                phase: status.phase.clone(),
                pcm_bytes: status.pcm_bytes,
                audio_rms: status.audio_rms,
                last_speech_at: status.last_speech_at,
                archive_error: status.archive_error.clone(),
                ..Status::default()
            }
        };
        (progress, partial)
    }

    pub async fn changed(&mut self) -> Result<()> {
        self.status.changed().await.context("capture closed")
    }
}

struct Active {
    generation: u64,
    source: Source,
    input: mpsc::Sender<Input>,
    updates: NetworkUpdateSender,
    partial: watch::Receiver<Arc<str>>,
    cancel: CancellationToken,
    stop: CancellationToken,
    stop_admitted_at: Arc<OnceLock<Instant>>,
    operation_deadline: Arc<OnceLock<Instant>>,
    recording_recovery: Arc<OnceLock<Arc<RecordingRecovery>>>,
    wake: SessionWake,
    // The acceptance barrier makes "cancel accepted" mutually exclusive with
    // publishing a successful terminal commit.
    committing: Arc<Mutex<bool>>,
    input_high_watermark: Arc<AtomicUsize>,
    asr_ready: Arc<AtomicBool>,
    state: watch::Receiver<Status>,
    task: JoinHandle<Result<()>>,
    finishing: bool,
}

#[derive(Clone, Debug)]
pub struct CommitOutcome {
    pub generation: u64,
    pub recording_id: Uuid,
    pub error: Option<String>,
}

type DurableTask = JoinHandle<Option<String>>;
type DurableTasks = Arc<Mutex<Vec<DurableTask>>>;

pub struct Host {
    store: RecordingStore,
    archive_options: ArchiveOptions,
    native: Option<NativeAudio>,
    api_key: Option<Arc<str>>,
    next_generation: u64,
    active: Option<Active>,
    durable: DurableTasks,
    commit_failures: broadcast::Sender<CommitOutcome>,
    durable_errors: Vec<String>,
    draining_commit: Option<DurableTask>,
}

impl Drop for Host {
    fn drop(&mut self) {
        if let Some(active) = &self.active {
            // Async owners should still call shutdown() to wait for persistence.
            // A dropped owner must not leave a stream/capture running forever.
            if let Ok(committing) = active.committing.lock()
                && !*committing
            {
                active.cancel.cancel();
            }
            active.stop.cancel();
            active.wake.signal();
        }
    }
}

impl Host {
    pub fn new(
        store: RecordingStore,
        native: Option<NativeAudio>,
        api_key: Option<String>,
    ) -> Self {
        Self {
            store,
            archive_options: ArchiveOptions::default(),
            native,
            api_key: api_key.map(Arc::from),
            next_generation: 0,
            active: None,
            durable: Arc::default(),
            commit_failures: broadcast::channel(64).0,
            durable_errors: Vec::new(),
            draining_commit: None,
        }
    }

    pub fn store(&self) -> &RecordingStore {
        &self.store
    }
    pub fn subscribe_commits(&self) -> broadcast::Receiver<CommitOutcome> {
        self.commit_failures.subscribe()
    }

    #[doc(hidden)]
    pub fn stall_first_archive_write_for_test(
        &mut self,
        byte_budget: u32,
        release: CancellationToken,
    ) {
        self.archive_options = ArchiveOptions {
            byte_budget,
            before_first_write: Some(Box::pin(release.cancelled_owned())),
            ..ArchiveOptions::default()
        };
    }

    #[doc(hidden)]
    pub fn delay_archive_writes_for_test(&mut self, first: Duration, subsequent: Duration) {
        self.archive_options = ArchiveOptions {
            before_first_write: Some(Box::pin(async move { tokio::time::sleep(first).await })),
            subsequent_write_delay: subsequent,
            ..ArchiveOptions::default()
        };
    }

    async fn drain_commits(&mut self, all: bool) {
        loop {
            if self.draining_commit.is_none() {
                let mut tasks = self.durable.lock().unwrap();
                self.draining_commit = tasks
                    .iter()
                    .position(|task| all || task.is_finished())
                    .map(|index| tasks.swap_remove(index));
            }
            let Some(task) = &mut self.draining_commit else {
                break;
            };
            if !all && !task.is_finished() {
                break;
            }
            match task.await {
                Ok(Some(error)) => self.durable_errors.push(error),
                Err(error) => self
                    .durable_errors
                    .push(format!("recording commit worker failed: {error}")),
                Ok(None) => {}
            }
            self.draining_commit = None;
        }
    }

    pub fn native_loaded(&self) -> bool {
        self.native.is_some()
    }

    pub fn status(&self) -> Status {
        let mut status = self
            .active
            .as_ref()
            .map(|a| a.state.borrow().clone())
            .unwrap_or_default();
        if let Some(active) = &self.active {
            status.input_queue_high_watermark = active.input_high_watermark.load(Ordering::Relaxed);
            status.asr_ready = active.asr_ready.load(Ordering::Acquire);
        }
        status.native_busy = self.native.as_ref().is_some_and(NativeAudio::busy);
        status.native_quarantined = self.native.as_ref().is_some_and(NativeAudio::quarantined);
        status
    }

    pub async fn start(&mut self, request: StartRequest) -> Result<Status> {
        self.start_with_acceptance(request, None, || {}).await
    }

    pub async fn start_external(&mut self, source: Source, asr: ExternalAsr) -> Result<Status> {
        ensure!(
            !asr.model.is_empty() && asr.model.len() <= 256,
            "invalid ASR model"
        );
        self.start_with_acceptance(StartRequest { source, asr: None }, Some(asr), || {})
            .await
    }

    pub fn subscribe(&self) -> Option<watch::Receiver<Status>> {
        self.active.as_ref().map(|active| active.state.clone())
    }

    /// Subscribe to capture progress without copying transcript strings on
    /// level-only ticks. The text slot changes only on a new partial result.
    pub fn subscribe_capture(&self) -> Option<CaptureUpdates> {
        self.active.as_ref().map(|active| CaptureUpdates {
            status: active.state.clone(),
            partial: active.partial.clone(),
        })
    }

    pub fn operation_deadline(&self, generation: u64) -> Option<Instant> {
        self.active
            .as_ref()
            .filter(|active| active.generation == generation)?
            .operation_deadline
            .get()
            .copied()
    }

    pub fn recording_recovery(&self, generation: u64) -> Option<Arc<RecordingRecovery>> {
        self.active
            .as_ref()
            .filter(|active| active.generation == generation)?
            .recording_recovery
            .get()
            .cloned()
    }

    /// Report admission after validation and reservation, before PCM can arrive.
    pub async fn start_with_acceptance(
        &mut self,
        request: StartRequest,
        external: Option<ExternalAsr>,
        on_accepted: impl FnOnce(),
    ) -> Result<Status> {
        self.start_with_acceptance_preroll(request, external, false, on_accepted)
            .await
    }

    /// Like `start_with_acceptance`, optionally splicing the standby pre-roll prefix.
    pub async fn start_with_acceptance_preroll(
        &mut self,
        request: StartRequest,
        external: Option<ExternalAsr>,
        include_preroll: bool,
        on_accepted: impl FnOnce(),
    ) -> Result<Status> {
        let started_at = Instant::now();
        if let Some(active) = &self.active {
            ensure!(
                active.state.borrow().phase.terminal(),
                "a session is already active"
            );
        }
        if let Some(asr) = &request.asr {
            asr.validate()?;
        }
        if let Some(dsp) = request.source.native_dsp() {
            dsp.validate()?;
            let native = self
                .native
                .as_ref()
                .context("native input requires --native-library")?;
            ensure!(
                !native.quarantined(),
                "native cleanup failed; restart host before capturing again"
            );
            ensure!(!native.busy(), "native cleanup is still in flight");
        }
        if let Some(active) = self.active.take()
            && let Err(error) = active
                .task
                .await
                .context("previous session worker failed")?
        {
            self.durable_errors.push(error.to_string());
        }
        self.drain_commits(false).await;
        self.next_generation = self
            .next_generation
            .checked_add(1)
            .context("session generation overflow")?;
        let generation = self.next_generation;
        let model = request
            .asr
            .as_ref()
            .map(|a| a.model.as_str())
            .or_else(|| external.as_ref().map(|a| a.model.as_str()))
            .unwrap_or("local-recording");
        let writer = self.store.reserve(generation, model)?;
        let initial = Status {
            generation,
            phase: Phase::Starting,
            recording_id: Some(writer.id()),
            ..Default::default()
        };
        let (state_tx, state_rx) = watch::channel(initial);
        let archive_state = state_tx.clone();
        let archive = ArchiveWriter::spawn(
            writer,
            std::mem::take(&mut self.archive_options),
            move |progress| {
                archive_state.send_modify(|s| match progress {
                    ArchiveProgress::Appended(pcm_bytes) => {
                        s.archived_pcm_bytes = pcm_bytes;
                        s.pcm_bytes = pcm_bytes;
                    }
                    ArchiveProgress::Sealed(pcm_bytes) => s.sealed_pcm_bytes = pcm_bytes,
                });
            },
        );
        let (input_tx, input_rx) = mpsc::channel(crate::AUDIO_QUEUE_BLOCKS);
        let (updates, network_updates) = NetworkUpdateSender::channel();
        let (partial_tx, partial_rx) = watch::channel(Arc::from(""));
        let cancel = CancellationToken::new();
        let stop = CancellationToken::new();
        let stop_admitted_at = Arc::new(OnceLock::new());
        let operation_deadline = Arc::new(OnceLock::new());
        let recording_recovery = Arc::new(OnceLock::new());
        let wake = SessionWake::default();
        let committing = Arc::new(Mutex::new(false));
        let asr_ready = Arc::new(AtomicBool::new(false));
        let input_high_watermark = Arc::new(AtomicUsize::new(0));
        let context = Session {
            started_at,
            last_pcm: None,
            observed_pcm_bytes: 0,
            source: request.source.clone(),
            include_preroll,
            asr: request.asr,
            external,
            api_key: self.api_key.clone(),
            native: self.native.clone(),
            input_tx: input_tx.clone(),
            input_rx,
            updates: network_updates,
            partial: partial_tx,
            cancel: cancel.clone(),
            stop: stop.clone(),
            stop_admitted_at: stop_admitted_at.clone(),
            operation_deadline: operation_deadline.clone(),
            recording_recovery: recording_recovery.clone(),
            wake: wake.clone(),
            committing: committing.clone(),
            asr_ready: asr_ready.clone(),
            input_high_watermark: input_high_watermark.clone(),
            state: state_tx,
            archive,
            store: self.store.clone(),
            durable: self.durable.clone(),
            commit_failures: self.commit_failures.clone(),
        };
        on_accepted();
        let task = tokio::spawn(context.run());
        self.active = Some(Active {
            generation,
            source: request.source,
            input: input_tx,
            updates,
            partial: partial_rx,
            cancel,
            stop,
            stop_admitted_at,
            operation_deadline,
            recording_recovery,
            wake,
            committing,
            input_high_watermark,
            asr_ready,
            state: state_rx,
            task,
            finishing: false,
        });
        Ok(self.status())
    }

    fn active_for(&mut self, generation: u64) -> Result<&mut Active> {
        let active = self.active.as_mut().context("no active session")?;
        ensure!(generation == active.generation, "stale session generation");
        ensure!(
            !active.task.is_finished() && !active.state.borrow().phase.terminal(),
            "session has already ended"
        );
        ensure!(
            !active.cancel.is_cancelled(),
            "session is cancelling or closing"
        );
        Ok(active)
    }

    pub fn append(&mut self, generation: u64, pcm: Bytes) -> Result<()> {
        self.append_with_rms(generation, pcm, None)
    }

    pub fn append_with_rms(&mut self, generation: u64, pcm: Bytes, rms: Option<f64>) -> Result<()> {
        let produced_at = Instant::now();
        ensure!(
            !pcm.is_empty() && pcm.len() <= crate::BLOCK_BYTES && pcm.len().is_multiple_of(2),
            "PCM block must contain 1–640 complete mono PCM16 frames"
        );
        let active = self.active_for(generation)?;
        ensure!(
            matches!(active.source, Source::Stream),
            "append is only available for stream input"
        );
        ensure!(!active.finishing, "session input is already finished");
        active
            .input
            .try_send(Input::Pcm {
                bytes: pcm,
                rms,
                produced_at,
            })
            .map_err(|error| match error {
                mpsc::error::TrySendError::Full(_) => anyhow::anyhow!(
                    "input queue full; block was not accepted; retry with backpressure"
                ),
                mpsc::error::TrySendError::Closed(_) => anyhow::anyhow!("session input is closed"),
            })?;
        active.input_high_watermark.fetch_max(
            crate::AUDIO_QUEUE_BLOCKS - active.input.capacity(),
            Ordering::Relaxed,
        );
        Ok(())
    }

    pub fn append_discontinuity(&mut self, generation: u64) -> Result<()> {
        let active = self.active_for(generation)?;
        ensure!(
            matches!(active.source, Source::Stream),
            "discontinuity injection is only available for stream input"
        );
        if active.finishing {
            return Ok(());
        }
        let _ = active.input.try_send(Input::Discontinuity);
        Ok(())
    }

    pub fn append_image(
        &mut self,
        generation: u64,
        jpeg: impl TryInto<ScreenImage, Error: Into<anyhow::Error>>,
    ) -> Result<()> {
        let jpeg = jpeg.try_into().map_err(Into::into)?;
        let active = self.active_for(generation)?;
        ensure!(!active.finishing, "session input is already finished");
        active.updates.image(jpeg);
        Ok(())
    }

    pub fn update_context(&mut self, generation: u64, context: serde_json::Value) -> Result<()> {
        let active = self.active_for(generation)?;
        let revoking = context["excluded"] == true || context["disable_screen"] == true;
        if revoking {
            active.updates.clear_image();
        }
        if active.finishing && !revoking {
            return Ok(());
        }
        active.updates.context(Arc::new(context));
        Ok(())
    }

    pub fn finish(&mut self, generation: u64) -> Result<()> {
        self.finish_until(generation, Instant::now() + FINISH_OPERATION_BUDGET)
    }

    pub fn finish_until(&mut self, generation: u64, deadline: Instant) -> Result<()> {
        let stop_admitted_at = Instant::now();
        let active = self.active_for(generation)?;
        if active.finishing || active.state.borrow().phase == Phase::Finishing {
            return Ok(());
        }
        let stream_finish = matches!(active.source, Source::Stream)
            .then(|| active.input.try_reserve())
            .transpose()
            .context("input queue full or closed; finish was not accepted")?;
        active
            .stop_admitted_at
            .set(stop_admitted_at)
            .expect("first accepted stop");
        let _ = active
            .operation_deadline
            .set(deadline.min(stop_admitted_at + FINISH_OPERATION_BUDGET));
        crate::diagnostics::record(crate::diagnostics::Stage::StopAdmitted, Duration::ZERO);
        active.wake.record_stop_admitted(stop_admitted_at);
        active.stop.cancel();
        active.wake.signal();
        if let Some(slot) = stream_finish {
            slot.send(Input::Finish);
        }
        active.finishing = true;
        Ok(())
    }

    pub fn cancel(&mut self, generation: u64) -> Result<()> {
        let active = self.active.as_mut().context("no active session")?;
        ensure!(generation == active.generation, "stale session generation");
        if active.state.borrow().phase == Phase::Cancelled {
            return Ok(());
        }
        let committing = active
            .committing
            .lock()
            .map_err(|_| anyhow::anyhow!("commit barrier poisoned"))?;
        ensure!(
            !*committing && !active.task.is_finished(),
            "session has entered terminal commit; cancellation was not accepted"
        );
        active.cancel.cancel();
        active.stop.cancel();
        active.wake.signal();
        Ok(())
    }

    pub async fn flush_commits(&mut self) -> Result<()> {
        self.drain_commits(true).await;
        ensure!(
            self.durable_errors.is_empty(),
            "{}",
            self.durable_errors.join("; ")
        );
        Ok(())
    }

    pub async fn shutdown(&mut self) -> Result<()> {
        self.shutdown_with_progress_interval(ARCHIVE_STALL_NOTICE)
            .await
    }

    async fn shutdown_with_progress_interval(&mut self, progress_interval: Duration) -> Result<()> {
        let session = self.stop_session(progress_interval).await;
        let commits = self.flush_commits().await;
        match (session, commits) {
            (Err(session), Err(commit)) => bail!("{session}; {commit}"),
            (session, commits) => session.and(commits),
        }
    }

    async fn stop_session(&mut self, progress_interval: Duration) -> Result<()> {
        let Some(active) = self.active.as_mut() else {
            return Ok(());
        };
        {
            let committing = active
                .committing
                .lock()
                .map_err(|_| anyhow::anyhow!("commit barrier poisoned"))?;
            if !*committing {
                active.cancel.cancel();
            }
        }
        active.stop.cancel();
        active.wake.signal();
        let started = Instant::now();
        let result = loop {
            if let Ok(result) = timeout(progress_interval, &mut active.task).await {
                break result;
            }
            eprintln!(
                "Vocal More shutdown is still waiting for recording cleanup after {:.1}s",
                started.elapsed().as_secs_f64()
            );
        };
        self.active = None;
        if let Err(error) = result.context("session worker failed during shutdown")? {
            self.durable_errors.push(error.to_string());
        }
        Ok(())
    }
}

enum CaptureCompletion {
    Finished,
    RunnerFailed(anyhow::Error),
    ForwardingFailed(anyhow::Error),
}

struct Session {
    started_at: Instant,
    last_pcm: Option<Duration>,
    observed_pcm_bytes: u64,
    source: Source,
    include_preroll: bool,
    asr: Option<RealtimeConfig>,
    external: Option<ExternalAsr>,
    api_key: Option<Arc<str>>,
    native: Option<NativeAudio>,
    input_tx: mpsc::Sender<Input>,
    input_rx: mpsc::Receiver<Input>,
    updates: NetworkUpdates,
    partial: watch::Sender<Arc<str>>,
    cancel: CancellationToken,
    stop: CancellationToken,
    stop_admitted_at: Arc<OnceLock<Instant>>,
    operation_deadline: Arc<OnceLock<Instant>>,
    recording_recovery: Arc<OnceLock<Arc<RecordingRecovery>>>,
    wake: SessionWake,
    committing: Arc<Mutex<bool>>,
    asr_ready: Arc<AtomicBool>,
    input_high_watermark: Arc<AtomicUsize>,
    state: watch::Sender<Status>,
    archive: ArchiveWriter,
    store: RecordingStore,
    durable: DurableTasks,
    commit_failures: broadcast::Sender<CommitOutcome>,
}

impl Session {
    async fn run(mut self) -> Result<()> {
        let source_cancel = self.cancel.child_token();
        let network_cancel = self.cancel.child_token();
        let (network_tx, network_rx) = PcmSender::channel();
        let (finish_tx, finish_rx) = watch::channel(None);
        let owns_archive_recovery = Arc::new(AtomicBool::new(false));
        let committed_segments = Arc::new(Mutex::new(BTreeMap::new()));
        let recover_network_failure = self.external.is_some();
        let finish_budget = Arc::new(Mutex::new(if recover_network_failure {
            EXTERNAL_FINISH_BUDGET
        } else {
            FINISH_OPERATION_BUDGET
        }));
        let cloud_audio_limit = self
            .external
            .as_ref()
            .and_then(|a| a.audio_limit_bytes)
            .or_else(|| {
                self.asr
                    .as_ref()
                    .and_then(RealtimeConfig::cloud_audio_limit_bytes)
            });
        let reporter = NetworkReporter {
            started_at: self.started_at,
            ready: self.asr_ready.clone(),
            active_epoch: Arc::new(AtomicUsize::new(0)),
            epoch: 0,
            state: self.state.clone(),
            finish_budget: finish_budget.clone(),
            finish: finish_rx,
            owns_archive_recovery: owns_archive_recovery.clone(),
            committed_segments: committed_segments.clone(),
            updates: self.updates.clone(),
            partial: self.partial.clone(),
        };
        let mut network = if let Some(external) = self.external.take() {
            let cancel = network_cancel.clone();
            Some(tokio::spawn(async move {
                (external.run)(network_rx, cancel, reporter).await
            }))
        } else {
            self.asr.clone().map(|config| {
                tokio::spawn(run_network(
                    config,
                    self.api_key.clone(),
                    network_rx,
                    network_cancel.clone(),
                    reporter,
                ))
            })
        };
        // Queue admission is synchronous; connection readiness is not capture
        // admission. Start both now and retain the beginning in the bounded
        // sender queue/archive while the provider performs its handshake.
        let admission = audio::spawn(
            self.source.clone(),
            self.include_preroll,
            self.input_tx.clone(),
            self.stop.clone(),
            source_cancel.clone(),
            self.native.clone(),
            self.wake.clone(),
            self.started_at + SOURCE_START_TIMEOUT,
        );
        let mut source_terminal = false;
        let outcome = match admission {
            Ok(()) => {
                self.drive(
                    &network_tx,
                    &mut network,
                    &network_cancel,
                    cloud_audio_limit,
                    recover_network_failure,
                    &mut source_terminal,
                )
                .await
            }
            Err(error) => Err(error),
        };
        let finish_at = Instant::now();
        let operation_deadline = *self
            .operation_deadline
            .get_or_init(|| finish_at + FINISH_OPERATION_BUDGET);
        // Revoke recognition and wake capture immediately.
        source_cancel.cancel();
        self.stop.cancel();
        self.wake.signal();
        if outcome.is_err() {
            network_cancel.cancel();
        }
        self.state.send_modify(|s| s.phase = Phase::Finishing);
        let mut archive_error = self.finish_audio_input();
        if let Some(error) = &archive_error {
            self.state.send_modify(|s| {
                s.error = Some(error.clone());
                s.archive_error = Some(error.clone());
            });
        }
        self.close_archive();
        // Send NetworkInput::Finish immediately so ASR commits in parallel with
        // WAV sealing instead of waiting behind disk flush/rename.
        let mut finish_sent = false;
        if matches!(outcome, Ok(CaptureCompletion::Finished))
            && network.is_some()
            && archive_error.is_none()
        {
            let budget = *finish_budget.lock().unwrap();
            let deadline = operation_deadline.min(finish_at + budget);
            let send_budget = if recover_network_failure {
                EXTERNAL_QUEUE_SEND_BUDGET
            } else {
                SEND_TIMEOUT
            };
            if timeout_at(
                deadline.min(Instant::now() + send_budget),
                network_tx.tx.send(NetworkInput::Finish),
            )
            .await
            .is_ok_and(|res| res.is_ok())
            {
                finish_sent = true;
            }
        }
        let mut archive_failure = self.archive.subscribe_failure();
        let finish_notice_at = Instant::now() + ARCHIVE_STALL_NOTICE;
        let seal = {
            let join = self.archive.join();
            tokio::pin!(join);
            let mut notice = false;
            loop {
                tokio::select! {
                    result = &mut join => break result,
                    Ok(error) = archive_failure.wait_for(|error| error.is_some()), if archive_error.is_none() => {
                        archive_error = error.clone();
                        self.state.send_modify(|s| {
                            s.error.clone_from(&archive_error);
                            s.archive_error.clone_from(&archive_error);
                        });
                    }
                    _ = tokio::time::sleep_until(finish_notice_at), if !notice => {
                        self.state.send_modify(|s| {
                            s.error = Some(match &archive_error {
                                Some(error) => format!("{error}; still waiting for recording archive storage"),
                                None => "still waiting for recording archive storage".into(),
                            });
                        });
                        notice = true;
                    }
                }
            }
        };
        let archive_error = archive_error.or_else(|| self.archive.failure());
        let (outcome, from_runner) = match (outcome, network) {
            (Ok(CaptureCompletion::Finished), Some(task))
                if seal.is_ok() && archive_error.is_none() =>
            {
                let budget = *finish_budget.lock().unwrap();
                let deadline = operation_deadline.min(finish_at + budget);
                let record = seal
                    .as_ref()
                    .unwrap()
                    .sealed_record()
                    .expect("sealed archive");
                let _ = finish_tx.send(Some(NetworkFinish {
                    path: self.store.directory().join(record.filename),
                    deadline,
                }));
                let result = self
                    .complete_network(
                        &network_tx,
                        task,
                        &network_cancel,
                        finish_at,
                        deadline,
                        recover_network_failure,
                        finish_sent,
                    )
                    .await;
                (result, true)
            }
            (outcome, task) => {
                network_cancel.cancel();
                if let Some(task) = task {
                    Self::join_cancelled_network(task, recover_network_failure).await;
                }
                match outcome {
                    Ok(CaptureCompletion::Finished) => (Ok(String::new()), false),
                    Ok(CaptureCompletion::RunnerFailed(error)) => (Err(error), true),
                    Ok(CaptureCompletion::ForwardingFailed(error)) | Err(error) => {
                        (Err(error), false)
                    }
                }
            }
        };
        let cancelled = {
            let mut committing = self.committing.lock().expect("commit barrier");
            *committing = true;
            self.cancel.is_cancelled()
        };
        self.cancel.cancel();
        let mut writer = match seal {
            Ok(writer) => writer,
            Err(error) => {
                let message = match archive_error {
                    Some(archive) if archive != error.to_string() => {
                        format!("{archive}; {error:#}")
                    }
                    _ => format!("{error:#}"),
                };
                self.state.send_modify(|s| {
                    s.phase = Phase::Failed;
                    s.error = Some(message.clone());
                    s.archive_error = Some(message.clone());
                });
                bail!(message);
            }
        };
        writer.set_audio_discontinuity(self.state.borrow().audio_discontinuity);
        let mut record = writer.sealed_record().expect("sealed recording");
        let (phase, status, text, error) = if let Some(error) = &archive_error {
            (Phase::Failed, "failed", String::new(), Some(error.clone()))
        } else if cancelled {
            (Phase::Cancelled, "cancelled", String::new(), None)
        } else {
            match outcome {
                Ok(text) => (Phase::Completed, "completed", text, None),
                Err(error) => (
                    Phase::Failed,
                    "failed",
                    String::new(),
                    Some(
                        if from_runner
                            && record.pcm_bytes > 0
                            && owns_archive_recovery.load(Ordering::Acquire)
                        {
                            format!("{ARCHIVE_RECOVERY_FAILURE}: {error:#}")
                        } else {
                            error.to_string()
                        },
                    ),
                ),
            }
        };
        record.status = status.into();
        record.transcript.clone_from(&text);
        record.error.clone_from(&error);
        let id = record.id;
        let generation = record.generation;
        let pcm_bytes = record.pcm_bytes;
        let recovery = if phase == Phase::Failed
            && archive_error.is_none()
            && owns_archive_recovery.load(Ordering::Acquire)
        {
            let committed = std::mem::take(&mut *committed_segments.lock().unwrap())
                .into_values()
                .collect();
            let plan = RecordingRecovery {
                pcm_bytes,
                committed,
            };
            if !plan.committed.is_empty() && plan.validate().is_ok() {
                let plan = Arc::new(plan);
                let _ = self.recording_recovery.set(plan.clone());
                Some(plan)
            } else {
                None
            }
        } else {
            None
        };
        let receipt = self.store.begin_commit(id);
        let store = self.store;
        let failures = self.commit_failures;
        let commit_text = text.clone();
        let commit_error = error.clone();
        let task = tokio::spawn(async move {
            let _commit_span =
                crate::diagnostics::Span::new(crate::diagnostics::Stage::DurableCommit);
            let result = writer
                .finish_with_recovery(status, commit_text, commit_error, recovery.as_deref())
                .await;
            store.end_commit(id);
            drop(receipt);
            let error = result.err().map(|error| error.to_string());
            let _ = failures.send(CommitOutcome {
                generation,
                recording_id: id,
                error: error.clone(),
            });
            error.map(|error| format!("recording {id} commit failed: {error}"))
        });
        self.durable.lock().unwrap().push(task);
        self.state.send_modify(|s| {
            s.phase = phase;
            s.recording = Some(Arc::new(record));
            s.pcm_bytes = pcm_bytes;
            s.transcript = text;
            s.error = error;
            s.archive_error = archive_error;
        });
        Ok(())
    }

    fn finish_audio_input(&mut self) -> Option<String> {
        let mut archive_error = self.archive.failure();

        // In-process and replay sources may still have an admitted FIFO prefix.
        self.input_rx.close();
        while let Ok(input) = self.input_rx.try_recv() {
            self.retain_archive_input(input, &mut archive_error);
        }
        archive_error
    }

    fn retain_archive_input(&mut self, input: Input, archive_error: &mut Option<String>) {
        match input {
            Input::Pcm {
                bytes,
                rms,
                produced_at,
            } if Self::valid_pcm(&bytes) => {
                self.observe_pcm(&bytes, rms, produced_at);
                if archive_error.is_none()
                    && let Err(error) = self.archive.try_append(bytes)
                {
                    *archive_error = Some(error.to_string());
                }
            }
            Input::Discontinuity => self.mark_discontinuity(),
            _ => {}
        }
    }

    async fn drive(
        &mut self,
        network_tx: &PcmSender,
        network: &mut Option<JoinHandle<Result<String>>>,
        network_cancel: &CancellationToken,
        cloud_audio_limit: Option<u64>,
        recover_network_failure: bool,
        source_terminal: &mut bool,
    ) -> Result<CaptureCompletion> {
        let native = self.source.is_native();
        let mut network_error = None;
        let mut ready = matches!(self.source, Source::Stream);
        let start_deadline = self.started_at + SOURCE_START_TIMEOUT;
        let mut audio_deadline = start_deadline;
        if ready {
            self.state.send_modify(|s| s.phase = Phase::Recording);
        }
        let mut archive_failure = self.archive.subscribe_failure();
        loop {
            enum Event {
                Input(Option<Input>),
                Network(Result<String>),
                ArchiveFailed(String),
                DrainTimeout,
                StartupTimeout,
                Cancel,
                CheckProducer,
            }
            let event = tokio::select! {
                biased;
                _ = self.cancel.cancelled() => Event::Cancel,
                Ok(error) = archive_failure.wait_for(|error| error.is_some()) => {
                    Event::ArchiveFailed(error.as_ref().unwrap().clone())
                },
                _ = stop_deadline(&self.stop, &self.stop_admitted_at) => Event::DrainTimeout,
                _ = deadline_elapsed(start_deadline), if !native && !ready => Event::StartupTimeout,
                _ = deadline_elapsed(audio_deadline), if native && self.stop_admitted_at.get().is_none() => Event::CheckProducer,
                value = async {
                    network.as_mut().expect("active network").await.context("realtime worker failed")?
                }, if network.is_some() && network_error.is_none() => Event::Network(value),
                value = self.input_rx.recv() => Event::Input(value),
            };
            match event {
                Event::Cancel => bail!("session cancelled"),
                Event::ArchiveFailed(error) => bail!(error),
                Event::CheckProducer => {
                    // Sample ingress, including PCM still queued for this consumer.
                    if self.stop_admitted_at.get().is_some() {
                        continue;
                    }
                    let last_pcm = self.wake.last_producer_pcm_at();
                    audio_deadline = last_pcm.unwrap_or(self.started_at) + SOURCE_START_TIMEOUT;
                    if Instant::now() >= audio_deadline {
                        self.wake.mark_deadline_exceeded();
                        ensure!(
                            ready || last_pcm.is_some(),
                            "audio source startup deadline exceeded"
                        );
                        bail!(
                            "native audio produced no PCM for 3 seconds; capture cleanup remains isolated"
                        );
                    }
                }
                Event::StartupTimeout | Event::DrainTimeout => {
                    if native {
                        self.wake.mark_deadline_exceeded();
                    }
                    bail!(match event {
                        Event::StartupTimeout => "audio source startup deadline exceeded",
                        _ => "audio drain deadline exceeded; capture cleanup remains isolated",
                    });
                }
                Event::Network(result) => {
                    *network = None;
                    let error = result.err().unwrap_or_else(|| {
                        anyhow::anyhow!("provider completed before audio input finished")
                    });
                    if !recover_network_failure {
                        return Err(error);
                    }
                    network_cancel.cancel();
                    self.state
                        .send_modify(|s| s.error = Some(format!("realtime degraded: {error}")));
                    network_error = Some(CaptureCompletion::RunnerFailed(error));
                }
                Event::Input(Some(Input::Ready)) => {
                    if !ready {
                        crate::diagnostics::record(
                            crate::diagnostics::Stage::AudioSourceReady,
                            self.started_at.elapsed(),
                        );
                        ready = true;
                        self.state.send_modify(|s| {
                            s.startup_timing_ms.source_ready_ms =
                                Some(self.started_at.elapsed().as_secs_f64() * 1000.0);
                        });
                    }
                }
                Event::Input(Some(Input::Pcm {
                    bytes: pcm,
                    rms,
                    produced_at,
                })) => {
                    ensure!(Self::valid_pcm(&pcm), "source produced invalid PCM block");
                    self.input_high_watermark
                        .fetch_max(self.input_rx.len(), Ordering::Relaxed);
                    self.observe_pcm(&pcm, rms, produced_at);
                    self.archive.try_append(pcm.clone())?;
                    if network.is_none() || network_error.is_some() {
                        continue;
                    }
                    let network_result = if cloud_audio_limit
                        .is_some_and(|limit| self.observed_pcm_bytes > limit)
                    {
                        Err(anyhow::anyhow!(
                            "cloud model audio context limit reached; audio saved; split into shorter sessions"
                        ))
                    } else if matches!(self.source, Source::Wav { .. }) {
                        self.send_replay_pcm(network_tx, pcm, recover_network_failure)
                            .await
                    } else {
                        network_tx.try_send(pcm)
                    };
                    let queue_depth = crate::AUDIO_QUEUE_BLOCKS - network_tx.tx.capacity();
                    self.state.send_if_modified(|s| {
                        if queue_depth <= s.asr_queue_high_watermark {
                            return false;
                        }
                        s.asr_queue_high_watermark = queue_depth;
                        true
                    });
                    if let Err(error) = network_result {
                        if !recover_network_failure || self.cancel.is_cancelled() {
                            return Err(error);
                        }
                        network_cancel.cancel();
                        self.state.send_modify(|s| {
                            s.error = Some(format!("realtime degraded: {error}"));
                        });
                        network_error = Some(CaptureCompletion::ForwardingFailed(error));
                    }
                }
                Event::Input(Some(Input::Discontinuity)) => self.mark_discontinuity(),
                Event::Input(Some(Input::Finish)) => {
                    *source_terminal = true;
                    if network.is_some() && network_error.is_none() {
                        ensure!(
                            self.observed_pcm_bytes >= 3_200,
                            "realtime recording must contain at least 100 ms of audio"
                        );
                    }
                    return Ok(network_error.unwrap_or(CaptureCompletion::Finished));
                }
                Event::Input(Some(Input::Fault(error))) => {
                    *source_terminal = true;
                    bail!(error);
                }
                Event::Input(None) => {
                    *source_terminal = true;
                    bail!("audio source closed without finish");
                }
            }
        }
    }

    fn mark_discontinuity(&self) {
        self.state.send_modify(|s| s.audio_discontinuity = true);
    }

    #[allow(clippy::too_many_arguments)]
    async fn complete_network(
        &mut self,
        tx: &PcmSender,
        mut task: JoinHandle<Result<String>>,
        cancel: &CancellationToken,
        finish_at: Instant,
        deadline: Instant,
        external: bool,
        finish_already_sent: bool,
    ) -> Result<String> {
        let send_budget = if external {
            EXTERNAL_QUEUE_SEND_BUDGET
        } else {
            SEND_TIMEOUT
        };
        let result = tokio::select! {
            biased;
            _ = cancel.cancelled() => Err(anyhow::anyhow!("session cancelled")),
            result = async {
                if !finish_already_sent {
                    timeout_at(deadline.min(Instant::now() + send_budget), tx.tx.send(NetworkInput::Finish))
                        .await
                        .context("ASR finish deadline exceeded while sending to the network queue")?
                        .context("ASR channel closed before finish")?;
                }
                timeout_at(deadline, &mut task).await.context("ASR finish deadline exceeded")?
                    .context("ASR worker failed")?
            } => result,
        };
        crate::diagnostics::record(
            crate::diagnostics::Stage::FinishToAsrDone,
            finish_at.elapsed(),
        );
        if result.is_ok() {
            crate::diagnostics::record(
                crate::diagnostics::Stage::ProviderFinal,
                self.started_at.elapsed(),
            );
        }
        cancel.cancel();
        // A completed JoinHandle cannot be polled again. On a closed queue
        // or a deadline, the task can still be alive even though send ended.
        if !task.is_finished() {
            Self::join_cancelled_network(task, external).await;
        }
        result
    }

    async fn join_cancelled_network(mut task: JoinHandle<Result<String>>, external: bool) {
        if !external || timeout(ASR_CANCELLATION_GRACE, &mut task).await.is_err() {
            task.abort();
        }
    }

    fn valid_pcm(pcm: &[u8]) -> bool {
        !pcm.is_empty() && pcm.len() <= crate::BLOCK_BYTES && pcm.len().is_multiple_of(2)
    }

    fn observe_pcm(&mut self, pcm: &[u8], measured_rms: Option<f64>, produced_at: Instant) {
        let elapsed = produced_at.duration_since(self.started_at);
        let first = self.observed_pcm_bytes == 0;
        self.last_pcm = Some(elapsed);
        if first {
            crate::diagnostics::record(crate::diagnostics::Stage::FirstPcm, elapsed);
        }
        let rms = measured_rms.unwrap_or_else(|| {
            audio::pcm_rms(
                pcm.as_chunks::<2>()
                    .0
                    .iter()
                    .copied()
                    .map(i16::from_le_bytes),
            )
        });
        self.observed_pcm_bytes += pcm.len() as u64;
        self.state.send_modify(|s| {
            s.observed_pcm_bytes = self.observed_pcm_bytes;
            s.audio_rms = rms;
            if rms >= SPEECH_RMS_THRESHOLD {
                s.last_speech_at = Some(produced_at.into_std());
            }
            if first {
                s.startup_timing_ms.first_pcm_ms = Some(elapsed.as_secs_f64() * 1000.0);
                if s.phase == Phase::Starting {
                    s.phase = Phase::Recording;
                }
            }
        });
    }

    fn close_archive(&mut self) {
        if let Some(elapsed) = self.last_pcm.take() {
            crate::diagnostics::record(crate::diagnostics::Stage::LastPcm, elapsed);
        }
        self.archive.close();
    }

    async fn send_replay_pcm(&mut self, tx: &PcmSender, pcm: Bytes, external: bool) -> Result<()> {
        let mut archive_failure = self.archive.subscribe_failure();
        tokio::select! {
            biased;
            _ = self.cancel.cancelled() => bail!("session cancelled"),
            Ok(error) = archive_failure.wait_for(|error| error.is_some()) => {
                bail!("{}", error.as_ref().unwrap())
            },
            _ = stop_deadline(&self.stop, &self.stop_admitted_at) => bail!("audio drain deadline exceeded"),
            _ = tokio::time::sleep(EXTERNAL_QUEUE_SEND_BUDGET), if external => {
                bail!("ASR replay PCM send deadline exceeded")
            },
            result = tx.send(pcm) => result,
        }
    }
}

async fn stop_deadline(stop: &CancellationToken, admitted_at: &OnceLock<Instant>) {
    stop.cancelled().await;
    match admitted_at.get() {
        Some(admitted_at) => deadline_elapsed(*admitted_at + STOP_DRAIN_BUDGET).await,
        None => std::future::pending().await,
    }
}

async fn deadline_elapsed(deadline: Instant) {
    // Overdue timers win even if a busy consumer has yet to service Tokio's timer wheel.
    if Instant::now() < deadline {
        tokio::time::sleep_until(deadline).await;
    }
}

async fn run_network(
    config: RealtimeConfig,
    api_key: Option<Arc<str>>,
    mut input: mpsc::Receiver<NetworkInput>,
    cancel: CancellationToken,
    reporter: NetworkReporter,
) -> Result<String> {
    let mut updates = reporter.updates();
    tokio::select! {
        biased;
        _ = cancel.cancelled() => bail!("realtime session cancelled"),
        result = async {
            let socket = timeout(CONNECT_TIMEOUT, protocol::connect(&config, api_key.as_deref()))
                .await.context("realtime connect deadline exceeded")??;
            let (mut sink, mut stream) = socket.split();
            let (admitted, ready) = tokio::sync::oneshot::channel();
            let committed = AtomicBool::new(false);
            let reader = async {
                timeout(CONNECT_TIMEOUT, async {
                    loop {
                        let value = protocol::receive_live(&mut stream).await?;
                        if value["type"] == "session.updated" {
                            break Ok::<_, anyhow::Error>(());
                        }
                        Transcript::default().consume(&value, false)?;
                    }
                }).await.context("session.updated deadline exceeded")??;
                let _ = admitted.send(());
                let mut transcript = Transcript::default();
                loop {
                    let value = protocol::receive_live(&mut stream).await?;
                    if transcript.consume(&value, committed.load(Ordering::Acquire))? {
                        return Ok(transcript.text().to_owned());
                    }
                }
            };
            let writer = async {
                sink.send(Message::Text(protocol::session_update(&config).to_string().into())).await?;
                ready.await.context("realtime admission closed")?;
                reporter.ready();
                let mut pcm_frame = Vec::with_capacity(crate::NETWORK_FRAME_BYTES);
                let mut audio_sent = false;
                let mut heartbeat = tokio::time::interval_at(
                    Instant::now() + Duration::from_secs(15), Duration::from_secs(15));
                let mut visual_tick = tokio::time::interval(Duration::from_millis(350));
                visual_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                loop {
                    let next = tokio::select! {
                        biased;
                        _ = heartbeat.tick() => {
                            sink.send(Message::Ping(Bytes::new())).await?;
                            continue;
                        }
                        _ = visual_tick.tick(), if audio_sent && input.is_empty() && !committed.load(Ordering::Acquire) => {
                            let _ = updates.take_context();
                            if let Some(image) = updates.take_image() {
                                sink.send(protocol::image_message(&image.base64())?).await?;
                            }
                            continue;
                        }
                        next = input.recv(), if !committed.load(Ordering::Acquire) => next,
                    };
                    match next {
                        Some(NetworkInput::Pcm(pcm)) => {
                            let mut remaining = pcm.as_ref();
                            while !remaining.is_empty() {
                                let count = remaining.len().min(crate::NETWORK_FRAME_BYTES - pcm_frame.len());
                                pcm_frame.extend_from_slice(&remaining[..count]);
                                remaining = &remaining[count..];
                                if pcm_frame.len() == crate::NETWORK_FRAME_BYTES {
                                    sink.send(Message::Text(protocol::append_event_text(&pcm_frame).into())).await?;
                                    pcm_frame.clear();
                                    if !audio_sent && let Some(image) = updates.take_image() {
                                        sink.send(protocol::image_message(&image.base64())?).await?;
                                    }
                                    audio_sent = true;
                                }
                            }
                        }
                        Some(NetworkInput::Finish) => {
                            if !pcm_frame.is_empty() {
                                sink.send(Message::Text(protocol::append_event_text(&pcm_frame).into())).await?;
                                audio_sent = true;
                            }
                            if audio_sent && let Some(image) = updates.take_image() {
                                sink.send(protocol::image_message(&image.base64())?).await?;
                            }
                            committed.store(true, Ordering::Release);
                            for command in ["input_audio_buffer.commit", "response.create"] {
                                sink.feed(Message::Text(protocol::command(command).to_string().into())).await?;
                            }
                            sink.flush().await?;
                        }
                        Some(NetworkInput::Image(_) | NetworkInput::Context(_)) => {}
                        None => bail!("audio sender closed without commit"),
                    }
                }
            };
            let result = protocol::complete_duplex(reader, writer).await;
            if result.is_ok() {
                tokio::spawn(async move {
                    let _ = timeout(Duration::from_millis(500), sink.close()).await;
                });
            }
            result
        } => result,
    }
}

pub async fn wait_terminal(host: &Host, deadline: Duration) -> Result<Status> {
    let Some(mut status) = host.subscribe() else {
        return Ok(host.status());
    };
    timeout(deadline, status.wait_for(|s| s.phase.terminal()))
        .await
        .context("session did not reach terminal state")?
        .context("session worker stopped before publishing a terminal state")?;
    Ok(host.status())
}

pub async fn records(host: &Host) -> Result<Vec<Recording>> {
    host.store.list().await
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::oneshot;

    #[tokio::test]
    async fn pcm_byte_budget_holds_until_consumer_releases_pcm() -> Result<()> {
        let (tx, mut rx) = PcmSender::channel();
        let first = Bytes::from(vec![1; NETWORK_PCM_BYTES - 2]);
        tx.try_send(first)?;
        let in_flight = rx.recv().await.context("missing PCM")?;
        // The queue has room, but the in-flight block still owns its permits.
        tx.try_send(Bytes::from_static(&[2, 0]))?;
        assert!(tx.try_send(Bytes::from_static(&[3, 0])).is_err());
        assert_eq!(tx.budget.available_permits(), 0);
        assert_eq!(rx.len(), 1);
        drop(in_flight);
        tx.try_send(Bytes::from_static(&[3, 0]))?;
        assert_eq!(tx.budget.available_permits(), NETWORK_PCM_BYTES - 4);
        Ok(())
    }

    #[tokio::test]
    async fn built_in_runner_sends_pending_jpeg_on_short_finish() -> Result<()> {
        use serde_json::{Value, json};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let config = RealtimeConfig {
            endpoint: format!("ws://{}", listener.local_addr()?),
            model: "qwen3.8-omni-flash-realtime".into(),
            instructions: String::new(),
        };
        let peer = tokio::spawn(async move {
            let (stream, _) = listener.accept().await?;
            let mut socket = tokio_tungstenite::accept_async(stream).await?;
            assert_eq!(
                socket.next().await.unwrap()?.to_text()?.parse::<Value>()?["type"],
                "session.update"
            );
            socket
                .send(Message::Text(
                    json!({"type":"session.updated"}).to_string().into(),
                ))
                .await?;
            for expected in [
                "input_audio_buffer.append",
                "input_image_buffer.append",
                "input_audio_buffer.commit",
                "response.create",
            ] {
                let value: Value = socket.next().await.unwrap()?.to_text()?.parse()?;
                assert_eq!(value["type"], expected);
            }
            socket
                .send(Message::Text(
                    json!({"type":"response.done",
                "response":{"status":"completed","text":"screen final"}})
                    .to_string()
                    .into(),
                ))
                .await?;
            Ok::<_, anyhow::Error>(())
        });
        let (tx, rx) = PcmSender::channel();
        let (updates, update_rx) = NetworkUpdateSender::channel();
        let reporter = NetworkReporter {
            started_at: Instant::now(),
            ready: Arc::default(),
            active_epoch: Arc::default(),
            epoch: 0,
            state: watch::channel(Status::default()).0,
            finish_budget: Arc::new(Mutex::new(FINISH_OPERATION_BUDGET)),
            finish: watch::channel(None).1,
            owns_archive_recovery: Arc::default(),
            committed_segments: Arc::default(),
            updates: update_rx,
            partial: watch::channel(Arc::from("")).0,
        };
        updates.image(ScreenImage::from_jpeg(Bytes::from_static(&[
            0xff, 0xd8, 0xff, 0xe0,
        ]))?);
        tx.try_send(Bytes::from_static(&[1; 1280]))?;
        tx.try_finish()?;
        let result = timeout(
            Duration::from_secs(2),
            run_network(config, None, rx, CancellationToken::new(), reporter),
        )
        .await??;
        assert_eq!(result, "screen final");
        peer.await??;
        Ok(())
    }

    #[tokio::test]
    async fn shutdown_keeps_waiting_for_admitted_archive_writes() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut host = Host::new(RecordingStore::open(dir.path()).await?, None, None);
        let (entered, writing) = oneshot::channel();
        let (release, stalled) = oneshot::channel();
        host.archive_options.before_first_write = Some(Box::pin(async move {
            let _ = entered.send(());
            let _ = stalled.await;
        }));
        let start = host.start(StartRequest::default()).await?;
        let id = start.recording_id.context("recording ID")?;
        let pcm = Bytes::from_static(&[1, 0, 2, 0, 3, 0]);
        host.append(start.generation, pcm.clone())?;
        timeout(Duration::from_secs(2), writing).await??;

        let interval = Duration::from_millis(20);
        let mut shutdown = Box::pin(host.shutdown_with_progress_interval(interval));
        assert!(timeout(interval * 3, &mut shutdown).await.is_err());
        release
            .send(())
            .expect("archive writer still owns the admitted block");
        timeout(Duration::from_secs(2), shutdown).await??;
        let wav = tokio::fs::read(dir.path().join(format!("{id}.wav"))).await?;
        assert_eq!(&wav[44..], pcm.as_ref());
        Ok(())
    }

    #[tokio::test]
    async fn archive_budget_exhaustion_keeps_only_the_admitted_prefix() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut host = Host::new(RecordingStore::open(dir.path()).await?, None, None);
        for cancel in [false, true] {
            let (entered, wait_for_stall) = oneshot::channel();
            let (release, stall) = oneshot::channel();
            host.archive_options = ArchiveOptions {
                byte_budget: 8,
                before_first_write: Some(Box::pin(async move {
                    let _ = entered.send(());
                    let _ = stall.await;
                })),
                ..ArchiveOptions::default()
            };
            let start = host.start(StartRequest::default()).await?;
            let id = start.recording_id.unwrap();
            let mut state = host.subscribe().unwrap();
            host.append(start.generation, Bytes::from_static(&[1, 0, 2, 0]))?;
            timeout(Duration::from_secs(1), wait_for_stall).await??;
            host.append(start.generation, Bytes::from_static(&[3, 0, 4, 0]))?;
            host.append(start.generation, Bytes::from_static(&[5, 0]))?;
            let failed = timeout(
                Duration::from_secs(1),
                state.wait_for(|s| s.error.is_some()),
            )
            .await??
            .clone();
            assert_eq!(failed.phase, Phase::Finishing);
            let error = failed.error.unwrap();
            assert!(error.contains("archive byte budget exhausted (8 bytes)"));
            assert_eq!(failed.archive_error.as_deref(), Some(error.as_str()));
            assert_eq!(failed.observed_pcm_bytes, 10);
            assert_eq!(failed.archived_pcm_bytes, 0);
            assert_eq!(failed.sealed_pcm_bytes, 0);
            assert!(
                host.append(start.generation, Bytes::from_static(&[6, 0]))
                    .is_err()
            );
            assert!(!dir.path().join(format!("{id}.json")).exists());
            if cancel {
                host.cancel(start.generation)?;
            } else {
                host.finish(start.generation)?;
            }
            release.send(()).unwrap();
            let done = wait_terminal(&host, Duration::from_secs(3)).await?;
            assert_eq!(done.phase, Phase::Failed);
            assert_eq!(done.error.as_deref(), Some(error.as_str()));
            assert_eq!(done.archive_error.as_deref(), Some(error.as_str()));
            assert_eq!(done.observed_pcm_bytes, 10);
            assert_eq!(done.archived_pcm_bytes, 8);
            assert_eq!(done.sealed_pcm_bytes, 8);
            host.flush_commits().await?;
            let record = host.store().get(id).await?;
            assert_eq!(record.status, "failed");
            assert_eq!(record.error.as_deref(), Some(error.as_str()));
            let wave = tokio::fs::read(dir.path().join(&record.filename)).await?;
            assert_eq!(&wave[44..], &[1, 0, 2, 0, 3, 0, 4, 0]);
        }
        host.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn shutdown_reports_seal_failure_even_after_starting_another_session() -> Result<()> {
        for start_another_session in [false, true] {
            let dir = tempfile::tempdir()?;
            let mut host = Host::new(RecordingStore::open(dir.path()).await?, None, None);
            let start = host.start(StartRequest::default()).await?;
            let id = start.recording_id.unwrap();
            // Replacing a directory with the final WAV fails on both attempts.
            tokio::fs::create_dir(dir.path().join(format!("{id}.wav"))).await?;
            host.append(start.generation, Bytes::from_static(&[1, 0, 2, 0]))?;
            host.finish(start.generation)?;
            let failed = wait_terminal(&host, Duration::from_secs(5)).await?;
            assert_eq!(failed.phase, Phase::Failed);
            assert!(failed.recording.is_none());
            let archive_error = failed.archive_error.context("missing archive failure")?;
            assert!(
                archive_error.contains("recording seal failed"),
                "{archive_error}"
            );
            assert!(dir.path().join(format!("{id}.wav.part")).is_file());
            if start_another_session {
                let next = host.start(StartRequest::default()).await?;
                host.finish(next.generation)?;
                let done = wait_terminal(&host, Duration::from_secs(5)).await?;
                assert_eq!(done.phase, Phase::Completed);
            }
            assert_eq!(
                host.shutdown().await.unwrap_err().to_string(),
                archive_error
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn terminal_status_keeps_sealed_audio_when_metadata_commit_fails() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut host = Host::new(RecordingStore::open(dir.path()).await?, None, None);
        let mut commits = host.subscribe_commits();
        let start = host.start(StartRequest::default()).await?;
        let id = start.recording_id.unwrap();
        host.append(start.generation, Bytes::from_static(&[1, 0, 2, 0]))?;
        let mut status = host.subscribe().unwrap();
        timeout(
            Duration::from_secs(3),
            status.wait_for(|s| s.pcm_bytes == 4),
        )
        .await??;
        let failure_path = dir.path().join(format!("{id}.json.tmp"));
        let metadata = dir.path().join(format!("{id}.json"));
        let original = dir.path().join(format!("{id}.json.backup"));
        let blocked_commit = if cfg!(unix) {
            std::fs::rename(&metadata, &original)?;
            std::fs::create_dir(&metadata)?;
            ensure!(
                std::process::Command::new("mkfifo")
                    .arg(&failure_path)
                    .status()?
                    .success(),
                "could not create commit fixture FIFO"
            );
            let (release, wait) = std::sync::mpsc::channel();
            let fifo = failure_path.clone();
            let reader = tokio::task::spawn_blocking(move || {
                let _ = wait.recv_timeout(Duration::from_secs(5));
                std::fs::read(fifo)
            });
            Some((release, reader))
        } else {
            std::fs::create_dir(&failure_path)?;
            None
        };
        host.finish(start.generation)?;
        let result = wait_terminal(&host, Duration::from_secs(3)).await?;
        assert_eq!(result.phase, Phase::Completed);
        let recording = result.recording.unwrap();
        assert_eq!(recording.id, id);
        assert_eq!(
            std::fs::metadata(dir.path().join(&recording.filename))?.len(),
            48
        );

        let next = host.start(StartRequest::default()).await?;
        if let Some((release, reader)) = blocked_commit {
            assert!(commits.try_recv().is_err());
            assert!(
                timeout(Duration::from_millis(25), host.flush_commits())
                    .await
                    .is_err()
            );
            release.send(())?;
            assert!(!reader.await??.is_empty());
        }
        let failure = timeout(Duration::from_secs(3), commits.recv()).await??;
        assert_eq!(failure.generation, start.generation);
        assert_eq!(failure.recording_id, id);
        assert!(failure.error.is_some());
        assert_eq!(host.status().recording_id, next.recording_id);
        assert!(
            host.shutdown()
                .await
                .unwrap_err()
                .to_string()
                .contains(&id.to_string())
        );
        if cfg!(unix) {
            std::fs::remove_file(&failure_path)?;
            std::fs::remove_dir(&metadata)?;
            std::fs::rename(original, metadata)?;
        } else {
            std::fs::remove_dir(&failure_path)?;
        }
        drop(host);
        let recovered = RecordingStore::open(dir.path()).await?.get(id).await?;
        assert_eq!(recovered.status, "interrupted");
        assert_eq!(recovered.pcm_bytes, 4);
        Ok(())
    }
}
