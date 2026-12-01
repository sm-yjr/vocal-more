// SPDX-License-Identifier: GPL-3.0-only
//! Opt-in, content-free latency diagnostics. No audio, text, paths or credentials.
use std::{
    io::{self, Write},
    sync::{
        LazyLock, OnceLock,
        atomic::{AtomicUsize, Ordering},
        mpsc::{SyncSender, sync_channel},
    },
    thread,
    time::{Duration, Instant},
};

static ENABLED: LazyLock<bool> = LazyLock::new(|| {
    std::env::var_os("VOCAL_MORE_TRACE_TIMINGS").is_some_and(|value| value == "1")
});
static TRACE_SINK: OnceLock<TraceSink> = OnceLock::new();

fn trace_sink() -> &'static TraceSink {
    TRACE_SINK.get_or_init(|| TraceSink::with_writer(256, io::stderr()))
}

pub fn enabled() -> bool {
    *ENABLED
}

/// Starts the trace worker at startup when timing diagnostics are enabled.
pub fn init() {
    if *ENABLED {
        trace_sink();
    }
}

/// Milliseconds since the first call in this process, independent of wall time.
pub fn monotonic_ms() -> u64 {
    static START: OnceLock<Instant> = OnceLock::new();
    START
        .get_or_init(Instant::now)
        .elapsed()
        .as_millis()
        .try_into()
        .unwrap_or(u64::MAX)
}

#[derive(Clone, Copy)]
pub enum Stage {
    HotkeyToMain,
    MainToBackend,
    BackendToMain,
    BackendRequest,
    CapsuleShow,
    CapsulePresented,
    AudioSourceReady,
    NativeSample,
    FirstPcm,
    AsrReady,
    FinishToAsrDone,
    DurableCommit,
    FinishToFinalResult,
    ModelProcessing,
    AxCapture,
    NativePasteWait,
    NativePastePost,
    StateUiUpdate,
    PreviewUiUpdate,
    PhysicalEdge,
    AcceptedGeneration,
    ControlQueueWait,
    StopAdmitted,
    LastPcm,
    WavSealed,
    ProviderFinal,
    ResultDurable,
    ConfigWrite,
    DeviceEnum,
    AxProjection,
    PasteClaim,
    RecipientRead,
    QuitStart,
    QuitComplete,
}
impl Stage {
    fn name(self) -> &'static str {
        match self {
            Self::HotkeyToMain => "hotkey_to_main",
            Self::MainToBackend => "main_to_backend",
            Self::BackendToMain => "backend_to_main",
            Self::BackendRequest => "backend_request",
            Self::CapsuleShow => "hotkey_to_capsule",
            Self::CapsulePresented => "capsule_presented",
            Self::AudioSourceReady => "audio_source_ready",
            Self::NativeSample => "native_sample",
            Self::FirstPcm => "first_pcm",
            Self::AsrReady => "asr_ready",
            Self::FinishToAsrDone => "finish_to_asr_done",
            Self::DurableCommit => "durable_commit",
            Self::FinishToFinalResult => "finish_to_final_result",
            Self::ModelProcessing => "model_processing",
            Self::AxCapture => "ax_capture",
            Self::NativePasteWait => "native_paste_wait",
            Self::NativePastePost => "native_paste_post",
            Self::StateUiUpdate => "state_ui_update",
            Self::PreviewUiUpdate => "preview_ui_update",
            Self::PhysicalEdge => "physical_edge",
            Self::AcceptedGeneration => "accepted_generation",
            Self::ControlQueueWait => "control_queue_wait",
            Self::StopAdmitted => "stop_admitted",
            Self::LastPcm => "last_pcm",
            Self::WavSealed => "wav_sealed",
            Self::ProviderFinal => "provider_final",
            Self::ResultDurable => "result_durable",
            Self::ConfigWrite => "config_write",
            Self::DeviceEnum => "device_enum",
            Self::AxProjection => "ax_projection",
            Self::PasteClaim => "paste_claim",
            Self::RecipientRead => "recipient_read",
            Self::QuitStart => "quit_start",
            Self::QuitComplete => "quit_complete",
        }
    }
}

enum TraceEvent {
    Stage(Stage, Duration, u64),
    Timing(&'static str, Duration),
}

struct TraceSink {
    sender: SyncSender<TraceEvent>,
    dropped: AtomicUsize,
}

impl TraceSink {
    fn with_writer(capacity: usize, mut writer: impl Write + Send + 'static) -> Self {
        let (sender, receiver) = sync_channel(capacity);
        let _ = thread::Builder::new()
            .name("vocal-more-trace".into())
            .spawn(move || {
                let mut last_timestamp = 0;
                for event in receiver {
                    let _ = match event {
                        TraceEvent::Stage(stage, elapsed, timestamp) => {
                            // Concurrent producers can enqueue in a different
                            // order from their clock reads.
                            last_timestamp = last_timestamp.max(timestamp);
                            writeln!(
                                writer,
                                "vocal_more_timing stage={} elapsed_ms={:.3} timestamp_ms={last_timestamp}",
                                stage.name(),
                                elapsed.as_secs_f64() * 1000.0
                            )
                        }
                        TraceEvent::Timing(name, elapsed) => {
                            writeln!(
                                writer,
                                "[perf] {name} ms={:.3}",
                                elapsed.as_secs_f64() * 1000.0
                            )
                        }
                    };
                }
            });
        Self {
            sender,
            dropped: AtomicUsize::new(0),
        }
    }

    fn try_record(&self, event: TraceEvent) {
        if self.sender.try_send(event).is_err() {
            self.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }

    #[cfg(test)]
    fn dropped_count(&self) -> usize {
        self.dropped.load(Ordering::Relaxed)
    }
}

pub fn record(stage: Stage, elapsed: Duration) {
    if *ENABLED {
        trace_sink().try_record(TraceEvent::Stage(stage, elapsed, monotonic_ms()));
    }
}
pub struct Span {
    stage: Stage,
    start: Option<Instant>,
}
impl Span {
    pub fn new(stage: Stage) -> Self {
        Self {
            stage,
            start: (*ENABLED).then(Instant::now),
        }
    }
}
impl Drop for Span {
    fn drop(&mut self) {
        if let Some(start) = self.start {
            record(self.stage, start.elapsed());
        }
    }
}
pub struct Timing(&'static str, Option<Instant>);
impl Timing {
    pub fn new(name: &'static str) -> Self {
        let start = (*ENABLED
            && matches!(
                name,
                "core_metadata" | "core_seal" | "history_index" | "provider_close" | "workflow"
            ))
        .then(Instant::now);
        Self(name, start)
    }
}
impl Drop for Timing {
    fn drop(&mut self) {
        if let Some(started) = self.1 {
            trace_sink().try_record(TraceEvent::Timing(self.0, started.elapsed()));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{io, sync::mpsc, thread};

    #[test]
    fn init_is_safe_and_idempotent() {
        init();
        let sink = TRACE_SINK.get().map(std::ptr::from_ref);
        assert_eq!(sink.is_some(), *ENABLED);
        init();
        assert_eq!(sink, TRACE_SINK.get().map(std::ptr::from_ref));
    }

    #[test]
    fn timing_arms_only_for_approved_labels_when_enabled() {
        assert!(Timing::new("unapproved_label").1.is_none());
        for label in [
            "core_metadata",
            "core_seal",
            "history_index",
            "provider_close",
            "workflow",
        ] {
            let mut timing = Timing::new(label);
            assert_eq!(timing.1.take().is_some(), *ENABLED, "{label}");
        }
    }

    #[test]
    fn all_stage_names_are_lowercase_ascii_and_content_free() {
        for (stage, expected_name) in [
            (Stage::HotkeyToMain, "hotkey_to_main"),
            (Stage::MainToBackend, "main_to_backend"),
            (Stage::BackendToMain, "backend_to_main"),
            (Stage::BackendRequest, "backend_request"),
            (Stage::CapsuleShow, "hotkey_to_capsule"),
            (Stage::CapsulePresented, "capsule_presented"),
            (Stage::NativeSample, "native_sample"),
            (Stage::AudioSourceReady, "audio_source_ready"),
            (Stage::FirstPcm, "first_pcm"),
            (Stage::AsrReady, "asr_ready"),
            (Stage::FinishToAsrDone, "finish_to_asr_done"),
            (Stage::DurableCommit, "durable_commit"),
            (Stage::FinishToFinalResult, "finish_to_final_result"),
            (Stage::ModelProcessing, "model_processing"),
            (Stage::AxCapture, "ax_capture"),
            (Stage::NativePasteWait, "native_paste_wait"),
            (Stage::NativePastePost, "native_paste_post"),
            (Stage::StateUiUpdate, "state_ui_update"),
            (Stage::PreviewUiUpdate, "preview_ui_update"),
            (Stage::PhysicalEdge, "physical_edge"),
            (Stage::AcceptedGeneration, "accepted_generation"),
            (Stage::ControlQueueWait, "control_queue_wait"),
            (Stage::StopAdmitted, "stop_admitted"),
            (Stage::LastPcm, "last_pcm"),
            (Stage::WavSealed, "wav_sealed"),
            (Stage::ProviderFinal, "provider_final"),
            (Stage::ResultDurable, "result_durable"),
            (Stage::ConfigWrite, "config_write"),
            (Stage::DeviceEnum, "device_enum"),
            (Stage::AxProjection, "ax_projection"),
            (Stage::PasteClaim, "paste_claim"),
            (Stage::RecipientRead, "recipient_read"),
            (Stage::QuitStart, "quit_start"),
            (Stage::QuitComplete, "quit_complete"),
        ] {
            let name = stage.name();
            assert_eq!(name, expected_name);
            assert!(!name.is_empty());
            assert!(name.bytes().all(|b| b.is_ascii_lowercase() || b == b'_'));
        }
    }

    #[test]
    fn trace_sink_never_blocks_or_panics_when_queue_full_or_writer_errors() {
        struct FailingWriter {
            write_started: mpsc::SyncSender<()>,
            release: mpsc::Receiver<()>,
        }

        impl io::Write for FailingWriter {
            fn write(&mut self, _: &[u8]) -> io::Result<usize> {
                let _ = self.write_started.try_send(());
                let _ = self.release.recv();
                Err(io::ErrorKind::BrokenPipe.into())
            }

            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let (write_started, writes) = mpsc::sync_channel(1);
        let (release_writer, release) = mpsc::channel();
        let failing_writer = FailingWriter {
            write_started,
            release,
        };
        let sink = TraceSink::with_writer(4, failing_writer);
        let (done, completed) = mpsc::channel();
        let producer = thread::spawn(move || {
            for _ in 0..64 {
                sink.try_record(TraceEvent::Stage(Stage::FirstPcm, Duration::ZERO, 0));
            }
            done.send(sink.dropped_count()).unwrap();
        });

        let timeout = Duration::from_secs(5);
        writes.recv_timeout(timeout).unwrap();
        assert!(completed.recv_timeout(timeout).unwrap() > 0);
        drop(release_writer);
        writes.recv_timeout(timeout).unwrap();
        producer.join().unwrap();
    }

    #[test]
    fn monotonic_ms_is_non_decreasing() {
        let t1 = monotonic_ms();
        let t2 = monotonic_ms();
        assert!(t2 >= t1);
    }
}
