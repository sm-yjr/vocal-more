// SPDX-License-Identifier: GPL-3.0-only
//! Always-On continuous local recording, rolling timeline storage, and mark-window slicing.
pub mod ring;
pub mod store;
pub mod supervisor;

use anyhow::{Context, Result};
use futures_util::future::BoxFuture;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    path::Path,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::sync::{broadcast, mpsc, oneshot, watch};
use tokio_util::sync::CancellationToken;
use vocal_more_core::audio::{CaptureEvent, ContinuousCapture, NativeAudio, Source};

pub use ring::{DEFAULT_RING_CAPACITY_MS, LiveTapEvent, LiveTapGuard, PcmFrame, RollingRing};
pub use store::{
    AlwaysOnStore, AudioRangeSlice, MarkedSpan, PCM_BYTES_PER_MS, PruneReport, RetentionPolicy,
    StorageSummary, TimelineEventRecord, TimelineSegment, unix_now_ms,
};
pub use supervisor::{RuntimeConfig, StartedMark, SupervisorCommand};

const STARTUP_TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AlwaysOnState {
    #[default]
    Disabled,
    Starting,
    Listening,
    Marking,
    Paused,
    Suspended,
    Recovering,
    Error,
}

impl AlwaysOnState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Disabled => "disabled",
            Self::Starting => "starting",
            Self::Listening => "listening",
            Self::Marking => "marking",
            Self::Paused => "paused",
            Self::Suspended => "suspended",
            Self::Recovering => "recovering",
            Self::Error => "error",
        }
    }

    pub fn is_capturing(self) -> bool {
        matches!(
            self,
            Self::Starting | Self::Listening | Self::Marking | Self::Recovering
        )
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct AlwaysOnStatus {
    pub enabled: bool,
    pub state: AlwaysOnState,
    pub paused: bool,
    pub pause_reason: Option<String>,
    pub suspended: bool,
    pub device_name: String,
    pub bluetooth_advisory: bool,
    pub recovery_attempts: u32,
    pub last_error: Option<String>,
    pub live_rms: f64,
    pub speech_active: bool,
    pub active_segment_duration_ms: u64,
    pub mark_active: bool,
    pub mark_start_unix_ms: Option<u64>,
    pub storage: StorageSummary,
    pub retention: RetentionPolicy,
    pub preroll_ms: u64,
}

/// Extensibility seam for downstream context consumers (future VAD indexers,
/// meeting summarizers, or local timeline search).
#[derive(Clone, Debug)]
pub enum TimelineEvent {
    StateChanged(AlwaysOnStatus),
    SegmentSealed(TimelineSegment),
    SpanRecorded(MarkedSpan),
    DeviceInterrupted { unix_ms: u64, reason: String },
    DeviceRecovered { unix_ms: u64, device_name: String },
    RetentionPruned(PruneReport),
}

/// Pluggable continuous PCM stream (real native macOS audio or synthetic test stream).
pub trait CaptureStream: Send {
    fn recv(&mut self) -> BoxFuture<'_, Option<CaptureEvent>>;
    fn stop(&self);
}

struct NativeCaptureStream(ContinuousCapture);

impl CaptureStream for NativeCaptureStream {
    fn recv(&mut self) -> BoxFuture<'_, Option<CaptureEvent>> {
        Box::pin(self.0.recv())
    }

    fn stop(&self) {
        self.0.stop();
    }
}

/// Factory opening a continuous capture stream for a given audio source.
pub trait CaptureFactory: Send + Sync {
    fn open(&self, source: Source) -> BoxFuture<'static, Result<Box<dyn CaptureStream>>>;
}

pub struct NativeCaptureFactory {
    native: Option<NativeAudio>,
}

impl NativeCaptureFactory {
    pub fn new(native: Option<NativeAudio>) -> Arc<Self> {
        Arc::new(Self { native })
    }
}

impl CaptureFactory for NativeCaptureFactory {
    fn open(&self, source: Source) -> BoxFuture<'static, Result<Box<dyn CaptureStream>>> {
        let native = self.native.clone();
        Box::pin(async move {
            let native = native.context("Native audio library is unavailable")?;
            let auth = native.microphone_authorization()?;
            anyhow::ensure!(
                auth == 3,
                "Microphone permission is required for Always-On mode"
            );
            let deadline = tokio::time::Instant::now() + STARTUP_TIMEOUT;
            let capture = native.start_continuous_capture(&source, deadline)?;
            Ok(Box::new(NativeCaptureStream(capture)) as Box<dyn CaptureStream>)
        })
    }
}

/// Channel-backed capture stream for deterministic synthetic/simulated audio tests.
pub struct ChannelCaptureStream {
    rx: mpsc::Receiver<CaptureEvent>,
    stop: CancellationToken,
}

impl ChannelCaptureStream {
    pub fn boxed(
        rx: mpsc::Receiver<CaptureEvent>,
        stop: CancellationToken,
    ) -> Box<dyn CaptureStream> {
        Box::new(Self { rx, stop })
    }
}

impl CaptureStream for ChannelCaptureStream {
    fn recv(&mut self) -> BoxFuture<'_, Option<CaptureEvent>> {
        Box::pin(self.rx.recv())
    }

    fn stop(&self) {
        self.stop.cancel();
    }
}

pub struct AlwaysOnController {
    store: Arc<Mutex<AlwaysOnStore>>,
    commands: mpsc::Sender<SupervisorCommand>,
    status: watch::Receiver<AlwaysOnStatus>,
    events: broadcast::Sender<TimelineEvent>,
    shutdown: CancellationToken,
    task: Option<tokio::task::JoinHandle<()>>,
}

impl AlwaysOnController {
    pub fn open(
        data_dir: &Path,
        factory: Arc<dyn CaptureFactory>,
        backoff_override_ms: Option<Vec<u64>>,
    ) -> Result<Self> {
        let store = Arc::new(Mutex::new(AlwaysOnStore::open(data_dir.join("always_on"))?));
        let ring = RollingRing::new(DEFAULT_RING_CAPACITY_MS);
        let (status_tx, status) = watch::channel(AlwaysOnStatus::default());
        let (events, _) = broadcast::channel(128);
        let (commands, rx) = mpsc::channel(32);
        let shutdown = CancellationToken::new();
        let task = supervisor::Supervisor::spawn(
            Arc::clone(&store),
            ring,
            factory,
            backoff_override_ms,
            status_tx,
            events.clone(),
            rx,
            shutdown.clone(),
        );
        Ok(Self {
            store,
            commands,
            status,
            events,
            shutdown,
            task: Some(task),
        })
    }

    pub fn status(&self) -> AlwaysOnStatus {
        self.status.borrow().clone()
    }

    pub fn subscribe_events(&self) -> broadcast::Receiver<TimelineEvent> {
        self.events.subscribe()
    }

    pub async fn enable(&self, config: RuntimeConfig) -> Result<AlwaysOnStatus> {
        let (tx, rx) = oneshot::channel();
        self.commands
            .send(SupervisorCommand::Enable { config, reply: tx })
            .await
            .context("always-on supervisor stopped")?;
        rx.await.context("always-on enable cancelled")?
    }

    pub async fn disable(&self) -> Result<AlwaysOnStatus> {
        let (tx, rx) = oneshot::channel();
        self.commands
            .send(SupervisorCommand::Disable { reply: tx })
            .await
            .context("always-on supervisor stopped")?;
        rx.await.context("always-on disable cancelled")
    }

    pub async fn pause(&self, reason: impl Into<String>, user_initiated: bool) -> Result<AlwaysOnStatus> {
        let (tx, rx) = oneshot::channel();
        self.commands
            .send(SupervisorCommand::Pause {
                reason: reason.into(),
                user_initiated,
                reply: tx,
            })
            .await
            .context("always-on supervisor stopped")?;
        rx.await.context("always-on pause cancelled")
    }

    pub async fn resume(&self, config: RuntimeConfig) -> Result<AlwaysOnStatus> {
        let (tx, rx) = oneshot::channel();
        self.commands
            .send(SupervisorCommand::Resume { config, reply: tx })
            .await
            .context("always-on supervisor stopped")?;
        rx.await.context("always-on resume cancelled")?
    }

    pub async fn suspend(&self) -> Result<AlwaysOnStatus> {
        let (tx, rx) = oneshot::channel();
        self.commands
            .send(SupervisorCommand::Suspend { reply: tx })
            .await
            .context("always-on supervisor stopped")?;
        rx.await.context("always-on suspend cancelled")
    }

    pub async fn wake(&self, config: RuntimeConfig) -> Result<AlwaysOnStatus> {
        let (tx, rx) = oneshot::channel();
        self.commands
            .send(SupervisorCommand::Wake { config, reply: tx })
            .await
            .context("always-on supervisor stopped")?;
        rx.await.context("always-on wake cancelled")
    }

    pub async fn reconfigure(
        &self,
        config: RuntimeConfig,
        restart_capture: bool,
    ) -> Result<AlwaysOnStatus> {
        let (tx, rx) = oneshot::channel();
        self.commands
            .send(SupervisorCommand::Reconfigure {
                config,
                restart_capture,
                reply: tx,
            })
            .await
            .context("always-on supervisor stopped")?;
        rx.await.context("always-on reconfigure cancelled")
    }

    pub async fn begin_mark(&self, preroll_ms: u64) -> Result<StartedMark> {
        let (tx, rx) = oneshot::channel();
        self.commands
            .send(SupervisorCommand::BeginMark {
                preroll_ms,
                reply: tx,
            })
            .await
            .context("always-on supervisor stopped")?;
        rx.await.context("always-on begin_mark cancelled")?
    }

    pub async fn end_mark(&self, mark_id: u64) -> Option<(u64, u64)> {
        let (tx, rx) = oneshot::channel();
        self.commands
            .send(SupervisorCommand::EndMark { mark_id, reply: tx })
            .await
            .ok()?;
        rx.await.ok().flatten()
    }

    pub fn end_mark_nonblocking(&self, mark_id: u64) {
        let (tx, _rx) = oneshot::channel();
        if self
            .commands
            .try_send(SupervisorCommand::EndMark { mark_id, reply: tx })
            .is_err()
        {
            let commands = self.commands.clone();
            tokio::spawn(async move {
                let (tx, _rx) = oneshot::channel();
                let _ = commands
                    .send(SupervisorCommand::EndMark { mark_id, reply: tx })
                    .await;
            });
        }
    }

    pub async fn clear_storage(&self) -> Result<AlwaysOnStatus> {
        let (tx, rx) = oneshot::channel();
        self.commands
            .send(SupervisorCommand::ClearStorage { reply: tx })
            .await
            .context("always-on supervisor stopped")?;
        rx.await.context("always-on clear_storage cancelled")?
    }

    pub fn extract_pcm_range(
        &self,
        start_unix_ms: u64,
        end_unix_ms: u64,
    ) -> Result<AudioRangeSlice> {
        let mut store = self.store.lock().unwrap();
        store.extract_pcm_range(start_unix_ms, end_unix_ms)
    }

    pub fn write_slice_wav(&self, slice: &AudioRangeSlice, destination: &Path) -> Result<()> {
        let store = self.store.lock().unwrap();
        store.write_slice_wav(slice, destination)
    }

    pub fn record_span(&self, span: MarkedSpan) -> Result<()> {
        {
            let mut store = self.store.lock().unwrap();
            store.record_span(&span)?;
        }
        let _ = self.events.send(TimelineEvent::SpanRecorded(span));
        Ok(())
    }

    pub fn list_segments(
        &self,
        start_unix_ms: Option<u64>,
        end_unix_ms: Option<u64>,
        limit: usize,
    ) -> Result<Vec<TimelineSegment>> {
        let mut store = self.store.lock().unwrap();
        store.list_segments(start_unix_ms, end_unix_ms, limit)
    }

    pub fn list_spans(
        &self,
        start_unix_ms: Option<u64>,
        end_unix_ms: Option<u64>,
        limit: usize,
    ) -> Result<Vec<MarkedSpan>> {
        let store = self.store.lock().unwrap();
        store.list_spans(start_unix_ms, end_unix_ms, limit)
    }

    pub fn list_events(&self, limit: usize) -> Result<Vec<TimelineEventRecord>> {
        let store = self.store.lock().unwrap();
        store.list_events(limit)
    }

    pub fn storage_summary(&self) -> Result<StorageSummary> {
        let store = self.store.lock().unwrap();
        store.storage_summary()
    }

    pub async fn shutdown(&mut self) {
        let (tx, rx) = oneshot::channel();
        if self
            .commands
            .send(SupervisorCommand::Shutdown { reply: tx })
            .await
            .is_ok()
        {
            let _ = tokio::time::timeout(Duration::from_secs(2), rx).await;
        }
        self.shutdown.cancel();
        if let Some(task) = self.task.take() {
            let _ = tokio::time::timeout(Duration::from_secs(2), task).await;
        }
    }
}

impl Drop for AlwaysOnController {
    fn drop(&mut self) {
        self.shutdown.cancel();
    }
}

pub fn public_status_json(status: &AlwaysOnStatus) -> Value {
    json!({
        "enabled": status.enabled,
        "state": status.state.as_str(),
        "capturing": status.state.is_capturing(),
        "paused": status.paused,
        "pause_reason": status.pause_reason,
        "suspended": status.suspended,
        "device_name": status.device_name,
        "bluetooth_advisory": status.bluetooth_advisory,
        "recovery_attempts": status.recovery_attempts,
        "last_error": status.last_error,
        "live_rms": status.live_rms,
        "speech_active": status.speech_active,
        "active_segment_duration_ms": status.active_segment_duration_ms,
        "mark_active": status.mark_active,
        "mark_start_unix_ms": status.mark_start_unix_ms,
        "retention_hours": status.retention.retention_hours,
        "max_storage_mb": status.retention.max_storage_mb,
        "segment_seconds": status.retention.segment_seconds,
        "preroll_ms": status.preroll_ms,
        "storage": {
            "total_bytes": status.storage.total_bytes,
            "segment_count": status.storage.segment_count,
            "sealed_segment_count": status.storage.sealed_segment_count,
            "span_count": status.storage.span_count,
            "oldest_unix_ms": status.storage.oldest_unix_ms,
            "newest_unix_ms": status.storage.newest_unix_ms,
            "total_duration_ms": status.storage.total_duration_ms,
            "total_speech_ms": status.storage.total_speech_ms,
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::Bytes;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct ScriptedFactory {
        opens: Arc<AtomicUsize>,
        fail_first_n_reopens: usize,
        drop_after_frames: usize,
    }

    impl CaptureFactory for ScriptedFactory {
        fn open(&self, _source: Source) -> BoxFuture<'static, Result<Box<dyn CaptureStream>>> {
            let open_num = self.opens.fetch_add(1, Ordering::SeqCst);
            let fail_until = self.fail_first_n_reopens;
            let drop_after = self.drop_after_frames;
            Box::pin(async move {
                if open_num >= 1 && open_num <= fail_until {
                    anyhow::bail!("simulated device still reconnecting");
                }
                let (tx, rx) = mpsc::channel(64);
                let stop = CancellationToken::new();
                let stop_clone = stop.clone();
                tokio::spawn(async move {
                    let _ = tx.send(CaptureEvent::Ready).await;
                    let mut sent = 0usize;
                    let block = Bytes::from(vec![0x10u8; 1280]); // 40ms
                    while !stop_clone.is_cancelled() {
                        if open_num == 0 && drop_after > 0 && sent >= drop_after {
                            let _ = tx.send(CaptureEvent::Discontinuity).await;
                            let _ = tx.send(CaptureEvent::End).await;
                            break;
                        }
                        if tx
                            .send(CaptureEvent::Pcm {
                                bytes: block.clone(),
                                rms: 0.04,
                                produced_at: tokio::time::Instant::now(),
                            })
                            .await
                            .is_err()
                        {
                            break;
                        }
                        sent += 1;
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                });
                Ok(ChannelCaptureStream::boxed(rx, stop))
            })
        }
    }

    #[tokio::test]
    async fn supervisor_recovers_after_device_interruption_and_backoff() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let opens = Arc::new(AtomicUsize::new(0));
        let factory = Arc::new(ScriptedFactory {
            opens: Arc::clone(&opens),
            fail_first_n_reopens: 1,
            drop_after_frames: 4,
        });
        let mut controller =
            AlwaysOnController::open(dir.path(), factory, Some(vec![10, 10, 20]))?;
        let mut events = controller.subscribe_events();
        let cfg = RuntimeConfig {
            source: Source::Stream,
            device_name: "Synthetic USB Mic".into(),
            bluetooth_advisory: false,
            policy: RetentionPolicy {
                retention_hours: 24,
                max_storage_mb: 128,
                segment_seconds: 60,
            },
            preroll_ms: 150,
        };
        let status = controller.enable(cfg).await?;
        assert_eq!(status.state, AlwaysOnState::Listening);

        let mut saw_interrupted = false;
        let mut saw_recovered = false;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while tokio::time::Instant::now() < deadline && !(saw_interrupted && saw_recovered) {
            if let Ok(Ok(ev)) =
                tokio::time::timeout(Duration::from_millis(200), events.recv()).await
            {
                match ev {
                    TimelineEvent::DeviceInterrupted { .. } => saw_interrupted = true,
                    TimelineEvent::DeviceRecovered { .. } => saw_recovered = true,
                    _ => {}
                }
            }
        }
        assert!(saw_interrupted, "expected DeviceInterrupted event");
        assert!(saw_recovered, "expected DeviceRecovered event");
        assert!(opens.load(Ordering::SeqCst) >= 3);
        assert_eq!(controller.status().state, AlwaysOnState::Listening);

        // First segment before disconnect was sealed with discontinuity=true.
        let segments = controller.list_segments(None, None, 10)?;
        assert!(segments.iter().any(|s| s.status == "sealed" && s.discontinuity));

        controller.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn supervisor_handles_pause_resume_suspend_wake_and_mark_tap() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let opens = Arc::new(AtomicUsize::new(0));
        let factory = Arc::new(ScriptedFactory {
            opens: Arc::clone(&opens),
            fail_first_n_reopens: 0,
            drop_after_frames: 0,
        });
        let mut controller =
            AlwaysOnController::open(dir.path(), factory, Some(vec![10]))?;
        let cfg = RuntimeConfig {
            source: Source::Stream,
            device_name: "Synthetic Built-in Mic".into(),
            bluetooth_advisory: false,
            policy: RetentionPolicy::default(),
            preroll_ms: 120,
        };
        controller.enable(cfg.clone()).await?;
        tokio::time::sleep(Duration::from_millis(60)).await;

        // Begin mark -> get preroll + live frames while state is Marking.
        let mut mark = controller.begin_mark(120).await?;
        assert_eq!(controller.status().state, AlwaysOnState::Marking);
        assert!(!mark.preroll.is_empty(), "expected non-empty preroll");
        let live = tokio::time::timeout(Duration::from_millis(200), mark.rx.recv())
            .await?
            .expect("live frame");
        assert!(matches!(live, LiveTapEvent::Pcm(_)));

        let range = controller.end_mark(mark.mark_id).await.expect("mark range");
        assert!(range.1 >= range.0);
        assert_eq!(controller.status().state, AlwaysOnState::Listening);

        // Suspend on sleep/lock -> stops stream.
        let st = controller.suspend().await?;
        assert_eq!(st.state, AlwaysOnState::Suspended);
        assert!(st.suspended);

        // Wake -> resumes automatically.
        let st = controller.wake(cfg.clone()).await?;
        assert_eq!(st.state, AlwaysOnState::Listening);
        assert!(!st.suspended);

        // User pause -> stays paused across suspend/wake!
        let st = controller.pause("user", true).await?;
        assert_eq!(st.state, AlwaysOnState::Paused);
        controller.suspend().await?;
        let st = controller.wake(cfg.clone()).await?;
        assert_eq!(st.state, AlwaysOnState::Paused);

        // Explicit resume -> listening again.
        let st = controller.resume(cfg).await?;
        assert_eq!(st.state, AlwaysOnState::Listening);

        controller.shutdown().await;
        Ok(())
    }
}
