// SPDX-License-Identifier: GPL-3.0-only
//! Long-running Always-On capture supervisor: lifecycle, rollover, device recovery, and mark taps.
use super::{
    AlwaysOnState, AlwaysOnStatus, CaptureFactory, TimelineEvent,
    ring::{LiveTapEvent, LiveTapGuard, PcmFrame, RollingRing},
    store::{AlwaysOnStore, RetentionPolicy, unix_now_ms},
};
use anyhow::{Context, Result, ensure};
use serde_json::json;
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::sync::{broadcast, mpsc, oneshot, watch};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
use vocal_more_core::{
    audio::{CaptureEvent, Source},
    runtime::SPEECH_RMS_THRESHOLD,
};

const DEFAULT_BACKOFF_MS: &[u64] = &[250, 500, 1_000, 2_000, 5_000, 10_000];
const MAX_CONSECUTIVE_RECOVERY_FAILURES: u32 = 12;

#[derive(Clone)]
pub struct RuntimeConfig {
    pub source: Source,
    pub device_name: String,
    pub bluetooth_advisory: bool,
    pub policy: RetentionPolicy,
    pub preroll_ms: u64,
}

pub enum SupervisorCommand {
    Enable {
        config: RuntimeConfig,
        reply: oneshot::Sender<Result<AlwaysOnStatus>>,
    },
    Disable {
        reply: oneshot::Sender<AlwaysOnStatus>,
    },
    Pause {
        reason: String,
        user_initiated: bool,
        reply: oneshot::Sender<AlwaysOnStatus>,
    },
    Resume {
        config: RuntimeConfig,
        reply: oneshot::Sender<Result<AlwaysOnStatus>>,
    },
    Suspend {
        reply: oneshot::Sender<AlwaysOnStatus>,
    },
    Wake {
        config: RuntimeConfig,
        reply: oneshot::Sender<AlwaysOnStatus>,
    },
    Reconfigure {
        config: RuntimeConfig,
        restart_capture: bool,
        reply: oneshot::Sender<AlwaysOnStatus>,
    },
    BeginMark {
        preroll_ms: u64,
        reply: oneshot::Sender<Result<StartedMark>>,
    },
    EndMark {
        mark_id: u64,
        reply: oneshot::Sender<Option<(u64, u64)>>,
    },
    ClearStorage {
        reply: oneshot::Sender<Result<AlwaysOnStatus>>,
    },
    Shutdown {
        reply: oneshot::Sender<()>,
    },
}

pub struct StartedMark {
    pub mark_id: u64,
    pub press_unix_ms: u64,
    pub audio_start_unix_ms: u64,
    pub preroll: Vec<PcmFrame>,
    pub rx: mpsc::Receiver<LiveTapEvent>,
    pub guard: LiveTapGuard,
}

struct ActiveMark {
    id: u64,
    start_unix_ms: u64,
}

pub struct Supervisor {
    store: Arc<Mutex<AlwaysOnStore>>,
    ring: Arc<RollingRing>,
    factory: Arc<dyn CaptureFactory>,
    backoff_ms: Vec<u64>,
    status_tx: watch::Sender<AlwaysOnStatus>,
    events_tx: broadcast::Sender<TimelineEvent>,
    rx: mpsc::Receiver<SupervisorCommand>,
    shutdown: CancellationToken,

    enabled: bool,
    user_paused: bool,
    pause_reason: Option<String>,
    suspended: bool,
    config: Option<RuntimeConfig>,
    session_id: String,
    active_mark: Option<ActiveMark>,
    recovery_attempts: u32,
    last_error: Option<String>,
    last_rms: f64,
    speech_active: bool,
    stream: Option<Box<dyn super::CaptureStream>>,
    reconnect_deadline: Option<tokio::time::Instant>,
}

impl Supervisor {
    #[allow(clippy::too_many_arguments)]
    pub fn spawn(
        store: Arc<Mutex<AlwaysOnStore>>,
        ring: Arc<RollingRing>,
        factory: Arc<dyn CaptureFactory>,
        backoff_override_ms: Option<Vec<u64>>,
        status_tx: watch::Sender<AlwaysOnStatus>,
        events_tx: broadcast::Sender<TimelineEvent>,
        rx: mpsc::Receiver<SupervisorCommand>,
        shutdown: CancellationToken,
    ) -> tokio::task::JoinHandle<()> {
        let supervisor = Self {
            store,
            ring,
            factory,
            backoff_ms: backoff_override_ms.unwrap_or_else(|| DEFAULT_BACKOFF_MS.to_vec()),
            status_tx,
            events_tx,
            rx,
            shutdown,
            enabled: false,
            user_paused: false,
            pause_reason: None,
            suspended: false,
            config: None,
            session_id: Uuid::new_v4().to_string(),
            active_mark: None,
            recovery_attempts: 0,
            last_error: None,
            last_rms: 0.0,
            speech_active: false,
            stream: None,
            reconnect_deadline: None,
        };
        tokio::spawn(supervisor.run())
    }

    async fn run(mut self) {
        self.publish_status(AlwaysOnState::Disabled);
        loop {
            let reconnect_sleep = async {
                match self.reconnect_deadline {
                    Some(deadline) => tokio::time::sleep_until(deadline).await,
                    None => std::future::pending::<()>().await,
                }
            };
            tokio::select! {
                biased;
                _ = self.shutdown.cancelled() => {
                    self.stop_stream_and_seal(false);
                    self.publish_status(AlwaysOnState::Disabled);
                    break;
                }
                cmd = self.rx.recv() => {
                    let Some(cmd) = cmd else {
                        self.stop_stream_and_seal(false);
                        break;
                    };
                    if !self.handle_command(cmd).await {
                        break;
                    }
                }
                () = reconnect_sleep => {
                    self.reconnect_deadline = None;
                    if self.should_be_capturing() {
                        let _ = self.attempt_open_stream(true).await;
                    }
                }
                event = async {
                    match self.stream.as_mut() {
                        Some(stream) => stream.recv().await,
                        None => std::future::pending::<Option<CaptureEvent>>().await,
                    }
                } => {
                    self.handle_capture_event(event).await;
                }
            }
        }
    }

    fn should_be_capturing(&self) -> bool {
        self.enabled && !self.user_paused && !self.suspended && self.config.is_some()
    }

    async fn handle_command(&mut self, cmd: SupervisorCommand) -> bool {
        match cmd {
            SupervisorCommand::Enable { config, reply } => {
                self.enabled = true;
                self.user_paused = false;
                self.pause_reason = None;
                self.last_error = None;
                self.recovery_attempts = 0;
                self.config = Some(config);
                self.session_id = Uuid::new_v4().to_string();
                let res = if self.suspended {
                    self.publish_status(AlwaysOnState::Suspended);
                    Ok(self.current_status())
                } else {
                    self.attempt_open_stream(false).await
                };
                let _ = reply.send(res);
            }
            SupervisorCommand::Disable { reply } => {
                self.enabled = false;
                self.user_paused = false;
                self.pause_reason = None;
                self.active_mark = None;
                self.reconnect_deadline = None;
                self.recovery_attempts = 0;
                self.last_error = None;
                self.stop_stream_and_seal(false);
                self.ring.clear();
                self.record_event("stopped", json!({}));
                self.publish_status(AlwaysOnState::Disabled);
                let _ = reply.send(self.current_status());
            }
            SupervisorCommand::Pause {
                reason,
                user_initiated,
                reply,
            } => {
                if self.enabled {
                    self.user_paused = true;
                    self.pause_reason = Some(reason.clone());
                    self.reconnect_deadline = None;
                    self.active_mark = None;
                    self.stop_stream_and_seal(false);
                    self.ring.clear();
                    self.record_event(
                        "paused",
                        json!({"reason": reason, "user_initiated": user_initiated}),
                    );
                    self.publish_status(AlwaysOnState::Paused);
                }
                let _ = reply.send(self.current_status());
            }
            SupervisorCommand::Resume { config, reply } => {
                self.config = Some(config);
                if !self.enabled {
                    self.enabled = true;
                }
                self.user_paused = false;
                self.pause_reason = None;
                self.last_error = None;
                self.recovery_attempts = 0;
                self.session_id = Uuid::new_v4().to_string();
                let res = if self.suspended {
                    self.publish_status(AlwaysOnState::Suspended);
                    Ok(self.current_status())
                } else {
                    self.record_event("resumed", json!({}));
                    self.attempt_open_stream(false).await
                };
                let _ = reply.send(res);
            }
            SupervisorCommand::Suspend { reply } => {
                self.suspended = true;
                self.reconnect_deadline = None;
                if self.enabled {
                    self.stop_stream_and_seal(false);
                    self.ring.clear();
                    self.record_event("suspended", json!({"reason": "sleep_or_lock"}));
                    self.publish_status(AlwaysOnState::Suspended);
                }
                let _ = reply.send(self.current_status());
            }
            SupervisorCommand::Wake { config, reply } => {
                self.suspended = false;
                self.config = Some(config);
                if self.enabled && !self.user_paused {
                    self.recovery_attempts = 0;
                    self.last_error = None;
                    self.record_event("resumed", json!({"reason": "wake"}));
                    let _ = self.attempt_open_stream(true).await;
                } else if self.enabled && self.user_paused {
                    self.publish_status(AlwaysOnState::Paused);
                } else {
                    self.publish_status(AlwaysOnState::Disabled);
                }
                let _ = reply.send(self.current_status());
            }
            SupervisorCommand::Reconfigure {
                config,
                restart_capture,
                reply,
            } => {
                let policy = config.policy;
                self.config = Some(config);
                self.run_retention(policy);
                if restart_capture && self.should_be_capturing() {
                    self.stop_stream_and_seal(false);
                    self.ring.clear();
                    let _ = self.attempt_open_stream(true).await;
                } else {
                    let state = self.status_tx.borrow().state;
                    self.publish_status(state);
                }
                let _ = reply.send(self.current_status());
            }
            SupervisorCommand::BeginMark { preroll_ms, reply } => {
                let res = self.begin_mark(preroll_ms);
                let _ = reply.send(res);
            }
            SupervisorCommand::EndMark { mark_id, reply } => {
                let result = self.end_mark(mark_id);
                let _ = reply.send(result);
            }
            SupervisorCommand::ClearStorage { reply } => {
                let was_capturing = self.stream.is_some();
                if was_capturing {
                    self.stop_stream_and_seal(false);
                }
                self.ring.clear();
                let res = {
                    let mut store = self.store.lock().unwrap();
                    store.clear_all()
                };
                if let Err(error) = res {
                    let _ = reply.send(Err(error));
                } else {
                    if was_capturing && self.should_be_capturing() {
                        let _ = self.attempt_open_stream(true).await;
                    } else {
                        let state = self.status_tx.borrow().state;
                        self.publish_status(state);
                    }
                    let _ = reply.send(Ok(self.current_status()));
                }
            }
            SupervisorCommand::Shutdown { reply } => {
                self.stop_stream_and_seal(false);
                self.ring.clear();
                self.publish_status(AlwaysOnState::Disabled);
                let _ = reply.send(());
                return false;
            }
        }
        true
    }

    async fn attempt_open_stream(&mut self, recoverable: bool) -> Result<AlwaysOnStatus> {
        let config = self
            .config
            .clone()
            .context("always-on runtime config missing")?;
        self.stop_stream_and_seal(false);
        self.publish_status(if self.recovery_attempts > 0 {
            AlwaysOnState::Recovering
        } else {
            AlwaysOnState::Starting
        });
        match self.factory.open(config.source.clone()).await {
            Ok(stream) => {
                let was_recovering = self.recovery_attempts > 0;
                self.stream = Some(stream);
                self.recovery_attempts = 0;
                self.last_error = None;
                self.reconnect_deadline = None;
                self.run_retention(config.policy);
                if was_recovering {
                    self.record_event(
                        "device_recovered",
                        json!({"device_name": config.device_name}),
                    );
                    let _ = self.events_tx.send(TimelineEvent::DeviceRecovered {
                        unix_ms: unix_now_ms(),
                        device_name: config.device_name.clone(),
                    });
                } else {
                    self.record_event("started", json!({"device_name": config.device_name}));
                }
                let next_state = if self.active_mark.is_some() {
                    AlwaysOnState::Marking
                } else {
                    AlwaysOnState::Listening
                };
                self.publish_status(next_state);
                Ok(self.current_status())
            }
            Err(error) => {
                let message = error.to_string();
                self.last_error = Some(message.clone());
                if recoverable && self.recovery_attempts < MAX_CONSECUTIVE_RECOVERY_FAILURES {
                    self.schedule_recovery(&message);
                    Ok(self.current_status())
                } else {
                    self.reconnect_deadline = None;
                    self.publish_status(AlwaysOnState::Error);
                    Err(error)
                }
            }
        }
    }

    async fn handle_capture_event(&mut self, event: Option<CaptureEvent>) {
        let Some(event) = event else {
            // Stream closed unexpectedly.
            self.stream = None;
            self.ring.notify_discontinuity();
            self.seal_active_and_emit(true);
            if self.should_be_capturing() {
                self.schedule_recovery("audio stream ended unexpectedly");
            }
            return;
        };
        match event {
            CaptureEvent::Ready => {
                let next_state = if self.active_mark.is_some() {
                    AlwaysOnState::Marking
                } else {
                    AlwaysOnState::Listening
                };
                self.publish_status(next_state);
            }
            CaptureEvent::Pcm { bytes, rms, .. } => {
                let Some(config) = self.config.clone() else {
                    return;
                };
                let wall_ms = unix_now_ms();
                let outcome = {
                    let mut store = self.store.lock().unwrap();
                    store.append_pcm(
                        &self.session_id,
                        wall_ms,
                        &bytes,
                        rms,
                        &config.device_name,
                        config.policy.segment_target_bytes(),
                    )
                };
                match outcome {
                    Ok(outcome) => {
                        self.last_rms = rms;
                        self.speech_active = rms >= SPEECH_RMS_THRESHOLD;
                        self.ring.push(PcmFrame {
                            start_unix_ms: outcome.frame_start_unix_ms,
                            end_unix_ms: outcome.frame_end_unix_ms,
                            bytes,
                            rms,
                        });
                        if let Some(sealed) = outcome.sealed {
                            let _ = self.events_tx.send(TimelineEvent::SegmentSealed(sealed));
                            self.run_retention(config.policy);
                            let state = if self.active_mark.is_some() {
                                AlwaysOnState::Marking
                            } else {
                                AlwaysOnState::Listening
                            };
                            self.publish_status(state);
                        } else {
                            // Lightweight in-place live RMS update without full SQLite scan every 40ms.
                            self.status_tx.send_modify(|s| {
                                s.live_rms = rms;
                                s.speech_active = self.speech_active;
                                s.active_segment_duration_ms = outcome.active_segment_duration_ms;
                            });
                        }
                    }
                    Err(error) => {
                        let msg = format!("always-on storage write failed: {error}");
                        self.last_error = Some(msg.clone());
                        self.stop_stream_and_seal(true);
                        self.publish_status(AlwaysOnState::Error);
                    }
                }
            }
            CaptureEvent::Discontinuity => {
                self.ring.notify_discontinuity();
                self.seal_active_and_emit(true);
                self.record_event("device_interrupted", json!({"reason": "route_change"}));
                let _ = self.events_tx.send(TimelineEvent::DeviceInterrupted {
                    unix_ms: unix_now_ms(),
                    reason: "route_change".into(),
                });
            }
            CaptureEvent::End => {
                self.stream = None;
                self.seal_active_and_emit(true);
                if self.should_be_capturing() {
                    self.schedule_recovery("audio route changed; reconnecting");
                }
            }
            CaptureEvent::Fault(message) => {
                self.stream = None;
                self.ring.notify_discontinuity();
                self.seal_active_and_emit(true);
                self.record_event("device_interrupted", json!({"reason": message}));
                let _ = self.events_tx.send(TimelineEvent::DeviceInterrupted {
                    unix_ms: unix_now_ms(),
                    reason: message.clone(),
                });
                if self.should_be_capturing() {
                    self.schedule_recovery(&message);
                }
            }
        }
    }

    fn begin_mark(&mut self, preroll_ms: u64) -> Result<StartedMark> {
        ensure!(
            self.enabled && !self.user_paused && !self.suspended && self.stream.is_some(),
            "always-on capture is not currently listening"
        );
        ensure!(self.active_mark.is_none(), "a mark window is already active");
        let press_unix_ms = unix_now_ms();
        let (guard, preroll, rx) = self.ring.attach_tap(preroll_ms);
        let audio_start_unix_ms = preroll
            .first()
            .map(|f| f.start_unix_ms)
            .unwrap_or(press_unix_ms);
        let mark_id = guard.id();
        self.active_mark = Some(ActiveMark {
            id: mark_id,
            start_unix_ms: audio_start_unix_ms,
        });
        self.record_event(
            "mark_started",
            json!({
                "mark_id": mark_id,
                "press_unix_ms": press_unix_ms,
                "audio_start_unix_ms": audio_start_unix_ms,
                "preroll_frames": preroll.len(),
            }),
        );
        self.publish_status(AlwaysOnState::Marking);
        Ok(StartedMark {
            mark_id,
            press_unix_ms,
            audio_start_unix_ms,
            preroll,
            rx,
            guard,
        })
    }

    fn end_mark(&mut self, mark_id: u64) -> Option<(u64, u64)> {
        let active = self.active_mark.as_ref()?;
        if active.id != mark_id {
            return None;
        }
        let active = self.active_mark.take().unwrap();
        self.ring.detach_tap(mark_id);
        let end_unix_ms = self
            .ring
            .latest_end_unix_ms()
            .unwrap_or_else(unix_now_ms)
            .max(active.start_unix_ms);
        self.record_event(
            "mark_ended",
            json!({
                "mark_id": mark_id,
                "start_unix_ms": active.start_unix_ms,
                "end_unix_ms": end_unix_ms,
            }),
        );
        if self.stream.is_some() && self.should_be_capturing() {
            self.publish_status(AlwaysOnState::Listening);
        }
        Some((active.start_unix_ms, end_unix_ms))
    }

    fn schedule_recovery(&mut self, reason: &str) {
        self.last_error = Some(reason.to_owned());
        self.recovery_attempts = self.recovery_attempts.saturating_add(1);
        if self.recovery_attempts > MAX_CONSECUTIVE_RECOVERY_FAILURES {
            self.reconnect_deadline = None;
            self.publish_status(AlwaysOnState::Error);
            return;
        }
        let idx = (self.recovery_attempts as usize - 1).min(self.backoff_ms.len().saturating_sub(1));
        let delay_ms = self.backoff_ms.get(idx).copied().unwrap_or(1_000);
        self.reconnect_deadline = Some(tokio::time::Instant::now() + Duration::from_millis(delay_ms));
        self.publish_status(AlwaysOnState::Recovering);
    }

    fn stop_stream_and_seal(&mut self, discontinuity: bool) {
        if let Some(stream) = self.stream.take() {
            stream.stop();
        }
        self.ring.notify_stream_ended();
        self.seal_active_and_emit(discontinuity);
    }

    fn seal_active_and_emit(&mut self, discontinuity: bool) {
        let sealed = {
            let mut store = self.store.lock().unwrap();
            store.seal_active(discontinuity).ok().flatten()
        };
        if let Some(segment) = sealed {
            let _ = self.events_tx.send(TimelineEvent::SegmentSealed(segment));
            if let Some(config) = &self.config {
                self.run_retention(config.policy);
            }
        }
    }

    fn run_retention(&mut self, policy: RetentionPolicy) {
        let pinned = self
            .active_mark
            .as_ref()
            .map(|m| (m.start_unix_ms, unix_now_ms()));
        let report = {
            let mut store = self.store.lock().unwrap();
            store.prune_retention(unix_now_ms(), policy, pinned).ok()
        };
        if let Some(report) = report
            && report.deleted_segments > 0
        {
            let _ = self.events_tx.send(TimelineEvent::RetentionPruned(report));
        }
    }

    fn record_event(&self, kind: &str, detail: serde_json::Value) {
        if let Ok(mut store) = self.store.lock() {
            let _ = store.record_event(unix_now_ms(), kind, &detail);
        }
    }

    fn current_status(&self) -> AlwaysOnStatus {
        self.status_tx.borrow().clone()
    }

    fn publish_status(&self, state: AlwaysOnState) {
        let (summary, active_ms) = {
            let store = self.store.lock().unwrap();
            (
                store.storage_summary().unwrap_or_default(),
                store.active_segment_duration_ms(),
            )
        };
        let config = self.config.as_ref();
        let next = AlwaysOnStatus {
            enabled: self.enabled,
            state,
            paused: self.user_paused,
            pause_reason: self.pause_reason.clone(),
            suspended: self.suspended,
            device_name: config.map(|c| c.device_name.clone()).unwrap_or_default(),
            bluetooth_advisory: config.is_some_and(|c| c.bluetooth_advisory),
            recovery_attempts: self.recovery_attempts,
            last_error: self.last_error.clone(),
            live_rms: if matches!(state, AlwaysOnState::Listening | AlwaysOnState::Marking) {
                self.last_rms
            } else {
                0.0
            },
            speech_active: matches!(state, AlwaysOnState::Listening | AlwaysOnState::Marking)
                && self.speech_active,
            active_segment_duration_ms: active_ms,
            mark_active: self.active_mark.is_some(),
            mark_start_unix_ms: self.active_mark.as_ref().map(|m| m.start_unix_ms),
            storage: summary,
            retention: config.map(|c| c.policy).unwrap_or_default(),
            preroll_ms: config.map(|c| c.preroll_ms).unwrap_or(150),
        };
        let changed = self.status_tx.borrow().state != next.state
            || self.status_tx.borrow().enabled != next.enabled
            || self.status_tx.borrow().paused != next.paused
            || self.status_tx.borrow().suspended != next.suspended
            || self.status_tx.borrow().last_error != next.last_error
            || self.status_tx.borrow().storage.segment_count != next.storage.segment_count
            || self.status_tx.borrow().storage.span_count != next.storage.span_count
            || self.status_tx.borrow().bluetooth_advisory != next.bluetooth_advisory;
        self.status_tx.send_replace(next.clone());
        if changed {
            let _ = self.events_tx.send(TimelineEvent::StateChanged(next));
        }
    }
}
