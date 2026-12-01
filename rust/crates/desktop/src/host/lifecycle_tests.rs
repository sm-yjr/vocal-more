// SPDX-License-Identifier: GPL-3.0-only
//! Main-thread acceptance using real Host handlers and a native AppKit panel.
use super::*;
use crate::bridge::ControlIntent;
use anyhow::ensure;
use std::path::Path;
use vocal_more_backend::application::Options;

type Controls = async_channel::Receiver<ControlEvent>;

pub fn run_host_lifecycle_checks(cx: &mut App, data: &Path) -> Result<()> {
    let (driver, commands, UiReceivers { events, controls }) =
        BackendDriver::start(Options::new(data.into()))?;
    let (wake, _wake_rx) = async_channel::bounded(1);
    let host = DesktopHost::new(driver, commands, events, wake, true, false)?;
    let host = cx.new(|_| host);
    host.update(cx, |host, cx| {
        // Deliver replies explicitly so the chosen race is independent of driver timing.
        host.snapshot =
            json!({"state":"idle","generation":0,"config":{"default_mode":"walkie_talkie"}});
        let result = (|| {
            cancel_during_reversible_starting_hides_capsule_and_ignores_late_start(
                host, &controls, cx,
            )?;
            lost_starting_reconciles_on_terminal_or_active_phase(host, &controls, cx)?;
            authoritative_start_adopts_hands_free_in_place(host, &controls, cx)?;
            authoritative_start_retries_unshown_capsule(host, &controls, cx)?;
            delayed_snapshot_preserves_refreshed_devices(host, cx)
        })();
        host.close(cx);
        let deadline = Instant::now() + Duration::from_secs(2);
        while !host.driver.finished() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(1));
        }
        result?;
        ensure!(host.driver.finished(), "fixture backend did not finish");
        println!("PASS native Host lifecycle checks");
        Ok(())
    })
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
    let late_start = json!({"state":"starting","generation":1,"_ui_epoch":epoch});
    host.backend_event("state_changed", late_start.clone(), cx);
    assert_idle(host)?;
    host.backend_event(
        "state_changed",
        json!({"state":"idle","generation":1,"_ui_epoch":epoch}),
        cx,
    );
    host.backend_event("audio_input_status", json!({"phase":"planned"}), cx);
    host.backend_event(
        "resync",
        json!({"state":"starting","generation":1,"audio_input_status":{"phase":"starting"},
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
