// SPDX-License-Identifier: GPL-3.0-only
//! Headless acceptance using the native key state machine and real desktop
//! bridge/backend. Physical time is replayed independently of queue timing.
use anyhow::{Context, Result, bail, ensure};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    future::{Future as _, poll_fn},
    path::{Path, PathBuf},
    pin::pin,
    process::Command,
    sync::{Arc, Mutex, RwLock, mpsc},
    thread,
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
    runtime::Runtime,
    sync::{Notify, oneshot},
    task::JoinHandle,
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

#[derive(Clone, Copy, PartialEq, Eq)]
enum ControlAction {
    Press,
    Release,
    Cancel,
}

struct ControlTicket {
    id: u64,
    admitted: Instant,
    epoch: u64,
    action: ControlAction,
    driver_timing: oneshot::Receiver<(Instant, Instant)>,
}

#[derive(Clone, Copy)]
struct ControlSample {
    action: ControlAction,
    admitted: Instant,
    ui_wait: Duration,
    driver_wait: Duration,
    total_wait: Duration,
    replied: Instant,
}

enum Relay {
    Event(Event),
    BulkRequest(Request),
    CaptureEnd(Request),
    Forwarded(ControlTicket),
    Failed(anyhow::Error),
}

fn dispatch_control(
    mut request: Request,
    driver: &BackendDriver,
    relay: &async_channel::Sender<Relay>,
) -> Result<()> {
    let action = match request.method.as_str() {
        "hotkey_pressed" => {
            request.params["source"] = json!({"kind":"stream"});
            ControlAction::Press
        }
        "hotkey_released" => ControlAction::Release,
        "cancel" => ControlAction::Cancel,
        "end_hotkey_capture" => return Ok(relay.try_send(Relay::CaptureEnd(request))?),
        method => bail!("unexpected control method {method}"),
    };
    let ticket = ControlTicket {
        id: request.id,
        admitted: request.admitted_at,
        epoch: request.epoch,
        action,
        driver_timing: request.observe_driver_dequeue(),
    };
    driver.send_control(request);
    relay.try_send(Relay::Forwarded(ticket))?;
    Ok(())
}

async fn drain_ui(
    ui: UiReceivers,
    driver: Arc<BackendDriver>,
    sink: CommandSink,
    turn: Arc<Mutex<()>>,
    progress: Arc<Notify>,
    relay: &async_channel::Sender<Relay>,
) -> Result<()> {
    loop {
        for _ in 0..128 {
            for (_, request) in sink.take_control_fallback() {
                dispatch_control(request, &driver, relay)?;
            }
            let mut next = pin!(ui.next_for_test());
            let input = poll_fn(|cx| {
                // Serialize a dequeue with the producer's short fill/admit
                // turn, without holding the lock while waiting for work.
                let _turn = turn.lock().unwrap();
                next.as_mut().poll(cx)
            })
            .await;
            match input {
                Ok(UiInput::Control(request)) => dispatch_control(request, &driver, relay)?,
                Ok(UiInput::Bulk(UiEvent::Request(request))) => {
                    relay.try_send(Relay::BulkRequest(request))?;
                    progress.notify_one();
                }
                Ok(UiInput::Bulk(UiEvent::Backend {
                    method,
                    params,
                    queued_at,
                })) => {
                    progress.notify_one();
                    match method.as_str() {
                        // Empty fixture streams still exercise real finish and idle.
                        "error" if params["message"] == "No audio captured" => continue,
                        "error" | "rpc_error" | "backend_disconnected" | "resync" => {
                            bail!("{method}: {params}");
                        }
                        "initialized" | "gesture_changed" | "paste_requested" => {}
                        "rpc_response" if params["method"] != BULK_METHOD => {}
                        "state_changed"
                            if matches!(params["state"].as_str(), Some("idle" | "processing")) => {}
                        _ => continue,
                    }
                    relay.try_send(Relay::Event(Event {
                        method,
                        params,
                        queued_at,
                    }))?;
                }
                Err(_) => return Ok(()),
            }
            if let Some(error) = sink.take_overflow() {
                bail!("unexpected admission rejection: {error}");
            }
        }
        tokio::task::yield_now().await;
    }
}

struct Gate {
    runtime: Runtime,
    driver: Arc<BackendDriver>,
    sink: CommandSink,
    ui_events: async_channel::Receiver<UiEvent>,
    ui_turn: Arc<Mutex<()>>,
    ui_progress: Arc<Notify>,
    ui_task: JoinHandle<()>,
    relay: async_channel::Receiver<Relay>,
    bulk: VecDeque<Request>,
    inbox: VecDeque<Relay>,
}

impl Gate {
    fn start(options: Options, runtime: Runtime) -> Result<Self> {
        let (driver, sink, ui) = BackendDriver::start(options)?;
        let driver = Arc::new(driver);
        let ui_events = ui.events.clone();
        let ui_turn = Arc::new(Mutex::new(()));
        let ui_progress = Arc::new(Notify::new());
        let (send, relay) = async_channel::unbounded();
        let ui_task = runtime.spawn({
            let (driver, sink) = (driver.clone(), sink.clone());
            let (turn, progress) = (ui_turn.clone(), ui_progress.clone());
            async move {
                if let Err(error) = drain_ui(ui, driver, sink, turn, progress, &send).await {
                    let _ = send.try_send(Relay::Failed(error));
                }
            }
        });
        let mut gate = Self {
            runtime,
            driver,
            sink,
            ui_events,
            ui_turn,
            ui_progress,
            ui_task,
            relay,
            bulk: VecDeque::new(),
            inbox: VecDeque::new(),
        };
        gate.wait("initialization", |event| event.method == "initialized")?;
        Ok(gate)
    }

    fn wait_relay(
        &mut self,
        label: &str,
        timeout: Duration,
        matches: impl Fn(&Relay) -> bool,
    ) -> Result<Relay> {
        if let Some(index) = self.inbox.iter().position(&matches) {
            return Ok(self.inbox.remove(index).expect("indexed message"));
        }
        let deadline = Instant::now() + timeout;
        loop {
            let message = self
                .runtime
                .block_on(async {
                    Ok::<_, anyhow::Error>(
                        tokio::time::timeout_at(deadline.into(), self.relay.recv()).await??,
                    )
                })
                .with_context(|| format!("waiting for {label}"))?;
            if let Relay::Failed(error) = message {
                return Err(error);
            }
            if matches(&message) {
                return Ok(message);
            }
            self.inbox.push_back(message);
        }
    }

    fn wait(&mut self, label: &str, matches: impl Fn(&Event) -> bool) -> Result<Event> {
        self.wait_for(label, DEADLINE, matches)
    }

    fn wait_for(
        &mut self,
        label: &str,
        timeout: Duration,
        matches: impl Fn(&Event) -> bool,
    ) -> Result<Event> {
        let Relay::Event(event) = self.wait_relay(
            label,
            timeout,
            |message| matches!(message, Relay::Event(event) if matches(event)),
        )?
        else {
            unreachable!("matched an event");
        };
        Ok(event)
    }

    fn wait_for_ui_progress(&self, label: &str, ready: impl Fn() -> bool) -> Result<()> {
        self.runtime
            .block_on(async {
                tokio::time::timeout(DEADLINE, async {
                    while !ready() {
                        self.ui_progress.notified().await;
                    }
                })
                .await
            })
            .with_context(|| format!("waiting for {label}"))
    }

    fn bulk_request(&mut self, id: u64) -> Result<Request> {
        let Relay::BulkRequest(request) =
            self.wait_relay("bulk UI request", DEADLINE, |message| {
                matches!(message, Relay::BulkRequest(_))
            })?
        else {
            unreachable!("matched a bulk request");
        };
        ensure!(request.id == id, "bulk UI admission changed FIFO");
        Ok(request)
    }

    fn response(&mut self, id: u64) -> Result<Event> {
        self.response_for(id, DEADLINE)
    }

    fn response_for(&mut self, id: u64, timeout: Duration) -> Result<Event> {
        self.wait_for(&format!("request {id}"), timeout, |event| {
            event.method == "rpc_response" && event.params["request_id"] == id
        })
    }

    fn send_bulk(&mut self, method: &str, params: Value) -> Result<u64> {
        self.wait_for_ui_progress("room for bulk UI request", || {
            self.ui_events.len() <= UI_QUEUE_CAPACITY / 2
        })?;
        let id = self.sink.request_checked(method, params)?;
        let request = self.bulk_request(id)?;
        self.wait_for_ui_progress("room for backend bulk request", || {
            !self.driver.bulk_queue_is_full()
        })?;
        self.driver.send(request);
        Ok(id)
    }

    fn submit_under_load<T>(
        &mut self,
        submit: impl FnOnce(&CommandSink) -> Result<T>,
    ) -> Result<T> {
        if self.bulk.len() <= COMMAND_QUEUE_CAPACITY {
            self.wait_for_ui_progress("room for bulk refill", || {
                self.ui_events.len() <= UI_QUEUE_CAPACITY / 2
            })?;
            let batch = 4 * COMMAND_QUEUE_CAPACITY;
            let ids = (0..batch)
                .map(|_| self.sink.request_checked(BULK_METHOD, json!({})))
                .collect::<std::result::Result<Vec<_>, _>>()?;
            for id in ids {
                let request = self.bulk_request(id)?;
                self.bulk.push_back(request);
            }
        }
        // Start timing only after filling the bulk queues. Share a short
        // admission turn with the UI worker so it cannot drain the witnessed
        // capacity before the producer submits the control batch.
        let _turn = self.ui_turn.lock().unwrap();
        while self.sink.emit("gate_filler", Value::Null) {}
        ensure!(self.ui_events.len() == UI_QUEUE_CAPACITY);
        while !self.driver.bulk_queue_is_full() {
            self.driver
                .send(self.bulk.pop_front().context("bulk reserve exhausted")?);
        }
        submit(&self.sink)
    }

    fn end_capture(&mut self, replay: &mut HotkeyReplay, lease_id: u64) -> Result<()> {
        let id = self.submit_under_load(|sink| {
            Ok(sink.send_control(ControlIntent::EndHotkeyCapture { lease_id }))
        })?;
        let Relay::CaptureEnd(request) = self.wait_relay("capture end", DEADLINE, |message| {
            matches!(message, Relay::CaptureEnd(_))
        })?
        else {
            unreachable!("matched a capture end");
        };
        ensure!(request.id == id && request.params["lease_id"] == lease_id);
        replay.end_capture_request(&request);
        Ok(())
    }

    fn control_response(&mut self, id: u64) -> Result<(Value, ControlSample)> {
        let Relay::Forwarded(mut ticket) =
            self.wait_relay("UI control forwarding", DEADLINE, |message| {
                matches!(message, Relay::Forwarded(_))
            })?
        else {
            unreachable!("matched a forwarded control");
        };
        ensure!(ticket.id == id, "control FIFO changed");
        let event = self.response(id)?;
        ensure!(
            event.params["_ui_epoch"] == ticket.epoch,
            "reply lost control epoch"
        );
        if ticket.action == ControlAction::Press {
            ensure!(
                event.params["result"]["_ui_epoch"] == ticket.epoch,
                "accepted generation lost its admission epoch"
            );
        }
        let (forwarded, dequeued) = ticket.driver_timing.try_recv()?;
        ensure!(
            ticket.admitted <= forwarded && forwarded <= dequeued && dequeued <= event.queued_at
        );
        Ok((
            event.params["result"].clone(),
            ControlSample {
                action: ticket.action,
                admitted: ticket.admitted,
                ui_wait: forwarded.duration_since(ticket.admitted),
                driver_wait: dequeued.duration_since(forwarded),
                total_wait: dequeued.duration_since(ticket.admitted),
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
        self.runtime.block_on(self.ui_task)?;
        while let Ok(message) = self.relay.try_recv() {
            if let Relay::Failed(error) = message {
                return Err(error);
            }
        }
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
    // Finish earlier archive work before timing the next pulse. This keeps
    // the three injected stalls concurrent with a fresh production seal.
    let flush = gate.send_bulk("flush_recording_saves", json!({}))?;
    gate.response_for(flush, SHUTDOWN_DEADLINE)?;
    let deadline = Instant::now() + SHUTDOWN_DEADLINE;
    while gate.call("status", json!({}))?["history_compacting"] == true {
        ensure!(
            Instant::now() < deadline,
            "earlier history compaction did not finish"
        );
        thread::sleep(Duration::from_millis(10));
    }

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
    gate: &mut Gate,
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
    let edge = index * 1_000;
    check_capture(gate, replay, index, edge, outcomes)?;

    let generation = gate.sink.generation() + 1;
    let release_edge = edge + 10 + if tap { 330 } else { 370 };
    let (press, release) = gate.submit_under_load(|sink| {
        let press = replay
            .fn_edge(true, edge + 10)
            .context("missing native press")?;
        let press = sink.send_control(press);
        let release = replay
            .fn_edge(false, release_edge)
            .context("missing native release")?;
        Ok((press, sink.send_control(release)))
    })?;
    let (accepted, press) = gate.control_response(press)?;
    let epoch = accepted["_ui_epoch"]
        .as_u64()
        .context("missing accepted epoch")?;
    ensure!(
        accepted["generation"] == generation,
        "expected fresh generation {generation}: {accepted}"
    );
    ensure!(gate.sink.can_paste(epoch, generation));
    let (_, release) = gate.control_response(release)?;
    let classified = gate.wait("tap latch or hold finish", |event| {
        event.params["generation"] == generation
            && (event.method == "gesture_changed" || event.params["state"] == "processing")
    })?;
    let latched = classified.method == "gesture_changed" && classified.params["latched"] == true;
    outcomes.misclassified += u64::from(latched != tap);
    let mut samples = vec![press, release];
    if latched {
        let cancel = gate.submit_under_load(|sink| {
            Ok(sink.send_control(ControlIntent::Cancel {
                admitted_at: Instant::now(),
                edge_ms: release_edge + 1,
            }))
        })?;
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

fn verify_waits(cohort: &str, samples: impl Iterator<Item = Duration>, sample_count: u64) {
    let mut waits = samples.collect::<Vec<_>>();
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
    overall: Vec<ControlSample>,
    overlapping: Vec<ControlSample>,
}

fn run_shard(first_pulse: u64, pulse_turn: &RwLock<()>) -> Result<ShardResults> {
    let temp = tempfile::tempdir()?;
    let (devices, device_entered) = install_slow_devices(temp.path())?;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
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
        // Keep unrelated recording seals from other shards outside the
        // verified window. Both queues and all three stalls stay loaded on
        // this driver, and the ordinary replay blocks still run in parallel.
        let pulse_guard = pulse_turn.write().unwrap();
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
            "pulse {pulse}: generation reached idle after {:?}, last control replied after {:?}, with {:?} of common stall window",
            idle_at.duration_since(overlap_start),
            samples
                .last()
                .expect("press and release")
                .replied
                .duration_since(overlap_start),
            overlap_end.saturating_duration_since(overlap_start),
        );
        for sample in samples {
            ensure!(
                sample.admitted >= overlap_start && sample.replied < overlap_end,
                "pulse {pulse}: control did not execute entirely during all three stalls"
            );
            overlapping.push(sample);
        }

        let ax = gate.response(ax)?;
        ensure!(
            ax.params["result"]["ok"] == true && ax.queued_at > idle_at,
            "pulse {pulse}: projection reply did not follow the overlapping gesture"
        );
        ensure!(gate.response(config)?.queued_at > idle_at);
        ensure!(gate.response(device)?.queued_at > idle_at);
        gate.call("cancel_observation", json!({}))?;
        drop(pulse_guard);

        for index in first + 1..first + GESTURES_PER_PULSE {
            let _turn = pulse_turn.read().unwrap();
            // Offset parity by pulse so each block has 250 taps and 250 holds.
            let (samples, _) = gesture(
                &mut gate,
                &mut replay,
                index,
                (index + pulse).is_multiple_of(2),
                &mut outcomes,
            )
            .with_context(|| format!("gesture {index}"))?;
            overall.extend(samples);
        }
    }
    ensure!(gate.sink.generation() == (GESTURES_PER_PULSE + 1) * PULSES_PER_SHARD);
    gate.runtime.block_on(provider)??;
    gate.finish()?;
    overall.extend(overlapping.iter().copied());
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
    let pulse_turn = RwLock::new(());
    let results = thread::scope(|scope| {
        (0..SHARDS)
            .map(|shard| {
                let turn = &pulse_turn;
                scope.spawn(move || run_shard(shard * PULSES_PER_SHARD, turn))
            })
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
    verify_cohort("overall", &overall, GESTURES * 2 + GESTURES / 2);
    verify_cohort(
        "verified_stall_overlap",
        &overlapping,
        PULSES * 2 + PULSES / 2,
    );

    let overlap_release_cancel = overlapping
        .iter()
        .filter(|sample| sample.action != ControlAction::Press);
    assert_eq!(
        overlap_release_cancel
            .clone()
            .filter(|sample| sample.action == ControlAction::Release)
            .count() as u64,
        PULSES
    );
    assert_eq!(
        overlap_release_cancel
            .clone()
            .filter(|sample| sample.action == ControlAction::Cancel)
            .count() as u64,
        PULSES / 2
    );
    verify_waits(
        "overlap_release_and_cancel_ui",
        overlap_release_cancel.clone().map(|sample| sample.ui_wait),
        PULSES + PULSES / 2,
    );
    verify_waits(
        "overlap_release_and_cancel_total",
        overlap_release_cancel.map(|sample| sample.total_wait),
        PULSES + PULSES / 2,
    );
    Ok(())
}

fn verify_cohort(label: &str, samples: &[ControlSample], count: u64) {
    verify_waits(
        &format!("ui_control_{label}"),
        samples.iter().map(|sample| sample.ui_wait),
        count,
    );
    verify_waits(
        &format!("backend_control_{label}"),
        samples.iter().map(|sample| sample.driver_wait),
        count,
    );
    verify_waits(
        &format!("total_control_{label}"),
        samples.iter().map(|sample| sample.total_wait),
        count,
    );
}
