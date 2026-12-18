// SPDX-License-Identifier: GPL-3.0-only
//! Main-thread acceptance using real Host handlers and a native AppKit panel.
use super::*;
use crate::{
    bridge::{CONTROL_COMMAND_CAPACITY, ControlIntent, UI_QUEUE_CAPACITY},
    platform::HotkeyReplay,
};
use anyhow::ensure;
use base64::engine::general_purpose::STANDARD;
use std::path::Path;
use vocal_more_backend::{application::Options, config::ConfigRepository};

type Controls = async_channel::Receiver<ControlEvent>;

pub fn run_host_lifecycle_checks(cx: &mut App, data: &Path) -> Result<()> {
    let mut options = Options::new(data.into());
    options.allow_test_sources = true;
    options.environment_key = Some("fixture-only".into());
    let mut config = ConfigRepository::open(&data.join("config.yaml"))?;
    config.update("asr.model", &json!("qwen3.5-omni-plus"))?;
    config.update("enable_polish", &json!(false))?;
    config.update("auto_paste", &json!(false))?;
    let (endpoints, provider_result) = fixture_provider("lifecycle fixture words", 2)?;
    options.endpoints = endpoints;
    let (driver, commands, UiReceivers { events, controls }) = BackendDriver::start(options)?;
    let (wake, _wake_rx) = async_channel::bounded(1);
    let host = DesktopHost::new(driver, commands, events, wake, true, false)?;
    let host = cx.new(|_| host);
    host.update(cx, |host, cx| {
        let result = (|| {
            pump_until(host, cx, |event| {
                matches!(event,
                UiEvent::Backend { method, .. } if method == "environment_changed")
            })?;
            host.send(
                "set_config",
                json!({"key":"asr.model","value":"qwen3.5-omni-plus"}),
                None,
            );
            pump_until(host, cx, |event| {
                matches!(event,
                UiEvent::Backend { method, params, .. }
                    if method == "config_changed"
                        && params["config"]["asr"]["model"] == "qwen3.5-omni-plus")
            })?;
            let mut replay = HotkeyReplay::default();
            reconcile_with_full_driver_queue_hides_capsule_and_releases_app_nap(
                host,
                &controls,
                &mut replay,
                cx,
            )?;
            hold_release_with_full_driver_queue_hides_capsule_and_releases_app_nap(
                host,
                &controls,
                &mut replay,
                cx,
            )?;
            // The remaining fixtures deliver replies explicitly to choose their order.
            host.snapshot["config"]["default_mode"] = json!("walkie_talkie");
            cancel_during_reversible_starting_hides_capsule_and_ignores_late_start(
                host, &controls, cx,
            )?;
            lost_starting_reconciles_on_terminal_or_active_phase(host, &controls, cx)?;
            authoritative_start_adopts_hands_free_in_place(host, &controls, cx)?;
            authoritative_start_retries_unshown_capsule(host, &controls, cx)?;
            delayed_snapshot_preserves_refreshed_devices(host, cx)?;
            delayed_snapshot_preserves_current_config(host, cx)?;
            screen_context_start_honors_model_capability(host, &controls, cx)
        })();
        host.close(cx);
        let deadline = Instant::now() + Duration::from_secs(2);
        while !host.driver.finished() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(1));
        }
        result?;
        ensure!(host.driver.finished(), "fixture backend did not finish");
        provider_result
            .recv_blocking()
            .context("lifecycle provider did not complete")??;
        println!("PASS native Host lifecycle checks");
        Ok(())
    })
}

fn pump_until(
    host: &mut DesktopHost,
    cx: &mut Context<DesktopHost>,
    mut ready: impl FnMut(&UiEvent) -> bool,
) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Ok(event) = host.events.try_recv() {
            if let UiEvent::Backend { method, params, .. } = &event {
                ensure!(
                    method != "rpc_error" && method != "backend_disconnected",
                    "{method}: {params}"
                );
            }
            let reached = ready(&event);
            if let UiEvent::Backend { method, params, .. } = &event
                && method == "initialized"
            {
                // Exercise the capsule without opening the system clipboard,
                // updater, or event tap.
                host.snapshot = params.clone();
            } else {
                host.event(event, false, cx);
            }
            if reached {
                return Ok(());
            }
        }
        ensure!(Instant::now() < deadline, "host fixture timed out");
        std::thread::sleep(Duration::from_millis(1));
    }
}

fn reconcile_with_full_driver_queue_hides_capsule_and_releases_app_nap(
    host: &mut DesktopHost,
    controls: &Controls,
    replay: &mut HotkeyReplay,
    cx: &mut Context<DesktopHost>,
) -> Result<()> {
    saturated_driver_gesture_finishes(host, controls, replay, cx, true)?;
    println!("PASS reconcile_with_full_driver_queue_hides_capsule_and_releases_app_nap");
    Ok(())
}

fn hold_release_with_full_driver_queue_hides_capsule_and_releases_app_nap(
    host: &mut DesktopHost,
    controls: &Controls,
    replay: &mut HotkeyReplay,
    cx: &mut Context<DesktopHost>,
) -> Result<()> {
    saturated_driver_gesture_finishes(host, controls, replay, cx, false)?;
    println!("PASS hold_release_with_full_driver_queue_hides_capsule_and_releases_app_nap");
    Ok(())
}

fn saturated_driver_gesture_finishes(
    host: &mut DesktopHost,
    controls: &Controls,
    replay: &mut HotkeyReplay,
    cx: &mut Context<DesktopHost>,
    reconcile: bool,
) -> Result<()> {
    let press = host
        .commands
        .send_control(replay.fn_edge(true, 1_000).context("A press")?);
    let ControlEvent::Intent(_, mut request) = controls.try_recv()?;
    ensure!(request.id == press);
    request.params["source"] = json!({"kind":"stream"});
    host.control(request, cx);
    pump_until(host, cx, |event| {
        matches!(event,
        UiEvent::Backend { method, params, .. } if method == "state_changed" && params["state"] == "recording")
    })?;
    ensure!(host.activity.is_some());
    ensure!(
        host.capsule
            .as_ref()
            .is_some_and(|capsule| capsule.is_visible() && capsule.current_state() == "recording")
    );
    let generation = session_generation(&host.snapshot);
    let pcm = base64::Engine::encode(&STANDARD, [1u8; 1280]);
    for _ in 0..5 {
        let append = host
            .commands
            .request_checked("append", json!({"generation":generation, "pcm_base64":pcm}))?;
        pump_until(host, cx, |event| {
            matches!(event, UiEvent::Backend { method, params, .. }
                if method == "rpc_response" && params["request_id"] == append)
        })?;
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let status = host.commands.request_checked("status", json!({}))?;
        let mut captured = false;
        pump_until(host, cx, |event| {
            if let UiEvent::Backend { method, params, .. } = event
                && method == "rpc_response"
                && params["request_id"] == status
            {
                captured = params["result"]["core"]["pcm_bytes"]
                    .as_u64()
                    .is_some_and(|bytes| bytes >= 6400);
                return true;
            }
            false
        })?;
        if captured {
            break;
        }
        ensure!(Instant::now() < deadline, "fixture PCM never reached A");
    }

    let checkpoint = host.commands.request_checked("status", json!({}))?;
    let queue = host.events.clone();
    let request = loop {
        let event = queue.try_recv()?;
        match event {
            UiEvent::Request(request) if request.id == checkpoint => break request,
            other => host.event(other, false, cx),
        }
    };
    for _ in 0..UI_QUEUE_CAPACITY {
        host.commands.emit("queue_filler", json!({}));
    }
    ensure!(queue.is_full());
    host.driver.send(request);
    let deadline = Instant::now() + Duration::from_secs(5);
    while host.driver.pending_bulk_requests() != 0 {
        ensure!(
            Instant::now() < deadline,
            "driver did not take status checkpoint"
        );
        std::thread::sleep(Duration::from_millis(1));
    }
    for _ in 0..CONTROL_COMMAND_CAPACITY {
        dispatch_control(
            host,
            controls,
            ControlIntent::HotkeyPressed {
                gesture_id: 1,
                edge_ms: 1_001,
                admitted_at: Instant::now(),
            },
            cx,
        )?;
    }
    let a_terminal = if reconcile {
        replay.tap_disabled(1_200)
    } else {
        replay.fn_edge(false, 1_370)
    };
    let (terminal, _) = dispatch_control(host, controls, a_terminal.context("A terminal")?, cx)?;
    // Observe the rejection at driver admission. DesktopHost::control polls
    // and consumes overflow itself, so a second poll cannot assert this.
    let b_press = if reconcile { 1_210 } else { 1_380 };
    expect_driver_rejection(
        host,
        controls,
        replay.fn_edge(true, b_press).context("B press")?,
        "full",
    )?;
    expect_driver_rejection(
        host,
        controls,
        replay.fn_edge(false, b_press + 20).context("B release")?,
        "press was not accepted",
    )?;
    ensure!(host.provisional_start.is_none());
    ensure!(session_generation(&host.snapshot) == generation);
    ensure!(host.commands.take_overflow().is_none());
    let mut replied = false;
    let mut latched = false;
    let mut idle = false;
    pump_until(host, cx, |event| {
        if let UiEvent::Backend { method, params, .. } = event {
            replied |= method == "rpc_response"
                && params["request_id"] == terminal
                && params["result"] == json!({"ok":true});
            latched |= method == "gesture_changed" && params["latched"] == true;
            idle |= method == "state_changed"
                && params["state"] == "idle"
                && params["generation"] == generation;
        }
        replied && idle
    })?;
    ensure!(!latched, "A latched hands-free");
    let capsule = host.capsule.as_mut().context("capsule was never created")?;
    let deadline = Instant::now() + Duration::from_secs(2);
    while capsule.is_visible() {
        ensure!(
            Instant::now() < deadline,
            "capsule hide animation did not complete"
        );
        capsule.tick();
        std::thread::sleep(Duration::from_millis(1));
    }
    assert_idle(host)?;
    Ok(())
}

fn expect_driver_rejection(
    host: &DesktopHost,
    controls: &Controls,
    intent: ControlIntent,
    message: &str,
) -> Result<()> {
    let id = host.commands.send_control(intent);
    let ControlEvent::Intent(_, request) = controls.try_recv()?;
    ensure!(request.id == id);
    host.driver.send_control(request);
    let rejected = host
        .commands
        .take_overflow()
        .context("missing driver rejection")?;
    ensure!(rejected["request_id"] == id);
    ensure!(
        rejected["message"]
            .as_str()
            .is_some_and(|text| text.contains(message))
    );
    Ok(())
}

fn dispatch_control(
    host: &mut DesktopHost,
    controls: &Controls,
    intent: ControlIntent,
    cx: &mut Context<DesktopHost>,
) -> Result<(u64, u64)> {
    let id = host.commands.send_control(intent);
    let ControlEvent::Intent(_, request) = controls.try_recv()?;
    ensure!(request.id == id);
    let epoch = request.epoch;
    host.control(request, cx);
    Ok((id, epoch))
}

fn press(
    host: &mut DesktopHost,
    controls: &Controls,
    cx: &mut Context<DesktopHost>,
) -> Result<(u64, u64)> {
    let admitted = dispatch_control(
        host,
        controls,
        ControlIntent::HotkeyPressed {
            gesture_id: 1,
            edge_ms: 1,
            admitted_at: Instant::now(),
        },
        cx,
    )?;
    ensure!(
        host.provisional_start
            .is_some_and(|start| start.request_id == admitted.0)
    );
    ensure!(
        host.capsule
            .as_ref()
            .is_some_and(|capsule| capsule.is_visible() && capsule.current_state() == "starting")
    );
    ensure!(host.activity.is_some());
    Ok(admitted)
}

fn cancel_during_reversible_starting_hides_capsule_and_ignores_late_start(
    host: &mut DesktopHost,
    controls: &Controls,
    cx: &mut Context<DesktopHost>,
) -> Result<()> {
    let (_, epoch) = press(host, controls, cx)?;
    dispatch_control(
        host,
        controls,
        ControlIntent::Cancel {
            edge_ms: 2,
            admitted_at: Instant::now(),
        },
        cx,
    )?;
    assert_idle(host)?;
    let generation = session_generation(&host.snapshot) + 1;
    let late_start = json!({"state":"starting","generation":generation,"_ui_epoch":epoch});
    host.backend_event("state_changed", late_start.clone(), cx);
    assert_idle(host)?;
    host.backend_event(
        "state_changed",
        json!({"state":"idle","generation":generation,"_ui_epoch":epoch}),
        cx,
    );
    host.backend_event("audio_input_status", json!({"phase":"planned"}), cx);
    host.backend_event(
        "resync",
        json!({"state":"starting","generation":generation,"audio_input_status":{"phase":"starting"},
        "_ui_epoch":epoch,"config":{"default_mode":"walkie_talkie"}}),
        cx,
    );
    assert_idle(host)?;
    ensure!(host.snapshot["audio_input_status"]["phase"] == "planned");

    let (request_id, _) = press(host, controls, cx)?;
    host.backend_event("state_changed", late_start, cx);
    ensure!(
        host.provisional_start
            .is_some_and(|start| start.request_id == request_id)
    );
    dispatch_control(
        host,
        controls,
        ControlIntent::Cancel {
            edge_ms: 2,
            admitted_at: Instant::now(),
        },
        cx,
    )?;
    assert_idle(host)?;
    println!("PASS cancel_during_reversible_starting_hides_capsule_and_ignores_late_start");
    Ok(())
}

fn lost_starting_reconciles_on_terminal_or_active_phase(
    host: &mut DesktopHost,
    controls: &Controls,
    cx: &mut Context<DesktopHost>,
) -> Result<()> {
    for method in ["state_changed", "resync"] {
        let (_, epoch) = press(host, controls, cx)?;
        let generation = session_generation(&host.snapshot);
        // A snapshot taken before admission must leave this new request alone.
        host.backend_event(
            "resync",
            json!({"state":"idle","generation":generation,
            "_ui_epoch":epoch,"config":{"default_mode":"walkie_talkie"}}),
            cx,
        );
        ensure!(host.provisional_start.is_some() && host.activity.is_some());
        host.backend_event(
            method,
            json!({"state":"idle","generation":generation+1,
            "_ui_epoch":epoch,"config":{"default_mode":"walkie_talkie"}}),
            cx,
        );
        assert_idle(host)?;
    }
    for (method, state) in [("state_changed", "recording"), ("resync", "processing")] {
        let (_, epoch) = press(host, controls, cx)?;
        let generation = session_generation(&host.snapshot) + 1;
        host.backend_event(
            method,
            json!({"state":state,"generation":generation,
            "_ui_epoch":epoch,"config":{"default_mode":"walkie_talkie"}}),
            cx,
        );
        host.backend_event(
            "resync",
            json!({"state":"starting","generation":generation,
                "_ui_epoch":epoch,"config":{"default_mode":"walkie_talkie"}}),
            cx,
        );
        ensure!(host.provisional_start.is_none() && host.activity.is_some());
        ensure!(host.snapshot["state"] == state);
        ensure!(
            host.capsule
                .as_ref()
                .is_some_and(|capsule| capsule.current_state() == state)
        );
        host.backend_event(
            "state_changed",
            json!({"state":"idle","generation":generation,"_ui_epoch":epoch}),
            cx,
        );
        ensure!(host.activity.is_none() && host.provisional_start.is_none());
    }
    println!("PASS lost_starting_reconciles_on_terminal_or_active_phase");
    Ok(())
}

fn authoritative_start_adopts_hands_free_in_place(
    host: &mut DesktopHost,
    controls: &Controls,
    cx: &mut Context<DesktopHost>,
) -> Result<()> {
    let (id, epoch) = press(host, controls, cx)?;
    let generation = session_generation(&host.snapshot) + 1;
    let presentation = |host: &DesktopHost| -> Result<(String, bool)> {
        let (mode, finish) = host
            .capsule
            .as_ref()
            .context("missing capsule")?
            .recording_presentation();
        Ok((mode.to_owned(), finish))
    };
    ensure!(presentation(host)? == ("pushToTalk".into(), false));
    host.backend_event(
        "rpc_response",
        json!({"request_id":id,"method":"hotkey_pressed","_ui_epoch":epoch,
        "result":{"ok":true,"state":"starting","generation":generation}}),
        cx,
    );
    ensure!(host.provisional_start.is_none() && host.activity.is_some());
    ensure!(host.snapshot["state"] == "starting");
    host.backend_event(
        "state_changed",
        json!({"state":"starting","generation":generation,
        "_ui_epoch":epoch,"current_mode":"realtime_long"}),
        cx,
    );
    ensure!(presentation(host)? == ("handsFree".into(), false));
    host.backend_event(
        "state_changed",
        json!({"state":"recording","generation":generation,
        "_ui_epoch":epoch,"current_mode":"realtime_long"}),
        cx,
    );
    ensure!(presentation(host)? == ("handsFree".into(), true));
    host.backend_event(
        "state_changed",
        json!({"state":"idle","generation":generation,"_ui_epoch":epoch}),
        cx,
    );
    ensure!(host.activity.is_none());
    println!("PASS authoritative_start_adopts_hands_free_in_place");
    Ok(())
}

fn delayed_snapshot_preserves_refreshed_devices(
    host: &mut DesktopHost,
    cx: &mut Context<DesktopHost>,
) -> Result<()> {
    let generation = session_generation(&host.snapshot);
    host.backend_event(
        "devices_changed",
        json!({"devices_revision":2,
        "devices":[{"id":"refreshed"}],"audio_input_status":{"selected":"refreshed"}}),
        cx,
    );
    host.backend_event(
        "rpc_response",
        json!({"method":"snapshot","result":{
            "state":"idle","generation":generation,"config":{},"devices_revision":1,
            "devices":[{"id":"old"}],"audio_input_status":{"selected":"old"}
        }}),
        cx,
    );
    ensure!(host.snapshot["devices_revision"] == 2);
    ensure!(host.snapshot["devices"][0]["id"] == "refreshed");
    ensure!(host.snapshot["audio_input_status"]["selected"] == "refreshed");
    println!("PASS delayed_snapshot_preserves_refreshed_devices");
    Ok(())
}

fn delayed_snapshot_preserves_current_config(
    host: &mut DesktopHost,
    cx: &mut Context<DesktopHost>,
) -> Result<()> {
    let config = |revision, key_set, hotkeys| {
        json!({
            "config_revision":revision, "api_key_set":key_set,
            "config":{"hotkey":{"active_hotkeys":hotkeys}}
        })
    };
    let older = config(2, true, json!(["fn"]));
    for current in [
        config(3, false, json!([])),
        config(4, false, json!(["double_cmd"])),
    ] {
        host.backend_event("config_changed", current.clone(), cx);
        host.backend_event(
            "rpc_response",
            json!({"method":"snapshot","result":older}),
            cx,
        );
        for field in ["config", "api_key_set", "config_revision"] {
            ensure!(
                host.snapshot[field] == current[field],
                "stale snapshot replaced {field}"
            );
        }
    }
    println!("PASS delayed_snapshot_preserves_current_config");
    Ok(())
}

fn screen_context_start_honors_model_capability(
    host: &mut DesktopHost,
    controls: &Controls,
    cx: &mut Context<DesktopHost>,
) -> Result<()> {
    let previous_models = host.snapshot["asr_models"].clone();
    let previous_model = host.snapshot["config"]["asr"]["model"].clone();
    let previous_screen = host.snapshot["config"]["screen_context_enabled"].clone();

    host.snapshot["asr_models"] = json!([
        {"id": "qwen-audio-3.1-asr-flash-message", "supports_screen_context": false},
        {"id": "qwen3.8-omni-flash-realtime", "supports_screen_context": true}
    ]);
    host.snapshot["config"]["screen_context_enabled"] = json!(true);

    host.snapshot["config"]["asr"]["model"] = json!("qwen-audio-3.1-asr-flash-message");
    let id = host.commands.send_control(ControlIntent::HotkeyPressed {
        gesture_id: 1,
        edge_ms: 1,
        admitted_at: Instant::now(),
    });
    let ControlEvent::Intent(_, mut request) = controls.try_recv()?;
    ensure!(request.id == id);
    ensure!(!host.reserve_screen_context(&mut request));
    ensure!(request.params.get("screen_context").is_none());
    ensure!(host.screen.is_none());
    host.control(request, cx);
    ensure!(host.screen.is_none());
    dispatch_control(
        host,
        controls,
        ControlIntent::Cancel {
            edge_ms: 2,
            admitted_at: Instant::now(),
        },
        cx,
    )?;
    assert_idle(host)?;

    host.snapshot["config"]["asr"]["model"] = json!("qwen3.8-omni-flash-realtime");
    let id = host.commands.send_control(ControlIntent::HotkeyPressed {
        gesture_id: 1,
        edge_ms: 3,
        admitted_at: Instant::now(),
    });
    let ControlEvent::Intent(_, mut request) = controls.try_recv()?;
    ensure!(request.id == id);
    ensure!(host.reserve_screen_context(&mut request));
    ensure!(request.params["screen_context"] == json!(true));
    ensure!(host.screen.as_ref().is_some_and(|s| s.request == id));
    host.screen = None;
    host.control(request, cx);
    ensure!(host.screen.as_ref().is_some_and(|s| s.request == id));
    dispatch_control(
        host,
        controls,
        ControlIntent::Cancel {
            edge_ms: 4,
            admitted_at: Instant::now(),
        },
        cx,
    )?;
    ensure!(host.screen.is_none());
    assert_idle(host)?;

    host.snapshot["asr_models"] = previous_models;
    host.snapshot["config"]["asr"]["model"] = previous_model;
    host.snapshot["config"]["screen_context_enabled"] = previous_screen;
    println!("PASS screen_context_start_honors_model_capability");
    Ok(())
}

fn authoritative_start_retries_unshown_capsule(
    host: &mut DesktopHost,
    controls: &Controls,
    cx: &mut Context<DesktopHost>,
) -> Result<()> {
    let (_, epoch) = press(host, controls, cx)?;
    let generation = session_generation(&host.snapshot) + 1;
    // Reproduce the retained timestamp and missing panel after local creation fails.
    host.capsule.take();
    host.capsule_show_since = host.provisional_start.map(|start| start.admitted_at);
    host.backend_event(
        "state_changed",
        json!({"state":"starting","generation":generation,
            "_ui_epoch":epoch,"current_mode":"realtime_long"}),
        cx,
    );
    ensure!(host.capsule.as_ref().is_some_and(Capsule::is_visible));
    ensure!(
        host.capsule_show_since.is_none(),
        "retry must consume the timing sample"
    );
    host.backend_event(
        "state_changed",
        json!({"state":"idle","generation":generation,"_ui_epoch":epoch}),
        cx,
    );
    assert_idle(host)?;
    println!("PASS authoritative_start_retries_unshown_capsule");
    Ok(())
}

fn assert_idle(host: &DesktopHost) -> Result<()> {
    ensure!(host.snapshot["state"] == "idle");
    ensure!(
        host.provisional_start.is_none(),
        "provisional owner survived idle"
    );
    ensure!(host.activity.is_none(), "App Nap guard survived idle");
    ensure!(
        host.capsule
            .as_ref()
            .is_some_and(|capsule| !capsule.is_visible() && capsule.current_state() == "hidden"),
        "native capsule survived idle"
    );
    Ok(())
}

const NATIVE_TRACE_TEXT: &str = "native trace fixture words";
const NATIVE_TRACE_KEY: &str = "synthetic-native-key-must-not-appear-in-trace";

/// Install the core's device-free native ABI fixture. Its first read waits
/// for the WindowServer presentation check, and its sixth read proves the
/// first five blocks have already crossed the native owner.
fn trace_audio(data: &Path) -> Result<vocal_more_core::audio::NativeAudio> {
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
    let source = data.join("trace_audio.c");
    let library = data.join("trace_audio.dylib");
    std::fs::write(
        &source,
        format!(
            r#"
#define vm_audio_read fixture_read
#include "native_fixture.c"
#undef vm_audio_read
int32_t vm_audio_read(vm_audio_stream *stream, int16_t *dst, uint32_t capacity,
    uint32_t *frames, float *rms, uint32_t timeout, char *error, size_t size) {{
    if (stream->stopped) return 2;
    if (stream->blocks == 5) {{
        FILE *ready = fopen({ready:?}, "a");
        if (!ready || fclose(ready) != 0) return -1;
        ++stream->blocks;
    }}
    if (stream->blocks > 5 || access({gate:?}, F_OK) != 0) {{
        usleep(1000);
        return 0;
    }}
    return fixture_read(stream, dst, capacity, frames, rms, timeout, error, size);
}}
"#,
            ready = data.join("native-capture-ready"),
            gate = data.join("native-capture-start"),
        ),
    )?;
    let compile = std::process::Command::new("cc")
        .args(["-dynamiclib", "-pthread", "-I"])
        .arg(manifest.join("../core/tests"))
        .arg("-I")
        .arg(manifest.join("../../../native/audio/include"))
        .arg(source)
        .arg("-o")
        .arg(&library)
        .output()?;
    ensure!(
        compile.status.success(),
        "native trace audio compiler: {}",
        String::from_utf8_lossy(&compile.stderr)
    );
    vocal_more_core::audio::NativeAudio::load(&library)
}

fn fixture_provider(
    transcript: &'static str,
    sessions: usize,
) -> Result<(
    vocal_more_backend::provider::Endpoints,
    async_channel::Receiver<Result<()>>,
)> {
    use vocal_more_backend::provider::Endpoints;
    let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
    listener.set_nonblocking(true)?;
    let address = listener.local_addr()?;
    let (provider_done, provider_result) = async_channel::bounded(1);
    std::thread::Builder::new()
        .name("native-trace-provider".into())
        .spawn(move || {
            let result = (|| -> Result<()> {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()?;
                runtime.block_on(async {
                    let listener = tokio::net::TcpListener::from_std(listener)?;
                    for _ in 0..sessions {
                        let (stream, _) =
                            tokio::time::timeout(Duration::from_secs(15), listener.accept())
                                .await??;
                        tokio::time::timeout(
                            Duration::from_secs(5),
                            trace_provider(stream, transcript),
                        )
                        .await??;
                    }
                    Ok(())
                })
            })();
            let _ = provider_done.try_send(result);
        })?;

    Ok((
        Endpoints::loopback(&format!("http://{address}"), &format!("ws://{address}"))?,
        provider_result,
    ))
}

pub fn run_host_delivery_trace(
    cx: &mut App,
    data: &Path,
    quit_complete: impl FnOnce() + 'static,
) -> Result<()> {
    use std::{cell::RefCell, rc::Rc};

    diagnostics::init();
    let mut config = ConfigRepository::open(&data.join("config.yaml"))?;
    for (key, value) in [
        ("asr.model", json!("qwen3.5-omni-plus")),
        ("default_mode", json!("realtime_long")),
        ("enable_polish", json!(false)),
        ("cursor_context_enabled", json!(false)),
        ("screen_context_enabled", json!(false)),
        ("dictionary_learning.enabled", json!(false)),
        ("auto_paste", json!(true)),
        ("native_fast_paste", json!(false)),
        ("restore_clipboard", json!(true)),
        ("audio.blocksize", json!(1280)),
        ("audio.capture_channels", json!(3)),
        ("audio.capture_backend", json!("low_latency")),
        ("audio.gain", json!(1.0)),
        ("audio.gain_mode", json!("manual")),
        ("audio.input_device", json!("fixture mic")),
    ] {
        config.update(key, &value)?;
    }

    let (endpoints, provider_result) = fixture_provider(NATIVE_TRACE_TEXT, 1)?;
    let mut backend = Options::new(data.into());
    backend.allow_test_sources = true;
    backend.environment_key = Some(NATIVE_TRACE_KEY.into());
    backend.endpoints = endpoints;
    backend.native = Some(trace_audio(data)?);
    let host = DesktopHost::start(
        DesktopOptions {
            backend,
            no_hotkeys: true,
            show_settings: false,
            quit_after_ms: None,
            capsule_fixtures: None,
        },
        cx,
    )?;
    let data = data.to_path_buf();
    cx.spawn(async move |cx| {
        let result = async {
            wait_for_native_trace(&host, cx, "platform startup", |host| {
                host.platform.is_some()
            })
            .await?;
            host.update(cx, |host, _| {
                host.commands.request(
                    "set_config",
                    json!({"key":"asr.model","value":"qwen3.5-omni-plus"}),
                );
            });
            wait_for_native_trace(&host, cx, "fixture model update", |host| {
                host.snapshot["config"]["asr"]["model"] == "qwen3.5-omni-plus"
            })
            .await?;
            let deliveries = Rc::new(RefCell::new(Vec::new()));
            let recipient = deliveries.clone();
            let mut quartz = host.update(cx, |host, _| {
                host.fixture_quit_complete = Some(Box::new(quit_complete));
                host.platform
                    .as_mut()
                    .unwrap()
                    .set_fixture_paste_recipient(move |payload| {
                        recipient.borrow_mut().push(payload);
                        diagnostics::record(Stage::RecipientRead, Duration::ZERO);
                    });
                platform::QuartzReplay::new(host.commands.clone())
            });
            quartz.edge(true)?;
            wait_for_native_trace(
                &host,
                cx,
                "compositor to present the accepted gesture",
                |host| {
                    session_generation(&host.snapshot) > 0
                        && host.provisional_start.is_none()
                        && host
                            .capsule
                            .as_ref()
                            .is_some_and(Capsule::has_presented_frame)
                },
            )
            .await?;
            diagnostics::record(Stage::CapsulePresented, Duration::ZERO);
            std::fs::write(data.join("native-capture-start"), [])?;
            wait_for_native_trace(&host, cx, "native capture blocks", |host| {
                host.snapshot["state"] == "recording" && data.join("native-capture-ready").is_file()
            })
            .await?;
            quartz.edge(false)?;

            wait_for_native_trace(
                &host,
                cx,
                "production paste delivery to the fixture recipient",
                |_| !deliveries.borrow().is_empty(),
            )
            .await?;
            ensure!(
                deliveries.borrow().as_slice() == [NATIVE_TRACE_TEXT],
                "recipient did not receive exactly one correct paste"
            );
            provider_result
                .recv()
                .await
                .context("provider did not complete")??;
            let mut next_probe = Instant::now();
            wait_for_native_trace(&host, cx, "idle with durable history", |host| {
                if host.snapshot["state"] == "idle"
                    && host.snapshot["recordings"].as_array().is_some_and(|rows| {
                        rows.iter().any(|row| {
                            row["status"] == "success"
                                && row["transcript"] == NATIVE_TRACE_TEXT
                                && row["save_pending"] != true
                        })
                    })
                {
                    return true;
                }
                if Instant::now() >= next_probe {
                    host.send("list_recordings", json!({}), None);
                    next_probe = Instant::now() + Duration::from_millis(50);
                }
                false
            })
            .await?;
            ensure!(deliveries.borrow().len() == 1, "duplicate delivery");
            host.update(cx, |host, cx| host.begin_quit(cx));
            Ok::<_, anyhow::Error>(())
        }
        .await;
        if let Err(error) = result {
            eprintln!("Native delivery trace failed: {error:#}");
            std::process::exit(1);
        }
    })
    .detach();
    Ok(())
}

async fn wait_for_native_trace(
    host: &Entity<DesktopHost>,
    cx: &mut gpui_kit::AsyncApp,
    description: &str,
    mut ready: impl FnMut(&mut DesktopHost) -> bool,
) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if host.update(cx, |host, _| ready(host)) {
            return Ok(());
        }
        ensure!(
            Instant::now() < deadline,
            "timed out waiting for {description}"
        );
        cx.background_executor()
            .timer(Duration::from_millis(5))
            .await;
    }
}

pub fn validate_host_delivery_trace(log: &str) -> Result<()> {
    ensure!(
        !log.contains(NATIVE_TRACE_TEXT) && !log.contains(NATIVE_TRACE_KEY),
        "native trace leaked fixture content"
    );
    if let Some(error) = log.lines().find(|line| {
        line.starts_with("Native delivery trace failed:")
            || line.starts_with("Host lifecycle acceptance failed:")
            || line.contains("panicked at")
    }) {
        anyhow::bail!("{error}");
    }
    let expected = [
        "physical_edge",
        "hotkey_to_main",
        "accepted_generation",
        "capsule_presented",
        "native_sample",
        "first_pcm",
        "physical_edge",
        "hotkey_to_main",
        "stop_admitted",
        "last_pcm",
        "wav_sealed",
        "provider_final",
        "paste_claim",
        "native_paste_wait",
        "native_paste_post",
        "recipient_read",
        "quit_start",
        "quit_complete",
    ];
    let mut next = 0;
    let mut timestamp = 0;
    let mut durable = false;
    for line in log.lines() {
        let Some(timing) = line.strip_prefix("vocal_more_timing stage=") else {
            continue;
        };
        let fields = timing.split_ascii_whitespace().collect::<Vec<_>>();
        ensure!(fields.len() == 3, "malformed native trace");
        let stage = fields[0];
        ensure!(
            stage
                .bytes()
                .all(|byte| byte.is_ascii_lowercase() || byte == b'_'),
            "invalid native trace stage"
        );
        let elapsed: f64 = fields[1]
            .strip_prefix("elapsed_ms=")
            .context("native trace elapsed field")?
            .parse()?;
        let time: u64 = fields[2]
            .strip_prefix("timestamp_ms=")
            .context("native trace timestamp field")?
            .parse()?;
        ensure!(
            elapsed.is_finite() && elapsed >= 0.0 && time >= timestamp,
            "non-monotonic native trace"
        );
        timestamp = time;
        if stage == "result_durable" {
            // Host delivery is optimistic. Durability can complete on either
            // side of the paste, but always after the provider and before quit.
            let previous = &expected[..next];
            ensure!(
                !durable
                    && previous.contains(&"provider_final")
                    && !previous.contains(&"quit_start"),
                "durable result arrived out of order"
            );
            durable = true;
        } else if expected.contains(&stage) {
            ensure!(
                expected.get(next) == Some(&stage),
                "expected {:?}, observed {stage}",
                expected.get(next)
            );
            next += 1;
        }
    }
    ensure!(
        next == expected.len() && durable,
        "incomplete native trace near {:?}",
        expected.get(next)
    );
    Ok(())
}
