// SPDX-License-Identifier: GPL-3.0-only
//! Isolated real-backend acceptance for full UI/backend queues and quit. No
//! audio device, provider request, installation, or user's config is touched.
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use std::{
    collections::HashSet,
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};
use vocal_more_backend::{
    application::Options, config::ConfigRepository, dictionary::Dictionary, learning::Decision,
    learning_store::LearningStore,
};
use vocal_more_desktop::bridge::{
    BackendDriver, COMMAND_QUEUE_CAPACITY, CONTROL_COMMAND_CAPACITY, CONTROL_EVENT_CAPACITY,
    CommandSink, ControlEvent, ControlIntent, REQUEST_CAPACITY, Request, ShutdownFailures,
    UI_QUEUE_CAPACITY, UiEvent, UiReceivers, durable_request,
};

const DEADLINE: Duration = Duration::from_secs(20);

struct Host {
    driver: BackendDriver,
    sink: CommandSink,
    events: async_channel::Receiver<UiEvent>,
    controls: async_channel::Receiver<ControlEvent>,
}
impl Host {
    fn start(data: &Path) -> Result<Self> {
        Self::start_with(Options::new(data.into()))
    }
    fn start_with(options: Options) -> Result<Self> {
        let (driver, sink, UiReceivers { events, controls }) = BackendDriver::start(options)?;
        let host = Self {
            driver,
            sink,
            events,
            controls,
        };
        let deadline = Instant::now() + DEADLINE;
        let mut initialized = false;
        loop {
            match host.events.try_recv() {
                Ok(UiEvent::Backend { method, params, .. }) if method == "initialized" => {
                    ensure!(params["config"]["api_key"] == "");
                    initialized = true;
                }
                Ok(UiEvent::Backend { method, .. }) if method == "environment_changed" => {
                    // Startup device enumeration publishes this after devices_changed.
                    ensure!(initialized);
                    return Ok(host);
                }
                Ok(UiEvent::Backend { method, params, .. }) if method == "backend_disconnected" => {
                    bail!("{}", params["message"])
                }
                Err(async_channel::TryRecvError::Empty) => {
                    ensure!(Instant::now() < deadline);
                    thread::sleep(Duration::from_millis(1));
                }
                _ => {}
            }
        }
    }
    fn admit(&self, method: &str, params: Value, checked: bool) -> Result<Request> {
        let id = if checked {
            self.sink.request_checked(method, params)?
        } else {
            self.sink.request(method, params)
        };
        let deadline = Instant::now() + DEADLINE;
        loop {
            match self.events.try_recv() {
                Ok(UiEvent::Request(request)) => {
                    ensure!(request.id == id, "unexpected queued UI request");
                    return Ok(request);
                }
                Ok(UiEvent::Backend { method, params, .. }) if method == "backend_disconnected" => {
                    bail!("{}", params["message"])
                }
                Err(async_channel::TryRecvError::Empty) => {
                    ensure!(Instant::now() < deadline);
                    thread::sleep(Duration::from_millis(1));
                }
                _ => {}
            }
        }
    }
    fn response(&self, id: u64) -> Result<Value> {
        let deadline = Instant::now() + DEADLINE;
        loop {
            if let Ok(UiEvent::Backend { method, params, .. }) = self.events.try_recv() {
                if method == "rpc_response" && params["request_id"] == id {
                    return Ok(params["result"].clone());
                }
                if method == "backend_disconnected"
                    || (method == "rpc_error" && params["request_id"] == id)
                {
                    bail!("{method}: {params}");
                }
            }
            ensure!(Instant::now() < deadline, "request {id} did not reply");
            thread::yield_now();
        }
    }

    fn admit_checkpoint(&self) -> Result<Request> {
        self.admit("status", json!({}), false)
    }
    fn park_driver(&self, checkpoint: Request) -> Result<()> {
        self.fill_ui();
        self.driver.send(checkpoint);
        // A non-deferred status can leave the bulk queue but its response
        // cannot enter the full UI queue. Only then fill both driver lanes.
        let deadline = Instant::now() + DEADLINE;
        while self.driver.pending_bulk_requests() != 0 {
            ensure!(
                Instant::now() < deadline,
                "driver did not take the status checkpoint"
            );
            thread::sleep(Duration::from_millis(1));
        }
        Ok(())
    }
    fn fill_ui(&self) {
        for _ in 0..UI_QUEUE_CAPACITY {
            self.sink.emit("test_filler", json!({}));
        }
        assert_eq!(self.events.len(), UI_QUEUE_CAPACITY);
    }
    fn take_control(&self, id: u64) -> Result<(ControlIntent, Request)> {
        let ControlEvent::Intent(intent, request) = self.controls.try_recv()?;
        ensure!(request.id == id, "unexpected queued control request");
        Ok((intent, request))
    }
    fn await_finished(&self) -> Result<()> {
        let deadline = Instant::now() + DEADLINE;
        while !self.driver.finished() {
            ensure!(
                Instant::now() < deadline,
                "backend did not finish bounded shutdown"
            );
            thread::sleep(Duration::from_millis(1));
        }
        Ok(())
    }
    fn await_clean_finish(&self) -> Result<()> {
        self.await_finished()?;
        assert_eq!(self.driver.shutdown_failures(), ShutdownFailures::default());
        Ok(())
    }
    fn dirty_edit_handoff(&self, method: &str, params: Value) -> Result<Vec<Request>> {
        let id = self.sink.request_checked(method, params)?;
        self.sink.request("platform_quit", json!({}));
        assert!(self.sink.take_quit_request());
        let handoff = std::iter::from_fn(|| self.events.try_recv().ok())
            .filter_map(|event| match event {
                UiEvent::Request(request) if durable_request(&request) => Some(request),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(
            handoff.iter().map(|request| request.id).collect::<Vec<_>>(),
            [id]
        );
        Ok(handoff)
    }
    fn edit_then_quit(&self, method: &str, params: Value) -> Result<()> {
        self.driver
            .close_with_requests(self.dirty_edit_handoff(method, params)?)?;
        self.await_clean_finish()
    }
}

#[test]
fn quit_reports_directory_sync_uncertainty_from_in_flight_and_replayed_edits() -> Result<()> {
    for (replay, confirm_later) in [(false, false), (true, false), (false, true), (true, true)] {
        let data = tempfile::tempdir()?;
        let path = data.path().join("config.yaml");
        let mut options = Options::new(data.path().into());
        options.allow_test_sources = true;
        let (attempted, attempts) = mpsc::channel();
        let (release, gate) = mpsc::channel();
        let gate = Mutex::new(gate);
        let count = Arc::new(AtomicUsize::new(0));
        let calls = count.clone();
        let config_path = path.clone();
        options.set_config_directory_sync_hook_for_test(move || {
            let attempt = calls.fetch_add(1, Ordering::Relaxed);
            if attempt < 2 {
                // The write has already renamed the YAML. Check the actual
                // candidate while the writer is still handling this edit.
                let config = ConfigRepository::open(&config_path).unwrap().config;
                assert_eq!(config.get("audio.gain"), 23.0);
                attempted.send(attempt).unwrap();
                if attempt == 1 {
                    gate.lock().unwrap().recv_timeout(DEADLINE).unwrap();
                }
                return Err(std::io::Error::other("fixture directory sync failure"));
            }
            Ok(())
        });
        let host = Host::start_with(options)?;
        let first = json!({"key":"audio.gain","value":23});
        let confirmed = || json!({"key":"ui.language","value":"zh"});
        let mut in_flight_id = None;
        if replay {
            let mut edits = host.dirty_edit_handoff("set_config", first)?;
            if confirm_later {
                edits.push(host.admit("set_config", confirmed(), true)?);
            }
            host.driver.close_with_requests(edits)?;
        } else {
            let edit = host.admit("set_config", first, true)?;
            in_flight_id = Some(edit.id);
            host.driver.send(edit);
        }

        assert_eq!(attempts.recv_timeout(DEADLINE)?, 0);
        assert_eq!(attempts.recv_timeout(DEADLINE)?, 1);
        if let Some(id) = in_flight_id {
            let snapshot = host.admit("snapshot", json!({}), true)?;
            let snapshot_id = snapshot.id;
            host.driver.send(snapshot);
            assert_eq!(host.response(snapshot_id)?["config"]["audio"]["gain"], 23.0);
            if !confirm_later {
                release.send(())?;
                assert_eq!(host.response(id)?["durability"], "directory_sync_failed");
            }
            let edits = if confirm_later {
                host.dirty_edit_handoff("set_config", confirmed())?
            } else {
                Vec::new()
            };
            host.driver.close_with_requests(edits)?;
        }
        if replay || confirm_later {
            release.send(())?;
        }
        host.await_finished()?;
        let failures = host.driver.shutdown_failures();
        assert_eq!(
            failures.durability_uncertain_writes,
            usize::from(!confirm_later)
        );
        assert_eq!(failures.any(), !confirm_later);
        assert_eq!(failures.failed_durable_requests, 0);
        assert!(!failures.cleanup_failed);
        assert_eq!(
            count.load(Ordering::Relaxed),
            2 + usize::from(confirm_later)
        );

        let reopened = ConfigRepository::open(&path)?.config;
        assert_eq!(reopened.get("audio.gain"), 23.0);
        if confirm_later {
            assert_eq!(reopened.get("ui.language"), "zh");
        }
    }
    Ok(())
}

#[test]
fn each_terminal_control_ends_an_active_recording_with_the_driver_control_queue_full() -> Result<()>
{
    for terminal in ["hotkey_released", "hotkey_reconcile_released", "cancel"] {
        let data = tempfile::tempdir()?;
        ConfigRepository::open(&data.path().join("config.yaml"))?
            .update("asr.model", &json!("qwen3.5-omni-plus"))?;
        let mut options = Options::new(data.path().into());
        options.allow_test_sources = true;
        options.environment_key = Some("fixture-only".into());
        let host = Host::start_with(options)?;
        let press = host.sink.request_checked(
            "hotkey_pressed",
            json!({"gesture_id":1,"edge_ms":1_000,"source":{"kind":"stream"}}),
        )?;
        host.driver.send_control(host.take_control(press)?.1);
        let deadline = Instant::now() + DEADLINE;
        let generation = loop {
            match host.events.try_recv() {
                Ok(UiEvent::Backend { method, params, .. })
                    if method == "state_changed" && params["state"] == "recording" =>
                {
                    break params["generation"]
                        .as_u64()
                        .context("missing recording generation")?;
                }
                Ok(UiEvent::Backend { method, params, .. }) if method == "rpc_error" => {
                    bail!("{params}")
                }
                _ => {
                    ensure!(Instant::now() < deadline, "recording never started");
                    thread::sleep(Duration::from_millis(1));
                }
            }
        };
        loop {
            if matches!(host.events.try_recv(), Ok(UiEvent::Backend { method, params, .. })
                if method == "audio_level" && params["generation"] == generation)
            {
                break;
            }
            ensure!(
                Instant::now() < deadline,
                "initial recording level was not delivered"
            );
            thread::sleep(Duration::from_millis(1));
        }
        if terminal == "hotkey_reconcile_released" {
            // Independently exercise the actor matcher while A still owns
            // the press. An unpaired short release must leave A untouched.
            let unmatched = host.sink.send_control(ControlIntent::HotkeyReleased {
                gesture_id: 99,
                edge_ms: 1_100,
                admitted_at: Instant::now(),
            });
            host.driver.send_control(host.take_control(unmatched)?.1);
            loop {
                if let Ok(UiEvent::Backend { method, params, .. }) = host.events.try_recv() {
                    ensure!(method != "gesture_changed", "unmatched release latched A");
                    if method == "rpc_response" && params["request_id"] == unmatched {
                        assert_eq!(params["result"], json!({"ok":true,"ignored":true}));
                        break;
                    }
                }
                ensure!(Instant::now() < deadline, "unmatched release did not reply");
                thread::yield_now();
            }
        }
        host.park_driver(host.admit_checkpoint()?)?;
        for _ in 0..CONTROL_COMMAND_CAPACITY {
            // A press during an unlatched recording is inert. Controls already
            // queued before a sleep cancel are also in its revoked epoch.
            let id = host.sink.request_checked("hotkey_pressed", json!({}))?;
            host.driver.send_control(host.take_control(id)?.1);
        }
        let id = host.sink.request_checked(
            terminal,
            json!({"gesture_id":1,"edge_ms":if terminal == "hotkey_reconcile_released" { 1_200 } else { 1_370 }}),
        )?;
        host.driver.send_control(host.take_control(id)?.1);
        let mut second_release = None;
        if terminal == "hotkey_reconcile_released" {
            // Tap disable reconciles A. B's quick release follows in the
            // other fallback slot while the driver is still parked.
            let reconcile = id;
            let b = host.sink.send_control(ControlIntent::HotkeyPressed {
                gesture_id: 2,
                edge_ms: 1_210,
                admitted_at: Instant::now(),
            });
            host.driver.send_control(host.take_control(b)?.1);
            let rejected = host
                .sink
                .take_overflow()
                .context("B press was not rejected")?;
            assert_eq!(rejected["request_id"], b);
            assert!(rejected["message"].as_str().unwrap().contains("full"));
            let b_release = host.sink.send_control(ControlIntent::HotkeyReleased {
                gesture_id: 2,
                edge_ms: 1_230,
                admitted_at: Instant::now(),
            });
            let (_, request) = host.take_control(b_release)?;
            assert_eq!(request.params["gesture_id"], 2);
            assert!(reconcile < b_release);
            host.driver.send_control(request);
            second_release = Some(b_release);
        }
        assert!(host.sink.take_overflow().is_none());
        let deadline = Instant::now() + DEADLINE;
        let (mut replied, mut idle) = (false, false);
        while !(replied && idle && second_release.is_none()) {
            match host.events.try_recv() {
                Ok(UiEvent::Backend { method, params, .. }) if method == "rpc_response" => {
                    replied |= params["request_id"] == id && params["result"]["ok"] == true;
                    if params["request_id"].as_u64() == second_release && second_release.is_some() {
                        assert!(replied, "B release overtook reconciliation");
                        assert_eq!(params["result"], json!({"ok":true,"ignored":true}));
                        second_release = None;
                    }
                }
                Ok(UiEvent::Backend { method, params, .. }) if method == "state_changed" => {
                    idle |= params["state"] == "idle" && params["generation"] == generation;
                }
                Ok(UiEvent::Backend { method, params, .. }) if method == "rpc_error" => {
                    bail!("{params}")
                }
                Ok(UiEvent::Backend { method, params, .. }) if method == "gesture_changed" => {
                    assert_ne!(params["latched"], true, "A latched hands-free");
                }
                _ => {}
            }
            ensure!(
                Instant::now() < deadline,
                "{terminal} failed to end recording"
            );
            thread::yield_now();
        }
        host.driver.close();
        host.await_clean_finish()?;
    }
    Ok(())
}

#[test]
fn repro_wave1_saturated_queue_drops_hotkey_release_and_capture_end() -> Result<()> {
    let data = tempfile::tempdir()?;
    let host = Host::start(data.path())?;
    let checkpoint = host.admit_checkpoint()?;
    let checkpoint_id = checkpoint.id;
    let bulk = (0..COMMAND_QUEUE_CAPACITY)
        .map(|_| host.admit("status", json!({}), false))
        .collect::<Result<Vec<_>>>()?;
    let first_bulk = bulk[0].id;
    let too_many = host.admit("status", json!({}), false)?;
    let too_many_id = too_many.id;
    host.park_driver(checkpoint)?;
    for request in bulk {
        host.driver.send(request);
    }
    assert!(host.sink.take_overflow().is_none());
    host.driver.send(too_many);
    assert_eq!(
        host.sink.take_overflow().unwrap()["request_id"],
        too_many_id
    );

    let admitted_at = Instant::now();
    let release = host.sink.send_control(ControlIntent::HotkeyReleased {
        gesture_id: 1,
        admitted_at,
        edge_ms: 123,
    });
    let cancel = host.sink.send_control(ControlIntent::Cancel {
        admitted_at,
        edge_ms: 124,
    });
    let capture_end = host
        .sink
        .send_control(ControlIntent::EndHotkeyCapture { lease_id: 42 });
    let (_, release_request) = host.take_control(release)?;
    assert_eq!(release_request.admitted_at, admitted_at);
    assert_eq!(release_request.params["edge_ms"], 123);
    host.driver.send_control(release_request);
    host.driver.send_control(host.take_control(cancel)?.1);
    let (intent, request) = host.take_control(capture_end)?;
    assert!(matches!(
        intent,
        ControlIntent::EndHotkeyCapture { lease_id: 42 }
    ));
    assert_eq!(request.method, "end_hotkey_capture");
    assert_eq!(request.params["lease_id"], 42);
    assert_eq!(host.events.len(), UI_QUEUE_CAPACITY);
    assert!(host.sink.take_overflow().is_none());

    // Free response capacity only after proving control was admitted while
    // both bulk lanes were full. The first bulk response must follow control.
    let deadline = Instant::now() + DEADLINE;
    let mut completed = Vec::new();
    while completed.len() < 4 {
        match host.events.try_recv() {
            Ok(UiEvent::Backend { method, params, .. }) if method == "rpc_response" => {
                completed.push(params["request_id"].as_u64().unwrap());
            }
            Ok(UiEvent::Backend { method, params, .. })
                if matches!(method.as_str(), "rpc_error" | "backend_disconnected") =>
            {
                bail!("{method}: {params}");
            }
            Err(async_channel::TryRecvError::Empty) => {
                ensure!(Instant::now() < deadline, "control responses timed out");
                thread::sleep(Duration::from_millis(1));
            }
            _ => {}
        }
    }
    assert_eq!(completed, [checkpoint_id, release, cancel, first_bulk]);
    host.driver.close();
    host.await_clean_finish()?;
    Ok(())
}

#[test]
fn saturated_ui_control_queue_preserves_fallback_requests_for_dispatch() -> Result<()> {
    let data = tempfile::tempdir()?;
    let host = Host::start(data.path())?;
    for _ in 0..CONTROL_EVENT_CAPACITY {
        host.sink.request("hotkey_pressed", json!({}));
    }
    let cancel = host.sink.request_checked("cancel", json!({}))?;
    let reconcile = host
        .sink
        .send_control(ControlIntent::HotkeyReconcileReleased {
            gesture_id: 1,
            edge_ms: 1_200,
            admitted_at: Instant::now(),
        });
    let release = host.sink.send_control(ControlIntent::HotkeyReleased {
        gesture_id: 2,
        edge_ms: 1_230,
        admitted_at: Instant::now(),
    });
    let capture_end = host
        .sink
        .send_control(ControlIntent::EndHotkeyCapture { lease_id: 42 });
    assert_eq!(host.sink.take_control_fallback().count(), 0);
    for _ in 0..CONTROL_EVENT_CAPACITY {
        host.controls.try_recv()?;
    }

    let mut dispatched = Vec::new();
    let mut platform_capture_end = None;
    for (intent, request) in host.sink.take_control_fallback() {
        dispatched.push(request.id);
        match &intent {
            ControlIntent::HotkeyReconcileReleased { gesture_id: 1, .. } => {
                assert_eq!(request.params["gesture_id"], 1);
            }
            ControlIntent::HotkeyReleased { gesture_id: 2, .. } => {
                assert_eq!(request.params["gesture_id"], 2);
            }
            _ => {}
        }
        if let ControlIntent::EndHotkeyCapture { lease_id } = intent {
            // The production Host keeps this action on the platform side.
            assert_eq!(request.method, "end_hotkey_capture");
            assert_eq!(request.params["lease_id"], lease_id);
            platform_capture_end = Some((request.id, lease_id));
        } else {
            host.driver.send_control(request);
        }
    }
    assert_eq!(dispatched, [cancel, reconcile, release, capture_end]);
    assert_eq!(platform_capture_end, Some((capture_end, 42)));
    assert_eq!(host.sink.take_control_fallback().count(), 0);
    let deadline = Instant::now() + DEADLINE;
    let mut responses = Vec::new();
    while responses.len() < 3 {
        match host.events.try_recv() {
            Ok(UiEvent::Backend { method, params, .. }) if method == "rpc_response" => {
                responses.push(params["request_id"].as_u64().unwrap());
            }
            Ok(UiEvent::Backend { method, params, .. })
                if matches!(method.as_str(), "rpc_error" | "backend_disconnected") =>
            {
                bail!("{method}: {params}");
            }
            Ok(_) => {}
            Err(async_channel::TryRecvError::Empty) => {
                ensure!(Instant::now() < deadline, "fallback responses timed out");
                thread::sleep(Duration::from_millis(1));
            }
            Err(error) => return Err(error.into()),
        }
    }
    assert_eq!(responses, [cancel, reconcile, release]);
    assert!(host.sink.take_overflow().is_none());
    host.driver.close();
    host.await_clean_finish()
}

#[test]
fn saturated_backend_control_queue_reports_rejection() -> Result<()> {
    let data = tempfile::tempdir()?;
    let host = Host::start(data.path())?;
    let checkpoint = host.admit_checkpoint()?;
    host.park_driver(checkpoint)?;

    let mut queued = Vec::new();
    for _ in 0..CONTROL_EVENT_CAPACITY {
        queued.push(host.sink.request("hotkey_pressed", json!({})));
    }
    assert_eq!(host.controls.len(), CONTROL_EVENT_CAPACITY);
    assert!(host.sink.take_overflow().is_none());

    for id in queued.into_iter().take(CONTROL_COMMAND_CAPACITY + 1) {
        host.driver.send_control(host.take_control(id)?.1);
    }
    let rejection = host
        .sink
        .take_overflow()
        .context("missing control queue rejection")?;
    assert_eq!(rejection["method"], "hotkey_pressed");
    assert!(
        rejection["message"]
            .as_str()
            .unwrap()
            .contains("Backend control queue")
    );
    assert!(host.sink.take_overflow().is_none());
    host.driver.close();
    host.await_clean_finish()
}

#[test]
fn saturated_backend_control_queue_retains_terminals_in_id_order() -> Result<()> {
    let data = tempfile::tempdir()?;
    let host = Host::start(data.path())?;
    let checkpoint = host.admit_checkpoint()?;
    let checkpoint_id = checkpoint.id;
    let bulk = host.admit("status", json!({}), true)?;
    let bulk_id = bulk.id;
    host.park_driver(checkpoint)?;
    let forward = |method, params| -> Result<u64> {
        let id = host.sink.request_checked(method, params)?;
        host.driver.send_control(host.take_control(id)?.1);
        Ok(id)
    };
    // These controls are inert while idle and let us exercise all three slots.
    let mut expected = vec![checkpoint_id];
    for edge_ms in 0..CONTROL_COMMAND_CAPACITY {
        expected.push(forward("hotkey_released", json!({"edge_ms":edge_ms}))?);
    }
    let old_release = forward("hotkey_released", json!({"edge_ms":40}))?;
    let old_cancel = forward("cancel", json!({"edge_ms":41}))?;
    let cancel = forward("cancel", json!({"edge_ms":42}))?;
    let reconcile = forward("hotkey_reconcile_released", json!({"edge_ms":43}))?;
    let release = forward("hotkey_released", json!({"edge_ms":44}))?;
    assert!(cancel < reconcile && reconcile < release);
    expected.extend([cancel, reconcile, release, bulk_id]);
    host.driver.send(bulk);
    for id in [old_cancel, old_release] {
        let rejected = host.sink.take_overflow().context("missing superseded ID")?;
        assert_eq!(rejected["request_id"], id);
        assert!(rejected["message"].as_str().unwrap().contains("superseded"));
    }
    assert!(host.sink.take_overflow().is_none());
    let deadline = Instant::now() + DEADLINE;
    let mut replies = Vec::new();
    while replies.len() < expected.len() {
        match host.events.try_recv() {
            Ok(UiEvent::Backend { method, params, .. }) if method == "rpc_response" => {
                replies.push(params["request_id"].as_u64().unwrap());
            }
            Ok(UiEvent::Backend { method, params, .. })
                if matches!(method.as_str(), "rpc_error" | "backend_disconnected") =>
            {
                bail!("{method}: {params}");
            }
            Err(async_channel::TryRecvError::Empty) => {
                ensure!(
                    Instant::now() < deadline,
                    "retained terminal replies timed out"
                );
                thread::sleep(Duration::from_millis(1));
            }
            _ => {}
        }
    }
    assert_eq!(replies, expected);
    host.driver.close();
    host.await_clean_finish()
}

#[test]
fn checked_ui_rejections_are_direct_and_untracked_callbacks_coalesce() -> Result<()> {
    let data = tempfile::tempdir()?;
    let host = Host::start(data.path())?;
    host.fill_ui();
    let mut rejected = HashSet::new();
    for value in 0..4 {
        let error = host
            .sink
            .request_checked("set_config", json!({"key":"audio.gain","value":value}))
            .unwrap_err();
        assert!(rejected.insert(error.request.id));
        assert_eq!(error.request.params["value"], value);
        assert!(error.message.contains("full"));
        let params = error.into_params();
        assert_eq!(params["method"], "set_config");
        assert!(params["message"].as_str().unwrap().contains("not accepted"));
    }
    assert!(
        host.sink.take_overflow().is_none(),
        "checked failures must not depend on a later overflow poll"
    );
    let mut last = 0;
    for _ in 0..1000 {
        last = host.sink.request("status", json!({}));
    }
    let summary = host
        .sink
        .take_overflow()
        .context("missing aggregated callback rejection")?;
    assert_eq!(summary["request_id"], last);
    assert_eq!(summary["rejected_count"], 1000);
    assert!(host.sink.take_overflow().is_none());
    assert_eq!(host.events.len(), UI_QUEUE_CAPACITY);
    host.driver.close();
    assert!(
        host.sink
            .request_checked("status", json!({}))
            .unwrap_err()
            .message
            .contains("closed")
    );
    host.await_clean_finish()
}

#[test]
fn checked_request_budget_is_bounded_and_released_when_requests_are_consumed() -> Result<()> {
    let data = tempfile::tempdir()?;
    let host = Host::start(data.path())?;
    let mut held = Vec::with_capacity(REQUEST_CAPACITY);
    for _ in 0..REQUEST_CAPACITY {
        held.push(host.admit("status", json!({}), true)?);
    }
    assert!(
        host.sink
            .request_checked("status", json!({}))
            .unwrap_err()
            .message
            .contains("awaiting completion")
    );
    drop(held.pop());
    held.push(host.admit("status", json!({}), true)?);
    assert_eq!(held.len(), REQUEST_CAPACITY);
    drop(held);
    host.admit("status", json!({}), true)?;
    host.driver.close();
    host.await_clean_finish()
}

#[test]
fn full_backend_and_ui_queues_retain_every_checked_rejection_id() -> Result<()> {
    let data = tempfile::tempdir()?;
    let host = Host::start(data.path())?;
    let checkpoint = host.admit_checkpoint()?;
    let pending = (0..COMMAND_QUEUE_CAPACITY)
        .map(|_| host.admit("status", json!({}), true))
        .collect::<Result<Vec<_>>>()?;
    let rejected = (0..4)
        .map(|value| host.admit("status", json!({"correlation":value}), true))
        .collect::<Result<Vec<_>>>()?;
    let expected = rejected
        .iter()
        .map(|request| request.id)
        .collect::<Vec<_>>();
    host.park_driver(checkpoint)?;
    for request in pending {
        host.driver.send(request);
    }
    for request in rejected {
        host.driver.send(request);
    }
    assert_eq!(host.events.len(), UI_QUEUE_CAPACITY);
    for id in expected {
        let error = host
            .sink
            .take_overflow()
            .context("a rejected pending ID was lost while UI queue was full")?;
        assert_eq!(error["request_id"], id);
        assert_eq!(error["durable"], false);
        assert!(error.get("params").is_none());
        assert!(
            error["message"]
                .as_str()
                .unwrap()
                .contains("Backend command queue")
        );
    }
    assert!(host.sink.take_overflow().is_none());
    host.driver.close();
    host.await_clean_finish()
}

#[test]
fn quit_handoff_preserves_ui_edits_after_a_full_backend_queue_in_order() -> Result<()> {
    let data = tempfile::tempdir()?;
    let host = Host::start(data.path())?;
    let checkpoint = host.admit_checkpoint()?;
    let backend = (0..COMMAND_QUEUE_CAPACITY)
        .map(|_| {
            host.admit(
                "set_config",
                json!({"key":"ui.language","value":"zh"}),
                true,
            )
        })
        .collect::<Result<Vec<_>>>()?;
    let handoff = (0..UI_QUEUE_CAPACITY).map(|index| host.admit("ui_action",
        json!({"action":"setConfig","key":"ui.language","value":if index + 1 == UI_QUEUE_CAPACITY { "en" } else { "zh" }}), true)).collect::<Result<Vec<_>>>()?;
    assert_eq!(handoff.len(), UI_QUEUE_CAPACITY);
    host.park_driver(checkpoint)?;
    for request in backend {
        host.driver.send(request);
    }
    assert!(
        host.sink.take_overflow().is_none(),
        "backend slots were not all available"
    );
    let close = Instant::now();
    host.driver.close_with_requests(handoff)?;
    let close_elapsed = close.elapsed();
    assert!(
        close.elapsed() < Duration::from_millis(100),
        "close waited for backend writes on the caller thread"
    );
    host.await_clean_finish()?;
    println!(
        "queue_shutdown: {} backend + {} UI writes; caller {:.3} ms; durable completion {:.3} s",
        COMMAND_QUEUE_CAPACITY,
        UI_QUEUE_CAPACITY,
        close_elapsed.as_secs_f64() * 1000.0,
        close.elapsed().as_secs_f64()
    );
    assert_eq!(
        ConfigRepository::open(&data.path().join("config.yaml"))?
            .config
            .get("ui.language"),
        "en",
        "last accepted UI edit was dropped or executed before the older backend queue"
    );
    Ok(())
}

#[test]
fn close_handoff_is_bounded_and_wakes_an_idle_driver() -> Result<()> {
    let data = tempfile::tempdir()?;
    let host = Host::start(data.path())?;
    let mut oversized = Vec::with_capacity(UI_QUEUE_CAPACITY + 1);
    for _ in 0..=UI_QUEUE_CAPACITY {
        oversized.push(host.admit(
            "set_config",
            json!({"key":"ui.language","value":"en"}),
            false,
        )?);
    }
    assert!(
        host.driver
            .close_with_requests(oversized)
            .unwrap_err()
            .to_string()
            .contains("capacity")
    );
    // A rejected oversize handoff must leave normal bounded admission open.
    let save = host.admit(
        "set_config",
        json!({"key":"ui.language","value":"en"}),
        true,
    )?;
    host.driver.close_with_requests(vec![save])?;
    host.await_clean_finish()?;
    assert_eq!(
        ConfigRepository::open(&data.path().join("config.yaml"))?
            .config
            .get("ui.language"),
        "en"
    );
    Ok(())
}

#[test]
fn ignore_all_immediately_followed_by_quit_persists() -> Result<()> {
    let data = tempfile::tempdir()?;
    let path = data.path().join("dictionary-learning.sqlite3");
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_secs_f64();
    let ids = {
        let mut store = LearningStore::open(&path, now)?;
        let mut ids = Vec::new();
        for index in 0..2 {
            let job = store
                .enqueue(&[json!({"observation_id":format!("fixture-{index}")})], now)?
                .remove(0);
            store.finish(&job.id, "review", &Decision::ignore("fixture"), None, now)?;
            ids.push(job.id);
        }
        ids
    };
    let host = Host::start(data.path())?;
    host.edit_then_quit(
        "ui_action",
        json!({"action":"rejectAllDictionaryLearning","ids":ids}),
    )?;
    let store = LearningStore::open(&path, now)?;
    for id in ids {
        assert_eq!(
            store.get(&id)?.context("review row missing")?.status,
            "ignored"
        );
    }
    Ok(())
}

#[test]
fn platform_audio_preset_immediately_followed_by_quit_persists() -> Result<()> {
    let data = tempfile::tempdir()?;
    let host = Host::start(data.path())?;
    host.edit_then_quit("platform_apply_audio_preset", json!({"preset":"noisy"}))?;
    let config = ConfigRepository::open(&data.path().join("config.yaml"))?.config;
    assert_eq!(config.get("audio.gain_mode"), "manual");
    assert_eq!(config.get("audio.gain"), 6.0);
    assert_eq!(config.get("audio.highpass_filter"), true);
    assert_eq!(config.get("audio.highpass_freq"), 280);
    assert_eq!(config.get("audio.soft_limiter"), true);
    Ok(())
}

#[test]
fn shutdown_reports_config_write_failures_and_continues_both_durable_queues() -> Result<()> {
    let data = tempfile::tempdir()?;
    let host = Host::start(data.path())?;
    assert!(!host.driver.finished());
    assert_eq!(host.driver.shutdown_failures(), ShutdownFailures::default());
    let checkpoint = host.admit_checkpoint()?;
    let mut backend = vec![
        host.admit(
            "set_config",
            json!({"key":"api_key","value":"isolated-secret-must-not-leak"}),
            true,
        )?,
        host.admit(
            "add_dict_entry",
            json!({"term":"backend saved after failure"}),
            true,
        )?,
        host.admit(
            "set_config",
            json!({"key":"ui.language","value":"zh"}),
            true,
        )?,
    ];
    while backend.len() < COMMAND_QUEUE_CAPACITY {
        backend.push(host.admit("status", json!({}), true)?);
    }
    let handoff = vec![
        host.admit(
            "ui_action",
            json!({"action":"setConfig","key":"llm.prompt_overrides","value":{
                "tone":{"enabled":true,"prompt":"private prompt must not leak"}}}),
            true,
        )?,
        host.admit(
            "ui_action",
            json!({"action":"addDictEntry","term":"UI saved after failure"}),
            true,
        )?,
        host.admit("set_config", json!({"key":"audio.gain","value":23}), true)?,
        host.admit(
            "add_dict_entry",
            json!({"term":"final accepted edit saved"}),
            true,
        )?,
    ];
    host.park_driver(checkpoint)?;
    // The backend is already open and a successful RPC is blocked by the UI
    // queue. Replacing only this fixture's destination forces atomic rename
    // to fail; permissions/root behavior cannot accidentally bypass it.
    let config = data.path().join("config.yaml");
    std::fs::remove_file(&config)?;
    std::fs::create_dir(&config)?;
    for request in backend {
        host.driver.send(request);
    }
    assert!(host.sink.take_overflow().is_none());
    host.driver.close_with_requests(handoff)?;
    host.await_finished()?;
    let failures = host.driver.shutdown_failures();
    assert_eq!(
        failures,
        ShutdownFailures {
            failed_durable_requests: 4,
            durability_uncertain_writes: 0,
            cleanup_failed: false,
        }
    );
    // Exact aggregate output and fixed layout rule out requests, keys, API
    // credentials, prompts, file paths and error text leaking via this API.
    assert_eq!(
        failures.summary(),
        "ShutdownFailures { failed_durable_requests: 4, durability_uncertain_writes: 0, cleanup_failed: false }"
    );
    assert!(std::mem::size_of::<ShutdownFailures>() <= 3 * std::mem::size_of::<usize>());
    assert_eq!(host.driver.shutdown_failures(), failures);
    assert!(config.is_dir());
    let entries = Dictionary::open(&data.path().join("dictionary.yaml"))?.entries;
    assert_eq!(
        entries
            .iter()
            .map(|entry| entry.term.as_str())
            .collect::<Vec<_>>(),
        [
            "backend saved after failure",
            "UI saved after failure",
            "final accepted edit saved"
        ],
        "a failed save stopped later durable requests or reordered the handoff"
    );
    Ok(())
}
