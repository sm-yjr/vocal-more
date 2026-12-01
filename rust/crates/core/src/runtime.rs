// SPDX-License-Identifier: GPL-3.0-only
use crate::{
    audio::{self, NativeAudio, SessionWake, Source},
    protocol::{self, RealtimeConfig, Transcript},
    recording::{ArchiveOptions, ArchiveProgress, ArchiveWriter, Recording, RecordingStore},
};
use anyhow::{Context, Result, bail, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use bytes::Bytes;
use futures_util::SinkExt;
use serde::{Deserialize, Serialize};
use std::{
    borrow::Cow,
    future::pending,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::{
    sync::{broadcast, mpsc, watch},
    task::JoinHandle,
    time::{Instant, timeout},
};
use tokio_tungstenite::tungstenite::Message;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

pub const SPEECH_RMS_THRESHOLD: f64 = 0.008;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const SEND_TIMEOUT: Duration = Duration::from_secs(10);
const COMPLETION_TIMEOUT: Duration = Duration::from_secs(120);
const SOURCE_START_TIMEOUT: Duration = Duration::from_secs(3);
const STOP_DRAIN_BUDGET: Duration = Duration::from_millis(500);
const EXTERNAL_FINISH_SEND_BUDGET: Duration = Duration::from_millis(500);
const EXTERNAL_FINISH_BUDGET: Duration = Duration::from_secs(1);
const ASR_CANCELLATION_GRACE: Duration = Duration::from_millis(500);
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
    Finish {
        discontinuity: bool,
    },
    Fault {
        error: String,
        discontinuity: bool,
    },
}
pub const MAX_SCREEN_JPEG_BYTES: usize = 190 * 1024;

#[derive(Debug)]
pub struct ScreenImage(ScreenImageData);

#[derive(Debug)]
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
        let sextet = |byte| match byte {
            b'A'..=b'Z' => Some(byte - b'A'),
            b'a'..=b'z' => Some(byte - b'a' + 26),
            b'0'..=b'9' => Some(byte - b'0' + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        };
        let data = &bytes[..bytes.len() - padding];
        ensure!(
            data.iter().all(|&byte| sextet(byte).is_some()),
            "invalid screen frame Base64 alphabet or padding"
        );
        let last = sextet(data[data.len() - 1]).expect("validated Base64 alphabet");
        ensure!(
            last & ((1 << (padding * 2)) - 1) == 0,
            "invalid screen frame Base64 padding bits"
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
}

impl NetworkReporter {
    /// Transports with their own response deadlines can allow longer normal
    /// completion. Cancellation and archive sealing have independent budgets.
    pub fn set_finish_budget(&self, budget: Duration) {
        *self.finish_budget.lock().unwrap() = budget.min(COMPLETION_TIMEOUT);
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
        }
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

struct Active {
    generation: u64,
    source: Source,
    input: mpsc::Sender<Input>,
    visual: mpsc::Sender<ScreenImage>,
    context: mpsc::Sender<serde_json::Value>,
    cancel: CancellationToken,
    stop: CancellationToken,
    stop_admitted_at: Arc<OnceLock<Instant>>,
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

    /// Report admission after validation and reservation, before PCM can arrive.
    pub async fn start_with_acceptance(
        &mut self,
        request: StartRequest,
        external: Option<ExternalAsr>,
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
        let (visual_tx, visual_rx) = mpsc::channel(2);
        let (context_tx, context_rx) = mpsc::channel(2);
        let cancel = CancellationToken::new();
        let stop = CancellationToken::new();
        let stop_admitted_at = Arc::new(OnceLock::new());
        let wake = SessionWake::default();
        let committing = Arc::new(Mutex::new(false));
        let asr_ready = Arc::new(AtomicBool::new(false));
        let input_high_watermark = Arc::new(AtomicUsize::new(0));
        let context = Session {
            started_at,
            last_pcm: None,
            observed_pcm_bytes: 0,
            source: request.source.clone(),
            asr: request.asr,
            external,
            api_key: self.api_key.clone(),
            native: self.native.clone(),
            input_tx: input_tx.clone(),
            input_rx,
            visual_rx,
            context_rx,
            cancel: cancel.clone(),
            stop: stop.clone(),
            stop_admitted_at: stop_admitted_at.clone(),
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
            visual: visual_tx,
            context: context_tx,
            cancel,
            stop,
            stop_admitted_at,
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
                rms: None,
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

    pub fn append_image(
        &mut self,
        generation: u64,
        jpeg: impl TryInto<ScreenImage, Error: Into<anyhow::Error>>,
    ) -> Result<()> {
        let jpeg = jpeg.try_into().map_err(Into::into)?;
        let active = self.active_for(generation)?;
        ensure!(!active.finishing, "session input is already finished");
        active.visual.try_send(jpeg).map_err(|error| match error {
            mpsc::error::TrySendError::Full(_) => {
                anyhow::anyhow!("screen frame queue full; frame was not accepted")
            }
            mpsc::error::TrySendError::Closed(_) => {
                anyhow::anyhow!("session input is closed")
            }
        })?;
        Ok(())
    }

    pub fn update_context(&mut self, generation: u64, context: serde_json::Value) -> Result<()> {
        let active = self.active_for(generation)?;
        if active.finishing {
            return Ok(());
        }
        let _ = active.context.try_send(context);
        Ok(())
    }

    pub fn finish(&mut self, generation: u64) -> Result<()> {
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
        crate::diagnostics::record(crate::diagnostics::Stage::StopAdmitted, Duration::ZERO);
        active.stop.cancel();
        active.wake.signal();
        if let Some(slot) = stream_finish {
            slot.send(Input::Finish {
                discontinuity: false,
            });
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
        let session = self.stop_session().await;
        let commits = self.flush_commits().await;
        match (session, commits) {
            (Err(session), Err(commit)) => bail!("{session}; {commit}"),
            (session, commits) => session.and(commits),
        }
    }

    async fn stop_session(&mut self) -> Result<()> {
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
        // Keep ownership on timeout so admitted archive writes can finish and
        // a later shutdown can join the same session.
        let result = timeout(ARCHIVE_STALL_NOTICE, &mut active.task)
            .await
            .context("shutdown deadline exceeded; recording cleanup is still pending")?;
        self.active = None;
        if let Err(error) = result.context("session worker failed during shutdown")? {
            self.durable_errors.push(error.to_string());
        }
        Ok(())
    }
}

struct Session {
    started_at: Instant,
    last_pcm: Option<Duration>,
    observed_pcm_bytes: u64,
    source: Source,
    asr: Option<RealtimeConfig>,
    external: Option<ExternalAsr>,
    api_key: Option<Arc<str>>,
    native: Option<NativeAudio>,
    input_tx: mpsc::Sender<Input>,
    input_rx: mpsc::Receiver<Input>,
    visual_rx: mpsc::Receiver<ScreenImage>,
    context_rx: mpsc::Receiver<serde_json::Value>,
    cancel: CancellationToken,
    stop: CancellationToken,
    stop_admitted_at: Arc<OnceLock<Instant>>,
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
        let (network_tx, network_rx) = mpsc::channel(crate::AUDIO_QUEUE_BLOCKS);
        let recover_network_failure = self.external.is_some();
        let finish_budget = Arc::new(Mutex::new(if recover_network_failure {
            EXTERNAL_FINISH_BUDGET
        } else {
            COMPLETION_TIMEOUT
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
        let outcome = async {
            audio::spawn(
                self.source.clone(),
                self.input_tx.clone(),
                self.stop.clone(),
                source_cancel.clone(),
                self.native.clone(),
                self.wake.clone(),
                self.started_at + SOURCE_START_TIMEOUT,
            )?;
            self.drive(
                &network_tx,
                &mut network,
                &network_cancel,
                cloud_audio_limit,
                recover_network_failure,
            )
            .await
        }
        .await;
        let finish_at = Instant::now();
        // Stop admissions and wake any producer waiting on the bounded queue.
        source_cancel.cancel();
        self.stop.cancel();
        self.wake.signal();
        self.input_rx.close();
        self.visual_rx.close();
        self.context_rx.close();
        if outcome.is_err() {
            network_cancel.cancel();
        }

        // Retain queued input after transport failure or cancellation, up to
        // the archive budget. Once the archive fails, preserve its FIFO prefix.
        let mut archive_error = self.archive.failure();
        while let Ok(input) = self.input_rx.try_recv() {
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
                        archive_error = Some(error.to_string());
                    }
                }
                Input::Finish { discontinuity } | Input::Fault { discontinuity, .. } => {
                    self.mark_discontinuity(discontinuity);
                }
                _ => {}
            }
        }
        self.state.send_modify(|s| {
            s.phase = Phase::Finishing;
            if let Some(error) = &archive_error {
                s.error = Some(error.clone());
                s.archive_error = Some(error.clone());
            }
        });
        self.close_archive();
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
        let outcome = match (outcome, network) {
            (Ok(()), Some(task)) if seal.is_ok() && archive_error.is_none() => {
                let budget = *finish_budget.lock().unwrap();
                self.complete_network(
                    &network_tx,
                    task,
                    &network_cancel,
                    finish_at,
                    budget,
                    recover_network_failure,
                )
                .await
            }
            (outcome, task) => {
                network_cancel.cancel();
                if let Some(task) = task {
                    Self::join_cancelled_network(task, recover_network_failure).await;
                }
                outcome.map(|()| String::new())
            }
        };
        let cancelled = {
            let mut committing = self.committing.lock().expect("commit barrier");
            *committing = true;
            self.cancel.is_cancelled()
        };
        self.cancel.cancel();
        let writer = match seal {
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
                    Some(error.to_string()),
                ),
            }
        };
        let mut record = writer.sealed_record().expect("sealed recording");
        record.status = status.into();
        record.transcript.clone_from(&text);
        record.error.clone_from(&error);
        let id = record.id;
        let generation = record.generation;
        let pcm_bytes = record.pcm_bytes;
        let receipt = self.store.begin_commit(id);
        let store = self.store;
        let failures = self.commit_failures;
        let commit_text = text.clone();
        let commit_error = error.clone();
        let task = tokio::spawn(async move {
            let _commit_span =
                crate::diagnostics::Span::new(crate::diagnostics::Stage::DurableCommit);
            let result = writer.finish(status, commit_text, commit_error).await;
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

    async fn drive(
        &mut self,
        network_tx: &mpsc::Sender<NetworkInput>,
        network: &mut Option<JoinHandle<Result<String>>>,
        network_cancel: &CancellationToken,
        cloud_audio_limit: Option<u64>,
        recover_network_failure: bool,
    ) -> Result<()> {
        let native = self.source.is_native();
        let mut network_error = None;
        let mut ready = matches!(self.source, Source::Stream);
        let start_deadline = self.started_at + SOURCE_START_TIMEOUT;
        let mut audio_deadline = start_deadline;
        let mut archive_failure = self.archive.subscribe_failure();
        loop {
            enum Event {
                Input(Option<Input>),
                Image(Option<ScreenImage>),
                Context(Option<serde_json::Value>),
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
                value = self.context_rx.recv() => Event::Context(value),
                value = self.visual_rx.recv() => Event::Image(value),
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
                    network_error = Some(error);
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
                        self.send_replay_pcm(network_tx, pcm).await
                    } else {
                        network_tx
                            .try_send(NetworkInput::Pcm(pcm))
                            .map_err(|error| {
                                if matches!(error, mpsc::error::TrySendError::Closed(_)) {
                                    anyhow::anyhow!("ASR channel closed")
                                } else {
                                    anyhow::anyhow!(
                                        "ASR queue full; recording stopped with recoverable audio"
                                    )
                                }
                            })
                    };
                    let queue_depth = crate::AUDIO_QUEUE_BLOCKS - network_tx.capacity();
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
                        network_error = Some(error);
                    }
                }
                Event::Image(Some(jpeg)) => {
                    if network.is_some() && network_error.is_none() {
                        let _ = network_tx.try_send(NetworkInput::Image(jpeg));
                    }
                }
                Event::Context(Some(context)) => {
                    if network.is_some() && network_error.is_none() {
                        let _ = network_tx.try_send(NetworkInput::Context(context));
                    }
                }
                Event::Input(Some(Input::Finish { discontinuity })) => {
                    self.mark_discontinuity(discontinuity);
                    if network.is_some() && network_error.is_none() {
                        ensure!(
                            self.observed_pcm_bytes >= 3_200,
                            "realtime recording must contain at least 100 ms of audio"
                        );
                    }
                    return network_error.map_or(Ok(()), Err);
                }
                Event::Input(Some(Input::Fault {
                    error,
                    discontinuity,
                })) => {
                    self.mark_discontinuity(discontinuity);
                    bail!(error);
                }
                Event::Input(None) => bail!("audio source closed without finish"),
                Event::Image(None) | Event::Context(None) => {}
            }
        }
    }

    fn mark_discontinuity(&self, discontinuity: bool) {
        if discontinuity {
            self.state.send_modify(|s| s.audio_discontinuity = true);
        }
    }

    async fn complete_network(
        &mut self,
        tx: &mpsc::Sender<NetworkInput>,
        mut task: JoinHandle<Result<String>>,
        cancel: &CancellationToken,
        finish_at: Instant,
        budget: Duration,
        external: bool,
    ) -> Result<String> {
        let send_budget = if external {
            EXTERNAL_FINISH_SEND_BUDGET
        } else {
            SEND_TIMEOUT
        };
        let result = tokio::select! {
            biased;
            _ = cancel.cancelled() => Err(anyhow::anyhow!("session cancelled")),
            result = async {
                timeout(send_budget, tx.send(NetworkInput::Finish))
                    .await
                    .context("ASR finish deadline exceeded while sending to the network queue")?
                    .context("ASR channel closed before finish")?;
                timeout(budget, &mut task).await.context("ASR finish deadline exceeded")?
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
                s.phase = Phase::Recording;
            }
        });
    }

    fn close_archive(&mut self) {
        if let Some(elapsed) = self.last_pcm.take() {
            crate::diagnostics::record(crate::diagnostics::Stage::LastPcm, elapsed);
        }
        self.archive.close();
    }

    async fn send_replay_pcm(&mut self, tx: &mpsc::Sender<NetworkInput>, pcm: Bytes) -> Result<()> {
        let mut archive_failure = self.archive.subscribe_failure();
        tokio::select! {
            biased;
            _ = self.cancel.cancelled() => bail!("session cancelled"),
            Ok(error) = archive_failure.wait_for(|error| error.is_some()) => {
                bail!("{}", error.as_ref().unwrap())
            },
            _ = stop_deadline(&self.stop, &self.stop_admitted_at) => bail!("audio drain deadline exceeded"),
            result = tx.send(NetworkInput::Pcm(pcm)) => result.context("ASR closed; recording stopped with recoverable audio"),
        }
    }
}

async fn stop_deadline(stop: &CancellationToken, admitted_at: &OnceLock<Instant>) {
    stop.cancelled().await;
    match admitted_at.get() {
        Some(admitted_at) => deadline_elapsed(*admitted_at + STOP_DRAIN_BUDGET).await,
        None => pending().await,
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
    tokio::select! {
        biased;
        _ = cancel.cancelled() => bail!("realtime session cancelled"),
        result = async {
            let mut socket = timeout(CONNECT_TIMEOUT, protocol::connect(&config, api_key.as_deref())).await.context("realtime connect deadline exceeded")??;
            timeout(SEND_TIMEOUT, protocol::send(&mut socket, protocol::session_update(&config))).await.context("session.update send timeout")??;
            timeout(CONNECT_TIMEOUT, async {
                loop {
                    let value = protocol::receive(&mut socket).await?;
                    if value["type"] == "session.updated" { return Ok::<_, anyhow::Error>(()) }
                    Transcript::default().consume(&value, false)?;
                }
            }).await.context("session.updated deadline exceeded")??;
            reporter.ready();
            let mut pending_pcm = Vec::with_capacity(crate::NETWORK_FRAME_BYTES);
            let mut transcript = Transcript::default();
            let mut committed = false;
            let mut completion_deadline = None;
            let mut heartbeat = tokio::time::interval(Duration::from_secs(15));
            heartbeat.tick().await;
            loop {
                enum Event { Input(Option<NetworkInput>), Server(serde_json::Value), Heartbeat, Timeout }
                let event = tokio::select! {
                    value = input.recv(), if !committed => Event::Input(value),
                    value = protocol::receive(&mut socket) => Event::Server(value?),
                    _ = heartbeat.tick() => Event::Heartbeat,
                    _ = async { match completion_deadline { Some(deadline) => tokio::time::sleep_until(deadline).await, None => pending().await } } => Event::Timeout,
                };
                match event {
                    Event::Timeout => bail!("realtime response completion deadline exceeded"),
                    Event::Heartbeat => {
                        timeout(SEND_TIMEOUT, socket.send(tokio_tungstenite::tungstenite::Message::Ping(Bytes::new()))).await.context("heartbeat timeout")??;
                    },
                    Event::Input(Some(NetworkInput::Pcm(pcm))) => {
                        let mut remaining = pcm.as_ref();
                        while !remaining.is_empty() {
                            let count = remaining.len().min(crate::NETWORK_FRAME_BYTES - pending_pcm.len());
                            pending_pcm.extend_from_slice(&remaining[..count]); remaining = &remaining[count..];
                            if pending_pcm.len() == crate::NETWORK_FRAME_BYTES {
                                timeout(SEND_TIMEOUT, socket.send(Message::Text(protocol::append_event_text(&pending_pcm).into()))).await.context("audio send timeout")??;
                                pending_pcm.clear();
                            }
                        }
                    },
                    Event::Input(Some(NetworkInput::Image(_))) => {
                        bail!("screen frames are unsupported by the core realtime protocol")
                    },
                    Event::Input(Some(NetworkInput::Context(_))) => {},
                    Event::Input(Some(NetworkInput::Finish)) => {
                        if !pending_pcm.is_empty() {
                            timeout(SEND_TIMEOUT, socket.send(Message::Text(protocol::append_event_text(&pending_pcm).into()))).await.context("tail audio send timeout")??;
                            pending_pcm.clear();
                        }
                        timeout(SEND_TIMEOUT, async {
                            for command in ["input_audio_buffer.commit", "response.create"] {
                                socket.feed(Message::Text(protocol::command(command).to_string().into())).await?;
                            }
                            socket.flush().await
                        }).await.context("commit send timeout")??;
                        committed = true;
                        completion_deadline = Some(Instant::now() + COMPLETION_TIMEOUT);
                    },
                    Event::Input(None) => bail!("audio sender closed without commit"),
                    Event::Server(value) => {
                        if transcript.consume(&value, committed)? {
                            // Consumed sessions are never reused with prior audio/context.
                            tokio::spawn(async move {
                                let _ = timeout(Duration::from_millis(500), socket.close(None)).await;
                            });
                            return Ok(transcript.text().to_owned())
                        }
                    },
                }
            }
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
    async fn first_pcm_publication_is_independent_of_a_250_ms_disk_stall() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut host = Host::new(RecordingStore::open(dir.path()).await?, None, None);
        let mut samples = Vec::new();
        for _ in 0..30 {
            host.archive_options.before_first_write = Some(Box::pin(async {
                tokio::task::spawn_blocking(|| std::thread::sleep(Duration::from_millis(250)))
                    .await
                    .unwrap();
            }));
            let start = host.start(StartRequest::default()).await?;
            assert_eq!(start.phase, Phase::Starting);
            let mut state = host.subscribe().unwrap();
            let started = Instant::now();
            host.append(start.generation, Bytes::from_static(&[0, 64, 0, 64]))?;
            let first = timeout(
                Duration::from_secs(1),
                state.wait_for(|s| s.phase == Phase::Recording),
            )
            .await??
            .clone();
            samples.push(started.elapsed().as_secs_f64() * 1000.0);
            assert_eq!(first.audio_rms, 0.5);
            assert!(first.startup_timing_ms.first_pcm_ms.is_some());
            assert_eq!(first.observed_pcm_bytes, 4);
            assert_eq!(first.archived_pcm_bytes, 0);
            assert_eq!(first.sealed_pcm_bytes, 0);
            let id = start.recording_id.unwrap();
            assert!(!dir.path().join(format!("{id}.wav.part")).exists());
            host.finish(start.generation)?;
            let done = wait_terminal(&host, Duration::from_secs(3)).await?;
            assert_eq!(done.phase, Phase::Completed);
            assert_eq!(done.archived_pcm_bytes, 4);
            assert_eq!(done.sealed_pcm_bytes, 4);
        }
        host.shutdown().await?;
        samples.sort_by(f64::total_cmp);
        let percentile = |percent: usize| samples[(samples.len() * percent).div_ceil(100) - 1];
        println!(
            "First PCM publication (n={}, 250 ms first-write stall): p50={:.3} ms, p95={:.3} ms, p99={:.3} ms, max={:.3} ms",
            samples.len(),
            percentile(50),
            percentile(95),
            percentile(99),
            percentile(100),
        );
        assert!(percentile(99) <= 10.0);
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
