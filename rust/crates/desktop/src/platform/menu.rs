// SPDX-License-Identifier: GPL-3.0-only
use super::{class, ns};
use crate::bridge::CommandSink;
use objc2::{
    DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send, rc::Retained,
    runtime::AnyObject, sel,
};
use objc2_foundation::{NSObject, NSObjectProtocol, NSString};
use serde_json::{Value, json};
use std::cell::Cell;
use vocal_more_backend::audio_profile::{AUDIO_PRESETS, active_audio_preset};

struct TargetIvars {
    commands: CommandSink,
    audio_busy: Cell<bool>,
}
define_class!(
    #[unsafe(super=NSObject)] #[name="VMRustMenuTarget"] #[thread_kind=MainThreadOnly] #[ivars=TargetIvars]
    struct Target;
    unsafe impl NSObjectProtocol for Target {}
    impl Target {
        #[unsafe(method(invoke:))]
        fn invoke(&self,sender:&AnyObject) {
            // Menu tracking can retain old items while live config replaces
            // the displayed menu. Keep each action on its own native item;
            // reusing global numeric tags could invoke a different new action.
            let encoded:Option<Retained<NSString>>=unsafe {msg_send![sender,representedObject]};
            if let Some(encoded)=encoded.and_then(|v|serde_json::from_str::<Value>(&v.to_string()).ok()) && let Some(method)=encoded["method"].as_str() {
                if method == "platform_apply_audio_preset" && self.ivars().audio_busy.get() {
                    return;
                }
                self.ivars().commands.request_menu(method, encoded["params"].clone());
            }
        }
        #[unsafe(method(userNotificationCenter:shouldPresentNotification:))]
        fn should_present(&self,_center:&AnyObject,_notification:&AnyObject)->bool {true}
    }
);
impl Target {
    fn new(mtm: MainThreadMarker, commands: CommandSink) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(TargetIvars {
            commands,
            audio_busy: Cell::new(false),
        });
        unsafe { msg_send![super(this), init] }
    }
}
pub struct Menu {
    status: Option<Retained<AnyObject>>,
    target: Retained<Target>,
    state_item: Option<Retained<AnyObject>>,
    copy_item: Option<Retained<AnyObject>>,
    button: Option<Retained<AnyObject>>,
    idle_icon: Option<Retained<AnyObject>>,
    recording_icon: Option<Retained<AnyObject>>,
    current_is_recording: Option<bool>,
    audio_controls: Vec<Retained<AnyObject>>,
    audio_busy: Option<bool>,
    structure: Vec<Value>,
    selected_audio_preset: Option<&'static str>,
    last_status_title: String,
    language: String,
    /// Name of the first active trigger key, shown in the idle status line;
    /// `None` when no key starts a recording (all off, or `--no-hotkeys`).
    trigger: Option<String>,
    hotkeys_enabled: bool,
    /// Whether there is a last result for "Copy Last Result" to copy.
    has_result: bool,
    /// True when API key or any macOS environment check needs user action.
    has_issue: bool,
    /// Current always-on capture state ("disabled", "listening", "marking", "paused", etc.).
    always_on_state: String,
}
pub(super) fn menu_structure_fields(snapshot: &Value) -> [&Value; 17] {
    let config = &snapshot["config"];
    [
        &config["ui"]["language"],
        &config["ui"]["advanced_settings"],
        &config["hotkey"]["active_hotkeys"],
        &config["hotkey"]["custom_keys"],
        &config["default_mode"],
        &config["always_on"]["enabled"],
        &snapshot["always_on"]["paused"],
        &config["asr"]["scenes"],
        &config["audio"]["input_device"],
        &config["enable_polish"],
        &config["llm"]["level"],
        &config["cursor_context_enabled"],
        &config["screen_context_enabled"],
        &config["smart_context"]["prediction_enabled"],
        &snapshot["devices"],
        &snapshot["version"],
        &snapshot["dictionary_path"],
    ]
}

fn menu(title: &str) -> Retained<AnyObject> {
    unsafe {
        let allocated: objc2::rc::Allocated<AnyObject> = msg_send![class(c"NSMenu"), alloc];
        let result: Retained<AnyObject> = msg_send![allocated,initWithTitle:&*ns(title)];
        let _: () = msg_send![&*result,setAutoenablesItems:false];
        result
    }
}
fn status_icon(name: &str, symbol: &str) -> Option<Retained<AnyObject>> {
    use std::path::PathBuf;
    let mut paths = Vec::new();
    unsafe {
        let main: Retained<AnyObject> = msg_send![class(c"NSBundle"), mainBundle];
        let root: Option<Retained<NSString>> = msg_send![&*main, resourcePath];
        if let Some(root) = root {
            let root = PathBuf::from(root.to_string());
            paths.extend([root.join("resources/icons"), root.join("icons")]);
        }
        if let Some(root) = std::env::var_os("VOCAL_MORE_RESOURCE_ROOT") {
            paths.push(PathBuf::from(root).join("resources/icons"));
        }
        paths.push(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../../resources/icons"));
        let image: Option<Retained<AnyObject>> = paths.into_iter()
            .map(|path| path.join(format!("{name}.png")))
            .find(|path| path.is_file())
            .and_then(|path| {
                let allocated: objc2::rc::Allocated<AnyObject> = msg_send![class(c"NSImage"), alloc];
                msg_send![allocated, initWithContentsOfFile: &*ns(path.to_str()?)]
            })
            .or_else(|| msg_send![class(c"NSImage"), imageWithSystemSymbolName: &*ns(symbol), accessibilityDescription: &*ns("Vocal More")]);
        if let Some(image) = &image {
            let _: () = msg_send![&**image, setTemplate: true];
        }
        image
    }
}
impl Menu {
    pub fn set_visible(&mut self, visible: bool) {
        if let Some(status) = &self.status {
            // Keep the same status item, menu, and target for the next show.
            unsafe {
                let _: () = msg_send![&**status, setVisible: visible];
            }
        }
    }

    pub fn new(mtm: MainThreadMarker, commands: CommandSink, hotkeys_enabled: bool) -> Self {
        let bar: Retained<AnyObject> = unsafe { msg_send![class(c"NSStatusBar"), systemStatusBar] };
        let status: Retained<AnyObject> = unsafe { msg_send![&*bar,statusItemWithLength:-1.0_f64] };
        let button: Option<Retained<AnyObject>> = unsafe { msg_send![&*status, button] };
        let target = Target::new(mtm, commands);
        if let Some(center) = objc2::runtime::AnyClass::get(c"NSUserNotificationCenter") {
            unsafe {
                let center: Option<Retained<AnyObject>> =
                    msg_send![center, defaultUserNotificationCenter];
                if let Some(center) = center {
                    let _: () = msg_send![&*center,setDelegate:&*target];
                }
            }
        }
        Self {
            status: Some(status),
            target,
            state_item: None,
            copy_item: None,
            button,
            idle_icon: status_icon("icon_idle", "waveform"),
            recording_icon: status_icon("icon_recording", "mic.fill"),
            current_is_recording: None,
            audio_controls: Vec::new(),
            audio_busy: None,
            structure: Vec::new(),
            selected_audio_preset: None,
            last_status_title: String::new(),
            language: "zh".into(),
            trigger: Some("Fn".into()),
            hotkeys_enabled,
            has_result: false,
            has_issue: false,
            always_on_state: "disabled".into(),
        }
    }
    fn item(
        &self,
        title: &str,
        method: Option<&str>,
        params: Value,
        checked: bool,
    ) -> Retained<AnyObject> {
        unsafe {
            let allocated: objc2::rc::Allocated<AnyObject> = msg_send![class(c"NSMenuItem"), alloc];
            let action = method.map(|_| sel!(invoke:));
            let item: Retained<AnyObject> =
                msg_send![allocated,initWithTitle:&*ns(title),action:action,keyEquivalent:&*ns("")];
            if let Some(method) = method {
                let action = json!({"method":method,"params":params}).to_string();
                let _: () = msg_send![&*item,setRepresentedObject:&*ns(&action)];
                let _: () = msg_send![&*item,setTarget:&*self.target];
            }
            let _: () = msg_send![&*item,setEnabled:method.is_some()];
            let _: () = msg_send![&*item,setState:if checked {1isize}else{0}];
            item
        }
    }
    fn add(
        &self,
        menu: &AnyObject,
        title: &str,
        method: Option<&str>,
        params: Value,
        checked: bool,
    ) -> Retained<AnyObject> {
        let item = self.item(title, method, params, checked);
        unsafe {
            let _: () = msg_send![menu,addItem:&*item];
        }
        item
    }
    fn shortcut(item: &AnyObject, key: &str) {
        unsafe {
            let _: () = msg_send![item,setKeyEquivalent:&*ns(key)];
        }
    }
    /// Small gray group title (macOS 14+ `sectionHeaderWithTitle:`).
    fn header(menu: &AnyObject, title: &str) {
        unsafe {
            let item: Retained<AnyObject> =
                msg_send![class(c"NSMenuItem"),sectionHeaderWithTitle:&*ns(title)];
            let _: () = msg_send![menu,addItem:&*item];
        }
    }
    fn sub(&self, menu: &AnyObject, title: &str) -> Retained<AnyObject> {
        let item = self.add(menu, title, None, Value::Null, false);
        let submenu = super::menu::menu(title);
        unsafe {
            let _: () = msg_send![&*item,setEnabled:true];
            let _: () = msg_send![&*item,setSubmenu:&*submenu];
        }
        submenu
    }
    fn separator(menu: &AnyObject) {
        unsafe {
            let item: Retained<AnyObject> = msg_send![class(c"NSMenuItem"), separatorItem];
            let _: () = msg_send![menu,addItem:&*item];
        }
    }
    pub fn update(&mut self, snapshot: &Value) {
        let structure = menu_structure_fields(snapshot);
        let config = &snapshot["config"];
        let preset = active_audio_preset(config);
        if self.structure.iter().eq(structure) {
            if self.selected_audio_preset != preset {
                self.selected_audio_preset = preset;
                for (id, item) in AUDIO_PRESETS
                    .iter()
                    .map(|spec| spec.id)
                    .zip(&self.audio_controls)
                {
                    Self::check_item(item, preset == Some(id));
                }
            }
            self.update_status(snapshot);
            return;
        }
        self.structure = structure.map(Value::clone).into();
        self.selected_audio_preset = preset;
        self.language = snapshot
            .pointer("/config/ui/language")
            .and_then(Value::as_str)
            .unwrap_or("zh")
            .into();
        let fn_active = config["hotkey"]["active_hotkeys"]
            .as_array()
            .is_none_or(|keys| keys.iter().any(|key| key == "fn"));
        self.trigger = if !self.hotkeys_enabled {
            None
        } else if fn_active {
            Some("Fn".into())
        } else {
            config["hotkey"]["custom_keys"]
                .as_array()
                .and_then(|keys| keys.first())
                .and_then(|key| key["display_name"].as_str())
                .map(str::to_owned)
        };
        self.update_issue(snapshot);
        self.audio_controls.clear();
        self.audio_busy = None;
        let menu = menu("Vocal More");
        // Status first: what is happening and how to start, in one line.
        self.state_item = Some(self.add(
            &menu,
            &self.status_title(snapshot["state"].as_str().unwrap_or("idle")),
            None,
            Value::Null,
            false,
        ));
        let copy = self.add(
            &menu,
            self.t("复制最近结果", "Copy Last Result"),
            Some("platform_copy_last"),
            json!({}),
            false,
        );
        unsafe {
            let _: () = msg_send![&*copy,setEnabled:self.has_result];
        }
        self.copy_item = Some(copy);
        let open_home = self.add(
            &menu,
            self.t("打开 Vocal More…", "Open Vocal More…"),
            Some("platform_show_settings"),
            json!({"tab":"home"}),
            false,
        );
        Self::shortcut(&open_home, ",");
        self.add(
            &menu,
            self.t("录音历史…", "Recording History…"),
            Some("platform_show_settings"),
            json!({"tab":"history"}),
            false,
        );

        Self::separator(&menu);
        Self::header(&menu, self.t("录音", "Recording"));
        let voice_scenes = self.sub(&menu, self.t("声音场景", "Voice Scene"));
        for (id, zh, en) in [
            (
                "whisper",
                "办公室低声（推荐）",
                "Office Whisper (Recommended)",
            ),
            ("normal", "正常说话", "Normal Voice"),
            ("noisy", "嘈杂环境", "Noisy Room"),
            ("cardioid", "心形麦降噪", "Cardioid Mic"),
        ] {
            let item = self.add(
                &voice_scenes,
                self.t(zh, en),
                Some("platform_apply_audio_preset"),
                json!({"preset":id}),
                preset == Some(id),
            );
            self.audio_controls.push(item);
        }
        Self::separator(&voice_scenes);
        let calibration = self.add(
            &voice_scenes,
            self.t("8 秒低声校准…", "8s Whisper Calibration…"),
            Some("platform_show_settings"),
            json!({"tab":"audio","open_calibration":true}),
            false,
        );
        self.audio_controls.push(calibration);
        let modes = self.sub(&menu, self.t("录音模式", "Recording Mode"));
        // Same wording as the settings window.
        for (id, zh, en) in [
            ("walkie_talkie", "按住说话", "Push to Talk"),
            ("realtime_long", "免提长录音", "Hands Free"),
        ] {
            self.add(
                &modes,
                self.t(zh, en),
                Some("set_mode"),
                json!({"mode":id}),
                config["default_mode"] == id,
            );
        }
        let always_on_enabled = config["always_on"]["enabled"].as_bool().unwrap_or(false);
        if always_on_enabled {
            let paused = snapshot["always_on"]["paused"].as_bool().unwrap_or(false);
            self.add(
                &menu,
                if paused {
                    self.t("恢复常开录音（实验室）", "Resume Always-On (Labs)")
                } else {
                    self.t("暂停常开录音（实验室）", "Pause Always-On (Labs)")
                },
                Some(if paused {
                    "always_on_resume"
                } else {
                    "always_on_pause"
                }),
                json!({}),
                false,
            );
            self.add(
                &menu,
                self.t("关闭常开录音", "Turn Off Always-On"),
                Some("set_config"),
                json!({"key":"always_on.enabled","value":false}),
                false,
            );
        }
        let scenes = self.sub(&menu, self.t("听写场景", "Dictation Scene"));
        let scene_config = &config["asr"]["scenes"];
        self.add(
            &scenes,
            self.t("无场景", "No Scene"),
            Some("select_dictation_scene"),
            json!({"id":null}),
            scene_config["active_id"].is_null(),
        );
        if let Some(entries) = scene_config["entries"].as_array() {
            for scene in entries {
                if let Some(name) = scene["name"].as_str() {
                    self.add(
                        &scenes,
                        name,
                        Some("select_dictation_scene"),
                        json!({"id":scene["id"]}),
                        scene_config["active_id"] == scene["id"],
                    );
                }
            }
        }
        Self::separator(&scenes);
        self.add(
            &scenes,
            self.t("管理场景…", "Manage Scenes…"),
            Some("platform_show_settings"),
            json!({"tab":"smart-context"}),
            false,
        );
        let devices = self.sub(&menu, self.t("麦克风", "Microphone"));
        self.add(
            &devices,
            self.t("系统默认", "System Default"),
            Some("set_device"),
            json!({"device":null}),
            config["audio"]["input_device"].is_null(),
        );
        if let Some(values) = snapshot["devices"].as_array() {
            if !values.is_empty() {
                Self::separator(&devices);
            }
            for device in values {
                if let Some(name) = device["name"].as_str() {
                    self.add(
                        &devices,
                        name,
                        Some("set_device"),
                        json!({"device":name}),
                        config["audio"]["input_device"] == name
                            || config["audio"]["input_device"] == device["uid"],
                    );
                }
            }
        }
        Self::separator(&devices);
        self.add(
            &devices,
            self.t("刷新设备列表", "Refresh Device List"),
            Some("refresh_devices"),
            json!({}),
            false,
        );

        Self::separator(&menu);
        Self::header(&menu, self.t("文字", "Text"));
        let polish = config["enable_polish"].as_bool().unwrap_or(false);
        self.add(
            &menu,
            self.t("润色", "Polish"),
            Some("set_config"),
            json!({"key":"enable_polish","value":!polish}),
            polish,
        );
        if polish {
            let levels = self.sub(&menu, self.t("润色程度", "Polish Level"));
            for (id, zh, en) in [
                ("minimal", "轻度", "Minimal"),
                ("balanced", "适中", "Balanced"),
                ("strong", "深度", "Strong"),
            ] {
                self.add(
                    &levels,
                    self.t(zh, en),
                    Some("set_config"),
                    json!({"key":"llm.level","value":id}),
                    config["llm"]["level"] == id,
                );
            }
        }
        let smart_ctx = self.sub(&menu, self.t("智能上下文", "Smart Context"));
        let cursor = config["cursor_context_enabled"].as_bool().unwrap_or(true);
        self.add(
            &smart_ctx,
            self.t("读光标上下文", "Read Cursor Context"),
            Some("set_config"),
            json!({"key":"cursor_context_enabled","value":!cursor}),
            cursor,
        );
        let prediction = config["smart_context"]["prediction_enabled"]
            .as_bool()
            .unwrap_or(true);
        self.add(
            &smart_ctx,
            self.t("语音输入预测", "Speech Input Prediction"),
            Some("set_config"),
            json!({"key":"smart_context.prediction_enabled","value":!prediction}),
            prediction,
        );
        let screen = config["screen_context_enabled"].as_bool().unwrap_or(false);
        self.add(
            &smart_ctx,
            self.t("看当前窗口", "Active Window Context"),
            Some("set_config"),
            json!({"key":"screen_context_enabled","value":!screen}),
            screen,
        );
        Self::separator(&smart_ctx);
        self.add(
            &smart_ctx,
            self.t("智能上下文设置…", "Smart Context Settings…"),
            Some("platform_show_settings"),
            json!({"tab":"smart-context"}),
            false,
        );

        Self::separator(&menu);
        self.add(
            &menu,
            self.t("设置…", "Settings…"),
            Some("platform_show_settings"),
            json!({"tab":"general"}),
            false,
        );
        self.add(
            &menu,
            self.t("检查更新…", "Check for Updates…"),
            Some("platform_check_updates"),
            json!({}),
            false,
        );
        let help = self.sub(&menu, self.t("帮助", "Help"));
        for (zh, en, method, params) in [
            (
                "环境检查…",
                "Environment Check…",
                "platform_show_settings",
                json!({"tab":"home"}),
            ),
            (
                "导出诊断包…",
                "Export Diagnostics…",
                "platform_export_diagnostics",
                json!({}),
            ),
        ] {
            self.add(&help, self.t(zh, en), Some(method), params, false);
        }
        Self::separator(&help);
        self.add(
            &help,
            &format!(
                "{} {}",
                self.t("版本", "Version"),
                snapshot["version"]
                    .as_str()
                    .unwrap_or(vocal_more_backend::PRODUCT_VERSION)
            ),
            None,
            Value::Null,
            false,
        );

        Self::separator(&menu);
        let item = self.add(
            &menu,
            self.t("退出 Vocal More", "Quit Vocal More"),
            Some("platform_quit"),
            json!({}),
            false,
        );
        Self::shortcut(&item, "q");
        if let Some(status) = &self.status {
            unsafe {
                let _: () = msg_send![&**status,setMenu:&*menu];
            }
        }
        self.update_status(snapshot);
    }
    fn check_item(item: &AnyObject, checked: bool) {
        let _: () = unsafe { msg_send![item, setState: isize::from(checked)] };
    }

    fn update_issue(&mut self, snapshot: &Value) {
        let screen_needed = snapshot["config"]["screen_context_enabled"] == true;
        self.has_issue = snapshot["api_key_set"] != true
            || snapshot["environment_checks"]
                .as_array()
                .is_some_and(|checks| {
                    checks.iter().any(|check| {
                        check["status"] != "ok"
                            && (screen_needed || check["key"] != "screen_recording")
                    })
                });
    }
    pub fn update_status(&mut self, snapshot: &Value) {
        self.update_issue(snapshot);
        self.always_on_state = snapshot["always_on"]["state"]
            .as_str()
            .unwrap_or("disabled")
            .to_owned();
        let state = snapshot["state"].as_str().unwrap_or("idle");
        let busy = state != "idle"
            || matches!(
                snapshot["audio_input_status"]["phase"].as_str(),
                Some("starting" | "active" | "stopping")
            );
        self.target.ivars().audio_busy.set(busy);
        if self.audio_busy != Some(busy) {
            self.audio_busy = Some(busy);
            for item in &self.audio_controls {
                unsafe {
                    let _: () = msg_send![&**item, setEnabled: !busy];
                }
            }
        }
        self.set_status(state);
    }
    fn t<'a>(&self, zh: &'a str, en: &'a str) -> &'a str {
        if self.language == "en" { en } else { zh }
    }
    fn status_title(&self, state: &str) -> String {
        if state == "idle" {
            if self.has_issue {
                return self
                    .t(
                        "需要完成配置 · 点击打开设置",
                        "Setup needed · Open Vocal More",
                    )
                    .to_owned();
            }
            match self.always_on_state.as_str() {
                "listening" | "starting" => {
                    return match (&self.trigger, self.language == "en") {
                        (Some(key), true) => {
                            format!("Always-On Listening · Tap or hold {key} to mark")
                        }
                        (Some(key), false) => {
                            format!("常开录音中 · 轻按或按住 {key} 标记转写")
                        }
                        (None, true) => "Always-On Listening".into(),
                        (None, false) => "常开录音中".into(),
                    };
                }
                "paused" => {
                    return self
                        .t("常开录音已暂停 · 随时可恢复", "Always-On Paused")
                        .to_owned();
                }
                "suspended" => {
                    return self
                        .t("常开录音已随锁屏暂停", "Always-On Suspended (Locked)")
                        .to_owned();
                }
                "recovering" => {
                    return self
                        .t("常开麦克风重连中…", "Always-On Reconnecting Mic…")
                        .to_owned();
                }
                "error" => {
                    return self
                        .t("常开录音异常 · 打开设置查看", "Always-On Error · Open Settings")
                        .to_owned();
                }
                _ => {}
            }
            return match (&self.trigger, self.language == "en") {
                (Some(key), true) => format!("Ready · Tap or hold {key} to talk"),
                (Some(key), false) => format!("就绪 · 轻按免提或按住 {key} 说话"),
                (None, true) => "Ready · Shortcuts are off".into(),
                (None, false) => "就绪 · 快捷键已关闭".into(),
            };
        }
        let (zh, en) = match state {
            "starting" => ("启动中…", "Starting…"),
            "recording" => ("录音中…", "Recording…"),
            "stopping" => ("停止中…", "Stopping…"),
            "processing" => ("处理中…", "Processing…"),
            "cancelling" => ("取消中…", "Cancelling…"),
            "failed" => ("出错了", "Something went wrong"),
            _ => ("未知", "Unknown"),
        };
        self.t(zh, en).to_owned()
    }
    pub fn set_has_result(&mut self, has_result: bool) {
        self.has_result = has_result;
        if let Some(item) = &self.copy_item {
            unsafe {
                let _: () = msg_send![&**item,setEnabled:has_result];
            }
        }
    }
    pub fn set_status(&mut self, state: &str) {
        let title = self.status_title(state);
        if title != self.last_status_title {
            self.last_status_title = title;
            let title = ns(&self.last_status_title);
            unsafe {
                if let Some(item) = &self.state_item {
                    let _: () = msg_send![&**item, setTitle: &*title];
                }
                if let Some(button) = &self.button {
                    let _: () = msg_send![&**button, setToolTip: &*title];
                }
            }
        }
        if let Some(button) = &self.button {
            unsafe {
                let recording = matches!(state, "starting" | "recording")
                    || matches!(
                        self.always_on_state.as_str(),
                        "listening" | "marking" | "starting"
                    );
                if self.current_is_recording != Some(recording) {
                    self.current_is_recording = Some(recording);
                    let image = if recording {
                        &self.recording_icon
                    } else {
                        &self.idle_icon
                    };
                    let _: () = msg_send![&**button, setImage: image.as_deref()];
                }
            }
        }
    }
    pub fn notify(&self, message: &str) {
        let Some(class) = objc2::runtime::AnyClass::get(c"NSUserNotification") else {
            return;
        };
        unsafe {
            let allocated: objc2::rc::Allocated<AnyObject> = msg_send![class, alloc];
            let notification: Retained<AnyObject> = msg_send![allocated, init];
            let _: () = msg_send![&*notification,setTitle:&*ns("Vocal More")];
            let _: () = msg_send![&*notification,setInformativeText:&*ns(message)];
            let center: Option<Retained<AnyObject>> = msg_send![
                super::class(c"NSUserNotificationCenter"),
                defaultUserNotificationCenter
            ];
            if let Some(center) = center {
                let _: () = msg_send![&*center,deliverNotification:&*notification];
            }
        }
    }
    pub fn close(&mut self) {
        if let Some(status) = self.status.take() {
            unsafe {
                let bar: Retained<AnyObject> = msg_send![class(c"NSStatusBar"), systemStatusBar];
                let _: () = msg_send![&*bar,removeStatusItem:&*status];
            }
        }
        self.button = None;
        self.state_item = None;
        self.copy_item = None;
        if let Some(class) = objc2::runtime::AnyClass::get(c"NSUserNotificationCenter") {
            unsafe {
                let center: Option<Retained<AnyObject>> =
                    msg_send![class, defaultUserNotificationCenter];
                if let Some(center) = center {
                    let _: () = msg_send![&*center,setDelegate:std::ptr::null::<AnyObject>()];
                }
            }
        }
    }
}
impl Drop for Menu {
    fn drop(&mut self) {
        self.close();
    }
}
