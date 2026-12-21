// SPDX-License-Identifier: GPL-3.0-only
//! Main-thread GPUI Kit acceptance using the production Settings view, real
//! Metal pixels, native pointer/keyboard dispatch and the real BackendDriver.
fn main() {
    #[cfg(target_os = "macos")]
    macos::run().unwrap();
    #[cfg(not(target_os = "macos"))]
    panic!("settings rendering acceptance requires GPUI Kit's real macOS Metal renderer");
}

#[cfg(target_os = "macos")]
mod macos {
    use anyhow::{Context, Result, bail, ensure};
    use base64::{Engine, engine::general_purpose::STANDARD};
    use gpui_kit::{
        AnyWindowHandle, App, ElementId, Entity, HeadlessAppContext, ScrollDelta, SharedString,
        Window, point, px, size,
        test::{ElementSnapshot, TestWindowExt},
    };
    use serde_json::{Value, json};
    use std::{
        collections::HashMap,
        fs,
        path::{Path, PathBuf},
        sync::Arc,
        thread,
        time::{Duration, Instant},
    };
    use vocal_more_backend::{
        application::Options,
        config::ConfigRepository,
        dictionary::Dictionary,
        history::History,
        learning::{self, Decision},
        learning_store::LearningStore,
    };
    use vocal_more_core::recording::RecordingStore;
    use vocal_more_desktop::{
        assets::Assets,
        bridge::{
            BackendDriver, CommandSink, ControlEvent, UI_QUEUE_CAPACITY, UiEvent, UiReceivers,
        },
        settings::{
            self, Settings,
            schema::{self, Field, Kind, Tab},
        },
    };

    struct Harness {
        window: AnyWindowHandle,
        view: Entity<Settings>,
        driver: BackendDriver,
        sink: CommandSink,
        events: async_channel::Receiver<UiEvent>,
        controls: async_channel::Receiver<ControlEvent>,
        terminal: HashMap<u64, (String, Value)>,
        intents: Vec<(String, Value)>,
        intent_ids: Vec<u64>,
        data: tempfile::TempDir,
        output: PathBuf,
        shots: Vec<Value>,
        configuration_coverage: Value,
        preview_events: Vec<Value>,
        // Entity handles must drop before HeadlessAppContext's leak detector.
        cx: HeadlessAppContext,
    }
    impl Harness {
        fn start() -> Result<Self> {
            let data = tempfile::tempdir()?;
            let mut repository = ConfigRepository::open(&data.path().join("config.yaml"))?;
            repository.update("ui.onboarding_completed", &json!(true))?;
            repository.update("ui.advanced_settings", &json!(true))?;
            repository.update("ui.language", &json!("en"))?;
            seed_recording(data.path())?;
            seed_learning_records(data.path())?;
            let mut options = Options::new(data.path().into());
            options.allow_test_sources = true;
            options.icloud_sync_dir = Some(data.path().join("icloud-sync"));
            let (driver, sink, UiReceivers { events, controls }) = BackendDriver::start(options)?;
            let deadline = Instant::now() + Duration::from_secs(5);
            let snapshot = loop {
                if let Ok(UiEvent::Backend { method, params, .. }) = events.try_recv()
                    && method == "initialized"
                {
                    break params;
                }
                ensure!(Instant::now() < deadline, "backend did not initialize");
                thread::sleep(Duration::from_millis(2));
            };
            assert_eq!(snapshot["config"]["api_key"], "");
            let mut cx = HeadlessAppContext::with_platform(
                gpui_kit::platform::current_platform(true).text_system(),
                Arc::new(Assets),
                gpui_kit::platform::current_headless_renderer,
            );
            cx.update(gpui_kit::init);
            cx.update(vocal_more_desktop::theme::install)?;
            let (window, view) = cx.update(|cx| settings::open(snapshot, sink.clone(), cx))?;
            let output = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("../../../.build/settings-rendering");
            fs::create_dir_all(&output)?;
            let mut this = Self {
                cx,
                window,
                view,
                driver,
                sink,
                events,
                controls,
                terminal: HashMap::new(),
                intents: vec![],
                intent_ids: vec![],
                data,
                output,
                shots: vec![],
                configuration_coverage: Value::Null,
                preview_events: vec![],
            };
            // GPUI emits Focus/Blur only for the active platform window;
            // headless construction alone does not activate TestPlatform.
            this.window(|window, _| window.activate_window())?;
            this.pump()?;
            Ok(this)
        }
        fn window<R>(&mut self, operation: impl FnOnce(&mut Window, &mut App) -> R) -> Result<R> {
            self.cx
                .update_window(self.window, |_, window, cx| operation(window, cx))
        }
        fn pump(&mut self) -> Result<()> {
            self.pump_backend()?;
            self.window(|window, cx| window.render_frame(cx))?;
            Ok(())
        }
        fn pump_backend(&mut self) -> Result<()> {
            self.cx.run_until_parked();
            let view = self.view.clone();
            while let Ok(ControlEvent::Intent(_, request)) = self.controls.try_recv() {
                self.intent_ids.push(request.id);
                self.intents
                    .push((request.method.clone(), request.params.clone()));
                if request.method != "end_hotkey_capture" {
                    self.driver.send_control(request);
                }
            }
            while let Ok(event) = self.events.try_recv() {
                match event {
                    UiEvent::Request(mut request) => {
                        self.intent_ids.push(request.id);
                        self.intents
                            .push((request.method.clone(), request.params.clone()));
                        // Hardware-free source injection is test harness ownership;
                        // the production UI still emits its real startMicTest intent.
                        if request.method == "ui_action"
                            && request.params["action"] == "startMicTest"
                        {
                            request.params["source"] = json!({"kind":"stream"});
                        }
                        // These belong to Host's platform executor, never the
                        // Application RPC dispatcher. Coverage injects a
                        // synthetic key event through the real UI event route.
                        if request.method == "begin_hotkey_capture" {
                            self.sink.emit(
                                "rpc_response",
                                json!({
                                    "request_id":request.id,"method":request.method,
                                    "result":{"lease_id":request.id}
                                }),
                            );
                            continue;
                        }
                        // The acceptance harness has no Sparkle / NSSavePanel controller.
                        // Acknowledge the host routes without sending them to Application.
                        if matches!(
                            request.method.as_str(),
                            "platform_check_updates" | "platform_export_diagnostics"
                        ) {
                            self.sink.emit(
                                "rpc_response",
                                json!({
                                    "request_id": request.id,
                                    "method": request.method,
                                    "durable": false,
                                    "result": {"ok":true},
                                }),
                            );
                            continue;
                        }
                        self.driver.send(request);
                    }
                    UiEvent::Backend { method, params, .. } => {
                        if method.starts_with("mic_test_") || method == "state_changed" {
                            self.preview_events
                                .push(json!({"event":method,"params":params}));
                            if self.preview_events.len() > 24 {
                                self.preview_events.remove(0);
                            }
                        }
                        if method == "backend_disconnected" {
                            bail!("backend disconnected: {}", params["message"]);
                        }
                        if method == "state_changed" {
                            self.sink.update_session(
                                params["state"].as_str().unwrap_or("idle"),
                                params["generation"].as_u64().unwrap_or_default(),
                            );
                        }
                        if matches!(method.as_str(), "rpc_response" | "rpc_error") {
                            self.terminal.insert(
                                params["request_id"].as_u64().unwrap(),
                                (method.clone(), params.clone()),
                            );
                        }
                        self.cx.update_window(self.window, |_, window, cx| {
                            view.update(cx, |view, cx| view.on_event(&method, &params, window, cx))
                        })?;
                    }
                }
            }
            self.cx.run_until_parked();
            Ok(())
        }
        fn completed_ui_actions(&self, action: &str) -> usize {
            self.intent_ids
                .iter()
                .zip(&self.intents)
                .filter(|(id, (method, params))| {
                    method == "ui_action"
                        && params["action"] == action
                        && self.terminal.contains_key(id)
                })
                .count()
        }
        fn wait_for_config_edit(&mut self, since: usize, key: &str, outcome: &str) -> Result<()> {
            self.wait(|this| {
                this.intents[since..]
                    .iter()
                    .zip(&this.intent_ids[since..])
                    .any(|((method, params), id)| {
                        method == "set_config"
                            && params["key"] == key
                            && this
                                .terminal
                                .get(id)
                                .is_some_and(|(method, _)| method == outcome)
                    })
            })
            .with_context(|| format!("waiting for {outcome} for the {key} edit"))
        }
        fn wait(&mut self, predicate: impl Fn(&Self) -> bool) -> Result<()> {
            let deadline = Instant::now() + Duration::from_secs(5);
            while !predicate(self) {
                self.pump()?;
                ensure!(
                    Instant::now() < deadline,
                    "UI/backend condition did not settle"
                );
                thread::sleep(Duration::from_millis(2));
            }
            self.pump()
        }
        fn call(&mut self, method: &str, params: Value) -> Result<Value> {
            let id = self.sink.request(method, params);
            self.wait(|this| this.terminal.contains_key(&id))
                .with_context(|| format!("waiting for {method} request {id}"))?;
            self.response(id)
        }
        fn wait_preview(
            &mut self,
            label: &str,
            predicate: impl Fn(&mut Self) -> bool,
        ) -> Result<()> {
            // Backend has a real five-second preview safety timer. Metal
            // rendering on the hosted runner must not consume that deadline
            // once per polling iteration or PCM append. UI tasks still run.
            let deadline = Instant::now() + Duration::from_secs(5);
            while !predicate(self) {
                self.pump_backend()?;
                ensure!(
                    Instant::now() < deadline,
                    "{label} did not settle; preview events: {:?}; recent intents: {:?}",
                    self.preview_events,
                    self.intents
                        .iter()
                        .rev()
                        .take(8)
                        .map(|(method, params)| (method, &params["action"]))
                        .collect::<Vec<_>>()
                );
                thread::sleep(Duration::from_millis(2));
            }
            self.pump_backend()
        }
        fn call_preview(&mut self, method: &str, params: Value) -> Result<Value> {
            let id = self.sink.request(method, params);
            self.wait_preview(&format!("preview {method} request {id}"), |this| {
                this.terminal.contains_key(&id)
            })?;
            self.response(id)
        }
        fn response(&mut self, id: u64) -> Result<Value> {
            let (method, params) = self.terminal.remove(&id).unwrap();
            ensure!(
                method == "rpc_response",
                "backend rejected: {}",
                params["message"]
            );
            Ok(params["result"].clone())
        }
        fn set(&mut self, key: &str, value: Value) -> Result<()> {
            self.call("set_config", json!({"key":key,"value":value}))?;
            Ok(())
        }
        fn settle(&mut self) -> Result<()> {
            // A status response is a barrier after earlier GUI intents, while
            // leaving a revealed key and focused editor contents untouched.
            self.call("status", json!({}))?;
            Ok(())
        }
        fn click(&mut self, id: impl Into<ElementId>) -> Result<()> {
            let id = id.into();
            self.window(|window, cx| window.click(id, cx))?;
            self.pump()
        }
        fn edit(&mut self, id: &'static str, value: &str) -> Result<()> {
            self.click(id)?;
            self.window(|window, cx| {
                assert_eq!(window.find(id).focused(), Some(true));
                window.press("cmd-a", cx);
                if value.is_empty() {
                    window.press("backspace", cx);
                } else {
                    window.input(value, cx);
                }
                window.press("enter", cx);
            })?;
            self.settle()
        }
        fn find(&mut self, id: impl Into<ElementId>) -> Result<ElementSnapshot> {
            let id = id.into();
            self.window(|window, _| window.find(id))
        }
        fn control_id(&mut self, key: &str) -> Result<ElementId> {
            let view = self.view.clone();
            self.cx
                .update(|cx| view.read(cx).testing_control_id(key))
                .with_context(|| format!("no production control identity for {key}"))
        }
        fn select_index(&mut self, key: &'static str, target: usize) -> Result<()> {
            self.scroll_to(key)?;
            self.window(|window, cx| window.within(key).click("input", cx))?;
            self.pump()?;
            ensure!(
                self.find(key)?.expanded() == Some(true),
                "{key} did not open"
            );
            let view = self.view.clone();
            for _ in 0..30 {
                let cursor = self
                    .cx
                    .update(|cx| view.read(cx).testing_select_cursor(key, cx));
                if cursor == Some(target) {
                    self.window(|window, cx| window.press("enter", cx))?;
                    return self.settle();
                }
                let key = if cursor.is_some_and(|cursor| cursor > target) {
                    "up"
                } else {
                    "down"
                };
                self.window(|window, cx| window.press(key, cx))?;
                self.pump()?;
            }
            bail!("native dropdown cursor did not reach {key} option {target}")
        }
        fn drag_slider(&mut self, id: ElementId, fraction: f32) -> Result<()> {
            self.scroll_to(id.clone())?;
            self.window(|window, cx| {
                let scope = window.within(id);
                let thumb = scope.find(("slider-thumb", 0u32)).bounds();
                let track = scope.find("slider-bar-container").bounds();
                window.drag(
                    thumb.center(),
                    point(track.left() + track.size.width * fraction, track.center().y),
                    cx,
                );
            })?;
            self.settle()
        }
        fn ensure_toggle(&mut self, key: &'static str, value: bool) -> Result<()> {
            self.scroll_to(key)?;
            if self.find(key)?.checked() != Some(value) {
                self.click(key)?;
                self.settle()?;
            }
            ensure!(
                self.find(key)?.checked() == Some(value),
                "toggle {key} did not become {value}"
            );
            Ok(())
        }
        fn resize(&mut self, width: f32, height: f32) -> Result<()> {
            self.window(|window, cx| {
                let expected = size(px(width), px(height));
                window.resize(expected);
                // TestPlatform::resize changes the render target without the
                // native resize callback. Use GPUI's public callback hook so
                // the layout viewport changes along with the Metal texture.
                window.bounds_changed(cx);
                assert_eq!(window.viewport_size(), expected);
            })?;
            self.pump()
        }
        fn scroll_to(&mut self, id: impl Into<ElementId>) -> Result<()> {
            let id = id.into();
            let page = self.window(|window, _| {
                if window.try_find("settings-page").is_some() {
                    "settings-page"
                } else {
                    "onboarding-page"
                }
            })?;
            for _ in 0..30 {
                let target = self.find(id.clone())?;
                let viewport = self.find(page)?.bounds();
                if target.visible() && viewport.contains(&target.bounds().center()) {
                    return Ok(());
                }
                let delta = if target.bounds().center().y < viewport.top() {
                    220.
                } else {
                    -220.
                };
                self.window(|window, cx| {
                    window.scroll(page, ScrollDelta::Pixels(point(px(0.), px(delta))), cx)
                })?;
            }
            bail!("target remained outside scroll viewport: {id:?}")
        }
        fn top(&mut self) -> Result<()> {
            self.window(|window, cx| {
                window.scroll(
                    "settings-page",
                    ScrollDelta::Pixels(point(px(0.), px(10000.))),
                    cx,
                )
            })
        }
        fn shot(&mut self, name: &str) -> Result<()> {
            self.pump()?;
            let image = self
                .cx
                .capture_screenshot(self.window)
                .context("real Metal renderer unavailable")?;
            let first = &image.as_raw()[0..4];
            let differing = image
                .as_raw()
                .as_chunks::<4>()
                .0
                .iter()
                .filter(|pixel| pixel.as_slice() != first)
                .count();
            ensure!(differing > 500, "image contains no rendered UI");
            let (width, height) = image.dimensions();
            let surface = image.get_pixel(2, height / 2).0;
            let brightness = surface[0] as u16 + surface[1] as u16 + surface[2] as u16;
            if name.contains("-light-") {
                ensure!(
                    brightness > 500,
                    "light theme did not change actual surface pixels"
                );
            }
            if name.contains("-dark-") {
                ensure!(
                    brightness < 400,
                    "dark theme did not change actual surface pixels"
                );
            }
            image.save(self.output.join(format!("{name}.png")))?;
            let observations =
                self.window(|window, _| gpui_kit::base::test_support::snapshots(window))?;
            let viewport = self.window(|window, _| window.viewport_size())?;
            let scale = self.window(|window, _| window.scale_factor())?;
            ensure!(
                width == (f32::from(viewport.width) * scale).round() as u32
                    && height == (f32::from(viewport.height) * scale).round() as u32,
                "Metal texture and layout viewport disagree in {name}"
            );
            for item in &observations {
                if matches!(
                    item.role(),
                    Some(
                        gpui_kit::Role::Button
                            | gpui_kit::Role::TextInput
                            | gpui_kit::Role::PasswordInput
                            | gpui_kit::Role::Switch
                            | gpui_kit::Role::ComboBox
                            | gpui_kit::Role::Slider
                    )
                ) {
                    let bounds = item.bounds();
                    ensure!(
                        bounds.origin.x >= px(-1.) && bounds.right() <= viewport.width + px(1.),
                        "horizontal layout overflow in {name}: {item:?}"
                    );
                }
            }
            self.shots.push(json!({"name":name,"width":width,"height":height,"logical_width":f32::from(viewport.width),"logical_height":f32::from(viewport.height),"surface_rgba":surface,"non_background_pixels":differing,"native_elements":observations.len()}));
            Ok(())
        }
        fn control_pixels(&mut self, id: &'static str) -> Result<Vec<u8>> {
            self.pump()?;
            let bounds = self.find(id)?.bounds();
            let viewport = self.window(|window, _| window.viewport_size())?;
            let image = self.cx.capture_screenshot(self.window)?;
            let scale = image.width() as f32 / f32::from(viewport.width);
            let x0 = (f32::from(bounds.left()) * scale).round().max(0.) as u32;
            let y0 = (f32::from(bounds.top()) * scale).round().max(0.) as u32;
            let x1 = (f32::from(bounds.right()) * scale)
                .round()
                .min(image.width() as f32) as u32;
            let y1 = (f32::from(bounds.bottom()) * scale)
                .round()
                .min(image.height() as f32) as u32;
            let mut pixels = Vec::new();
            for y in y0..y1 {
                for x in x0..x1 {
                    pixels.extend_from_slice(&image.get_pixel(x, y).0);
                }
            }
            Ok(pixels)
        }
        fn close(&mut self) -> Result<()> {
            let view = self.view.clone();
            self.cx.update(|cx| {
                view.update(cx, |view, cx| {
                    let flushed = view.flush(cx);
                    view.close();
                    flushed
                })
            })?;
            self.pump()?;
            self.driver.close();
            let deadline = Instant::now() + Duration::from_secs(5);
            while !self.driver.finished() {
                ensure!(
                    Instant::now() < deadline,
                    "driver failed to stop after rendering acceptance"
                );
                thread::sleep(Duration::from_millis(2));
            }
            Ok(())
        }
    }
    impl Drop for Harness {
        fn drop(&mut self) {
            self.driver.close();
        }
    }

    fn seed_recording(path: &Path) -> Result<()> {
        tokio::runtime::Runtime::new()?.block_on(async {
            let history =
                History::open(RecordingStore::open(path.join("recordings")).await?).await?;
            let mut writer = history
                .store()
                .create(1, "qwen3.5-omni-plus-realtime")
                .await?;
            writer.append(&[1, 0].repeat(3200)).await?;
            let record = writer
                .finish("completed", "Synthetic acceptance transcript".into(), None)
                .await?;
            history.register(&record, "realtime_long", "en")?;
            history.update(
                &record.id.to_string(),
                "success",
                Some("Synthetic acceptance transcript"),
                None,
                None,
            )?;
            Ok(())
        })
    }

    fn seed_learning_records(path: &Path) -> Result<()> {
        let mut store = LearningStore::open(&path.join("dictionary-learning.sqlite3"), 1000.0)?;
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs_f64())
            .unwrap_or(1_700_000_000.0);

        let review_ev = learning::evidence(&json!({
            "raw_text": "白练平台",
            "pasted_text": "白练平台",
            "baseline_text": "白练平台",
            "edited_text": "百炼平台",
            "recording_id": "rec-review",
            "observation_id": "obs-review"
        }))?;
        store.enqueue(&learning::split(&review_ev, "obs-review"), now - 120.0)?;
        let review_job = store.claim(now - 120.0)?.unwrap();
        let review_decision = Decision::parse(json!({
            "decision": "review",
            "term": "百炼平台",
            "aliases": ["白练平台"],
            "term_type": "proper_name",
            "confidence": 0.91,
            "reason_code": "awaiting_independent_correction"
        }))?;
        store.finish(
            &review_job.id,
            "review",
            &review_decision,
            None,
            now - 110.0,
        )?;

        let ignored_ev = learning::evidence(&json!({
            "raw_text": "今天天气不错",
            "pasted_text": "今天天气不错",
            "baseline_text": "今天天气不错",
            "edited_text": "今天天气很好",
            "recording_id": "rec-ignored",
            "observation_id": "obs-ignored"
        }))?;
        store.enqueue(&learning::split(&ignored_ev, "obs-ignored"), now - 300.0)?;
        let ignored_job = store.claim(now - 300.0)?.unwrap();
        store.finish(
            &ignored_job.id,
            "ignored",
            &Decision::ignore("not_a_reusable_term"),
            None,
            now - 290.0,
        )?;
        Ok(())
    }

    fn matrix(this: &mut Harness) -> Result<()> {
        for (prefix, width, height) in [("", 890., 687.), ("minimum-", 640., 480.)] {
            this.resize(width, height)?;
            for (language, english) in [("en", true), ("zh", false)] {
                this.set("ui.language", json!(language))?;
                for theme in ["light", "dark"] {
                    this.set("ui.color_scheme", json!(theme))?;
                    for tab in Tab::ALL {
                        this.click(tab.id())?;
                        this.settle()?;
                        this.top()?;
                        let button = this.find(tab.id())?;
                        assert_eq!(button.label(), Some(tab.title(english)));
                        let anchor = match tab {
                            Tab::Engine => "home-goto-audio",
                            Tab::History => "history-filter",
                            Tab::Dictionary => "dictionary-term",
                            Tab::Audio => "calibrate-whisper",
                            Tab::Recognition => "enable_polish",
                            Tab::SmartContext => "cursor_context_enabled",
                            Tab::General => "check-updates",
                            Tab::Labs => "always_on.enabled",
                        };
                        assert!(
                            this.find(anchor)?.role().is_some(),
                            "selected tab {} did not render its native control",
                            tab.id()
                        );
                        this.shot(&format!("{prefix}{language}-{theme}-{}", tab.id()))?;
                    }
                    this.set("ui.onboarding_completed", json!(false))?;
                    this.shot(&format!("{prefix}{language}-{theme}-onboarding"))?;
                    this.set("ui.onboarding_completed", json!(true))?;
                }
            }
        }
        this.set("ui.language", json!("en"))?;
        this.set("ui.color_scheme", json!("light"))?;
        this.resize(890., 687.)?;
        Ok(())
    }

    fn settings_navigation(this: &mut Harness) -> Result<()> {
        this.set("ui.language", json!("en"))?;
        this.click("engine")?;
        this.click("general")?;
        this.scroll_to("check-updates")?;
        let update_mark = this.intents.len();
        this.click("check-updates")?;
        ensure!(
            this.intents[update_mark..]
                .iter()
                .any(|(method, _)| method == "platform_check_updates")
        );

        // Type without pressing Enter so live filtering is independently observable.
        this.click("settings-sidebar-search")?;
        this.window(|window, cx| window.input("Custom terms", cx))?;
        this.pump()?;
        assert!(this.find("dictionary")?.visible());
        ensure!(this.window(|window, _| window.try_find("general").is_none())?);
        this.window(|window, cx| window.press("enter", cx))?;
        this.pump()?;
        assert!(this.find("dictionary-term")?.visible());

        this.click("nav-back")?;
        assert!(this.find("ui.reduce_motion")?.visible());
        this.click("nav-forward")?;
        assert!(this.find("dictionary-term")?.visible());
        this.click("nav-back")?;
        this.click("history")?;
        assert!(this.find("history-filter")?.role().is_some());
        this.click("nav-forward")?;
        assert!(this.find("history-filter")?.role().is_some());
        this.click("nav-back")?;
        assert!(this.find("ui.reduce_motion")?.visible());

        this.edit("settings-sidebar-search", "fixture with no match")?;
        assert!(this.find("settings-search-empty")?.visible());
        this.edit("settings-sidebar-search", "API key")?;
        assert!(this.find("api_key")?.visible());
        assert!(this.find("home-goto-audio")?.role().is_some());
        Ok(())
    }

    fn saved_value(this: &Harness, key: &str) -> Result<Value> {
        Ok(
            ConfigRepository::open(&this.data.path().join("config.yaml"))?
                .config
                .get(key)
                .clone(),
        )
    }

    fn writes_key(method: &str, params: &Value, key: &str) -> bool {
        (method == "set_config" || method == "preview_config") && params["key"] == key
            || method == "ui_action"
                && matches!(
                    (params["action"].as_str(), key),
                    (Some("setDevice"), "audio.input_device")
                        | (Some("setActiveHotkeys"), "hotkey.active_hotkeys")
                )
    }

    fn disabled_control(this: &mut Harness, field: Field) -> Result<Value> {
        let id = this.control_id(field.key)?;
        this.scroll_to(id.clone())?;
        let observed = this.find(id.clone())?;
        ensure!(
            observed.disabled() != Some(false),
            "{} advertised an enabled state while its dependency was off",
            field.key
        );
        let before = saved_value(this, field.key)?;
        let mark = this.intents.len();
        if matches!(field.kind, Kind::Slider { .. }) {
            this.drag_slider(id, 0.35)?;
        } else if matches!(field.kind, Kind::Choice(_) | Kind::Device) {
            this.window(|window, cx| window.within(id.clone()).click("input", cx))?;
            this.pump()?;
            ensure!(
                this.find(id)?.expanded() == Some(false),
                "disabled select opened"
            );
        } else {
            this.click(id)?;
        }
        this.settle()?;
        ensure!(
            saved_value(this, field.key)? == before,
            "disabled {} changed disk config",
            field.key
        );
        ensure!(
            !this.intents[mark..]
                .iter()
                .any(|(method, params)| writes_key(method, params, field.key)),
            "disabled {} dispatched a write",
            field.key
        );
        Ok(
            json!({"key":field.key,"native_disabled_flag":observed.disabled(),"disabled_behavior_verified":true,"pointer_attempt":"ignored","write_intents":0,"disk_unchanged":true}),
        )
    }

    fn configuration_gates(this: &mut Harness) -> Result<Vec<Value>> {
        let mut gates = vec![];
        this.click("engine")?;
        this.top()?;
        ensure!(
            this.find("home-summary-strip")?.visible(),
            "Home overview must render the at-a-glance summary strip"
        );
        ensure!(
            this.window(|window, _| window.try_find("setting-row-icon-api_key").is_some())?,
            "primary api_key row must render its icon anchor"
        );

        this.click("general")?;
        this.ensure_toggle("ui.advanced_settings", false)?;
        // Global switch remains visible in collapsed mode while General's advanced items are hidden.
        this.scroll_to("ui.advanced_settings")?;
        ensure!(this.find("ui.advanced_settings")?.visible());
        let general_divider = this.find("advanced-section-divider")?.bounds();
        for primary in [
            "ui.reduce_motion",
            "reset-capsule-position",
            "ui.language",
            "icloud_sync.enabled",
            "check-updates",
        ] {
            let bounds = this.find(primary)?.bounds();
            ensure!(
                bounds.bottom() <= general_divider.top(),
                "general primary control {primary} rendered below advanced-section-divider"
            );
        }
        ensure!(
            this.find("disclosure-general")?.bounds().top() >= general_divider.bottom(),
            "disclosure-general rendered above advanced-section-divider"
        );
        for hidden_key in ["restore_clipboard", "network.proxy_url"] {
            ensure!(
                this.window(|window, _| window.try_find(hidden_key).is_none())?,
                "advanced general control {hidden_key} remained visible while collapsed"
            );
        }
        this.scroll_to("disclosure-general")?;
        this.click("disclosure-general")?;
        ensure!(
            this.window(|window, _| window.try_find("network.proxy_url").is_some())?,
            "clicking disclosure-general did not expand network.proxy_url"
        );
        ensure!(
            this.window(|window, _| window.try_find("update_channel").is_none())?,
            "retired update_channel control must not exist in General settings"
        );
        ensure!(
            this.window(|window, _| window.try_find("setting-row-icon-ui.language").is_some())?,
            "primary ui.language row must render its icon anchor"
        );
        ensure!(
            this.window(|window, _| window
                .try_find("setting-row-icon-icloud_sync.enabled")
                .is_some())?,
            "primary icloud_sync.enabled row must render its icon anchor"
        );
        ensure!(
            this.window(|window, _| window
                .try_find("setting-row-icon-network.proxy_url")
                .is_none())?,
            "recessed advanced row network.proxy_url must not render a row icon anchor"
        );

        this.click("audio")?;
        let audio_divider = this.find("advanced-section-divider")?.bounds();
        for primary in [
            "fn-hotkey",
            "default_mode",
            "auto_paste",
            "audio.input_device",
            "calibrate-whisper",
            "start-mic-test",
        ] {
            let bounds = this.find(primary)?.bounds();
            ensure!(
                bounds.bottom() <= audio_divider.top(),
                "audio primary control {primary} rendered below advanced-section-divider"
            );
        }
        ensure!(
            this.find("disclosure-audio")?.bounds().top() >= audio_divider.bottom(),
            "disclosure-audio rendered above advanced-section-divider"
        );
        let gain_id = this.control_id("audio.gain")?;
        let backend_id = this.control_id("audio.capture_backend")?;
        let gain_mode_id = this.control_id("audio.gain_mode")?;
        for id in [backend_id.clone(), gain_mode_id.clone(), gain_id.clone()] {
            ensure!(
                this.window(|window, _| window.try_find(id.clone()).is_none())?,
                "advanced audio control remained visible while disclosure was collapsed"
            );
        }
        this.scroll_to("disclosure-audio")?;
        this.shot("narrow-advanced-collapsed-audio")?;
        this.click("disclosure-audio")?;
        ensure!(
            this.window(|window, _| window.try_find(backend_id.clone()).is_some())?
                && this.window(|window, _| window.try_find(gain_mode_id.clone()).is_some())?
                && this.window(|window, _| window.try_find(gain_id.clone()).is_some())?,
            "clicking disclosure-audio did not expand engine and DSP controls"
        );
        ensure!(
            this.window(|window, _| window.try_find("setting-row-icon-auto_paste").is_some())?,
            "primary auto_paste row must render its icon anchor"
        );
        ensure!(
            this.window(|window, _| window.try_find("setting-row-icon-audio.gain").is_none())?,
            "recessed advanced row audio.gain must not render a row icon anchor"
        );
        this.shot("narrow-advanced-expanded-audio")?;

        // Audio diagnostics: no raw JSON markdown element; localized rows + copy/export actions.
        this.scroll_to("disclosure-audio-diagnostics")?;
        this.click("disclosure-audio-diagnostics")?;
        ensure!(
            this.window(|window, _| window.try_find("audio-diagnostics").is_none())?,
            "raw JSON audio-diagnostics markdown element must not be rendered"
        );
        this.scroll_to("copy-audio-diagnostics")?;
        ensure!(this.find("copy-audio-diagnostics")?.visible());
        this.scroll_to("export-diagnostics")?;
        let export_mark = this.intents.len();
        this.click("export-diagnostics")?;
        this.pump()?;
        ensure!(
            this.intents[export_mark..]
                .iter()
                .any(|(method, _)| method == "platform_export_diagnostics"),
            "export-diagnostics did not emit platform_export_diagnostics"
        );

        // Recognition: all primary polish controls + smart context link sit above a single bottom advanced divider.
        this.click("recognition")?;
        this.scroll_to("enable_polish")?;
        this.ensure_toggle("enable_polish", true)?;
        let recognition_divider = this.find("advanced-section-divider")?.bounds();
        for primary in [
            "enable_polish",
            "polish-style-technical",
            "llm.output_language",
            "llm.level",
            "recognition-goto-smart-context",
        ] {
            let bounds = this.find(primary)?.bounds();
            ensure!(
                bounds.bottom() <= recognition_divider.top(),
                "recognition primary control {primary} rendered below advanced-section-divider"
            );
        }
        for disclosure in [
            "disclosure-polish-style",
            "disclosure-polish",
            "disclosure-recognition",
        ] {
            ensure!(
                this.find(disclosure)?.bounds().top() >= recognition_divider.bottom(),
                "{disclosure} rendered above advanced-section-divider"
            );
        }
        let tone_id = this.control_id("llm.tone")?;
        ensure!(
            this.window(|window, _| window.try_find(tone_id.clone()).is_none())?
                && this.window(|window, _| window.try_find("custom-prompt-enabled").is_none())?
                && this.window(|window, _| window.try_find("asr.realtime_url").is_none())?,
            "advanced recognition/polish controls remained visible while disclosures were collapsed"
        );
        let original_output_lang = saved_value(this, "llm.output_language")?;
        this.scroll_to("polish-style-technical")?;
        this.click("polish-style-technical")?;
        this.settle()?;
        ensure!(saved_value(this, "llm.polish_mode")? == "dictation");
        ensure!(saved_value(this, "llm.level")? == "balanced");
        ensure!(saved_value(this, "llm.structured")? == true);
        ensure!(saved_value(this, "llm.tone")? == "direct");
        ensure!(saved_value(this, "llm.persona")? == "technical");
        ensure!(saved_value(this, "llm.output_language")? == original_output_lang);
        this.scroll_to("disclosure-polish-style")?;
        this.click("disclosure-polish-style")?;
        ensure!(
            this.window(|window, _| window.try_find(tone_id.clone()).is_some())?,
            "clicking disclosure-polish-style did not expand fine-tune style controls"
        );
        ensure!(
            this.window(|window, _| window.try_find("setting-row-icon-enable_polish").is_some())?,
            "primary enable_polish row must render its icon anchor"
        );
        ensure!(
            this.window(|window, _| window.try_find("setting-row-icon-llm.tone").is_none())?,
            "recessed advanced row llm.tone must not render a row icon anchor"
        );
        this.scroll_to("disclosure-polish")?;
        this.click("disclosure-polish")?;
        ensure!(
            this.window(|window, _| window.try_find("custom-prompt-enabled").is_some())?,
            "clicking disclosure-polish did not expand custom prompt controls"
        );
        this.scroll_to("disclosure-recognition")?;
        this.click("disclosure-recognition")?;
        ensure!(
            this.window(|window, _| window.try_find("asr.realtime_url").is_some())?,
            "clicking disclosure-recognition did not expand asr.realtime_url"
        );
        for retired in [
            "asr.model",
            "asr.language",
            "llm.model",
            "llm.temperature",
            "llm.enable_thinking",
        ] {
            ensure!(
                this.window(|window, _| window.try_find(retired).is_none())?,
                "retired control {retired} must not exist in Recognition settings"
            );
        }

        // Smart Context: prediction fine-tuning and diagnostics live collapsed below the single bottom divider.
        this.click("smart-context")?;
        let smart_divider = this.find("advanced-section-divider")?.bounds();
        for primary in [
            "screen_context_enabled",
            "cursor_context_enabled",
            "semantic_memory.enabled",
            "smart-context-privacy-link",
        ] {
            let bounds = this.find(primary)?.bounds();
            ensure!(
                bounds.bottom() <= smart_divider.top(),
                "smart-context primary control {primary} rendered below advanced-section-divider"
            );
        }
        for hidden in [
            "smart_context.prediction_enabled",
            "smart-context-diagnostics-card",
        ] {
            ensure!(
                this.window(|window, _| window.try_find(hidden).is_none())?,
                "smart-context advanced element {hidden} remained visible while collapsed"
            );
        }
        this.scroll_to("disclosure-smart-context-prediction")?;
        this.click("disclosure-smart-context-prediction")?;
        ensure!(
            this.window(|window, _| window
                .try_find("smart_context.prediction_enabled")
                .is_some())?,
            "clicking disclosure-smart-context-prediction did not expand prediction controls"
        );
        for primary_icon in [
            "setting-row-icon-screen_context_enabled",
            "setting-row-icon-cursor_context_enabled",
            "setting-row-icon-semantic_memory.enabled",
        ] {
            ensure!(
                this.window(|window, _| window.try_find(primary_icon).is_some())?,
                "primary smart-context icon {primary_icon} missing"
            );
        }
        ensure!(
            this.window(|window, _| window
                .try_find("setting-row-icon-smart_context.prediction_enabled")
                .is_none())?,
            "recessed advanced row smart_context.prediction_enabled must not render a row icon anchor"
        );
        this.scroll_to("disclosure-smart-context-diagnostics")?;
        this.click("disclosure-smart-context-diagnostics")?;
        ensure!(
            this.window(|window, _| window.try_find("smart-context-diagnostics-card").is_some())?,
            "clicking disclosure-smart-context-diagnostics did not expand diagnostics card"
        );
        this.scroll_to("toggle-semantic-memory-panel")?;
        this.click("toggle-semantic-memory-panel")?;
        ensure!(
            this.window(|window, _| window.try_find("semantic_memory.model").is_none())?,
            "retired semantic_memory.model control must not exist in Smart Context settings"
        );
        ensure!(
            this.window(|window, _| window.try_find("screen-context-model-paused").is_none())?,
            "retired screen-context-model-paused banner must not exist in Smart Context settings"
        );
        this.scroll_to("toggle-semantic-memory-panel")?;
        this.click("toggle-semantic-memory-panel")?;
        for retired in [
            "asr.model",
            "asr.language",
            "llm.model",
            "llm.temperature",
            "llm.enable_thinking",
            "semantic_memory.model",
            "update_channel",
        ] {
            ensure!(
                !schema::FIELDS.iter().any(|field| field.key == retired)
                    && schema::RETIRED_UI_KEYS.contains(&retired),
                "retired key {retired} must be absent from schema::FIELDS and present in RETIRED_UI_KEYS"
            );
        }

        // Dictionary Privacy: raw Bundle ID input and YAML file actions hidden in advanced drawer.
        this.click("dictionary")?;
        this.click("dict-tab-privacy")?;
        ensure!(
            this.window(|window, _| {
                window
                    .try_find("dictionary_learning.excluded_bundle_ids")
                    .is_none()
            })?,
            "excluded_bundle_ids remained visible while disclosure-dictionary-advanced was collapsed"
        );
        this.scroll_to("disclosure-dictionary-advanced")?;
        this.click("disclosure-dictionary-advanced")?;
        ensure!(
            this.window(|window, _| {
                window
                    .try_find("dictionary_learning.excluded_bundle_ids")
                    .is_some()
            })?,
            "clicking disclosure-dictionary-advanced did not expand manual Bundle ID controls"
        );

        // Global off -> search opens one drawer (Enter, sidebar click across subtab, same-tab) -> on -> off.
        this.click("general")?;
        this.ensure_toggle("ui.advanced_settings", true)?;
        this.ensure_toggle("ui.advanced_settings", false)?;
        ensure!(
            this.window(|window, _| window.try_find("network.proxy_url").is_none())?,
            "turning off ui.advanced_settings did not clear local section overrides"
        );

        // 1) Cross-tab Enter search from Engine -> General proxy (visible in viewport before manual scroll)
        this.click("engine")?;
        this.click("settings-sidebar-search")?;
        this.window(|window, cx| {
            window.input("proxy", cx);
            window.press("enter", cx);
        })?;
        this.pump()?;
        this.pump()?;
        let proxy_el = this.find("network.proxy_url")?;
        let viewport = this.find("settings-page")?.bounds();
        ensure!(
            proxy_el.visible() && viewport.contains(&proxy_el.bounds().center()),
            "search Enter for proxy did not auto-expand and scroll network.proxy_url into 640x480 viewport"
        );

        // 2) Cross-subtab sidebar click: from Dictionary Terms -> search Bundle ID -> click dictionary
        this.click("dictionary")?;
        this.click("dict-tab-terms")?;
        this.click("settings-sidebar-search")?;
        this.window(|window, cx| window.input("Bundle ID", cx))?;
        this.pump()?;
        this.click("dictionary")?;
        this.pump()?;
        this.pump()?;
        let excluded_el = this.find("dictionary_learning.excluded_bundle_ids")?;
        let viewport = this.find("settings-page")?.bounds();
        ensure!(
            excluded_el.visible() && viewport.contains(&excluded_el.bounds().center()),
            "sidebar click search for Bundle ID did not switch to Privacy, expand drawer, and scroll into viewport"
        );

        // 3) Same-tab Enter search on Recognition -> endpoint
        this.click("recognition")?;
        ensure!(this.window(|window, _| window.try_find("asr.realtime_url").is_none())?);
        this.click("settings-sidebar-search")?;
        this.window(|window, cx| {
            window.input("endpoint", cx);
            window.press("enter", cx);
        })?;
        this.pump()?;
        this.pump()?;
        let endpoint_el = this.find("asr.realtime_url")?;
        let viewport = this.find("settings-page")?.bounds();
        ensure!(
            endpoint_el.visible() && viewport.contains(&endpoint_el.bounds().center()),
            "same-tab search Enter for endpoint did not auto-expand and scroll asr.realtime_url into viewport"
        );

        // 4) Search "custom prompts" opens Polish advanced drawer; "custom terms" switches Dictionary back to Terms.
        this.click("settings-sidebar-search")?;
        this.window(|window, cx| {
            window.input("custom prompts", cx);
            window.press("enter", cx);
        })?;
        this.pump()?;
        this.pump()?;
        ensure!(
            this.window(|window, _| window.try_find("custom-prompt-enabled").is_some())?,
            "search for custom prompts did not expand disclosure-polish"
        );
        this.click("settings-sidebar-search")?;
        this.window(|window, cx| {
            window.input("custom terms", cx);
            window.press("enter", cx);
        })?;
        this.pump()?;
        ensure!(
            this.window(|window, _| window.try_find("dictionary-term").is_some())?,
            "search for custom terms did not switch Dictionary back to Terms subtab"
        );

        // 5) Search auto-expands Smart Context disclosures (prediction + diagnostics).
        this.click("settings-sidebar-search")?;
        this.window(|window, cx| {
            window.input("hotwords", cx);
            window.press("enter", cx);
        })?;
        this.pump()?;
        this.pump()?;
        let hotwords_el = this.find("smart_context.dynamic_hotwords_enabled")?;
        let viewport = this.find("settings-page")?.bounds();
        ensure!(
            hotwords_el.visible() && viewport.contains(&hotwords_el.bounds().center()),
            "search Enter for hotwords did not auto-expand and scroll smart_context.dynamic_hotwords_enabled into viewport"
        );
        this.click("settings-sidebar-search")?;
        this.window(|window, cx| window.input("diagnostics", cx))?;
        this.pump()?;
        this.click("smart-context")?;
        this.pump()?;
        this.pump()?;
        let diag_el = this.find("smart-context-diagnostics-card")?;
        let viewport = this.find("settings-page")?.bounds();
        ensure!(
            diag_el.visible() && viewport.contains(&diag_el.bounds().center()),
            "sidebar click search for diagnostics on Smart Context did not auto-expand disclosure-smart-context-diagnostics"
        );

        // 6) Engine -> Audio diagnostics shortcut opens Audio and expands diagnostics drawer.
        this.click("engine")?;
        this.scroll_to("home-goto-audio-diagnostics")?;
        this.click("home-goto-audio-diagnostics")?;
        this.pump()?;
        this.pump()?;
        ensure!(
            this.window(|window, _| window.try_find("copy-audio-diagnostics").is_some())?,
            "Engine -> Audio diagnostics button did not open expanded diagnostics drawer"
        );

        // Restore global expanded mode for subsequent field/dependency checks.
        this.click("general")?;
        this.ensure_toggle("ui.advanced_settings", true)?;
        this.click("audio")?;
        this.scroll_to(gain_id.clone())?;
        ensure!(this.find(gain_id)?.role() == Some(gpui_kit::Role::Slider));
        gates.push(json!({"dependency":"ui.advanced_settings","pointer_off_hides_advanced_control":true,"per_section_disclosure_toggle":true,"search_auto_expands_and_scrolls":true,"pointer_on_restores_native_control":true}));

        this.click("general")?;
        this.scroll_to("ui.capsule_position--custom")?;
        this.click("ui.capsule_position--custom")?;
        this.settle()?;
        ensure!(saved_value(this, "ui.capsule_position")? == "custom");
        this.scroll_to("reset-capsule-position")?;
        let reset_mark = this.intents.len();
        this.click("reset-capsule-position")?;
        this.settle()?;
        ensure!(saved_value(this, "ui.capsule_position")? == "bottom");
        ensure!(saved_value(this, "ui.capsule_custom_x")?.is_null());
        ensure!(saved_value(this, "ui.capsule_custom_y")?.is_null());
        ensure!(
            this.intents[reset_mark..]
                .iter()
                .any(|(method, _)| method == "sync_form_state"),
            "reset-capsule-position must submit atomic sync_form_state"
        );
        ensure!(
            this.window(|window, _| window.try_find("dismiss-settings-error").is_none())?,
            "reset-capsule-position produced an unexpected RPC error"
        );

        this.click("audio")?;
        this.ensure_toggle("auto_paste", false)?;
        for key in ["restore_clipboard"] {
            let field = *schema::FIELDS
                .iter()
                .find(|field| field.key == key)
                .unwrap();
            this.click("general")?;
            let mut gate = disabled_control(this, field)?;
            this.click("audio")?;
            this.ensure_toggle("auto_paste", true)?;
            this.click("general")?;
            this.scroll_to(key)?;
            ensure!(this.find(key)?.disabled() != Some(true));
            gate["dependency"] = json!("auto_paste");
            gate["disabled_flag_after_dependency"] = json!(this.find(key)?.disabled());
            gate["enabled_interaction_verified_by_field"] = json!(key);
            gates.push(gate);
            this.click("audio")?;
            this.ensure_toggle("auto_paste", false)?;
        }
        this.click("audio")?;
        this.ensure_toggle("auto_paste", true)?;

        this.click("audio")?;
        this.ensure_toggle("audio.highpass_filter", false)?;
        let frequency = *schema::FIELDS
            .iter()
            .find(|field| field.key == "audio.highpass_freq")
            .unwrap();
        let mut gate = disabled_control(this, frequency)?;
        this.ensure_toggle("audio.highpass_filter", true)?;
        let frequency_id = this.control_id(frequency.key)?;
        this.scroll_to(frequency_id.clone())?;
        ensure!(this.find(frequency_id.clone())?.disabled() != Some(true));
        gate["dependency"] = json!("audio.highpass_filter");
        gate["disabled_flag_after_dependency"] = json!(this.find(frequency_id)?.disabled());
        gate["enabled_interaction_verified_by_field"] = json!(frequency.key);
        gates.push(gate);

        this.click("recognition")?;
        this.ensure_toggle("enable_polish", false)?;
        for field in schema::FIELDS
            .iter()
            .filter(|field| field.key.starts_with("llm."))
        {
            gates.push(disabled_control(this, *field)?);
        }
        this.ensure_toggle("enable_polish", true)?;
        for gate in &mut gates {
            if gate["key"]
                .as_str()
                .is_some_and(|key| key.starts_with("llm."))
            {
                let key = gate["key"].as_str().unwrap().to_owned();
                let id = this.control_id(&key)?;
                this.scroll_to(id.clone())?;
                ensure!(
                    this.find(id.clone())?.disabled() != Some(true),
                    "polish dependency did not enable {key}"
                );
                gate["dependency"] = json!("enable_polish");
                gate["disabled_flag_after_dependency"] = json!(this.find(id)?.disabled());
                gate["enabled_interaction_verified_by_field"] = json!(key);
            }
        }
        Ok(gates)
    }

    fn configuration_field(this: &mut Harness, field: Field) -> Result<Value> {
        this.click(field.tab.id())?;
        this.settle()?;
        if field.advanced || field.key == "api_key" {
            this.click("general")?;
            this.ensure_toggle("ui.advanced_settings", true)?;
            this.click(field.tab.id())?;
        }
        match field.key {
            "restore_clipboard" => {
                this.click("audio")?;
                this.ensure_toggle("auto_paste", true)?;
                this.click("general")?;
            }
            "audio.gain" | "audio.soft_limiter" | "audio.noise_gate" => {
                this.select_index("audio.gain_mode", 1)?;
            }
            "audio.noise_gate_threshold_db" => {
                this.select_index("audio.gain_mode", 1)?;
                this.ensure_toggle("audio.noise_gate", true)?;
            }
            "audio.highpass_freq" => this.ensure_toggle("audio.highpass_filter", true)?,
            "dictionary_learning.excluded_bundle_ids" => {
                this.scroll_to("dict-tab-privacy")?;
                this.click("dict-tab-privacy")?;
            }
            "smart_context.prediction_enabled"
            | "smart_context.dynamic_hotwords_enabled"
            | "smart_context.context_detail" => {
                if this.window(|window, _| window.try_find(field.key).is_none())? {
                    this.scroll_to("disclosure-smart-context-prediction")?;
                    this.click("disclosure-smart-context-prediction")?;
                }
            }
            "smart_context.boundary_adjustment_enabled" => {
                this.ensure_toggle("cursor_context_enabled", true)?;
                if this.window(|window, _| window.try_find(field.key).is_none())? {
                    this.scroll_to("disclosure-smart-context-prediction")?;
                    this.click("disclosure-smart-context-prediction")?;
                }
            }
            key if key.starts_with("llm.") => this.ensure_toggle("enable_polish", true)?,
            _ => {}
        }
        let before = saved_value(this, field.key)?;
        let tile_value = match (field.key, field.kind) {
            (
                "ui.app_icon" | "ui.color_scheme" | "ui.interface_material" | "ui.capsule_position",
                Kind::Choice(options),
            ) => options
                .iter()
                .find(|(value, _, _)| before != *value)
                .map(|(value, _, _)| *value),
            _ => None,
        };
        let id = if let Some(value) = tile_value {
            SharedString::from(format!("{}--{value}", field.key)).into()
        } else {
            this.control_id(field.key)?
        };
        let initial = this
            .window(|window, _| window.try_find(id.clone()))?
            .with_context(|| format!("{} has no rendered production control", field.key))?;
        let initially_in_view = this
            .find("settings-page")?
            .bounds()
            .contains(&initial.bounds().center());
        this.scroll_to(id.clone())?;
        let observed = this.find(id.clone())?;
        let viewport = this.find("settings-page")?.bounds();
        ensure!(
            observed.visible() && viewport.contains(&observed.bounds().center()),
            "{} is unreachable at 640x480",
            field.key
        );
        ensure!(
            observed.disabled() != Some(true),
            "{} stayed disabled after dependency controls",
            field.key
        );
        let expected_role = match field.kind {
            Kind::Toggle => gpui_kit::Role::Switch,
            Kind::Secret => gpui_kit::Role::PasswordInput,
            Kind::Text | Kind::List => gpui_kit::Role::TextInput,
            Kind::Slider { .. } => gpui_kit::Role::Slider,
            Kind::Choice(_) if tile_value.is_some() => gpui_kit::Role::Button,
            Kind::Choice(_) | Kind::Device => gpui_kit::Role::ComboBox,
        };
        ensure!(
            observed.role() == Some(expected_role),
            "{} did not render its native {:?} control: {:?}",
            field.key,
            expected_role,
            observed.role()
        );
        let mark = this.intents.len();
        let mut desired = Value::Null;
        let operation = match field.kind {
            Kind::Toggle => {
                let current = if field.key == "ui.reduce_motion" && before.is_null() {
                    false
                } else {
                    before.as_bool().context("toggle config is not boolean")?
                };
                desired = json!(!current);
                this.click(id.clone())?;
                this.settle()?;
                "pointer-toggle"
            }
            Kind::Secret | Kind::Text | Kind::List => {
                let text = match field.key {
                    "api_key" => "synthetic-configuration-coverage-key",
                    "network.proxy_url" => "http://127.0.0.1:8137",
                    "asr.realtime_url" => {
                        "wss://configuration-fixture.maas.aliyuncs.com/api-ws/v1/realtime"
                    }
                    "dictionary_learning.excluded_bundle_ids" => {
                        "com.example.coverage, org.example.notes"
                    }
                    _ => bail!("no safe native typing fixture for {}", field.key),
                };
                desired = if matches!(field.kind, Kind::List) {
                    json!(["com.example.coverage", "org.example.notes"])
                } else {
                    json!(text)
                };
                this.edit(field.key, text)?;
                "pointer-focus-cmd-a-type-enter"
            }
            Kind::Choice(_) if tile_value.is_some() => {
                desired = json!(tile_value.unwrap());
                this.click(id.clone())?;
                this.settle()?;
                "pointer-choice-tile"
            }
            Kind::Choice(options) => {
                let target = options
                    .iter()
                    .position(|(value, _, _)| json!(value) != before)
                    .context("choice has no alternate value")?;
                desired = json!(options[target].0);
                this.select_index(field.key, target)?;
                "pointer-open-keyboard-arrow-enter"
            }
            Kind::Device => {
                this.select_index(field.key, 0)?;
                "pointer-open-keyboard-confirm-system-default"
            }
            Kind::Slider { .. } => {
                this.drag_slider(id.clone(), 0.35)?;
                if saved_value(this, field.key)? == before {
                    this.drag_slider(id.clone(), 0.45)?;
                }
                "native-pointer-thumb-drag-release"
            }
        };
        let (offset, submitted) = this.intents[mark..]
            .iter()
            .enumerate()
            .rev()
            .find(|(_, (method, params))| {
                method != "preview_config" && writes_key(method, params, field.key)
            })
            .with_context(|| format!("{} pointer/key operation emitted no save", field.key))?;
        let submitted_id = this.intent_ids[mark + offset];
        let save_method = submitted.0.clone();
        if matches!(field.kind, Kind::Slider { .. }) {
            desired = submitted.1["value"].clone();
            ensure!(
                this.intents[mark..].iter().any(
                    |(method, params)| method == "preview_config" && params["key"] == field.key
                ),
                "{} drag emitted no preview",
                field.key
            );
        }
        ensure!(
            this.terminal
                .get(&submitted_id)
                .is_some_and(|(method, params)| {
                    method == "rpc_response" && params["method"] == save_method
                }),
            "{} has no matching successful backend response",
            field.key
        );
        let persisted = saved_value(this, field.key)?;
        if let (Some(actual), Some(expected)) = (persisted.as_f64(), desired.as_f64()) {
            ensure!(
                (actual - expected).abs() < 0.00001,
                "{} did not persist requested numeric value",
                field.key
            );
        } else {
            ensure!(
                persisted == desired,
                "{} persisted a different value: requested {desired}, got {persisted}",
                field.key
            );
        }
        let snapshot = this.call("snapshot", json!({}))?;
        if field.key == "api_key" {
            ensure!(snapshot["api_key_set"] == true && snapshot["config"]["api_key"] == "");
        } else {
            ensure!(
                schema::get(&snapshot["config"], field.key) == &persisted,
                "{} snapshot and disk disagree",
                field.key
            );
        }
        ensure!(
            matches!(field.kind, Kind::Device) || persisted != before,
            "{} was not changed by its native control",
            field.key
        );
        this.shot(&format!("configuration-{}", field.key.replace('.', "-")))?;
        let bounds = observed.bounds();
        let record = json!({"key":field.key,"tab":field.tab.id(),"role":format!("{expected_role:?}"),"native_path":format!("{:?}",observed.path()),"viewport":[640,480],"initially_in_scroll_viewport":initially_in_view,"reachable_after_pointer_scroll":true,"bounds":{"x":f32::from(bounds.left()),"y":f32::from(bounds.top()),"width":f32::from(bounds.size.width),"height":f32::from(bounds.size.height)},"native_disabled":observed.disabled(),"operation":operation,"save_method":save_method,"backend_response":"rpc_response","disk_readback_matches":true,"snapshot_readback_matches":true,"changed":persisted!=before,"device_limitation":if matches!(field.kind,Kind::Device){Some("native=None fixture enumerates no physical devices; system-default confirmation persisted")}else{None},"sensitive_value_exported":false,"passed":true});
        if field.key == "ui.language" {
            this.select_index("ui.language", 1)?;
        } else if field.key == "network.proxy_url" {
            this.edit("network.proxy_url", "")?;
        } else if field.key == "asr.realtime_url" {
            this.scroll_to("public-endpoint")?;
            this.click("public-endpoint")?;
            this.settle()?;
            ensure!(saved_value(this, field.key)? == "");
        }
        Ok(record)
    }

    fn configuration_composites(this: &mut Harness) -> Result<Vec<Value>> {
        let mut records = vec![];
        this.click("recognition")?;
        this.scroll_to("enable_polish")?;
        this.ensure_toggle("enable_polish", true)?;
        let mut prompt_categories = vec![];
        for &(category, _, _) in schema::PROMPT_CATEGORIES {
            this.scroll_to(category)?;
            ensure!(this.find(category)?.role() == Some(gpui_kit::Role::Button));
            this.click(category)?;
            this.ensure_toggle("custom-prompt-enabled", true)?;
            let view = this.view.clone();
            let prompt = this
                .cx
                .update(|cx| view.read(cx).testing_prompt_id(category))
                .with_context(|| {
                    format!("no real textarea identity for prompt category {category}")
                })?;
            this.scroll_to(prompt.clone())?;
            this.click(prompt.clone())?;
            ensure!(this.find(prompt.clone())?.focused() == Some(true));
            let text =
                format!("Synthetic coverage for {category}\nKeep the dictated content literal.");
            this.window(|window, cx| {
                window.press("cmd-a", cx);
                window.input(&text, cx);
                window.blur(cx);
            })?;
            this.settle()?;
            let overrides = saved_value(this, "llm.prompt_overrides")?;
            ensure!(
                overrides[category]["enabled"] == true && overrides[category]["prompt"] == text,
                "prompt {category} typing/blur did not persist"
            );
            this.scroll_to("reload-prompt-preset")?;
            this.click("reload-prompt-preset")?;
            this.settle()?;
            let preset = saved_value(this, "llm.prompt_overrides")?;
            ensure!(
                preset[category]["prompt"]
                    .as_str()
                    .is_some_and(|preset| !preset.is_empty() && preset != text),
                "prompt {category} did not load the actual system preset"
            );
            prompt_categories.push(json!({"category":category,"native_textarea":true,"pointer_toggle_and_type_blur_persisted":true,"reload_preset_persisted":true}));
        }
        records.push(json!({"key":"llm.prompt_overrides","entry":"5 real category buttons, custom switch, textarea and reload button","categories":prompt_categories,"passed":true}));

        this.click("audio")?;
        this.scroll_to("fn-hotkey")?;
        this.ensure_toggle("fn-hotkey", false)?;
        ensure!(saved_value(this, "hotkey.active_hotkeys")? == json!([]));
        this.ensure_toggle("fn-hotkey", true)?;
        ensure!(saved_value(this, "hotkey.active_hotkeys")? == json!(["fn"]));
        records.push(json!({"key":"hotkey.active_hotkeys","entry":"native Fn switch off/on","disk_readback_matches":true,"passed":true}));
        this.scroll_to("capture-key")?;
        let mark = this.intents.len();
        this.click("capture-key")?;
        this.settle()?;
        let lease_id = this.intents[mark..]
            .iter()
            .zip(&this.intent_ids[mark..])
            .find_map(|((method, _), id)| (method == "begin_hotkey_capture").then_some(*id))
            .context("capture button did not request platform capture")?;
        // A hardware-free event enters the same lease-aware Settings route.
        this.sink.emit("hotkey_capture", json!({"lease_id":lease_id,"key_code":105,"display_name":"F13","is_modifier":false,"flag_mask":0,"repeat":false}));
        this.pump()?;
        this.settle()?;
        let keys = saved_value(this, "hotkey.custom_keys")?;
        let legacy = saved_value(this, "hotkey.custom_key")?;
        ensure!(keys[0]["key_code"] == 105 && legacy == keys[0]);
        ensure!(
            this.window(|window, _| window.try_find("shortcut-filter").is_none())?,
            "redundant shortcut-filter search box must be removed"
        );
        this.scroll_to(("remove-key", 105usize))?;
        this.click(("remove-key", 105usize))?;
        this.settle()?;
        ensure!(saved_value(this, "hotkey.custom_keys")? == json!([]));
        ensure!(saved_value(this, "hotkey.custom_key")?.is_null());
        for key in ["hotkey.custom_keys", "hotkey.custom_key"] {
            records.push(json!({"key":key,"entry":"native Add trigger key, synthetic F13 platform event, native Remove","capture_and_delete_disk_readback_matches":true,"global_key_capture_verified":false,"passed":true}));
        }

        let snapshot = this.call("snapshot", json!({}))?;
        let selected = snapshot["asr_models"]
            .as_array()
            .context("missing actual ASR catalog")?
            .iter()
            .find(|model| model["id"] == snapshot["config"]["asr"]["model"])
            .context("selected model missing from catalog")?;
        ensure!(saved_value(this, "asr.backend")? == selected["transport"]);
        records.push(json!({"key":"asr.backend","entry":"native ASR model selection persists its catalog transport","transport_verified":selected["transport"],"all_transports_verified":false,"passed":true}));

        this.click("general")?;
        this.scroll_to("rerun-setup")?;
        this.click("rerun-setup")?;
        this.scroll_to("rerun-confirm")?;
        this.click("rerun-confirm")?;
        this.settle()?;
        ensure!(saved_value(this, "ui.onboarding_completed")? == false);
        ensure!(saved_value(this, "ui.onboarding_skipped")? == false);
        this.scroll_to("finish-onboarding")?;
        let mark = this.intents.len();
        this.click("finish-onboarding")?;
        this.settle()?;
        ensure!(
            saved_value(this, "ui.onboarding_completed")? == false,
            "Finish bypassed unavailable real permission prerequisites"
        );
        ensure!(
            !this.intents[mark..]
                .iter()
                .any(|(method, params)| method == "set_config"
                    && params["key"] == "ui.onboarding_completed")
        );
        this.scroll_to("skip-onboarding")?;
        this.click("skip-onboarding")?;
        this.settle()?;
        ensure!(saved_value(this, "ui.onboarding_completed")? == true);
        ensure!(saved_value(this, "ui.onboarding_skipped")? == true);
        for key in ["ui.onboarding_completed", "ui.onboarding_skipped"] {
            records.push(json!({"key":key,"entry":"native Run setup again / Confirm / disabled Finish / Skip","disk_readback_matches":true,"successful_permission_gated_finish_verified":false,"passed":true}));
        }
        this.shot("configuration-onboarding-native-entries")?;
        Ok(records)
    }

    fn configuration_coverage(this: &mut Harness) -> Result<()> {
        this.resize(640., 480.)?;
        let mut fields = vec![];
        let mut composites = vec![];
        let mut gates = vec![];
        let outcome = (|| -> Result<()> {
            gates = configuration_gates(this)?;
            for field in schema::FIELDS {
                match configuration_field(this, *field) {
                    Ok(record) => {
                        println!(
                            "configuration coverage: {} native interaction + backend + disk passed",
                            field.key
                        );
                        fields.push(record);
                    }
                    Err(error) => {
                        eprintln!("configuration coverage failed for {}: {error:#}", field.key);
                        fields.push(json!({"key":field.key,"tab":field.tab.id(),"passed":false,"error":format!("{error:#}")}));
                        this.window(|window, cx| window.press("escape", cx))?;
                        this.pump()?;
                        if this.window(|window, _| {
                            window.try_find("dismiss-settings-error").is_some()
                        })? {
                            this.click("dismiss-settings-error")?;
                        }
                    }
                }
            }
            composites = configuration_composites(this)?;
            Ok(())
        })();
        let missing_fields = schema::FIELDS
            .iter()
            .filter(|field| {
                !fields
                    .iter()
                    .any(|record| record["key"] == field.key && record["passed"] == true)
            })
            .map(|field| field.key)
            .collect::<Vec<_>>();
        for gate in &mut gates {
            if let Some(key) = gate["enabled_interaction_verified_by_field"].as_str() {
                let verified = fields
                    .iter()
                    .any(|field| field["key"] == key && field["passed"] == true);
                gate["enabled_interaction_verified"] = json!(verified);
            }
        }
        let missing_composites = schema::COMPOSITE_KEYS
            .iter()
            .copied()
            .filter(|key| {
                !composites
                    .iter()
                    .any(|record| record["key"] == *key && record["passed"] == true)
            })
            .collect::<Vec<_>>();
        this.configuration_coverage = json!({
            "case":"configuration-coverage","viewport":[640,480],
            "renderer":"real Metal","controls":"production Settings",
            "backend":"real BackendDriver + Application","persistence":"ConfigRepository config.yaml readback after matching successful rpc_response",
            "harness_set_used":false,"native_microphone":false,"provider_requests":false,"system_permission_pages_opened":false,
            "field_count":schema::FIELDS.len(),"fields":fields,"missing_fields":missing_fields,
            "composite_count":schema::COMPOSITE_KEYS.len(),"composites":composites,"missing_composites":missing_composites,
            "conditional_controls":gates,
            "not_verified":["physical audio device switching (native=None fixture has only system default)","Apple AGC / actual audio-busy runtime gates","LLM catalog without thinking support (current authoritative catalog has only thinking-capable models)","global Quartz hotkey capture / left-right modifier hardware","permission-gated onboarding Finish with real TCC grants","ASR transports beyond the actual selectable realtime catalog","native disabled accessibility flags / VoiceOver (GPUI Kit omits the observed flags; inert pointer behavior is verified instead)"],
            "failure":outcome.as_ref().err().map(|error|format!("{error:#}")),
            "passed":outcome.is_ok()&&missing_fields.is_empty()&&missing_composites.is_empty()
        });
        fs::write(
            this.output.join("configuration-coverage.json"),
            serde_json::to_vec_pretty(&this.configuration_coverage)?,
        )?;
        outcome?;
        ensure!(
            missing_fields.is_empty(),
            "independent configuration fields not verified: {missing_fields:?}"
        );
        ensure!(
            missing_composites.is_empty(),
            "composite configuration entries not verified: {missing_composites:?}"
        );
        this.click("engine")?;
        this.scroll_to("clear-api-key")?;
        this.click("clear-api-key")?;
        this.settle()?;
        this.resize(890., 687.)?;
        Ok(())
    }

    fn key_and_rejection(this: &mut Harness) -> Result<()> {
        this.click("engine")?;
        this.scroll_to("api_key")?;
        this.edit("api_key", "metal-fixture-not-a-credential")?;
        let snapshot = this.call("snapshot", json!({}))?;
        assert_eq!(snapshot["api_key_set"], true);
        assert_eq!(snapshot["config"]["api_key"], "");
        this.scroll_to("show-api-key")?;
        this.click("show-api-key")?;
        this.settle()?;
        let view = this.view.clone();
        assert_eq!(
            this.cx
                .update(|cx| view.read(cx).testing_input_value("api_key", cx))
                .as_deref(),
            Some("metal-fixture-not-a-credential")
        );
        assert_eq!(
            this.cx
                .update(|cx| view.read(cx).testing_input_masked("api_key", cx)),
            Some(false)
        );
        assert_eq!(
            this.find("api_key")?.value(),
            None,
            "Password input must remain private to accessibility clients"
        );
        this.shot("key-revealed-synthetic-only")?;
        let revealed_pixels = this.control_pixels("api_key")?;
        this.scroll_to("show-api-key")?;
        this.click("show-api-key")?;
        this.settle()?;
        assert_eq!(
            this.cx
                .update(|cx| view.read(cx).testing_input_value("api_key", cx))
                .as_deref(),
            Some("")
        );
        assert_eq!(
            this.cx
                .update(|cx| view.read(cx).testing_input_masked("api_key", cx)),
            Some(true)
        );
        let hidden_pixels = this.control_pixels("api_key")?;
        assert_eq!(revealed_pixels.len(), hidden_pixels.len());
        ensure!(
            revealed_pixels
                .iter()
                .zip(&hidden_pixels)
                .filter(|(before, after)| before != after)
                .count()
                > 200,
            "show/hide did not change actual Metal pixels"
        );
        this.shot("key-hidden-with-saved-status")?;
        let mark = this.intents.len();
        this.click("clear-api-key")?;
        this.wait_for_config_edit(mark, "api_key", "rpc_response")?;
        assert_eq!(this.call("snapshot", json!({}))?["api_key_set"], false);

        // A real persistence failure restores the optimistic UI from backend
        // readback; no forged rpc_error and no provider or actual credential.
        this.click("audio")?;
        this.scroll_to("auto_paste")?;
        let before = this.find("auto_paste")?.checked();
        let config_path = this.data.path().join("config.yaml");
        let backup = fs::read(&config_path)?;
        fs::remove_file(&config_path)?;
        fs::create_dir(&config_path)?;
        this.click("engine")?;
        this.scroll_to("api_key")?;
        let mark = this.intents.len();
        this.edit("api_key", "rejected-synthetic-key")?;
        this.wait_for_config_edit(mark, "api_key", "rpc_error")?;
        let public = this.call("snapshot", json!({}))?;
        assert_eq!(public["api_key_set"], false);
        assert_eq!(public["config"]["api_key"], "");
        assert_eq!(
            this.cx
                .update(|cx| view.read(cx).testing_input_value("api_key", cx))
                .as_deref(),
            Some("")
        );
        assert_eq!(
            this.cx
                .update(|cx| view.read(cx).testing_input_masked("api_key", cx)),
            Some(true)
        );
        this.click("audio")?;
        this.scroll_to("auto_paste")?;
        let mark = this.intents.len();
        this.click("auto_paste")?;
        this.wait_for_config_edit(mark, "auto_paste", "rpc_error")?;
        this.call("snapshot", json!({}))?;
        assert_eq!(this.find("auto_paste")?.checked(), before);
        assert!(this.find("dismiss-settings-error")?.visible());
        this.shot("save-rejected-and-readback-restored")?;
        fs::remove_dir(&config_path)?;
        fs::write(&config_path, backup)?;
        this.click("dismiss-settings-error")?;
        Ok(())
    }

    fn controls_and_history(this: &mut Harness) -> Result<()> {
        this.click("general")?;
        this.ensure_toggle("ui.advanced_settings", true)?;
        this.top()?;
        let proxy = "http://127.0.0.1:49152";
        // Focus by itself leaves durable state alone. A blur saves the draft
        // once, and Enter submits the next edit without a subsequent duplicate.
        this.scroll_to("network.proxy_url")?;
        let mark = this.intents.len();
        this.click("network.proxy_url")?;
        this.window(|window, cx| {
            window.press("cmd-a", cx);
            window.input(proxy, cx);
            window.blur(cx);
        })?;
        this.settle()?;
        assert_eq!(
            this.call("snapshot", json!({}))?["config"]["network"]["proxy_url"],
            proxy
        );
        this.edit("network.proxy_url", "")?;
        this.window(|window, cx| window.blur(cx))?;
        this.settle()?;
        assert_eq!(
            this.call("snapshot", json!({}))?["config"]["network"]["proxy_url"],
            ""
        );
        assert_eq!(
            this.intents[mark..]
                .iter()
                .filter(|(method, params)| {
                    method == "set_config" && params["key"] == "network.proxy_url"
                })
                .count(),
            2
        );
        this.click("audio")?;
        let original = this.call("snapshot", json!({}))?["config"]["default_mode"].clone();
        this.scroll_to("default_mode")?;
        this.window(|window, cx| {
            window.within("default_mode").click("input", cx);
            assert_eq!(window.find("default_mode").expanded(), Some(true));
            window.press("down", cx);
            window.press("enter", cx);
        })?;
        this.settle()?;
        let changed = this.call("snapshot", json!({}))?["config"]["default_mode"].clone();
        assert_ne!(
            original, changed,
            "dropdown interaction did not change backend mode"
        );
        this.click("general")?;
        this.top()?;
        this.scroll_to("network.proxy_url")?;
        this.edit("network.proxy_url", "http://127.0.0.1:7890")?;
        assert_eq!(
            this.call("snapshot", json!({}))?["config"]["network"]["proxy_url"],
            "http://127.0.0.1:7890"
        );
        this.edit("network.proxy_url", "https://invalid:80")?;
        assert!(this.find("dismiss-settings-error")?.visible());
        assert_eq!(
            this.call("snapshot", json!({}))?["config"]["network"]["proxy_url"],
            "http://127.0.0.1:7890"
        );
        this.click("dismiss-settings-error")?;
        this.edit("network.proxy_url", "")?;
        assert_eq!(
            this.call("snapshot", json!({}))?["config"]["network"]["proxy_url"],
            ""
        );

        this.click("audio")?;
        this.top()?;
        this.set("audio.gain_mode", json!("manual"))?;
        let before = this.call("snapshot", json!({}))?["config"]["audio"]["gain"]
            .as_f64()
            .unwrap();
        let view = this.view.clone();
        let slider = this
            .cx
            .update(|cx| view.read(cx).testing_control_id("audio.gain"))
            .unwrap();
        this.scroll_to(slider.clone())?;
        let mark = this.intents.len();
        this.window(|window, cx| {
            let scope = window.within(slider.clone());
            let thumb = scope.find(("slider-thumb", 0u32)).bounds();
            let track = scope.find("slider-bar-container").bounds();
            // Dispatch a real pointer drag from the existing native thumb.
            window.drag(
                thumb.center(),
                point(track.left() + track.size.width * 0.8, track.center().y),
                cx,
            );
        })?;
        this.settle()?;
        let gain = this.call("snapshot", json!({}))?["config"]["audio"]["gain"]
            .as_f64()
            .unwrap();
        assert_ne!(before, gain, "slider release did not persist");
        assert!(
            this.intents[mark..]
                .iter()
                .any(|(method, _)| method == "preview_config")
        );
        assert!(
            this.intents[mark..]
                .iter()
                .any(|(method, params)| method == "set_config" && params["key"] == "audio.gain")
        );
        this.shot("slider-native-drag-readback")?;

        this.click("recognition")?;
        this.top()?;
        this.set("enable_polish", json!(true))?;
        if this.window(|window, _| window.try_find("custom-prompt-enabled").is_none())? {
            this.scroll_to("disclosure-polish")?;
            this.click("disclosure-polish")?;
        }
        this.scroll_to("custom-prompt-enabled")?;
        if this.find("custom-prompt-enabled")?.checked() != Some(true) {
            this.click("custom-prompt-enabled")?;
            this.settle()?;
        }
        let prompt = this
            .cx
            .update(|cx| view.read(cx).testing_prompt_id("output_type"))
            .unwrap();
        this.scroll_to(prompt.clone())?;
        this.click(prompt.clone())?;
        this.window(|window, cx| {
            assert_eq!(window.find(prompt.clone()).focused(), Some(true));
            window.press("cmd-a", cx);
            window.input("Synthetic custom prompt\nKeep content literal.", cx);
            assert_eq!(
                window.find(prompt.clone()).value(),
                Some("Synthetic custom prompt\nKeep content literal."),
                "textarea rejected actual native typing"
            );
            window.blur(cx);
            window.render_frame(cx);
        })?;
        this.settle()?;
        assert_eq!(
            this.call("snapshot", json!({}))?["config"]["llm"]["prompt_overrides"]["output_type"]["prompt"],
            "Synthetic custom prompt\nKeep content literal."
        );
        this.shot("textarea-focus-edit-blur-save")?;

        this.click("dictionary")?;
        this.top()?;
        this.click("dict-tab-terms")?;
        this.scroll_to("dictionary-term")?;
        this.click("dictionary-term")?;
        this.window(|window, cx| {
            window.press("cmd-a", cx);
            window.input("Metal term", cx);
        })?;
        this.click("dictionary-aliases")?;
        this.window(|window, cx| {
            window.press("cmd-a", cx);
            window.input("metal alias, native alias", cx);
        })?;
        this.pump()?;
        this.click("add-term")?;
        this.settle()?;
        let added_dict = this.call("get_dictionary", json!({}))?;
        assert_eq!(added_dict[0]["term"], "Metal term");
        assert_eq!(
            added_dict[0]["aliases"],
            json!(["metal alias", "native alias"])
        );
        this.scroll_to(("remove-term", 0usize))?;
        this.click(("remove-term", 0usize))?;
        this.settle()?;
        assert!(
            this.call("get_dictionary", json!({}))?
                .as_array()
                .unwrap()
                .is_empty()
        );

        this.click("history")?;
        this.settle()?;
        this.top()?;
        assert_eq!(
            this.call("get_recordings", json!({}))?
                .as_array()
                .unwrap()
                .len(),
            1
        );
        this.scroll_to("history-filter")?;
        this.edit("history-filter", "no matching transcript")?;
        assert!(this.window(|window, _| window.try_find(("delete-recording", 0usize)).is_none())?);
        this.edit("history-filter", "")?;
        this.scroll_to(("delete-recording", 0usize))?;
        let mark = this.intents.len();
        this.click(("delete-recording", 0usize))?;
        this.settle()?;
        this.top()?;
        this.scroll_to("undo-deletion")?;
        this.click("undo-deletion")?;
        this.cx.advance_clock(Duration::from_millis(5100));
        this.pump()?;
        this.settle()?;
        assert_eq!(
            this.call("get_recordings", json!({}))?
                .as_array()
                .unwrap()
                .len(),
            1
        );
        assert!(
            !this.intents[mark..]
                .iter()
                .any(|(_, params)| params["action"] == "deleteRecording"),
            "undo still dispatched durable deletion"
        );
        this.scroll_to(("delete-recording", 0usize))?;
        this.click(("delete-recording", 0usize))?;
        this.pump()?;
        this.cx.advance_clock(Duration::from_millis(5100));
        this.pump()?;
        this.settle()?;
        assert!(
            this.call("get_recordings", json!({}))?
                .as_array()
                .unwrap()
                .is_empty()
        );
        this.shot("history-delete-after-undo-window")?;
        Ok(())
    }

    fn onboarding(this: &mut Harness) -> Result<()> {
        this.set("ui.onboarding_completed", json!(false))?;
        let view = this.view.clone();
        assert!(
            !this.cx.update(|cx| view.read(cx).sandbox_focused()),
            "Step 1 must never enable the sandbox fast path"
        );
        this.scroll_to("finish-onboarding")?;
        let mark = this.intents.len();
        this.click("finish-onboarding")?;
        this.settle()?;
        assert_eq!(
            this.call("snapshot", json!({}))?["config"]["ui"]["onboarding_completed"],
            false,
            "missing credential and permissions must block Finish"
        );
        assert!(
            !this.intents[mark..]
                .iter()
                .any(|(method, params)| method == "set_config"
                    && params["key"] == "ui.onboarding_completed"),
            "disabled Finish emitted a durable operation"
        );

        // Step 2: 3 macOS permission rows with inline grant buttons and conditional warning banner.
        this.scroll_to("onboarding-next")?;
        this.click("onboarding-next")?;
        assert!(!this.cx.update(|cx| view.read(cx).sandbox_focused()));
        this.sink.emit(
            "environment_changed",
            json!([
                {"key": "api_key", "status": "error"},
                {"key": "microphone_permission", "status": "error"},
                {"key": "input_device", "status": "unknown"},
                {"key": "accessibility", "status": "error"},
                {"key": "screen_recording", "status": "unknown"},
                {"key": "hotkey_listener", "status": "error"}
            ]),
        );
        this.pump()?;
        for id in [
            "onboarding-perm-microphone",
            "onboarding-perm-accessibility",
            "onboarding-perm-screen-recording",
            "onboarding-microphone",
            "onboarding-accessibility",
            "onboarding-screen-recording",
            "onboarding-refresh",
        ] {
            assert!(this.find(id)?.visible(), "Step 2 missing {id}");
        }
        assert!(
            this.window(|window, _| window.try_find("onboarding-step2-warning").is_none())?,
            "Step 2 should not show hardware/hotkey warning before permissions are granted"
        );

        this.sink.emit(
            "environment_changed",
            json!([
                {"key": "api_key", "status": "ok"},
                {"key": "microphone_permission", "status": "ok"},
                {"key": "input_device", "status": "ok"},
                {"key": "accessibility", "status": "ok"},
                {"key": "screen_recording", "status": "unknown"},
                {"key": "hotkey_listener", "status": "ok"}
            ]),
        );
        this.pump()?;
        assert!(
            this.window(|window, _| window.try_find("onboarding-microphone").is_none())?,
            "granted microphone permission should replace grant button with badge"
        );
        assert!(
            this.window(|window, _| window.try_find("onboarding-accessibility").is_none())?,
            "granted accessibility permission should replace grant button with badge"
        );
        assert!(
            this.find("onboarding-screen-recording")?.visible(),
            "optional screen recording grant button stays available until granted"
        );
        assert!(
            this.window(|window, _| window.try_find("onboarding-step2-warning").is_none())?,
            "Step 2 hides warning banner when input_device and hotkey_listener are ready"
        );

        this.sink.emit(
            "environment_changed",
            json!([
                {"key": "api_key", "status": "ok"},
                {"key": "microphone_permission", "status": "ok"},
                {"key": "input_device", "status": "error"},
                {"key": "accessibility", "status": "ok"},
                {"key": "screen_recording", "status": "unknown"},
                {"key": "hotkey_listener", "status": "ok"}
            ]),
        );
        this.pump()?;
        assert!(
            this.find("onboarding-step2-warning")?.visible(),
            "Step 2 must warn when input_device is missing"
        );

        this.sink.emit(
            "environment_changed",
            json!([
                {"key": "api_key", "status": "ok"},
                {"key": "microphone_permission", "status": "ok"},
                {"key": "input_device", "status": "ok"},
                {"key": "accessibility", "status": "ok"},
                {"key": "screen_recording", "status": "unknown"},
                {"key": "hotkey_listener", "status": "ok"}
            ]),
        );
        this.pump()?;

        // Step 3: Auto-focused sandbox, active preset badge, actionable guard, and correlated dictation badge.
        this.scroll_to("onboarding-next")?;
        this.click("onboarding-next")?;
        assert!(this.find("onboarding-sandbox")?.visible());
        assert!(this.find("onboarding-active-preset")?.visible());
        assert!(
            this.window(|window, _| window.try_find("mic-test").is_none())?,
            "raw mic test must start collapsed inside troubleshooting disclosure"
        );
        assert!(
            this.cx.update(|cx| view.read(cx).sandbox_focused()),
            "entering Step 3 must auto-focus the onboarding sandbox"
        );

        // Actionable guard when auto_paste is false or accessibility is missing.
        this.set("auto_paste", json!(false))?;
        this.scroll_to("onboarding-guard-enable-autopaste")?;
        assert!(this.find("onboarding-sandbox-guard")?.visible());
        this.click("onboarding-guard-enable-autopaste")?;
        this.settle()?;
        assert_eq!(
            this.call("snapshot", json!({}))?["config"]["auto_paste"],
            true,
            "1-click guard button must re-enable auto_paste"
        );
        assert!(
            this.cx.update(|cx| view.read(cx).sandbox_focused()),
            "enabling auto_paste from Step 3 guard must return focus to sandbox"
        );

        this.sink.emit(
            "environment_changed",
            json!([
                {"key": "api_key", "status": "ok"},
                {"key": "microphone_permission", "status": "ok"},
                {"key": "input_device", "status": "ok"},
                {"key": "accessibility", "status": "error"},
                {"key": "screen_recording", "status": "unknown"},
                {"key": "hotkey_listener", "status": "error"}
            ]),
        );
        this.pump()?;
        assert!(this.find("onboarding-sandbox-guard")?.visible());
        assert!(this.find("onboarding-guard-step2")?.visible());

        this.sink.emit(
            "environment_changed",
            json!([
                {"key": "api_key", "status": "ok"},
                {"key": "microphone_permission", "status": "ok"},
                {"key": "input_device", "status": "ok"},
                {"key": "accessibility", "status": "ok"},
                {"key": "screen_recording", "status": "unknown"},
                {"key": "hotkey_listener", "status": "ok"}
            ]),
        );
        this.pump()?;

        // Manual typing alone must never trigger onboarding-dictation-success.
        this.scroll_to("onboarding-sandbox")?;
        this.click("onboarding-sandbox")?;
        this.window(|window, cx| window.input("manual typing check", cx))?;
        this.pump()?;
        assert!(
            this.window(|window, _| window.try_find("onboarding-dictation-success").is_none())?,
            "manual typing alone must not mark first dictation succeeded"
        );

        // final_result alone (before paste lands) must never trigger onboarding-dictation-success.
        this.sink.emit(
            "final_result",
            json!({"text": "你好，首次听写测试", "generation": 1}),
        );
        this.pump()?;
        assert!(
            this.window(|window, _| window.try_find("onboarding-dictation-success").is_none())?,
            "final_result alone without sandbox paste must not mark first dictation succeeded"
        );

        // Once the correlated dictated text actually lands in the sandbox, show verified success!
        this.window(|window, cx| window.input(" 你好，首次听写测试", cx))?;
        this.pump()?;
        this.scroll_to("onboarding-dictation-success")?;
        assert!(
            this.find("onboarding-dictation-success")?.visible(),
            "correlated final_result + sandbox change must reveal onboarding-dictation-success"
        );

        // Returning to Step 1 must immediately clear sandbox_focused so API key field stays protected.
        this.scroll_to(("onboarding-step", 0usize))?;
        this.click(("onboarding-step", 0usize))?;
        assert!(
            !this.cx.update(|cx| view.read(cx).sandbox_focused()),
            "leaving Step 3 must immediately disable sandbox fast path"
        );

        this.scroll_to("skip-onboarding")?;
        this.click("skip-onboarding")?;
        this.settle()?;
        let snapshot = this.call("snapshot", json!({}))?;
        assert_eq!(snapshot["config"]["ui"]["onboarding_completed"], true);
        assert_eq!(snapshot["config"]["ui"]["onboarding_skipped"], true);
        assert!(!this.cx.update(|cx| view.read(cx).sandbox_focused()));
        assert!(this.find("general")?.visible());
        this.shot("onboarding-skip-native-readback")?;
        this.set("ui.onboarding_skipped", json!(false))?;
        Ok(())
    }

    fn admission_rejection(this: &mut Harness) -> Result<()> {
        this.resize(890., 687.)?;
        this.click("audio")?;
        this.top()?;
        this.scroll_to("auto_paste")?;
        let before = this.find("auto_paste")?.checked();
        let view = this.view.clone();
        let baseline = this.cx.update(|cx| view.read(cx).testing_pending_count());
        let mark = this.intents.len();
        for _ in 0..UI_QUEUE_CAPACITY {
            this.sink.emit("acceptance_queue_filler", json!({}));
        }
        assert_eq!(this.events.len(), UI_QUEUE_CAPACITY);
        this.click("auto_paste")?;
        assert_eq!(this.find("auto_paste")?.checked(), before);
        assert_eq!(
            this.cx.update(|cx| view.read(cx).testing_pending_count()),
            baseline
        );
        assert!(this.find("dismiss-settings-error")?.visible());
        assert!(
            !this.intents[mark..]
                .iter()
                .any(|(method, _)| method == "set_config")
        );
        this.shot("full-ui-queue-rejects-toggle-and-restores")?;
        this.click("dismiss-settings-error")?;

        this.click("engine")?;
        this.top()?;
        this.scroll_to("api_key")?;
        this.click("api_key")?;
        this.window(|window, cx| {
            window.press("cmd-a", cx);
            window.input("rejected-admission-fixture", cx);
        })?;
        for _ in 0..UI_QUEUE_CAPACITY {
            this.sink.emit("acceptance_queue_filler", json!({}));
        }
        this.window(|window, cx| window.press("enter", cx))?;
        this.pump()?;
        assert_eq!(
            this.cx.update(|cx| view.read(cx).testing_pending_count()),
            baseline
        );
        assert_eq!(
            this.cx
                .update(|cx| view.read(cx).testing_input_value("api_key", cx))
                .as_deref(),
            Some("")
        );
        assert_eq!(this.call("snapshot", json!({}))?["api_key_set"], false);
        this.click("dismiss-settings-error")?;

        // Closing while an editor still owns focus must report an unadmitted
        // draft. The failure message names the field without exposing its value.
        this.click("general")?;
        this.ensure_toggle("ui.advanced_settings", true)?;
        let previous_proxy =
            this.call("snapshot", json!({}))?["config"]["network"]["proxy_url"].clone();
        this.top()?;
        this.scroll_to("network.proxy_url")?;
        this.click("network.proxy_url")?;
        this.window(|window, cx| {
            window.press("cmd-a", cx);
            window.input("http://127.0.0.1:8123", cx);
        })?;
        for _ in 0..UI_QUEUE_CAPACITY {
            this.sink.emit("acceptance_queue_filler", json!({}));
        }
        let flushed = this
            .cx
            .update(|cx| view.update(cx, |settings, cx| settings.flush(cx)));
        let message = flushed
            .expect_err("full queue falsely reported focused draft as saved")
            .to_string();
        assert!(message.contains("Network proxy"));
        assert!(!message.contains("8123"));
        this.pump()?;
        assert_eq!(
            this.call("snapshot", json!({}))?["config"]["network"]["proxy_url"],
            previous_proxy
        );
        this.click("dismiss-settings-error")?;

        this.click("audio")?;
        this.top()?;
        this.scroll_to("start-mic-test")?;
        let mark = this.intents.len();
        for _ in 0..UI_QUEUE_CAPACITY {
            this.sink.emit("acceptance_queue_filler", json!({}));
        }
        this.click("start-mic-test")?;
        assert_eq!(
            this.cx.update(|cx| view.read(cx).testing_pending_count()),
            baseline
        );
        assert_eq!(
            this.cx.update(|cx| view.read(cx).testing_mic_state()),
            "error"
        );
        assert!(
            !this.intents[mark..]
                .iter()
                .any(|(_, params)| params["action"] == "startMicTest")
        );
        assert_eq!(this.call("status", json!({}))?["state"], "idle");
        this.shot("full-ui-queue-rejects-preview-start")?;
        this.click("dismiss-settings-error")?;
        Ok(())
    }

    fn snapshot_resync_preserves_dirty_prompt_draft_and_masked_api_key(
        this: &mut Harness,
    ) -> Result<()> {
        let view = this.view.clone();
        this.click("recognition")?;
        this.top()?;
        this.set("enable_polish", json!(true))?;
        if this.window(|window, _| window.try_find("custom-prompt-enabled").is_none())? {
            this.scroll_to("disclosure-polish")?;
            this.click("disclosure-polish")?;
        }
        this.scroll_to("custom-prompt-enabled")?;
        this.ensure_toggle("custom-prompt-enabled", true)?;
        let prompt = this
            .cx
            .update(|cx| view.read(cx).testing_prompt_id("output_type"))
            .context("missing custom prompt input")?;
        this.scroll_to(prompt.clone())?;
        this.click(prompt.clone())?;
        this.window(|window, cx| {
            window.press("cmd-a", cx);
            window.input("Unsaved native prompt", cx);
        })?;
        let mut snapshot = this.call("snapshot", json!({}))?;
        snapshot["config"]["llm"]["prompt_overrides"]["output_type"]["prompt"] =
            json!("Prompt delivered by resync");
        assert!(this.sink.emit("resync", snapshot));
        this.set("ui.color_scheme", json!("dark"))?;
        assert_eq!(this.find(prompt)?.value(), Some("Unsaved native prompt"));

        this.click("engine")?;
        this.top()?;
        this.scroll_to("api_key")?;
        this.click("api_key")?;
        this.window(|window, cx| window.input("synthetic-unsaved-key", cx))?;
        let snapshot = this.call("snapshot", json!({}))?;
        assert!(this.sink.emit("resync", snapshot));
        this.set("ui.color_scheme", json!("light"))?;
        assert_eq!(
            this.cx
                .update(|cx| view.read(cx).testing_input_value("api_key", cx))
                .as_deref(),
            Some("synthetic-unsaved-key")
        );
        assert_eq!(
            this.cx
                .update(|cx| view.read(cx).testing_input_masked("api_key", cx)),
            Some(true)
        );
        this.window(|window, cx| {
            window.press("cmd-a", cx);
            window.press("backspace", cx);
            window.blur(cx);
        })?;
        this.settle()?;
        Ok(())
    }

    fn ordinary_mic_test_timer_from_take_a_cannot_stop_take_b(this: &mut Harness) -> Result<()> {
        this.click("audio")?;
        this.top()?;
        this.scroll_to("start-mic-test")?;
        this.click("start-mic-test")?;
        this.wait_preview("ordinary take A recording", |this| {
            this.cx.update(|cx| this.view.read(cx).testing_mic_state()) == "recording"
        })?;
        let generation = this.call_preview("status", json!({}))?["generation"].clone();
        this.call_preview(
            "append",
            json!({"generation":generation,"pcm_base64":STANDARD.encode(32i16.to_le_bytes().repeat(640))}),
        )?;
        this.cx.advance_clock(Duration::from_millis(1000));
        this.pump()?;
        this.scroll_to("stop-mic-test")?;
        this.click("stop-mic-test")?;
        this.wait_preview("ordinary take A complete", |this| {
            this.cx.update(|cx| this.view.read(cx).testing_mic_state()) == "done"
        })?;
        assert_eq!(this.call_preview("status", json!({}))?["state"], "idle");
        this.pump()?;
        this.scroll_to("start-mic-test")?;
        this.click("start-mic-test")?;
        this.wait_preview("ordinary take B recording", |this| {
            this.cx.update(|cx| this.view.read(cx).testing_mic_state()) == "recording"
        })?;
        let before = this.intents.len();
        this.cx.advance_clock(Duration::from_millis(4500));
        this.pump_backend()?;
        assert_eq!(
            this.cx.update(|cx| this.view.read(cx).testing_mic_state()),
            "recording"
        );
        assert!(
            this.intents[before..]
                .iter()
                .all(|(_, params)| params["action"] != "stopMicTest"),
            "take A's timer sent a stop during take B"
        );
        let generation = this.call_preview("status", json!({}))?["generation"].clone();
        this.call_preview(
            "append",
            json!({"generation":generation,"pcm_base64":STANDARD.encode(32i16.to_le_bytes().repeat(640))}),
        )?;
        this.click("engine")?;
        this.wait_preview("ordinary take B complete", |this| {
            this.cx.update(|cx| this.view.read(cx).testing_mic_state()) == "done"
        })?;
        Ok(())
    }

    fn calibration(this: &mut Harness) -> Result<()> {
        this.click("audio")?;
        this.top()?;
        this.set("audio.gain_mode", json!("manual"))?;
        this.set("audio.gain", json!(4.0))?;
        this.scroll_to("calibrate-whisper")?;
        this.click("calibrate-whisper")?;
        this.shot("calibration-ready")?;
        let stop_count = this.completed_ui_actions("stopMicTest");
        this.click("start-calibration")?;
        let start_count = this
            .intents
            .iter()
            .filter(|(_, params)| params["action"] == "startMicTest")
            .count();
        for (phase, sample, duration) in [("quiet", 32i16, 3000u64), ("whisper", 655i16, 4500u64)] {
            let count = if phase == "quiet" {
                start_count
            } else {
                start_count + 1
            };
            this.wait_preview(&format!("calibration {phase} start intent"), |this| {
                this.intents
                    .iter()
                    .filter(|(_, params)| params["action"] == "startMicTest")
                    .count()
                    >= count
            })?;
            // The RPC status barrier alone does not prove mic_test_started was
            // delivered or that the virtual phase timer was registered.
            this.wait_preview(&format!("calibration {phase} recording"), |this| {
                this.cx.update(|cx| this.view.read(cx).testing_mic_state()) == "recording"
            })?;
            let status = this.call_preview("status", json!({}))?;
            ensure!(
                status["state"] == "recording",
                "calibration {phase} preview not recording: {status}"
            );
            let generation = status["generation"]
                .as_u64()
                .context("preview generation missing")?;
            for _ in 0..12 {
                let status = this.call_preview("status", json!({}))?;
                ensure!(
                    status["state"] == "recording" && status["generation"] == generation,
                    "calibration {phase} generation {generation} ended before PCM (real preview deadline): {status}; events: {:?}",
                    this.preview_events
                );
                this.call_preview("append", json!({"generation":generation,"pcm_base64":STANDARD.encode(sample.to_le_bytes().repeat(640))}))
                    .with_context(|| format!("calibration {phase} append generation {generation}"))?;
                // Allow the actual preview worker to publish a new RMS sample.
                thread::sleep(Duration::from_millis(45));
                this.pump_backend()?;
            }
            this.wait_preview(&format!("calibration {phase} samples"), |this| {
                this.preview_events
                    .iter()
                    .filter(|event| {
                        event["event"] == "mic_test_level"
                            && event["params"]["generation"] == generation
                            && event["params"]["rms"].as_f64().is_some_and(|rms| rms > 0.)
                    })
                    .count()
                    >= 8
            })?;
            // Capturing a Metal image can block beyond the backend's real
            // five-second safety timer on hosted runners. Capture the dialog
            // before sampling and the recommendation after both previews;
            // keep active PCM/phase checks independent of screenshot latency.
            let status = this.call_preview("status", json!({}))?;
            ensure!(
                status["state"] == "recording" && status["generation"] == generation,
                "calibration {phase} generation {generation} ended before virtual phase deadline: {status}; events: {:?}",
                this.preview_events
            );
            this.cx.advance_clock(Duration::from_millis(duration));
            this.pump_backend()?;
            this.call_preview("status", json!({}))?;
        }
        this.wait_preview("calibration two UI phase stops", |this| {
            this.completed_ui_actions("stopMicTest") >= stop_count + 2
        })?;
        this.wait_preview("calibration final recording complete", |this| {
            this.cx.update(|cx| this.view.read(cx).testing_mic_state()) == "done"
        })?;
        this.pump()?;
        ensure!(
            this.window(|window, _| window
                .try_find("apply-calibration")
                .is_some_and(|button| button.visible()))?,
            "valid hardware-free preview did not produce a recommendation"
        );
        this.shot("calibration-recommendation")?;
        let mark = this.intents.len();
        this.click("apply-calibration")?;
        this.settle()?;
        let save_methods: Vec<_> = this.intents[mark..]
            .iter()
            .map(|(method, _)| method.as_str())
            .filter(|method| matches!(*method, "sync_form_state" | "set_config"))
            .collect();
        assert_eq!(save_methods, ["sync_form_state"]);
        let config = this.call("snapshot", json!({}))?["config"].clone();
        assert_eq!(config["audio"]["gain_mode"], "manual");
        ensure!(
            (config["audio"]["gain"].as_f64().unwrap() - 39.93).abs() < 0.2,
            "calibration gain did not preserve post-gain semantics: {}",
            config["audio"]["gain"]
        );
        assert_eq!(config["audio"]["highpass_filter"], true);
        assert_eq!(config["audio"]["soft_limiter"], true);
        assert_eq!(config["audio"]["waveform_ceiling_dbfs"], -12.0);
        assert!(this.window(|window, _| window.try_find("apply-calibration").is_none())?);
        this.scroll_to("calibrate-whisper")?;
        this.click("calibrate-whisper")?;
        this.click("start-calibration")?;
        this.settle()?;
        this.click("close-calibration")?;
        this.settle()?;
        this.cx.advance_clock(Duration::from_secs(8));
        this.pump()?;
        this.settle()?;
        assert_eq!(this.call("status", json!({}))?["state"], "idle");
        this.shot("calibration-cancelled")?;
        Ok(())
    }

    fn scenes(this: &mut Harness) -> Result<()> {
        this.resize(640., 480.)?;
        this.set("ui.language", json!("zh"))?;
        this.click("smart-context")?;
        this.top()?;
        this.scroll_to("scene-add")?;
        this.click("scene-add")?;
        let (name, description) = this
            .cx
            .update(|cx| this.view.read(cx).testing_scene_input_ids())
            .context("missing scene editor")?;
        this.scroll_to(name.clone())?;
        this.click(name)?;
        this.window(|window, cx| window.input("巫师 3", cx))?;
        this.scroll_to(description.clone())?;
        this.click(description)?;
        this.window(|window, cx| {
            window.input("我在玩《巫师 3》。常提到杰洛特、史凯利杰和昆特牌。", cx)
        })?;
        this.scroll_to("scene-save")?;
        this.shot("dictation-scene-editor")?;
        this.click("scene-save")?;
        this.settle()?;
        let created = saved_value(this, "asr.scenes")?;
        assert_eq!(created["entries"][0]["name"], "巫师 3");
        assert!(created["active_id"].is_null());
        let id = created["entries"][0]["id"]
            .as_str()
            .context("missing new scene ID")?;
        let activate = format!("scene-select-{id}");
        this.scroll_to(activate.clone())?;
        this.click(activate)?;
        this.settle()?;
        assert_eq!(saved_value(this, "asr.scenes")?["active_id"], id);
        this.shot("dictation-scene-active")?;
        let edit = format!("scene-edit-{id}");
        this.scroll_to(edit.clone())?;
        this.click(edit)?;
        let (_, description) = this
            .cx
            .update(|cx| this.view.read(cx).testing_scene_input_ids())
            .context("missing scene editor")?;
        this.scroll_to(description.clone())?;
        this.click(description)?;
        this.window(|window, cx| {
            window.press("cmd-a", cx);
            window.input("在《巫师 3》里打昆特牌。", cx);
        })?;
        this.scroll_to("scene-save")?;
        this.click("scene-save")?;
        this.settle()?;
        assert_eq!(
            saved_value(this, "asr.scenes")?["entries"][0]["description"],
            "在《巫师 3》里打昆特牌。"
        );
        this.scroll_to(format!("scene-edit-{id}"))?;
        this.click(format!("scene-edit-{id}"))?;
        this.scroll_to("scene-delete")?;
        this.click("scene-delete")?;
        this.click("scene-delete")?;
        this.settle()?;
        assert_eq!(
            saved_value(this, "asr.scenes")?,
            json!({"entries":[],"active_id":null})
        );
        this.set("ui.language", json!("en"))?;
        Ok(())
    }

    fn dictionary_workbench(this: &mut Harness) -> Result<()> {
        this.resize(890., 687.)?;
        this.set("ui.language", json!("zh"))?;
        this.click("dictionary")?;
        this.top()?;
        this.click("dict-tab-terms")?;

        // 1. Batch import multiple terms.
        this.scroll_to("dictionary-batch-toggle")?;
        this.click("dictionary-batch-toggle")?;
        let batch_id = this
            .cx
            .update(|cx| this.view.read(cx).testing_dict_batch_input_id());
        this.scroll_to(batch_id.clone())?;
        this.click(batch_id)?;
        this.window(|window, cx| {
            window.input("Kubernetes: k8s, 库伯内蒂斯\nGPUI Kit: gpui kit", cx)
        })?;
        this.scroll_to("dictionary-batch-import")?;
        this.click("dictionary-batch-import")?;
        this.settle()?;
        let dict = this.call("get_dictionary", json!({}))?;
        assert_eq!(dict.as_array().unwrap().len(), 2);
        this.shot("dictionary-terms-populated-zh-light")?;

        // 2. Inline edit term name + remove single alias chip + save.
        this.scroll_to(("edit-term", 0usize))?;
        this.click(("edit-term", 0usize))?;
        let (edit_term_id, _) = this
            .cx
            .update(|cx| this.view.read(cx).testing_dict_term_editor_ids())
            .context("missing dictionary term editor")?;
        this.scroll_to(edit_term_id.clone())?;
        this.click(edit_term_id)?;
        this.window(|window, cx| {
            window.press("cmd-a", cx);
            window.input("K8s Cluster", cx);
        })?;
        this.scroll_to(("dictionary-edit-remove-alias", 1usize))?;
        this.click(("dictionary-edit-remove-alias", 1usize))?;
        this.scroll_to("dictionary-edit-save")?;
        this.shot("dictionary-term-inline-editor")?;
        this.click("dictionary-edit-save")?;
        this.settle()?;
        let dict = this.call("get_dictionary", json!({}))?;
        assert_eq!(dict[0]["term"], "K8s Cluster");
        assert_eq!(dict[0]["aliases"], json!(["k8s"]));

        // 3. Search miss -> quick-add from search query.
        this.scroll_to("dictionary-search")?;
        this.edit("dictionary-search", "VocalMore")?;
        this.scroll_to("dictionary-quick-add-search")?;
        this.click("dictionary-quick-add-search")?;
        this.settle()?;
        assert!(
            this.call("get_dictionary", json!({}))?
                .as_array()
                .unwrap()
                .iter()
                .any(|entry| entry["term"] == "VocalMore")
        );

        // 4. Delete and restore at original index via 8s undo banner.
        this.scroll_to(("remove-term", 0usize))?;
        this.click(("remove-term", 0usize))?;
        this.settle()?;
        this.scroll_to("dictionary-undo-delete")?;
        this.click("dictionary-undo-delete")?;
        this.settle()?;
        assert_eq!(
            this.call("get_dictionary", json!({}))?[0]["term"],
            "K8s Cluster"
        );

        // 5. Suggestions segment: edit & approve review, undo applied, clear history.
        this.top()?;
        this.click("dict-tab-suggestions")?;
        this.shot("dictionary-suggestions-review-zh-light")?;
        this.scroll_to(("editDictionaryLearning", 0usize))?;
        this.click(("editDictionaryLearning", 0usize))?;
        let (review_term_id, _) = this
            .cx
            .update(|cx| this.view.read(cx).testing_dict_review_editor_ids())
            .context("missing review editor")?;
        this.scroll_to(review_term_id.clone())?;
        this.click(review_term_id)?;
        this.window(|window, cx| {
            window.press("cmd-a", cx);
            window.input("阿里云百炼", cx);
        })?;
        this.scroll_to("dict-review-edit-save")?;
        this.click("dict-review-edit-save")?;
        this.settle()?;
        assert!(
            this.call("get_dictionary", json!({}))?
                .as_array()
                .unwrap()
                .iter()
                .any(|entry| entry["term"] == "阿里云百炼")
        );

        this.scroll_to("dict-learning-applied")?;
        this.click("dict-learning-applied")?;
        this.shot("dictionary-suggestions-applied-zh-light")?;
        this.scroll_to(("undoDictionaryLearning", 0usize))?;
        this.click(("undoDictionaryLearning", 0usize))?;
        this.settle()?;

        this.scroll_to("dict-learning-history")?;
        this.click("dict-learning-history")?;
        this.scroll_to("dict-learning-clear-history")?;
        this.click("dict-learning-clear-history")?;
        this.settle()?;
        assert!(
            this.call("get_dictionary_learning", json!({}))?
                .as_array()
                .unwrap()
                .is_empty()
        );

        // 6. Privacy & File segment: draft merge with preset toggle + strict YAML reload.
        this.set("ui.advanced_settings", json!(true))?;
        this.top()?;
        this.click("dict-tab-privacy")?;
        this.scroll_to("dictionary_learning.excluded_bundle_ids")?;
        this.click("dictionary_learning.excluded_bundle_ids")?;
        this.window(|window, cx| {
            window.press("cmd-a", cx);
            window.input("com.example.custom", cx);
        })?;
        this.scroll_to("dict-preset-com.1password.1password")?;
        this.click("dict-preset-com.1password.1password")?;
        this.settle()?;
        let excluded = saved_value(this, "dictionary_learning.excluded_bundle_ids")?;
        assert_eq!(
            excluded,
            json!(["com.example.custom", "com.1password.1password"])
        );
        this.shot("dictionary-privacy-zh-light")?;

        let dict_path = this.data.path().join("dictionary.yaml");
        let mut disk_dict = Dictionary::open(&dict_path)?;
        disk_dict.add("ReloadedTerm", &json!(["reloaded"]))?;
        this.scroll_to("reload-dictionary")?;
        this.click("reload-dictionary")?;
        this.settle()?;
        assert!(
            this.call("get_dictionary", json!({}))?
                .as_array()
                .unwrap()
                .iter()
                .any(|entry| entry["term"] == "ReloadedTerm")
        );

        // Also capture dark theme & minimum 640x480 screenshots of populated dictionary segments.
        this.set("ui.color_scheme", json!("dark"))?;
        this.top()?;
        this.click("dict-tab-terms")?;
        this.shot("dictionary-terms-populated-zh-dark")?;
        this.resize(640., 480.)?;
        this.shot("minimum-dictionary-terms-populated-zh-dark")?;
        this.click("dict-tab-privacy")?;
        this.shot("minimum-dictionary-privacy-zh-dark")?;

        // Restore neutral viewport/theme/language for any following case.
        this.set("ui.color_scheme", json!("light"))?;
        this.resize(890., 687.)?;
        this.set("ui.language", json!("en"))?;
        Ok(())
    }

    fn smart_context_and_memory_panel(this: &mut Harness) -> Result<()> {
        this.resize(890., 687.)?;
        this.set("ui.language", json!("zh"))?;
        this.set("ui.color_scheme", json!("light"))?;
        let previous_advanced = saved_value(this, "ui.advanced_settings")? == true;
        this.click("general")?;
        this.ensure_toggle("ui.advanced_settings", false)?;
        this.click("smart-context")?;
        this.top()?;

        // Verify both advanced disclosures start collapsed when ui.advanced_settings == false.
        for hidden in [
            "smart_context.prediction_enabled",
            "smart_context.context_detail",
            "smart-context-diagnostics-card",
        ] {
            ensure!(
                this.window(|window, _| window.try_find(hidden).is_none())?,
                "{hidden} must start collapsed when ui.advanced_settings is false"
            );
        }

        // Verify primary everyday Smart Context controls render immediately.
        for key in [
            "screen_context_enabled",
            "cursor_context_enabled",
            "semantic_memory.enabled",
        ] {
            this.scroll_to(key)?;
            ensure!(
                this.find(key)?.role() == Some(gpui_kit::Role::Switch),
                "{key} must render as a native switch"
            );
        }

        // Verify quick privacy preset chips work directly on Smart Context and persist cleanly.
        let preset_id = "com.1password.1password";
        let preset_btn = format!("smart-context-privacy-preset-{preset_id}");
        let initial_excluded = saved_value(this, "dictionary_learning.excluded_bundle_ids")?;
        let had_preset = initial_excluded
            .as_array()
            .is_some_and(|arr| arr.iter().any(|v| v == preset_id));
        this.scroll_to(preset_btn.clone())?;
        ensure!(this.find(preset_btn.clone())?.visible());
        this.click(preset_btn.clone())?;
        this.settle()?;
        let toggled_excluded = saved_value(this, "dictionary_learning.excluded_bundle_ids")?;
        let has_preset_after = toggled_excluded
            .as_array()
            .is_some_and(|arr| arr.iter().any(|v| v == preset_id));
        ensure!(
            has_preset_after != had_preset,
            "clicking quick privacy preset chip on Smart Context did not toggle excluded_bundle_ids"
        );
        // Restore original excluded state.
        this.click(preset_btn)?;
        this.settle()?;
        ensure!(
            saved_value(this, "dictionary_learning.excluded_bundle_ids")? == initial_excluded,
            "toggling quick privacy preset chip twice did not restore excluded_bundle_ids"
        );

        // Expand prediction disclosure and verify fine-tuning controls render cleanly.
        this.scroll_to("disclosure-smart-context-prediction")?;
        this.click("disclosure-smart-context-prediction")?;
        for key in [
            "smart_context.prediction_enabled",
            "smart_context.dynamic_hotwords_enabled",
            "smart_context.boundary_adjustment_enabled",
        ] {
            this.scroll_to(key)?;
            ensure!(
                this.find(key)?.role() == Some(gpui_kit::Role::Switch),
                "{key} must render as a native switch"
            );
        }
        this.scroll_to("smart_context.context_detail")?;
        ensure!(
            this.find("smart_context.context_detail")?.role() == Some(gpui_kit::Role::ComboBox),
            "smart_context.context_detail must render as a native select"
        );

        // Single flagship vision model: enabling screen context never shows the retired model-paused banner.
        this.ensure_toggle("screen_context_enabled", true)?;
        ensure!(
            this.window(|window, _| window.try_find("screen-context-model-paused").is_none())?,
            "retired screen-context-model-paused banner must not render"
        );

        // Verify sanitized diagnostics card updates live, clears cleanly via real backend RPC,
        // and rejects stale lower-rev events after clearing.
        let diag_base_rev = this
            .call("get_smart_context_diagnostics", json!({}))?
            .get("view_rev")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        this.sink.emit(
            "smart_context_updated",
            json!({
                "view_rev": diag_base_rev + 1,
                "generation": 1,
                "access": "allowed",
                "app_name": "Cursor",
                "domain": "code",
                "position": "insert_middle",
                "intent": "technical_dictation",
                "language": "bilingual_zh_en",
                "format": "code_or_identifier",
                "confidence": "high",
                "predicted_terms": ["SpeechAnalyzer", "GPUI Kit"],
                "hotword_count": 12,
                "super_hotword_count": 4,
                "recent_turn_count": 2,
                "redacted_count": 1,
                "ax_elapsed_ms": 11,
                "inference_elapsed_us": 140,
                "injection": "included_in_start",
                "boundary_adjusted": true
            }),
        );
        this.pump()?;
        this.scroll_to("disclosure-smart-context-diagnostics")?;
        if this.window(|window, _| window.try_find("smart-context-diagnostics-card").is_none())? {
            this.click("disclosure-smart-context-diagnostics")?;
        }
        this.scroll_to("smart-context-diagnostics-card")?;
        ensure!(this.find("smart-context-diagnostics-card")?.visible());
        this.scroll_to("clear-smart-context-diagnostics")?;
        ensure!(this.find("clear-smart-context-diagnostics")?.visible());
        this.click("clear-smart-context-diagnostics")?;
        this.settle()?;
        ensure!(
            this.window(|window, _| window.try_find("clear-smart-context-diagnostics").is_none())?,
            "clear button must disappear once diagnostics are cleared"
        );
        // Stale event with lower view_rev must not resurrect cleared diagnostics.
        this.sink.emit(
            "smart_context_updated",
            json!({
                "view_rev": diag_base_rev,
                "generation": 1,
                "access": "allowed",
                "app_name": "StaleApp",
                "domain": "code",
                "position": "append",
                "intent": "general",
                "language": "chinese",
                "format": "natural_prose",
                "confidence": "low",
                "predicted_terms": [],
                "hotword_count": 0,
                "super_hotword_count": 0,
                "recent_turn_count": 0,
                "redacted_count": 0,
                "ax_elapsed_ms": 0,
                "inference_elapsed_us": 0,
                "injection": "skipped",
                "boundary_adjusted": false
            }),
        );
        this.pump()?;
        ensure!(
            this.window(|window, _| window.try_find("clear-smart-context-diagnostics").is_none())?,
            "stale smart_context_updated event must not resurrect cleared diagnostics"
        );

        // Expand memory management panel and exercise real backend note add + single-item delete.
        this.scroll_to("toggle-semantic-memory-panel")?;
        if this.window(|window, _| window.try_find("semantic-memory-panel").is_none())? {
            this.click("toggle-semantic-memory-panel")?;
        }
        this.scroll_to("semantic-memory-panel")?;
        ensure!(this.find("semantic-memory-panel")?.visible());

        this.scroll_to("semantic-memory-note-input")?;
        this.edit("semantic-memory-note-input", "偏好简洁技术中文表达")?;
        this.scroll_to(("long-memory-item", 0usize))?;
        ensure!(this.find(("long-memory-item", 0usize))?.visible());

        // Clear persisted test note via real backend RPC so disk state stays clean, then render
        // a rich Schema v2 payload (per-app focus/durable + recent-only ledger + global profile).
        let cleared = this.call("clear_semantic_memory", json!({"scope": "all"}))?;
        let base_rev = cleared["semantic_memory"]["view_rev"].as_u64().unwrap_or(0);
        let now_ts = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(1_700_000_000);
        this.sink.emit(
            "semantic_memory_changed",
            json!({
                "schema_version": 2,
                "view_rev": base_rev + 1,
                "enabled": true,
                "model": "qwen4-max",
                "digesting": false,
                "pending_count": 2,
                "last_compacted_at": now_ts,
                "last_dream_at": now_ts,
                "last_error": null,
                "total_digest_cost_cny": 0.0036,
                "total_digest_runs": 3,
                "long_term": [
                    {
                        "id": "lt-1",
                        "kind": "identity",
                        "text": "全栈 Rust 桌面应用开发者",
                        "updated_at": now_ts,
                        "manual": false,
                        "source_apps": ["com.microsoft.VSCode"]
                    },
                    {
                        "id": "lt-2",
                        "kind": "domain",
                        "text": "Rust 与 GPUI 桌面应用开发",
                        "updated_at": now_ts,
                        "manual": false,
                        "source_apps": ["com.microsoft.VSCode"]
                    },
                    {
                        "id": "lt-3",
                        "kind": "user_note",
                        "text": "偏好简洁技术中文表达",
                        "updated_at": now_ts,
                        "manual": true,
                        "source_apps": []
                    }
                ],
                "apps": [
                    {
                        "app_bundle_id": "com.microsoft.VSCode",
                        "app_name": "Visual Studio Code",
                        "last_used_at": now_ts,
                        "last_compacted_at": now_ts,
                        "pending_count": 1,
                        "recent_count": 3,
                        "focus": [
                            {
                                "id": "f-1",
                                "kind": "focus",
                                "text": "正在重构按应用隔离的语义记忆台账与设置面板",
                                "confidence": "high",
                                "updated_at": now_ts,
                                "mentions": 3
                            }
                        ],
                        "durable": [
                            {
                                "id": "d-1",
                                "kind": "term",
                                "text": "Vocal More 桌面端 GPUI Kit",
                                "confidence": "high",
                                "updated_at": now_ts,
                                "mentions": 4
                            },
                            {
                                "id": "d-2",
                                "kind": "correction_hint",
                                "text": "百炼（不是白练）",
                                "confidence": "medium",
                                "updated_at": now_ts,
                                "mentions": 1
                            }
                        ]
                    },
                    {
                        "app_bundle_id": "com.tinyspeck.slackmacgap",
                        "app_name": "Slack",
                        "last_used_at": now_ts,
                        "last_compacted_at": null,
                        "pending_count": 1,
                        "recent_count": 2,
                        "focus": [],
                        "durable": []
                    }
                ]
            }),
        );
        this.pump()?;
        for item_id in [
            gpui_kit::ElementId::from(("app-ledger-card", 0usize)),
            gpui_kit::ElementId::from(("app-focus-item", 0usize)),
            gpui_kit::ElementId::from(("app-durable-item", 0usize)),
            gpui_kit::ElementId::from(("app-durable-item", 1usize)),
            gpui_kit::ElementId::from(("app-ledger-card", 1usize)),
            gpui_kit::ElementId::from(("long-memory-item", 0usize)),
            gpui_kit::ElementId::from(("long-memory-item", 1usize)),
            gpui_kit::ElementId::from(("long-memory-item", 2usize)),
        ] {
            this.scroll_to(item_id.clone())?;
            ensure!(this.find(item_id)?.visible());
        }
        this.scroll_to("semantic-memory-meta")?;
        ensure!(this.find("semantic-memory-meta")?.visible());
        ensure!(this.find("refresh-semantic-memory")?.visible());
        ensure!(
            this.window(|window, _| window.try_find("semantic_memory.model").is_none())?,
            "retired semantic_memory.model control must not render in memory panel"
        );
        this.shot("smart-context-memory-panel-zh-light")?;

        // Check zero horizontal overflow at minimum 640x480 width too.
        this.resize(640., 480.)?;
        this.scroll_to(("app-ledger-card", 0usize))?;
        this.shot("minimum-smart-context-memory-panel-zh-light")?;
        this.resize(890., 687.)?;

        // Verify footer privacy link navigates to Dictionary -> Privacy.
        this.scroll_to("smart-context-privacy-link")?;
        this.click("smart-context-privacy-link")?;
        this.pump()?;
        ensure!(
            this.find("dict-preset-com.1password.1password")?.visible(),
            "smart-context-privacy-link did not navigate to Dictionary -> Privacy"
        );

        // Restore neutral defaults for subsequent test cases.
        if previous_advanced {
            this.click("general")?;
            this.ensure_toggle("ui.advanced_settings", true)?;
        }
        this.set("ui.language", json!("en"))?;
        this.set("ui.color_scheme", json!("light"))?;
        Ok(())
    }

    fn icloud_sync_card(this: &mut Harness) -> Result<()> {
        this.set("ui.language", json!("zh"))?;
        this.set("ui.color_scheme", json!("light"))?;
        this.click("general")?;
        this.settle()?;

        // Toggle icloud_sync.enabled on and confirm persistence on disk.
        this.ensure_toggle("icloud_sync.enabled", true)?;
        ensure!(
            saved_value(this, "icloud_sync.enabled")? == true,
            "icloud_sync.enabled toggle did not persist to disk"
        );
        ensure!(
            this.window(|window, _| window
                .try_find("setting-row-icon-icloud_sync.enabled")
                .is_some())?,
            "icloud_sync.enabled must render its Cloud icon anchor"
        );

        let now_ts = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs_f64())
            .unwrap_or(1_760_000_000.0);

        // 1. Synced state at 890x687 and 640x480 with zero horizontal overflow.
        this.sink.emit(
            "icloud_sync_changed",
            json!({
                "enabled": true,
                "available": true,
                "status": "synced",
                "device_count": 2,
                "last_synced_at": now_ts,
                "pending_downloads": 0,
                "last_error": null
            }),
        );
        this.pump()?;
        this.scroll_to("icloud-sync-status")?;
        ensure!(this.find("icloud-sync-status")?.visible());
        let sync_now = this.find("icloud-sync-now")?;
        ensure!(sync_now.visible() && sync_now.disabled() != Some(true));
        ensure!(
            this.window(|window, _| window.try_find("icloud-open-files-settings").is_none())?,
            "icloud-open-files-settings must not appear in synced state"
        );
        this.shot("icloud-sync-synced-zh-light")?;

        // Clicking Sync now emits sync_icloud_now.
        let sync_mark = this.intents.len();
        this.click("icloud-sync-now")?;
        this.settle()?;
        ensure!(
            this.intents[sync_mark..]
                .iter()
                .any(|(method, _)| method == "sync_icloud_now"),
            "icloud-sync-now click did not emit sync_icloud_now"
        );

        // 2. Syncing state disables Sync now button.
        this.sink.emit(
            "icloud_sync_changed",
            json!({
                "enabled": true,
                "available": true,
                "status": "syncing",
                "device_count": 2,
                "last_synced_at": now_ts,
                "pending_downloads": 0,
                "last_error": null
            }),
        );
        this.pump()?;
        this.scroll_to("icloud-sync-now")?;
        ensure!(
            this.find("icloud-sync-now")?.disabled() == Some(true),
            "icloud-sync-now must be disabled while syncing"
        );

        // 3. Narrow 640x480 checks across downloading, permission_denied, error, and unavailable.
        this.resize(640., 480.)?;
        this.sink.emit(
            "icloud_sync_changed",
            json!({
                "enabled": true,
                "available": true,
                "status": "downloading",
                "device_count": 2,
                "last_synced_at": now_ts,
                "pending_downloads": 1,
                "last_error": null
            }),
        );
        this.pump()?;
        this.scroll_to("icloud-sync-status")?;
        ensure!(this.find("icloud-sync-status")?.visible());
        this.shot("minimum-icloud-sync-downloading-zh-light")?;

        this.sink.emit(
            "icloud_sync_changed",
            json!({
                "enabled": true,
                "available": false,
                "status": "permission_denied",
                "device_count": 0,
                "last_synced_at": null,
                "pending_downloads": 0,
                "last_error": null
            }),
        );
        this.pump()?;
        this.scroll_to("icloud-open-files-settings")?;
        ensure!(this.find("icloud-open-files-settings")?.visible());
        this.shot("minimum-icloud-sync-permission-denied-zh-light")?;

        let files_mark = this.intents.len();
        this.click("icloud-open-files-settings")?;
        this.settle()?;
        ensure!(
            this.intents[files_mark..]
                .iter()
                .any(|(method, _)| method == "open_files_and_folders_settings"),
            "icloud-open-files-settings click did not emit open_files_and_folders_settings"
        );

        this.sink.emit(
            "icloud_sync_changed",
            json!({
                "enabled": true,
                "available": true,
                "status": "error",
                "device_count": 1,
                "last_synced_at": now_ts,
                "pending_downloads": 0,
                "last_error": "无法读取 iCloud 云盘同步目录"
            }),
        );
        this.pump()?;
        this.scroll_to("icloud-sync-status")?;
        ensure!(this.find("icloud-sync-status")?.visible());
        this.shot("minimum-icloud-sync-error-zh-light")?;

        // Toggle off and verify unavailable state still surfaces cleanly with Sync now disabled.
        this.ensure_toggle("icloud_sync.enabled", false)?;
        ensure!(
            saved_value(this, "icloud_sync.enabled")? == false,
            "icloud_sync.enabled toggle off did not persist to disk"
        );
        this.sink.emit(
            "icloud_sync_changed",
            json!({
                "enabled": false,
                "available": false,
                "status": "unavailable",
                "device_count": 0,
                "last_synced_at": null,
                "pending_downloads": 0,
                "last_error": null
            }),
        );
        this.pump()?;
        this.scroll_to("icloud-sync-status")?;
        ensure!(this.find("icloud-sync-status")?.visible());
        ensure!(this.find("icloud-sync-now")?.disabled() == Some(true));
        this.shot("minimum-icloud-sync-unavailable-zh-light")?;

        // Restore neutral defaults for subsequent test cases.
        this.sink.emit(
            "icloud_sync_changed",
            json!({
                "enabled": false,
                "available": true,
                "status": "disabled",
                "device_count": 0,
                "last_synced_at": null,
                "pending_downloads": 0,
                "last_error": null
            }),
        );
        this.pump()?;
        this.resize(890., 687.)?;
        this.set("ui.language", json!("en"))?;
        this.set("ui.color_scheme", json!("light"))?;
        Ok(())
    }

    pub fn run() -> Result<()> {
        let mut this = Harness::start()?;
        let case = std::env::var("VOCAL_MORE_UI_CASE").unwrap_or_else(|_| "all".into());
        ensure!(
            [
                "all",
                "matrix",
                "key",
                "controls",
                "scenes",
                "dictionary",
                "smart-context",
                "icloud-sync",
                "drafts",
                "mic-timer",
                "calibration",
                "onboarding",
                "admission",
                "configuration-coverage"
            ]
            .contains(&case.as_str()),
            "unknown UI acceptance case"
        );
        if case == "all" || case == "matrix" {
            matrix(&mut this)?;
            settings_navigation(&mut this)?;
            println!("Metal matrix: 6 tabs + onboarding, light/dark, en/zh, minimum window passed");
        }
        if case == "all" || case == "key" {
            key_and_rejection(&mut this)?;
            println!(
                "Native key focus/edit/save/show/hide/clear + real backend rejection/readback passed"
            );
        }
        if case == "all" || case == "controls" {
            controls_and_history(&mut this)?;
            println!(
                "Native dropdown, slider drag, text/textarea focus, dictionary add/remove, history filter/delete/undo passed"
            );
        }
        if case == "all" || case == "scenes" {
            scenes(&mut this)?;
            println!("Native scene create, select, edit and delete persisted");
        }
        if case == "all" || case == "dictionary" {
            dictionary_workbench(&mut this)?;
            println!(
                "Native dictionary workbench: batch, inline edit, search quick-add, undo restore, suggestions, privacy draft merge, reload passed"
            );
        }
        if case == "all" || case == "smart-context" {
            smart_context_and_memory_panel(&mut this)?;
            println!(
                "Native Smart Context card, memory panel, model-paused banner, and unified privacy link passed"
            );
        }
        if case == "all" || case == "icloud-sync" {
            icloud_sync_card(&mut this)?;
            println!(
                "Native iCloud Sync card: toggle persistence, synced/syncing/downloading/permission_denied/error/unavailable states at 640x480 passed"
            );
        }
        if case == "all" || case == "drafts" {
            snapshot_resync_preserves_dirty_prompt_draft_and_masked_api_key(&mut this)?;
            println!(
                "Native custom prompt and masked API key drafts survived resync and config changes"
            );
        }
        if case == "all" || case == "calibration" {
            calibration(&mut this)?;
            println!(
                "Native calibration quiet/whisper/apply/cancel with actual PCM preview backend passed"
            );
        }
        if case == "all" || case == "mic-timer" {
            ordinary_mic_test_timer_from_take_a_cannot_stop_take_b(&mut this)?;
            println!("Native ordinary mic test survived the previous take's timer");
        }
        if case == "all" || case == "onboarding" {
            onboarding(&mut this)?;
            println!("Native onboarding Finish admission/Skip persistence passed");
        }
        if case == "all" || case == "admission" {
            admission_rejection(&mut this)?;
            println!(
                "Native full-queue admission rejection restores controls and leaves no pending operation passed"
            );
        }
        if case == "all" || case == "configuration-coverage" {
            configuration_coverage(&mut this)?;
            println!(
                "Configuration coverage: every independent field and composite entry used native controls + real backend disk readback at 640x480"
            );
        }
        this.close()?;
        if !this.configuration_coverage.is_null() {
            this.configuration_coverage["driver_finished"] = json!(this.driver.finished());
            let failures = this.driver.shutdown_failures();
            this.configuration_coverage["shutdown_failures"] = json!({"failed_durable_requests":failures.failed_durable_requests,"cleanup_failed":failures.cleanup_failed});
            ensure!(
                failures.failed_durable_requests == 0 && !failures.cleanup_failed,
                "configuration acceptance shutdown reported a failure"
            );
            fs::write(
                this.output.join("configuration-coverage.json"),
                serde_json::to_vec_pretty(&this.configuration_coverage)?,
            )?;
        }
        let report = json!({"case":case,"renderer":"real GPUI Kit Metal","ui":"production Settings + native GPUI controls","backend":"real BackendDriver + Application","native_microphone":false,"provider_requests":false,"real_credentials":false,"driver_finished":this.driver.finished(),"screenshots":this.shots,"accepted_ui_intents":this.intents.len(),"configuration_coverage":this.configuration_coverage});
        let report_data = serde_json::to_vec_pretty(&report)?;
        fs::write(
            this.output.join(format!("report-{case}.json")),
            &report_data,
        )?;
        if case == "all" {
            fs::write(this.output.join("report.json"), report_data)?;
        }
        println!(
            "Settings rendering acceptance passed: {} screenshots",
            this.shots.len()
        );
        Ok(())
    }
}
