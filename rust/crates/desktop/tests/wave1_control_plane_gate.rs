// SPDX-License-Identifier: GPL-3.0-only
//! Headless acceptance using the native key state machine and real desktop
//! bridge/backend. Physical time is replayed independently of queue timing.
use anyhow::{Context, Result, bail, ensure};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    path::{Path, PathBuf},
    process::Command,
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
    runtime::Runtime,
    sync::oneshot,
};
use vocal_more_backend::{application::Options, provider::Endpoints};
use vocal_more_core::audio::NativeAudio;
use vocal_more_desktop::{
    bridge::{
        BackendDriver, COMMAND_QUEUE_CAPACITY, CommandSink, ControlIntent, Request,
        ShutdownFailures, UI_QUEUE_CAPACITY, UiEvent, UiInput, UiReceivers,
    },
    platform::HotkeyReplay,
};

const GESTURES: u64 = 10_000;
const GESTURES_PER_PULSE: u64 = 500;
const PULSES: u64 = GESTURES / GESTURES_PER_PULSE;
const SHARDS: u64 = 4;
const PULSES_PER_SHARD: u64 = PULSES / SHARDS;
const BULK_METHOD: &str = "get_dictionary";
const STALL: Duration = Duration::from_millis(250);
const DEADLINE: Duration = Duration::from_secs(5);
const SHUTDOWN_DEADLINE: Duration = Duration::from_secs(60);

struct Event {
    method: String,
    params: Value,
    queued_at: Instant,
}

struct ControlTicket {
    id: u64,
    admitted: Instant,
    epoch: u64,
    driver_timing: oneshot::Receiver<(Instant, Instant)>,
}

struct ControlSample {
    admitted: Instant,
    wait: Duration,
    replied: Instant,
}

struct Gate {
    runtime: Runtime,
    driver: BackendDriver,
    sink: CommandSink,
    ui: UiReceivers,
    bulk: VecDeque<Request>,
    inbox: VecDeque<Event>,
}

impl Gate {
    fn start(options: Options, runtime: Runtime) -> Result<Self> {
        let (driver, sink, ui) = BackendDriver::start(options)?;
        let mut gate = Self {
            driver,
            sink,
            ui,
            bulk: VecDeque::new(),
            inbox: VecDeque::new(),
            runtime,
        };
        gate.wait("initialization", |event| event.method == "initialized")?;
        Ok(gate)
    }

    fn receive(&self, deadline: Instant) -> Result<UiEvent> {
        if let Ok(event) = self.ui.events.try_recv() {
            return Ok(event);
        }
        self.runtime.block_on(async {
            Ok(tokio::time::timeout_at(deadline.into(), self.ui.events.recv()).await??)
        })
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
            "initialized" | "gesture_changed" | "paste_requested" => {}
            "rpc_response" if params["method"] != BULK_METHOD => {}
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
            let batch = 4 * COMMAND_QUEUE_CAPACITY;
            let ids = (0..batch)
                .map(|_| self.sink.request_checked(BULK_METHOD, json!({})))
                .collect::<std::result::Result<Vec<_>, _>>()?;
            let deadline = Instant::now() + DEADLINE;
            for id in ids {
                loop {
                    match self.receive(deadline)? {
                        UiEvent::Request(request) => {
                            ensure!(request.id == id, "batch admission changed FIFO");
                            self.bulk.push_back(request);
                            break;
                        }
                        event => self.retain(event)?,
                    }
                }
            }
        }
        // A full UI queue backpressures bulk replies. The bulk queue is
        // therefore filled with genuine pending RPCs, with no dropped filler.
        while self.sink.emit("gate_filler", Value::Null) {}
        // Observe both capacities without rereading a queue whose consumer
        // may already be selecting the next bulk request.
        ensure!(self.ui.events.len() == UI_QUEUE_CAPACITY);
        while !self.driver.bulk_queue_is_full() {
            self.driver
                .send(self.bulk.pop_front().context("bulk reserve exhausted")?);
        }
        Ok(())
    }

    fn next_control(&self, id: u64) -> Result<Request> {
        let request = if let Some((_, request)) = self.sink.take_control_fallback().next() {
            request
        } else {
            let input = self.runtime.block_on(async {
                tokio::time::timeout(DEADLINE, self.ui.next_for_test()).await
            })??;
            let UiInput::Control(request) = input else {
                bail!("bulk UI input overtook control {id}");
            };
            request
        };
        ensure!(request.id == id, "control FIFO changed");
        ensure!(
            self.sink.take_overflow().is_none(),
            "unexpected queue rejection"
        );
        Ok(request)
    }

    fn end_capture(&self, replay: &mut HotkeyReplay, lease_id: u64) -> Result<()> {
        let id = self
            .sink
            .send_control(ControlIntent::EndHotkeyCapture { lease_id });
        let request = self.next_control(id)?;
        ensure!(request.method == "end_hotkey_capture" && request.params["lease_id"] == lease_id);
        replay.end_capture_request(&request);
        Ok(())
    }

    fn forward_control(&self, id: u64) -> Result<ControlTicket> {
        let mut request = self.next_control(id)?;
        if request.method == "hotkey_pressed" {
            request.params["source"] = json!({"kind":"stream"});
        }
        let ticket = ControlTicket {
            id,
            admitted: request.admitted_at,
            epoch: request.epoch,
            driver_timing: request.observe_driver_dequeue(),
        };
        self.driver.send_control(request);
        ensure!(
            self.sink.take_overflow().is_none(),
            "backend control queue rejection"
        );
        Ok(ticket)
    }

    fn control_response(&mut self, mut ticket: ControlTicket) -> Result<(Value, ControlSample)> {
        let event = self.response(ticket.id)?;
        ensure!(
            event.params["_ui_epoch"] == ticket.epoch,
            "reply lost control epoch"
        );
        let (forwarded, dequeued) = ticket.driver_timing.try_recv()?;
        ensure!(
            ticket.admitted <= forwarded && forwarded <= dequeued && dequeued <= event.queued_at
        );
        Ok((
            event.params["result"].clone(),
            ControlSample {
                admitted: ticket.admitted,
                wait: dequeued.duration_since(forwarded),
                replied: event.queued_at,
            },
        ))
    }

    fn call(&mut self, method: &str, params: Value) -> Result<Value> {
        let id = self.send_bulk(method, params)?;
        Ok(self.response(id)?.params["result"].clone())
    }

    fn finish(self) -> Result<()> {
        self.driver.close();
        // Closing joins the durable history publisher after all generations
        // are already idle. That independent drain can outlast an RPC wait.
        let deadline = Instant::now() + SHUTDOWN_DEADLINE;
        while !self.driver.finished() {
            ensure!(
                Instant::now() < deadline,
                "backend did not drain on shutdown"
            );
            thread::sleep(Duration::from_millis(1));
        }
        ensure!(self.driver.shutdown_failures() == ShutdownFailures::default());
        Ok(())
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

async fn seed_reply(stream: TcpStream) -> Result<()> {
    let mut stream = BufReader::new(stream);
    let mut length = None;
    loop {
        let mut line = String::new();
        ensure!(
            stream.read_line(&mut line).await? > 0,
            "provider request closed"
        );
        if line == "\r\n" {
            break;
        }
        let line = line.to_ascii_lowercase();
        ensure!(
            !line.starts_with("authorization:"),
            "loopback provider received credentials"
        );
        if let Some(value) = line.strip_prefix("content-length:") {
            length = Some(value.trim().parse::<usize>()?);
        }
    }
    let length = length.context("missing provider content length")?;
    ensure!(length <= 64 * 1024, "unexpected provider request size");
    let mut request = vec![0; length];
    stream.read_exact(&mut request).await?;
    let request: Value = serde_json::from_slice(&request)?;
    ensure!(request["model"] == "qwen3.5-omni-plus");
    let body = r#"{"choices":[{"message":{"content":"github"},"finish_reason":"stop"}],"usage":{"input_tokens":1,"output_tokens":1}}"#;
    let reply = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.get_mut().write_all(reply.as_bytes()).await?;
    Ok(())
}

fn seed_observation(gate: &mut Gate) -> Result<(Value, Value)> {
    let started = gate.call("start", json!({"source":{"kind":"stream"}}))?;
    let generation = started["generation"]
        .as_u64()
        .context("missing seed generation")?;
    let pcm = STANDARD.encode([1u8; 1280]);
    for _ in 0..5 {
        gate.call("append", json!({"generation":generation,"pcm_base64":pcm}))?;
    }
    gate.call("finish", json!({}))?;
    let paste = gate.wait("loopback paste", |event| {
        event.method == "paste_requested" && event.params["generation"] == generation
    })?;
    let claimed = gate.call("claim_paste", json!({"token":paste.params["token"]}))?;
    ensure!(claimed["text"] == "github" && claimed["observe_correction"] == true);
    gate.wait("seed processing", |event| {
        event.params["generation"] == generation && event.params["state"] == "processing"
    })?;
    gate.idle(generation)?;

    let surround = "界".repeat(3997);
    let edited = format!("{surround}GitHub{surround}");
    ensure!(edited.chars().count() == 8_000);
    let snapshot = |value: &str| {
        json!({
            "pid":42,"target_id":"wave1-editor","app_bundle_id":"com.example.wave1-editor",
            "app_name":"Fixture Editor","is_secure":false,"selection_start":3997,"selection_length":0,
            "value":value,
        })
    };
    let prepared = gate.call(
        "prepare_paste_observation",
        json!({
            "token":paste.params["token"],
            "snapshot":snapshot(&format!("{surround}{surround}")),
        }),
    )?;
    let id = prepared["observation_id"]
        .as_str()
        .context("observation was not prepared")?;
    // The expected insertion supplies the 8,000-scalar baseline. Sending the
    // changed snapshot as the first poll makes this RPC invoke the projection.
    Ok((json!(id), snapshot(&edited)))
}

#[derive(Default)]
struct Outcomes {
    stranded: u64,
    misclassified: u64,
    stuck: u64,
}

fn check_capture(
    gate: &Gate,
    replay: &mut HotkeyReplay,
    index: u64,
    edge: u64,
    outcomes: &mut Outcomes,
) -> Result<()> {
    let now = Instant::now();
    match index % 3 {
        0 => {
            let capture_at = now - Duration::from_secs(15);
            let lease = replay.begin_capture(capture_at);
            ensure!(
                replay.key_down(0, now - Duration::from_millis(1), edge).0,
                "lease stopped consuming before its 15-second deadline"
            );
            let (consume, ended) = replay.key_down(0, now, edge + 1);
            outcomes.stuck += u64::from(consume);
            ensure!(
                ended == Some(lease) && !consume,
                "first key at expiry did not pass"
            );
            gate.end_capture(replay, lease)?;
        }
        1 => {
            let lease = replay.begin_capture(now);
            ensure!(replay.key_down(0, now, edge).0, "lease did not consume");
            ensure!(replay.key_down(53, now, edge + 1) == (true, Some(lease)));
            let consume = replay.key_down(0, now, edge + 2).0;
            outcomes.stuck += u64::from(consume);
            ensure!(!consume, "first key after Escape did not pass");
            gate.end_capture(replay, lease)?;
        }
        _ => {
            let lease = replay.begin_capture(now);
            gate.end_capture(replay, lease - 1)?;
            ensure!(
                replay.key_down(0, now, edge).0,
                "stale end released the current lease"
            );
            gate.end_capture(replay, lease)?;
            let consume = replay.key_down(0, now, edge + 1).0;
            outcomes.stuck += u64::from(consume);
            ensure!(!consume, "matching end left capture active");
        }
    }
    Ok(())
}

impl Gate {
    fn idle(&mut self, generation: u64) -> Result<Event> {
        self.wait("generation to return to idle", |event| {
            event.params["generation"] == generation && event.params["state"] == "idle"
        })
    }
}

fn gesture(
    gate: &mut Gate,
    replay: &mut HotkeyReplay,
    index: u64,
    tap: bool,
    outcomes: &mut Outcomes,
) -> Result<(Vec<ControlSample>, Instant)> {
    gate.saturate()?;
    let edge = index * 1_000;
    check_capture(gate, replay, index, edge, outcomes)?;

    let generation = gate.sink.generation() + 1;
    let press = replay
        .fn_edge(true, edge + 10)
        .context("missing native press")?;
    let press = gate.sink.send_control(press);
    let release_edge = edge + 10 + if tap { 330 } else { 370 };
    let release = replay
        .fn_edge(false, release_edge)
        .context("missing native release")?;
    let release = gate.sink.send_control(release);
    let press = gate.forward_control(press)?;
    let epoch = press.epoch;
    let release = gate.forward_control(release)?;
    let (accepted, press) = gate.control_response(press)?;
    ensure!(
        accepted["generation"] == generation,
        "expected fresh generation {generation}: {accepted}"
    );
    ensure!(accepted["_ui_epoch"] == epoch && gate.sink.can_paste(epoch, generation));
    let (_, release) = gate.control_response(release)?;
    let classified = gate.wait("tap latch or hold finish", |event| {
        event.params["generation"] == generation
            && (event.method == "gesture_changed" || event.params["state"] == "processing")
    })?;
    let latched = classified.method == "gesture_changed" && classified.params["latched"] == true;
    outcomes.misclassified += u64::from(latched != tap);
    let mut samples = vec![press, release];
    if latched {
        let cancel = gate.sink.send_control(ControlIntent::Cancel {
            admitted_at: Instant::now(),
            edge_ms: release_edge + 1,
        });
        let cancel = gate.forward_control(cancel)?;
        samples.push(gate.control_response(cancel)?.1);
        ensure!(
            !gate.sink.can_paste(epoch, generation),
            "cancel left the epoch open"
        );
    }
    let idle = gate.idle(generation);
    outcomes.stranded += u64::from(idle.is_err());
    Ok((samples, idle?.queued_at))
}

fn stall(entered: &mpsc::Sender<Instant>) {
    let _ = entered.send(Instant::now());
    thread::sleep(STALL);
}

fn verify_waits(cohort: &str, waits: &mut [Duration], sample_count: u64) {
    assert_eq!(waits.len() as u64, sample_count, "{cohort} sample count");
    waits.sort_unstable();
    let percentile = |p: usize| waits[(waits.len() * p).div_ceil(100) - 1];
    let ms = |elapsed: Duration| elapsed.as_secs_f64() * 1_000.0;
    println!(
        "wave1_gate cohort={cohort} samples={} p50_ms={:.3} p95_ms={:.3} p99_ms={:.3} max_ms={:.3}",
        waits.len(),
        ms(percentile(50)),
        ms(percentile(95)),
        ms(percentile(99)),
        ms(percentile(100)),
    );
    assert!(
        percentile(99) <= Duration::from_millis(10),
        "{cohort} p99 exceeded 10 ms"
    );
}

struct ShardResults {
    outcomes: Outcomes,
    overall: Vec<Duration>,
    overlapping: Vec<Duration>,
}

fn run_shard(first_pulse: u64) -> Result<ShardResults> {
    let temp = tempfile::tempdir()?;
    let (devices, device_entered) = install_slow_devices(temp.path())?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let (endpoints, provider) = runtime.block_on(async {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?;
        let endpoints =
            Endpoints::loopback(&format!("http://{address}"), &format!("ws://{address}"))?;
        let provider = tokio::spawn(async move {
            for _ in 0..PULSES_PER_SHARD {
                let (stream, _) = listener.accept().await?;
                seed_reply(stream).await?;
            }
            Ok::<_, anyhow::Error>(())
        });
        Ok::<_, anyhow::Error>((endpoints, provider))
    })?;
    let (config_hook, config_entered) = mpsc::channel();
    let (ax_hook, ax_entered) = mpsc::channel();
    let mut options = Options::new(temp.path().join("data"));
    options.allow_test_sources = true;
    options.native = Some(devices);
    options.endpoints = endpoints;
    options.environment_key = Some("synthetic-wave1-fixture-key".into());
    options.set_config_write_hook_for_test(move |revision| {
        if revision > 3 {
            stall(&config_hook);
        }
    });
    options.set_observation_projection_hook_for_test(move || stall(&ax_hook));
    let mut gate = Gate::start(options, runtime)?;
    for (key, value) in [
        ("asr.model", json!("qwen3.5-omni-plus")),
        ("enable_polish", json!(false)),
        ("dictionary_learning.enabled", json!(true)),
    ] {
        gate.call("set_config", json!({"key":key,"value":value}))?;
    }

    let mut replay = HotkeyReplay::default();
    // Reserve a previous ID even if this shard starts with the explicit-end case.
    let first_lease = replay.begin_capture(Instant::now());
    gate.end_capture(&mut replay, first_lease)?;
    let mut outcomes = Outcomes::default();
    let mut overall = Vec::new();
    let mut overlapping = Vec::new();
    for offset in 0..PULSES_PER_SHARD {
        let pulse = first_pulse + offset;
        let (observation_id, focused) =
            seed_observation(&mut gate).with_context(|| format!("seeding pulse {pulse}"))?;
        let device_requested = Instant::now();
        let device = gate.send_bulk("refresh_devices", json!({}))?;
        let config = gate.send_bulk("set_config", json!({
            "key":"ui.capsule_custom_x","value":if pulse.is_multiple_of(2) { 0.25 } else { 0.75 }
        }))?;
        let ax = gate.send_bulk(
            "poll_observation",
            json!({"observation_id":observation_id,"focused":focused}),
        )?;
        let config_started = config_entered.recv_timeout(DEADLINE)?;
        let ax_started = ax_entered.recv_timeout(DEADLINE)?;
        let deadline = Instant::now() + DEADLINE;
        while !std::fs::metadata(&device_entered).is_ok_and(|entry| entry.len() == offset + 1) {
            ensure!(
                Instant::now() < deadline,
                "device worker did not enter pulse {pulse}"
            );
            thread::sleep(Duration::from_micros(100));
        }
        let overlap_start = Instant::now();
        // The device request timestamp predates its native entry. Using it
        // with the two Rust entry timestamps underestimates the real window.
        let overlap_end = device_requested.min(config_started).min(ax_started) + STALL;

        let first = pulse * GESTURES_PER_PULSE;
        let (samples, idle_at) = gesture(
            &mut gate,
            &mut replay,
            first,
            pulse.is_multiple_of(2),
            &mut outcomes,
        )
        .with_context(|| format!("overlapping gesture for pulse {pulse}"))?;
        ensure!(
            idle_at < overlap_end,
            "pulse {pulse}: generation did not reach idle during all three stalls"
        );
        for sample in samples {
            ensure!(
                sample.admitted >= overlap_start && sample.replied < overlap_end,
                "pulse {pulse}: control did not execute entirely during all three stalls"
            );
            overall.push(sample.wait);
            overlapping.push(sample.wait);
        }

        let ax = gate.response(ax)?;
        ensure!(
            ax.params["result"]["ok"] == true && ax.queued_at > idle_at,
            "pulse {pulse}: projection reply did not follow the overlapping gesture"
        );
        ensure!(gate.response(config)?.queued_at > idle_at);
        ensure!(gate.response(device)?.queued_at > idle_at);
        gate.call("cancel_observation", json!({}))?;

        for index in first + 1..first + GESTURES_PER_PULSE {
            // Offset parity by pulse so each block has 250 taps and 250 holds.
            let (samples, _) = gesture(
                &mut gate,
                &mut replay,
                index,
                (index + pulse).is_multiple_of(2),
                &mut outcomes,
            )
            .with_context(|| format!("gesture {index}"))?;
            overall.extend(samples.into_iter().map(|sample| sample.wait));
        }
    }
    ensure!(gate.sink.generation() == (GESTURES_PER_PULSE + 1) * PULSES_PER_SHARD);
    gate.runtime.block_on(provider)??;
    gate.finish()?;
    Ok(ShardResults {
        outcomes,
        overall,
        overlapping,
    })
}

#[test]
fn wave1_gate_10000_gestures_under_queue_saturation_and_250ms_stalls() -> Result<()> {
    assert!(PULSES.is_multiple_of(SHARDS));
    // Each shard uses its own real driver and recording store. This keeps
    // the serial archive I/O per generation without serializing all 10,000.
    let results = thread::scope(|scope| {
        (0..SHARDS)
            .map(|shard| scope.spawn(move || run_shard(shard * PULSES_PER_SHARD)))
            .collect::<Vec<_>>()
            .into_iter()
            .enumerate()
            .map(|(shard, task)| {
                task.join()
                    .map_err(|_| anyhow::anyhow!("shard {shard} panicked"))?
                    .with_context(|| format!("shard {shard}"))
            })
            .collect::<Result<Vec<_>>>()
    })?;
    let mut outcomes = Outcomes::default();
    let mut overall = Vec::new();
    let mut overlapping = Vec::new();
    for shard in results {
        outcomes.stranded += shard.outcomes.stranded;
        outcomes.misclassified += shard.outcomes.misclassified;
        outcomes.stuck += shard.outcomes.stuck;
        overall.extend(shard.overall);
        overlapping.extend(shard.overlapping);
    }

    println!(
        "wave1_gate gestures={GESTURES} stall_pulses={PULSES} stranded={} misclassified={} stuck_captures={}",
        outcomes.stranded, outcomes.misclassified, outcomes.stuck
    );
    assert_eq!(outcomes.stranded, 0);
    assert_eq!(outcomes.misclassified, 0);
    assert_eq!(outcomes.stuck, 0);
    verify_waits(
        "backend_control_overall",
        &mut overall,
        GESTURES * 2 + GESTURES / 2,
    );
    verify_waits(
        "backend_control_verified_stall_overlap",
        &mut overlapping,
        PULSES * 2 + PULSES / 2,
    );
    Ok(())
}
