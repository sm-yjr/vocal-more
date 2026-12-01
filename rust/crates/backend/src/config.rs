// SPDX-License-Identifier: GPL-3.0-only
use crate::{
    catalog::{CONTRACT, asr_model, llm_model},
    persistence,
    scenes::Scenes,
};
use anyhow::{Result, bail, ensure};
use serde_json::{Value, json};
use std::{
    path::{Path, PathBuf},
    sync::{Arc, LazyLock, Mutex},
};

#[derive(Clone)]
pub struct Config(pub Value);

impl Default for Config {
    fn default() -> Self {
        Self(CONTRACT["defaults"].clone())
    }
}

pub fn py_string(v: &Value) -> String {
    match v {
        Value::Null => "None".into(),
        Value::Bool(true) => "True".into(),
        Value::Bool(false) => "False".into(),
        Value::String(s) => s.clone(),
        _ => v.to_string(),
    }
}

fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64() != Some(0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

pub fn boolean(v: &Value, default: bool) -> bool {
    match v {
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64() != Some(0.0),
        Value::String(s) => match s.trim().to_lowercase().as_str() {
            "1" | "true" | "yes" | "y" | "on" => true,
            "0" | "false" | "no" | "n" | "off" | "" => false,
            _ => default,
        },
        _ => default,
    }
}

fn number(v: &Value, default: f64) -> f64 {
    let number = match v {
        Value::Bool(b) => Some(u8::from(*b) as f64),
        Value::String(s) => s.trim().parse().ok(),
        _ => v.as_f64(),
    };
    number.filter(|n| n.is_finite()).unwrap_or(default)
}

fn choice(v: &Value, choices: &[&str], default: &str) -> Value {
    json!(
        v.as_str()
            .filter(|s| choices.contains(s))
            .unwrap_or(default)
    )
}

fn custom_key(v: &Value) -> Option<Value> {
    let code = v["key_code"].as_f64()?;
    CONTRACT["hotkey_keys"]
        .as_array()?
        .iter()
        .find(|key| {
            key["key_code"].as_f64() == Some(code)
                && number(&v["is_modifier"], -1.0) == number(&key["is_modifier"], -2.0)
                && number(&v["flag_mask"], -1.0) == number(&key["flag_mask"], -2.0)
                && (v["is_modifier"].is_boolean() || v["is_modifier"].is_number())
                && (v["flag_mask"].is_boolean() || v["flag_mask"].is_number())
        })
        .cloned()
}

impl Config {
    pub fn get(&self, key: &str) -> &Value {
        let mut value = &self.0;
        for part in key.split('.') {
            value = &value[part];
        }
        value
    }

    pub fn scenes(&self) -> Scenes {
        self.shared_scenes().as_ref().clone()
    }

    pub(crate) fn shared_scenes(&self) -> Arc<Scenes> {
        type SceneCache = Mutex<Option<(Value, Arc<Scenes>)>>;
        static CACHE: LazyLock<SceneCache> = LazyLock::new(Mutex::default);
        let value = self.get("asr.scenes");
        let mut cache = CACHE.lock().unwrap();
        if let Some((source, scenes)) = &*cache
            && source == value
        {
            return scenes.clone();
        }
        let scenes = Arc::new(serde_json::from_value(value.clone()).unwrap_or_default());
        *cache = Some((value.clone(), Arc::clone(&scenes)));
        scenes
    }

    pub fn public(&self) -> Value {
        let mut value = self.0.clone();
        value["api_key"] = json!("");
        value
    }

    pub fn from_persisted(value: &Value) -> Self {
        let mut config = Self::default();
        if !value.is_object() {
            return config;
        }
        let _ = config.apply_form_inner(value, true);
        if value.as_object().is_some_and(|m| !m.is_empty()) {
            for field in ["onboarding_completed", "advanced_settings"] {
                if value["ui"].get(field).is_none() {
                    config.0["ui"][field] = json!(true);
                }
            }
            if value["audio"].get("gain_mode").is_none() {
                config.0["audio"]["gain_mode"] = json!("manual");
            }
        }
        if value["audio"].get("capture_channels").is_none()
            && value["audio"].get("channels").is_some()
        {
            let _ = config.apply_update("audio.capture_channels", &value["audio"]["channels"]);
        }
        config
    }

    /// Validate the whole form before publishing any changes.
    pub fn apply_form(&mut self, value: &Value) -> Result<()> {
        let mut next = self.clone();
        next.apply_form_inner(value, false)?;
        *self = next;
        Ok(())
    }

    fn apply_form_inner(&mut self, value: &Value, ignore_unknown: bool) -> Result<()> {
        ensure!(value.is_object(), "Form state must be a dict");
        for key in [
            "api_key",
            "default_mode",
            "update_channel",
            "auto_paste",
            "streaming_paste",
            "native_fast_paste",
            "restore_clipboard",
            "screen_context_enabled",
            "cursor_context_enabled",
            "enable_polish",
        ] {
            if let Some(v) = value.get(key) {
                self.apply_update(key, v)?;
            }
        }
        for section in [
            "audio",
            "asr",
            "llm",
            "hotkey",
            "ui",
            "dictionary_learning",
            "network",
        ] {
            let Some(fields) = value[section].as_object() else {
                continue;
            };
            let priority: &[&str] = match section {
                "asr" => &["backend", "model"],
                "hotkey" => &["custom_key", "custom_keys"],
                _ => &[],
            };
            for field in priority.iter().copied().chain(
                fields
                    .keys()
                    .map(String::as_str)
                    .filter(|key| !priority.contains(key)),
            ) {
                if let Some(v) = fields.get(field) {
                    let result = self.apply_update(&format!("{section}.{field}"), v);
                    if !ignore_unknown {
                        result?;
                    }
                }
            }
        }
        Ok(())
    }

    pub fn apply_update(&mut self, key: &str, value: &Value) -> Result<()> {
        let current = self.get(key).clone();
        let v = match key {
            "api_key" => json!(if truthy(value) {
                py_string(value)
            } else {
                String::new()
            }),
            "enable_polish"
            | "auto_paste"
            | "streaming_paste"
            | "native_fast_paste"
            | "restore_clipboard"
            | "screen_context_enabled"
            | "cursor_context_enabled"
            | "audio.highpass_filter"
            | "audio.soft_limiter"
            | "asr.use_dictionary_corpus"
            | "llm.enable_thinking"
            | "llm.structured"
            | "ui.onboarding_completed"
            | "ui.onboarding_skipped"
            | "ui.advanced_settings"
            | "ui.reduce_motion"
            | "dictionary_learning.enabled" => {
                json!(boolean(value, current.as_bool().unwrap_or(false)))
            }
            "default_mode" => choice(value, &["walkie_talkie", "realtime_long"], "realtime_long"),
            // The retired "nightly" (alpha) choice is dropped, so old alpha
            // installs fall back to their bundle channel: stable.
            "update_channel" => value
                .as_str()
                .filter(|channel| ["stable", "beta"].contains(channel))
                .map_or(Value::Null, |channel| json!(channel)),
            "audio.sample_rate" => json!(16000),
            "audio.channels" => json!(1),
            "audio.capture_channels"
            | "audio.blocksize"
            | "audio.highpass_freq"
            | "audio.tail_padding_ms"
            | "llm.max_tokens" => {
                let (min, max) = match key {
                    "audio.capture_channels" => (1.0, 3.0),
                    "audio.blocksize" => (128.0, 8192.0),
                    "audio.highpass_freq" => (50.0, 500.0),
                    "audio.tail_padding_ms" => (0.0, 500.0),
                    _ => (1.0, 65536.0),
                };
                if key == "audio.blocksize" && ["640", "1600"].contains(&py_string(value).trim()) {
                    json!(1280)
                } else {
                    json!(
                        number(value, current.as_f64().unwrap())
                            .trunc()
                            .clamp(min, max) as i64
                    )
                }
            }
            "audio.gain"
            | "audio.waveform_ceiling_dbfs"
            | "llm.temperature"
            | "hotkey.double_tap_threshold" => {
                let (min, max) = match key {
                    "audio.gain" => (10_f64.powf(-6.0 / 20.0), 50.0),
                    "audio.waveform_ceiling_dbfs" => (-30.0, 0.0),
                    "llm.temperature" => (0.0, 1.0),
                    _ => (0.15, 0.5),
                };
                json!(number(value, current.as_f64().unwrap()).clamp(min, max))
            }
            "audio.input_device" => {
                let s = if truthy(value) {
                    py_string(value).trim().to_string()
                } else {
                    String::new()
                };
                if s.is_empty() { Value::Null } else { json!(s) }
            }
            "audio.capture_backend" => {
                choice(value, &["low_latency", "voice_processing"], "low_latency")
            }
            "audio.gain_mode" => choice(value, &["automatic", "manual"], "manual"),
            "asr.backend" => {
                let backend = choice(
                    value,
                    &["realtime_ws", "short_file", "omni_offline"],
                    "realtime_ws",
                );
                let model = self.get("asr.model").as_str().unwrap_or("");
                if asr_model(model).is_none_or(|m| m["transport"] != backend) {
                    self.0["asr"]["model"] = json!(match backend.as_str().unwrap() {
                        "short_file" => "qwen-audio-3.1-asr-flash",
                        "omni_offline" => "qwen3.8-omni-flash",
                        _ => "qwen-audio-3.1-asr-flash-message",
                    });
                }
                backend
            }
            "asr.model" => {
                let id = value
                    .as_str()
                    .filter(|id| asr_model(id).is_some())
                    .unwrap_or("qwen-audio-3.1-asr-flash-message");
                self.0["asr"]["backend"] = asr_model(id).unwrap()["transport"].clone();
                json!(id)
            }
            "asr.language" => choice(
                &json!(value.as_str().unwrap_or("").trim().to_lowercase()),
                &["zh", "en", "auto"],
                "auto",
            ),
            "asr.scenes" => {
                let mut scenes: Scenes = serde_json::from_value(value.clone())?;
                for scene in &mut scenes.entries {
                    scene.name = scene.name.trim().into();
                    scene.description = scene.description.trim().into();
                }
                scenes.validate()?;
                serde_json::to_value(scenes)?
            }
            "asr.batch_mode" => json!("manual"),
            "asr.realtime_url" => json!(normalize_realtime_url(value)?),
            "network.proxy_url" => json!(normalize_proxy_url(value)?),
            "asr.extra_corpus_terms" => json!(
                value
                    .as_array()
                    .map(|a| a
                        .iter()
                        .map(py_string)
                        .filter(|s| !s.trim().is_empty())
                        .collect::<Vec<_>>())
                    .unwrap_or_default()
            ),
            "llm.model" => json!(
                value
                    .as_str()
                    .map(|s| if s == "qwen-plus" { "qwen3.5-plus" } else { s })
                    .filter(|s| llm_model(s).is_some())
                    .unwrap_or("qwen3.8-flash")
            ),
            "llm.polish_mode" => choice(value, &["dictation", "prompt"], "dictation"),
            "llm.level" => {
                if value == "structured" {
                    json!("balanced")
                } else {
                    choice(value, &["minimal", "balanced", "strong"], "minimal")
                }
            }
            "llm.tone" => choice(value, &["neutral", "gentle", "direct"], "neutral"),
            "llm.persona" => choice(
                value,
                &["default", "technical", "bilingual", "professional", "chat"],
                "default",
            ),
            "llm.output_language" => choice(value, &["auto", "zh", "en"], "auto"),
            "llm.prompt_overrides" => {
                let mut result = json!({});
                for category in ["output_type", "level", "structured", "tone", "persona"] {
                    let Some(prompt) = value[category]["prompt"].as_str() else {
                        continue;
                    };
                    let prompt: String = prompt.chars().take(20_000).collect();
                    let enabled = boolean(&value[category]["enabled"], false);
                    if !prompt.is_empty() || enabled {
                        result[category] = json!({"enabled":enabled,"prompt":prompt});
                    }
                }
                result
            }
            "hotkey.primary_key" | "hotkey.fallback_key" => json!("fn"),
            "hotkey.active_hotkeys" => {
                let legacy = [
                    "right_cmd",
                    "double_cmd",
                    "f13",
                    "f14",
                    "f15",
                    "f16",
                    "f17",
                    "f18",
                    "f19",
                    "f20",
                    "printscreen",
                    "print_screen",
                ];
                let enabled = value.as_array().is_some_and(|a| {
                    a.iter()
                        .any(|v| v == "fn" || v.as_str().is_some_and(|s| legacy.contains(&s)))
                });
                if enabled { json!(["fn"]) } else { json!([]) }
            }
            "hotkey.custom_key" => {
                let parsed = custom_key(value).unwrap_or(Value::Null);
                self.0["hotkey"]["custom_keys"] = if parsed.is_null() {
                    json!([])
                } else {
                    json!([parsed.clone()])
                };
                parsed
            }
            "hotkey.custom_keys" => {
                let mut result = Vec::new();
                if let Some(keys) = value.as_array() {
                    for key in keys {
                        if let Some(key) = custom_key(key) {
                            if !result.contains(&key) {
                                result.push(key);
                            }
                            if result.len() >= 8 {
                                break;
                            }
                        }
                    }
                }
                self.0["hotkey"]["custom_key"] = result.first().cloned().unwrap_or(Value::Null);
                json!(result)
            }
            "ui.language" => choice(
                &json!(value.as_str().unwrap_or("").trim().to_lowercase()),
                &["zh", "en"],
                "en",
            ),
            "ui.capsule_position" => choice(value, &["bottom", "top", "custom"], "bottom"),
            "ui.color_scheme" => choice(value, &["auto", "light", "dark"], "auto"),
            "ui.interface_material" => choice(value, &["glass", "classic"], "glass"),
            "ui.app_icon" => choice(value, &["default", "night", "wave", "minimal"], "default"),
            "ui.icon_visibility" => choice(
                value,
                &["menu_only", "menu_and_dock", "dock_only"],
                "menu_only",
            ),
            "ui.capsule_custom_x" | "ui.capsule_custom_y" => {
                if value.is_null() {
                    Value::Null
                } else {
                    json!(number(value, current.as_f64().unwrap_or(0.5)).clamp(0.0, 1.0))
                }
            }
            "dictionary_learning.excluded_bundle_ids" => {
                let mut result = Vec::new();
                if let Some(items) = value.as_array() {
                    for item in items.iter().filter_map(Value::as_str) {
                        let s: String = item.trim().chars().take(255).collect();
                        if !s.is_empty() && !result.contains(&s) {
                            result.push(s);
                        }
                        if result.len() == 100 {
                            break;
                        }
                    }
                }
                json!(result)
            }
            _ => bail!("Unknown config key: {key}"),
        };
        if let Some((section, field)) = key.split_once('.') {
            self.0[section][field] = v;
        } else {
            self.0[key] = v;
        }
        Ok(())
    }
}

fn normalize_realtime_url(value: &Value) -> Result<String> {
    let raw = if truthy(value) {
        py_string(value).trim().to_string()
    } else {
        String::new()
    };
    if raw.is_empty() {
        return Ok(raw);
    }
    let url = url::Url::parse(&raw).map_err(|_| anyhow::anyhow!("invalid ASR realtime URL"))?;
    let host = url.host_str().unwrap_or("");
    ensure!(
        url.scheme() == "wss"
            && (host == "dashscope.aliyuncs.com" || host.ends_with(".maas.aliyuncs.com"))
            && url.username().is_empty()
            && url.password().is_none()
            && url.port().is_none_or(|p| p == 443)
            && url.path().trim_end_matches('/') == "/api-ws/v1/realtime"
            && url.query().is_none()
            && url.fragment().is_none(),
        "ASR realtime_url must use an official DashScope WSS endpoint"
    );
    // Preserve an explicitly supplied default port, matching existing settings.
    let authority = raw
        .split("//")
        .nth(1)
        .unwrap_or("")
        .split('/')
        .next()
        .unwrap_or("");
    Ok(format!(
        "wss://{host}{}/api-ws/v1/realtime",
        if authority.ends_with(":443") {
            ":443"
        } else {
            ""
        }
    ))
}

fn normalize_proxy_url(value: &Value) -> Result<String> {
    let raw = if truthy(value) {
        py_string(value).trim().to_string()
    } else {
        String::new()
    };
    if raw.is_empty() {
        return Ok(raw);
    }
    let url = url::Url::parse(&raw).map_err(|_| anyhow::anyhow!("invalid proxy URL"))?;
    let host = url.host_str().unwrap_or("");
    let authority = raw
        .split_once("://")
        .map(|(_, value)| value)
        .unwrap_or("")
        .trim_end_matches('/');
    let explicit_port = if authority.starts_with('[') {
        authority
            .split_once(']')
            .and_then(|(_, tail)| tail.strip_prefix(':'))
    } else {
        authority.rsplit_once(':').map(|(_, port)| port)
    }
    .and_then(|port| port.parse::<u16>().ok());
    ensure!(
        matches!(url.scheme(), "http" | "socks5")
            && !host.is_empty()
            && explicit_port.is_some_and(|port| port > 0)
            && url.username().is_empty()
            && url.password().is_none()
            && matches!(url.path(), "" | "/")
            && url.query().is_none()
            && url.fragment().is_none(),
        "Proxy URL must be http://host:port or socks5://host:port without credentials"
    );
    // url::Url already includes the required brackets in an IPv6 host_str.
    let host = host.to_lowercase();
    Ok(format!(
        "{}://{host}:{}",
        url.scheme(),
        explicit_port.unwrap()
    ))
}

pub struct ConfigRepository {
    pub path: PathBuf,
    pub config: Config,
}

impl ConfigRepository {
    pub fn open(path: &Path) -> Result<Self> {
        let raw = persistence::read_yaml(path)?;
        Ok(Self {
            path: path.into(),
            config: raw.as_ref().map(Config::from_persisted).unwrap_or_default(),
        })
    }
    pub fn update(&mut self, key: &str, value: &Value) -> Result<()> {
        let mut next = self.config.clone();
        next.apply_update(key, value)?;
        persistence::write_yaml(&self.path, &next.0)?;
        self.config = next;
        Ok(())
    }
    pub fn update_form(&mut self, value: &Value) -> Result<()> {
        let mut next = self.config.clone();
        next.apply_form_inner(value, false)?;
        persistence::write_yaml(&self.path, &next.0)?;
        self.config = next;
        Ok(())
    }
}

pub(crate) type ConfigWriteResult = std::result::Result<(), std::sync::Arc<str>>;
pub(crate) type ConfigWriteHook = std::sync::Arc<dyn Fn(u64) + Send + Sync>;

#[derive(Clone)]
pub(crate) struct ConfigWriteProgress {
    pub revision: u64,
    pub result: ConfigWriteResult,
    pub last_persisted_config: Option<std::sync::Arc<Config>>,
}

struct PendingConfig {
    revision: u64,
    yaml: String,
    snapshot: Option<std::sync::Arc<Config>>,
    replies: Vec<tokio::sync::oneshot::Sender<ConfigWriteResult>>,
}

/// Only this worker can publish an application settings snapshot. A newer
/// pending snapshot includes every edit in the snapshots it supersedes.
pub struct ConfigWriter {
    revision: u64,
    pending: std::sync::Arc<std::sync::Mutex<Option<PendingConfig>>>,
    wake: tokio::sync::mpsc::Sender<()>,
    completed: tokio::sync::watch::Receiver<ConfigWriteProgress>,
}

impl ConfigWriter {
    pub fn new(path: PathBuf) -> Self {
        Self::with_hook(path, None)
    }

    pub(crate) fn with_hook(path: PathBuf, before_write: Option<ConfigWriteHook>) -> Self {
        use std::sync::{Arc, Mutex};
        use tokio::sync::{mpsc, watch};

        let pending = Arc::new(Mutex::new(None::<PendingConfig>));
        let work = pending.clone();
        let (wake, mut ready) = mpsc::channel(1);
        let (completed_tx, completed) = watch::channel(ConfigWriteProgress {
            revision: 0,
            result: Ok(()),
            last_persisted_config: None,
        });
        tokio::spawn(async move {
            while ready.recv().await.is_some() {
                let Some(batch) = work.lock().unwrap().take() else {
                    continue;
                };
                let PendingConfig {
                    revision,
                    yaml,
                    snapshot,
                    replies,
                } = batch;
                let path = path.clone();
                let before_write = before_write.clone();
                let result = tokio::task::spawn_blocking(move || {
                    if let Some(hook) = before_write {
                        hook(revision);
                    }
                    persistence::atomic_write(&path, yaml.as_bytes())
                })
                .await
                .map_err(anyhow::Error::from)
                .and_then(|result| result)
                .map_err(|error| Arc::from(format!("cannot save configuration: {error}")));
                // Publish the durable state before any caller can observe its receipt.
                completed_tx.send_modify(|completed| {
                    completed.revision = revision;
                    completed.result = result.clone();
                    if result.is_ok() {
                        completed.last_persisted_config = snapshot;
                    }
                });
                for reply in replies {
                    let _ = reply.send(result.clone());
                }
            }
        });
        Self {
            revision: 0,
            pending,
            wake,
            completed,
        }
    }

    pub fn enqueue(
        &mut self,
        revision: u64,
        serialized_yaml: String,
    ) -> Result<tokio::sync::oneshot::Receiver<ConfigWriteResult>> {
        self.enqueue_inner(revision, serialized_yaml, None)
    }

    pub(crate) fn enqueue_snapshot(
        &mut self,
        revision: u64,
        serialized_yaml: String,
        snapshot: Config,
    ) -> Result<tokio::sync::oneshot::Receiver<ConfigWriteResult>> {
        self.enqueue_inner(
            revision,
            serialized_yaml,
            Some(std::sync::Arc::new(snapshot)),
        )
    }

    fn enqueue_inner(
        &mut self,
        revision: u64,
        serialized_yaml: String,
        snapshot: Option<std::sync::Arc<Config>>,
    ) -> Result<tokio::sync::oneshot::Receiver<ConfigWriteResult>> {
        use tokio::sync::mpsc::error::TrySendError;

        ensure!(
            revision > self.revision,
            "configuration revision must increase"
        );
        ensure!(
            serialized_yaml.len() as u64 <= persistence::MAX_DOCUMENT_BYTES,
            "document exceeds size limit"
        );
        let mut pending = self.pending.lock().unwrap();
        if let Some(batch) = pending.as_mut() {
            batch.replies.retain(|reply| !reply.is_closed());
            ensure!(
                batch.replies.len() < 128,
                "configuration writer queue is full"
            );
        }
        // Hold the slot lock until the batch has been published. A full wake
        // queue already has the notification needed for the same slot.
        if let Err(TrySendError::Closed(())) = self.wake.try_send(()) {
            bail!("configuration writer stopped");
        }
        let (reply, receipt) = tokio::sync::oneshot::channel();
        let mut replies = pending
            .take()
            .map(|batch| batch.replies)
            .unwrap_or_default();
        replies.push(reply);
        *pending = Some(PendingConfig {
            revision,
            yaml: serialized_yaml,
            snapshot,
            replies,
        });
        self.revision = revision;
        Ok(receipt)
    }

    pub(crate) fn subscribe(&self) -> tokio::sync::watch::Receiver<ConfigWriteProgress> {
        self.completed.clone()
    }

    pub async fn flush(&self) -> Result<()> {
        let mut completed = self.completed.clone();
        let result = completed
            .wait_for(|completed| completed.revision >= self.revision)
            .await?;
        result
            .result
            .clone()
            .map_err(|error| anyhow::anyhow!("{error}"))
    }
}
