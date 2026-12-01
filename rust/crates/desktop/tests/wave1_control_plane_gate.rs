// SPDX-License-Identifier: GPL-3.0-only
//! Headless acceptance using the native key state machine and real desktop
//! bridge/backend. Physical time is replayed independently of queue timing.
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    path::{Path, PathBuf},
    process::Command,
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};
use vocal_more_backend::{
    application::Options,
    observation::{ProjectionOutcome, project_bounded},
    provider::Endpoints,
};
use vocal_more_core::audio::NativeAudio;
use vocal_more_desktop::{
    bridge::{
        BackendDriver, COMMAND_QUEUE_CAPACITY, CommandSink, ControlEvent, ControlIntent, Request,
        ShutdownFailures, UI_QUEUE_CAPACITY, UiEvent, UiReceivers,
    },
    platform::HotkeyReplay,
};

const GESTURES: u64 = 10_000;
const GESTURES_PER_PULSE: u64 = 500;
const STALL: Duration = Duration::from_millis(250);
const DEADLINE: Duration = Duration::from_secs(5);

struct Event {
    method: String,
    params: Value,
    queued_at: Instant,
}

struct Gate {
    driver: BackendDriver,
    sink: CommandSink,
    ui: UiReceivers,
    bulk: VecDeque<Request>,
    inbox: VecDeque<Event>,
    waits: Vec<Duration>,
}

impl Gate {
    fn start(options: Options) -> Result<Self> {
        let (driver, sink, ui) = BackendDriver::start(options)?;
        let mut gate = Self {
            driver,
            sink,
            ui,
            bulk: VecDeque::new(),
            inbox: VecDeque::new(),
            waits: Vec::new(),
        };
        gate.wait("initialization", |event| event.method == "initialized")?;
        Ok(gate)
    }

    fn receive(&self, deadline: Instant) -> Result<UiEvent> {
        loop {
            match self.ui.events.try_recv() {
                Ok(event) => return Ok(event),
                Err(async_channel::TryRecvError::Empty) if Instant::now() < deadline => {
                    thread::sleep(Duration::from_micros(100));
                }
                Err(error) => return Err(error.into()),
            }
        }
    }

    fn retain(&mut self, event: UiEvent) -> Result<()> {
        let UiEvent::Backend {
            method,
            params,
            queued_at,
        } = event
        else {
            bail!("unexpected bulk UI request");
        };
        match method.as_str() {
            // The stream carries no PCM. A hold still has to reach processing
            // and idle through the real finish path, without a provider call.
            "error" if params["message"] == "No audio captured" => return Ok(()),
            "error" | "rpc_error" | "backend_disconnected" | "resync" => {
                bail!("{method}: {params}")
            }
            "initialized" | "gesture_changed" => {}
            "rpc_response" if params["method"] != "status" => {}
            "state_changed" if matches!(params["state"].as_str(), Some("idle" | "processing")) => {}
            _ => return Ok(()),
        }
        self.inbox.push_back(Event {
            method,
            params,
            queued_at,
        });
        Ok(())
    }

    fn wait(&mut self, label: &str, matches: impl Fn(&Event) -> bool) -> Result<Event> {
        let deadline = Instant::now() + DEADLINE;
        loop {
            if let Some(index) = self.inbox.iter().position(&matches) {
                return Ok(self.inbox.remove(index).expect("indexed event"));
            }
            ensure!(Instant::now() < deadline, "timed out waiting for {label}");
            let event = self
                .receive(deadline)
                .with_context(|| format!("waiting for {label}"))?;
            self.retain(event)?;
        }
    }

    fn request(&mut self, method: &str, params: Value) -> Result<Request> {
        let id = self.sink.request_checked(method, params)?;
        let deadline = Instant::now() + DEADLINE;
        loop {
            let event = self.receive(deadline)?;
            if let UiEvent::Request(request) = event {
                ensure!(request.id == id, "unexpected bulk UI request ID");
                return Ok(request);
            }
            self.retain(event)?;
        }
    }

    fn response(&mut self, id: u64) -> Result<Event> {
        self.wait(&format!("request {id}"), |event| {
            event.method == "rpc_response" && event.params["request_id"] == id
        })
    }

    fn send_bulk(&mut self, method: &str, params: Value) -> Result<u64> {
        let request = self.request(method, params)?;
        let id = request.id;
        let deadline = Instant::now() + DEADLINE;
        while self.driver.bulk_queue_is_full() {
            let event = self.receive(deadline)?;
            self.retain(event)?;
        }
        self.driver.send(request);
        Ok(id)
    }

    fn saturate(&mut self) -> Result<()> {
        if self.bulk.len() <= COMMAND_QUEUE_CAPACITY {
            while let Ok(event) = self.ui.events.try_recv() {
                self.retain(event)?;
            }
            for _ in 0..4 * COMMAND_QUEUE_CAPACITY {
                let request = self.request("status", json!({}))?;
                self.bulk.push_back(request);
            }
        }
        // A full UI queue backpressures status replies. The bulk queue is
        // therefore filled with genuine pending RPCs, with no dropped filler.
        while self.sink.emit("gate_filler", Value::Null) {}
        while !self.driver.bulk_queue_is_full() {
            self.driver
                .send(self.bulk.pop_front().context("status reserve exhausted")?);
        }
        ensure!(self.ui.events.len() == UI_QUEUE_CAPACITY);
        Ok(())
    }

    fn forward_control(
        &mut self,
        replay: &mut HotkeyReplay,
        intent: ControlIntent,
    ) -> Result<(u64, Instant, u64)> {
        let id = self.sink.send_control(intent);
        let ControlEvent::Intent(intent, mut request) = self.ui.controls.try_recv()?;
        ensure!(request.id == id, "control FIFO changed");
        let admitted = request.admitted_at;
        let epoch = request.epoch;
        if let ControlIntent::EndHotkeyCapture { lease_id } = intent {
            self.waits.push(admitted.elapsed());
            replay.end_capture(lease_id);
        } else {
            if matches!(intent, ControlIntent::HotkeyPressed { .. }) {
                request.params["source"] = json!({"kind":"stream"});
            }
            self.driver.send_control(request);
        }
        ensure!(
            self.sink.take_overflow().is_none(),
            "unexpected queue rejection"
        );
        Ok((id, admitted, epoch))
    }

    fn control_response(&mut self, ticket: (u64, Instant, u64)) -> Result<Event> {
        let event = self.response(ticket.0)?;
        ensure!(
            event.params["_ui_epoch"] == ticket.2,
            "reply lost control epoch"
        );
        // Enqueuing a reply follows driver dequeue and actor handling. This
        // conservatively bounds both real queue hops, including driver stalls.
        self.waits.push(event.queued_at.duration_since(ticket.1));
        Ok(event)
    }

    fn finish(self) -> Result<Vec<Duration>> {
        self.driver.close();
        let deadline = Instant::now() + DEADLINE;
        while !self.driver.finished() {
            ensure!(Instant::now() < deadline, "backend shutdown stranded");
            thread::sleep(Duration::from_millis(1));
        }
        ensure!(self.driver.shutdown_failures() == ShutdownFailures::default());
        Ok(self.waits)
    }
}

fn install_slow_devices(root: &Path) -> Result<(NativeAudio, PathBuf)> {
    let core = Path::new(env!("CARGO_MANIFEST_DIR")).join("../core");
    let source = root.join("slow_devices.c");
    let library = root.join("slow_devices.dylib");
    let entered = root.join("device-entered");
    std::fs::write(
        &source,
        format!(
            r#"
#define vm_audio_list_devices fixture_list_devices
#include "native_fixture.c"
#undef vm_audio_list_devices
#include <errno.h>

int32_t vm_audio_list_devices(char *buffer, size_t capacity) {{
    if (vm_test_enumerations() != 0) {{
        FILE *marker = fopen({entered:?}, "ab");
        if (!marker) return -1;
        fputc('x', marker);
        if (fclose(marker) != 0) return -1;
        struct timespec delay = {{0, {stall_ns}}};
        while (nanosleep(&delay, &delay) != 0) {{
            if (errno != EINTR) return -1;
        }}
    }}
    return fixture_list_devices(buffer, capacity);
}}
"#,
            stall_ns = STALL.as_nanos(),
        ),
    )?;
    let output = Command::new("cc")
        .args(["-dynamiclib", "-pthread", "-I"])
        .arg(core.join("tests"))
        .arg("-I")
        .arg(core.join("../../../native/audio/include"))
        .arg(source)
        .arg("-o")
        .arg(&library)
        .output()?;
    ensure!(
        output.status.success(),
        "device fixture compiler: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok((NativeAudio::load(&library)?, entered))
}

fn slow_ax() -> Result<(Instant, thread::JoinHandle<ProjectionOutcome>)> {
    let (entered, start) = mpsc::sync_channel(1);
    let task = thread::spawn(move || {
        let before = format!("{}github{}", "界".repeat(3997), "界".repeat(3997));
        let after = before.replace("github", "GitHub");
        assert_eq!(before.chars().count(), 8_000);
        assert_eq!(after.chars().count(), 8_000);
        // Simulate a slow AX read before invoking the real bounded projection.
        let _ = entered.send(Instant::now());
        thread::sleep(STALL);
        project_bounded(&before, &after, Some(3997..4003), 250_000)
    });
    Ok((start.recv_timeout(DEADLINE)?, task))
}

#[derive(Default)]
struct Outcomes {
    stranded: u64,
    misclassified: u64,
    stuck: u64,
}

fn gesture(
    gate: &mut Gate,
    replay: &mut HotkeyReplay,
    index: u64,
    outcomes: &mut Outcomes,
) -> Result<Instant> {
    gate.saturate()?;
    let now = Instant::now();
    let edge = index * 1_000;
    let tap = index.is_multiple_of(2);
    let capture_at = if index.is_multiple_of(3) {
        now - Duration::from_secs(15)
    } else {
        now
    };
    let lease = replay.begin_capture(capture_at);
    ensure!(
        replay.key_down(0, capture_at, edge).0,
        "lease failed to capture the initial key"
    );
    // Expiry and Escape release natively, even with the UI queue parked.
    // The explicit-end case depends on delivery through the priority lane.
    match index % 3 {
        0 => ensure!(replay.expire_capture(now) == Some(lease)),
        1 => ensure!(replay.key_down(53, now, edge + 1) == (true, Some(lease))),
        _ => {}
    }
    gate.forward_control(replay, ControlIntent::EndHotkeyCapture { lease_id: lease })?;
    outcomes.stuck += u64::from(replay.key_down(0, now, edge + 2).0);

    let press = replay
        .fn_edge(true, edge + 10)
        .context("missing native press")?;
    let press = gate.forward_control(replay, press)?;
    let release_edge = edge + 10 + if tap { 330 } else { 370 };
    let release = replay
        .fn_edge(false, release_edge)
        .context("missing native release")?;
    let release = gate.forward_control(replay, release)?;
    let accepted = gate.control_response(press)?;
    let generation = index + 1;
    ensure!(
        accepted.params["result"]["generation"] == generation,
        "gesture {index}: expected a fresh generation, got {}",
        accepted.params
    );
    ensure!(accepted.params["result"]["_ui_epoch"] == press.2);
    ensure!(
        gate.sink.can_paste(press.2, generation),
        "gesture {index}: accepted generation lacks original epoch"
    );
    let released = gate.control_response(release)?;
    let classified = gate.wait("tap latch or hold finish", |event| {
        event.params["generation"] == generation
            && (event.method == "gesture_changed" || event.params["state"] == "processing")
    })?;
    let latched = classified.method == "gesture_changed" && classified.params["latched"] == true;
    outcomes.misclassified += u64::from(latched != tap);
    if latched {
        // Cancel after observing the latch. Sending it with the press would
        // revoke the press epoch before the backend could admit the session.
        let cancel = gate.forward_control(
            replay,
            ControlIntent::Cancel {
                admitted_at: Instant::now(),
                edge_ms: release_edge + 1,
            },
        )?;
        gate.control_response(cancel)?;
        ensure!(
            !gate.sink.can_paste(press.2, generation),
            "cancel did not revoke the original epoch"
        );
    }
    let idle = gate.wait("generation to return to idle", |event| {
        event.params["generation"] == generation && event.params["state"] == "idle"
    });
    outcomes.stranded += u64::from(idle.is_err());
    idle?;
    Ok(released.queued_at)
}

#[test]
fn wave1_gate_10000_gestures_under_queue_saturation_and_250ms_stalls() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let (devices, device_entered) = install_slow_devices(temp.path())?;
    let (entered, config_entered) = mpsc::channel();
    let mut options = Options::new(temp.path().join("data"));
    options.allow_test_sources = true;
    options.native = Some(devices);
    options.endpoints = Endpoints::loopback("http://127.0.0.1:1", "ws://127.0.0.1:1")?;
    options.environment_key = Some("synthetic-wave1-fixture-key".into());
    options.set_config_write_hook_for_test(move |revision| {
        if revision > 1 {
            let _ = entered.send(Instant::now());
            thread::sleep(STALL);
        }
    });
    let mut gate = Gate::start(options)?;
    let model = gate.send_bulk(
        "set_config",
        json!({"key":"asr.model","value":"qwen3.5-omni-plus"}),
    )?;
    gate.response(model)?;
    let mut replay = HotkeyReplay::default();
    let mut outcomes = Outcomes::default();
    for pulse in 0..GESTURES / GESTURES_PER_PULSE {
        let device_requested = Instant::now();
        let device = gate.send_bulk("refresh_devices", json!({}))?;
        let config = gate.send_bulk("set_config", json!({
            "key":"ui.capsule_custom_x","value":if pulse.is_multiple_of(2) { 0.25 } else { 0.75 }
        }))?;
        let (ax_entered, ax) = slow_ax()?;
        let config_started = config_entered.recv_timeout(DEADLINE)?;
        let deadline = Instant::now() + DEADLINE;
        while !std::fs::metadata(&device_entered).is_ok_and(|entry| entry.len() == pulse + 1) {
            ensure!(
                Instant::now() < deadline,
                "device worker did not enter pulse {pulse}"
            );
            thread::sleep(Duration::from_micros(100));
        }
        let first = pulse * GESTURES_PER_PULSE;
        let released = gesture(&mut gate, &mut replay, first, &mut outcomes)
            .with_context(|| format!("gesture {first}"))?;
        ensure!(
            released < device_requested.min(config_started).min(ax_entered) + STALL,
            "pulse {pulse}: release did not complete during all three stalls"
        );
        for index in first + 1..first + GESTURES_PER_PULSE {
            gesture(&mut gate, &mut replay, index, &mut outcomes)
                .with_context(|| format!("gesture {index}"))?;
        }
        gate.response(config)?;
        gate.response(device)?;
        assert_eq!(
            ax.join().expect("AX fixture worker"),
            ProjectionOutcome::Projected("GitHub".into())
        );
    }
    let mut waits = gate.finish()?;
    waits.sort_unstable();
    assert_eq!(waits.len() as u64, GESTURES * 3 + GESTURES / 2);
    let percentile = |p: usize| waits[(waits.len() * p).div_ceil(100) - 1];
    let ms = |elapsed: Duration| elapsed.as_secs_f64() * 1_000.0;
    println!(
        "wave1_gate gestures={GESTURES} stall_pulses={} samples={} stranded={} misclassified={} stuck_captures={} p50_ms={:.3} p95_ms={:.3} p99_ms={:.3} max_ms={:.3}",
        GESTURES / GESTURES_PER_PULSE,
        waits.len(),
        outcomes.stranded,
        outcomes.misclassified,
        outcomes.stuck,
        ms(percentile(50)),
        ms(percentile(95)),
        ms(percentile(99)),
        ms(percentile(100)),
    );
    assert_eq!(outcomes.stranded, 0);
    assert_eq!(outcomes.misclassified, 0);
    assert_eq!(outcomes.stuck, 0);
    assert!(percentile(99) <= Duration::from_millis(10));
    Ok(())
}
