// SPDX-License-Identifier: GPL-3.0-only
use crate::{
    catalog::{CONTRACT, asr_model, llm_model},
    persistence,
    scenes::Scenes,
};
use anyhow::{Result, bail, ensure};
use serde_json::{Value, json};
use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    sync::{Arc, LazyLock, Mutex},
};
use vocal_more_core::diagnostics::{Span, Stage};

const PROMPT_OVERRIDE_CATEGORIES: [&str; 5] =
    ["output_type", "level", "structured", "tone", "persona"];

fn prompt_override(value: &Value) -> Option<Value> {
    let (enabled, prompt) = if let Some(prompt) = value.as_str() {
        (!prompt.is_empty(), prompt)
    } else {
        (boolean(&value["enabled"], false), value["prompt"].as_str()?)
    };
    let prompt: String = prompt.chars().take(20_000).collect();
    (enabled || !prompt.is_empty()).then(|| json!({"enabled":enabled,"prompt":prompt}))
}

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
            if value["ui"].get("onboarding_completed").is_none() {
                config.0["ui"]["onboarding_completed"] = json!(true);
            }
            if value["audio"].get("auto_preset_applied").is_none() {
                config.0["audio"]["auto_preset_applied"] = json!(true);
            }
            if value["audio"].get("gain_mode").is_none() {
                config.0["audio"]["gain_mode"] = json!("manual");
            }
            if value.get("semantic_memory").is_none() {
                let persisted_asr_backend = value["asr"].get("backend");
                let persisted_asr_model = value["asr"].get("model");
                let realtime_or_omitted = persisted_asr_backend.is_none_or(Value::is_null)
                    || persisted_asr_backend.and_then(Value::as_str) == Some("realtime_ws");
                if realtime_or_omitted
                    && (persisted_asr_model.is_none_or(Value::is_null)
                        || matches!(
                            persisted_asr_model.and_then(Value::as_str),
                            Some(
                                "qwen-audio-3.1-asr-flash-message"
                                    | "qwen3.8-omni-flash-realtime"
                            )
                        ))
                {
                    config.0["screen_context_enabled"] = json!(true);
                }
            }
            config.0["asr"]["model"] = json!("qwen3.8-omni-flash-realtime");
            config.0["asr"]["backend"] = json!("realtime_ws");
            config.0["llm"]["model"] = json!("deepseek-v4.1-flash-1214");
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
            "semantic_memory",
            "smart_context",
            "icloud_sync",
            "always_on",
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
        if let Some(category) = key.strip_prefix("llm.prompt_overrides.") {
            ensure!(
                PROMPT_OVERRIDE_CATEGORIES.contains(&category),
                "Unknown config key: {key}"
            );
            ensure!(
                value.is_null() || value.is_string() || value["prompt"].is_string(),
                "prompt override must be a string, null, or an object with a prompt string"
            );
            let overrides = &mut self.0["llm"]["prompt_overrides"];
            if !overrides.is_object() {
                *overrides = json!({});
            }
            let overrides = overrides.as_object_mut().unwrap();
            if let Some(entry) = prompt_override(value) {
                overrides.insert(category.into(), entry);
            } else {
                overrides.remove(category);
            }
            return Ok(());
        }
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
            | "audio.instant_capture"
            | "audio.highpass_filter"
            | "audio.soft_limiter"
            | "audio.noise_gate"
            | "audio.auto_preset_applied"
            | "asr.use_dictionary_corpus"
            | "llm.enable_thinking"
            | "llm.structured"
            | "ui.onboarding_completed"
            | "ui.onboarding_skipped"
            | "ui.advanced_settings"
            | "ui.reduce_motion"
            | "dictionary_learning.enabled"
            | "smart_context.prediction_enabled"
            | "smart_context.dynamic_hotwords_enabled"
            | "smart_context.boundary_adjustment_enabled"
            | "semantic_memory.enabled"
            | "icloud_sync.enabled"
            | "always_on.enabled" => {
                json!(boolean(value, current.as_bool().unwrap_or(false)))
            }
            "smart_context.context_detail" => {
                choice(value, &["minimal", "balanced", "extended"], "balanced")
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
            | "always_on.retention_hours"
            | "always_on.max_storage_mb"
            | "always_on.segment_seconds"
            | "always_on.preroll_ms"
            | "llm.max_tokens" => {
                let (min, max) = match key {
                    "audio.capture_channels" => (1.0, 3.0),
                    "audio.blocksize" => (128.0, 8192.0),
                    "audio.highpass_freq" => (50.0, 500.0),
                    "audio.tail_padding_ms" => (0.0, 500.0),
                    "always_on.retention_hours" => (1.0, 168.0),
                    "always_on.max_storage_mb" => (64.0, 16384.0),
                    "always_on.segment_seconds" => (10.0, 300.0),
                    "always_on.preroll_ms" => (0.0, 500.0),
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
            | "audio.noise_gate_threshold_db"
            | "audio.waveform_ceiling_dbfs"
            | "llm.temperature"
            | "hotkey.double_tap_threshold" => {
                let (min, max) = match key {
                    "audio.gain" => (10_f64.powf(-6.0 / 20.0), 50.0),
                    "audio.noise_gate_threshold_db" => (-65.0, -15.0),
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
                        _ => "qwen3.8-omni-flash-realtime",
                    });
                }
                backend
            }
            "asr.model" => {
                let id = value
                    .as_str()
                    .filter(|id| asr_model(id).is_some())
                    .unwrap_or("qwen3.8-omni-flash-realtime");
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
                    .unwrap_or("deepseek-v4.1-flash-1214")
            ),
            "semantic_memory.model" => json!(
                value
                    .as_str()
                    .filter(|s| llm_model(s).is_some())
                    .unwrap_or("qwen4-max")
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
                for category in PROMPT_OVERRIDE_CATEGORIES {
                    if value[category].is_object()
                        && let Some(entry) = prompt_override(&value[category])
                    {
                        result[category] = entry;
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
                let mut seen = HashSet::new();
                if let Some(items) = value.as_array() {
                    for item in items.iter().filter_map(Value::as_str) {
                        let s: String = item.trim().chars().take(255).collect();
                        if !s.is_empty() && seen.insert(s.to_ascii_lowercase()) {
                            result.push(s);
                        }
                        if result.len() == 256 {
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
        let config = raw.as_ref().map(Config::from_persisted).unwrap_or_default();
        if let Some(raw_value) = &raw
            && raw_value.as_object().is_some_and(|m| !m.is_empty())
            && (raw_value.get("semantic_memory").is_none()
                || raw_value["asr"]["model"] != config.0["asr"]["model"]
                || raw_value["asr"]["backend"] != config.0["asr"]["backend"]
                || raw_value["llm"]["model"] != config.0["llm"]["model"])
            && config.0 != *raw_value
            && let Ok(durability) = persistence::write_yaml_with_sync_hook(path, &config.0, None)
        {
            durability.warn_if_uncertain();
        }
        Ok(Self {
            path: path.into(),
            config,
        })
    }
    pub fn update(&mut self, key: &str, value: &Value) -> Result<()> {
        let mut next = self.config.clone();
        next.apply_update(key, value)?;
        persistence::write_yaml_with_sync_hook(&self.path, &next.0, None)?.warn_if_uncertain();
        self.config = next;
        Ok(())
    }
    pub fn update_form(&mut self, value: &Value) -> Result<()> {
        let mut next = self.config.clone();
        next.apply_form_inner(value, false)?;
        persistence::write_yaml_with_sync_hook(&self.path, &next.0, None)?.warn_if_uncertain();
        self.config = next;
        Ok(())
    }
}

pub(crate) type ConfigWriteResult = std::result::Result<persistence::Durability, Arc<str>>;
pub(crate) type ConfigWriteHook = std::sync::Arc<dyn Fn(u64) + Send + Sync>;
pub(crate) type ConfigMutation = Arc<dyn Fn(&Config) -> Result<Config> + Send + Sync>;

#[derive(Clone)]
pub(crate) struct ConfigWriteProgress {
    pub revision: u64,
    pub result: ConfigWriteResult,
    pub last_persisted_config: Arc<Config>,
    durability_uncertain_writes: usize,
}

struct PendingConfig {
    revision: u64,
    mutation: ConfigMutation,
    reply: tokio::sync::oneshot::Sender<ConfigWriteResult>,
}

/// Serializes batches of configuration mutations against the last successful
/// write. A failed batch never contributes to the next batch's document.
pub(crate) struct ConfigWriter {
    revision: u64,
    pending: Arc<Mutex<Vec<PendingConfig>>>,
    wake: tokio::sync::mpsc::Sender<()>,
    completed: tokio::sync::watch::Receiver<ConfigWriteProgress>,
}

impl ConfigWriter {
    pub(crate) fn new(
        path: PathBuf,
        initial: Config,
        before_write: Option<ConfigWriteHook>,
        before_sync: Option<persistence::DirectorySyncHook>,
    ) -> Self {
        use tokio::sync::{mpsc, watch};

        let pending = Arc::new(Mutex::new(Vec::<PendingConfig>::new()));
        let work = pending.clone();
        let (wake, mut ready) = mpsc::channel(1);
        // The initial effective config includes the launch credential overlay.
        let mut last_persisted_config = Arc::new(initial);
        let mut durability_uncertain_writes = 0;
        let (completed_tx, completed) = watch::channel(ConfigWriteProgress {
            revision: 0,
            result: Ok(persistence::Durability::Confirmed),
            last_persisted_config: last_persisted_config.clone(),
            durability_uncertain_writes,
        });
        tokio::spawn(async move {
            while ready.recv().await.is_some() {
                let batch = std::mem::take(&mut *work.lock().unwrap());
                let Some(revision) = batch.last().map(|edit| edit.revision) else {
                    continue;
                };
                let mut next = last_persisted_config.as_ref().clone();
                let mut replies = Vec::with_capacity(batch.len());
                for edit in batch {
                    let applied = (edit.mutation)(&next)
                        .map(|config| {
                            next = config;
                            persistence::Durability::Confirmed
                        })
                        .map_err(|error| Arc::from(error.to_string()));
                    replies.push((edit.reply, applied));
                }
                if replies.iter().any(|(_, applied)| applied.is_ok()) {
                    let path = path.clone();
                    let before_write = before_write.clone();
                    let before_sync = before_sync.clone();
                    let candidate = Arc::new(next);
                    let snapshot = candidate.clone();
                    let written = tokio::task::spawn_blocking(move || {
                        let _timing = Span::new(Stage::ConfigWrite);
                        if let Some(hook) = before_write {
                            hook(revision);
                        }
                        persistence::write_yaml_with_sync_hook(
                            &path,
                            &snapshot.0,
                            before_sync.as_ref(),
                        )
                    })
                    .await
                    .map_err(anyhow::Error::from)
                    .and_then(|result| result)
                    .map_err(|error| Arc::from(format!("cannot save configuration: {error}")));
                    if let Ok(durability) = written {
                        last_persisted_config = candidate;
                        match durability {
                            persistence::Durability::Confirmed => durability_uncertain_writes = 0,
                            persistence::Durability::DirectorySyncFailed => {
                                durability_uncertain_writes =
                                    durability_uncertain_writes.saturating_add(1);
                            }
                        }
                    }
                    for (_, result) in &mut replies {
                        if result.is_ok() {
                            *result = written.clone();
                        }
                    }
                }
                // Publish the durable state before any caller can observe its receipt.
                completed_tx.send_replace(ConfigWriteProgress {
                    revision,
                    result: replies.last().unwrap().1.clone(),
                    last_persisted_config: last_persisted_config.clone(),
                    durability_uncertain_writes,
                });
                for (reply, result) in replies {
                    let _ = reply.send(result);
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

    pub(crate) fn enqueue(
        &mut self,
        mutation: ConfigMutation,
    ) -> Result<(u64, tokio::sync::oneshot::Receiver<ConfigWriteResult>)> {
        use tokio::sync::mpsc::error::TrySendError;

        let revision = self.revision + 1;
        let mut pending = self.pending.lock().unwrap();
        ensure!(pending.len() < 128, "configuration writer queue is full");
        // Hold the slot lock until the batch has been published. A full wake
        // queue already has the notification needed for the same slot.
        if let Err(TrySendError::Closed(())) = self.wake.try_send(()) {
            bail!("configuration writer stopped");
        }
        let (reply, receipt) = tokio::sync::oneshot::channel();
        pending.push(PendingConfig {
            revision,
            mutation,
            reply,
        });
        self.revision = revision;
        Ok((revision, receipt))
    }

    pub(crate) fn subscribe(&self) -> tokio::sync::watch::Receiver<ConfigWriteProgress> {
        self.completed.clone()
    }

    pub(crate) async fn flush(&self) -> (usize, Result<()>) {
        let mut completed = self.completed.clone();
        let waited = completed
            .wait_for(|completed| completed.revision >= self.revision)
            .await
            .map(|_| ());
        let progress = completed.borrow();
        let result = waited.map_err(anyhow::Error::from).and_then(|()| {
            progress
                .result
                .as_ref()
                .map(|_| ())
                .map_err(|error| anyhow::anyhow!("{error}"))
        });
        (progress.durability_uncertain_writes, result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn excluded_bundle_ids_dedupes_case_insensitively_and_caps_at_256() {
        let mut config = Config::default();
        let mut input: Vec<Value> = vec![
            json!(" com.Example.Vault "),
            json!("com.example.vault"),
            json!("COM.EXAMPLE.VAULT"),
            json!(""),
        ];
        for i in 0..300 {
            input.push(json!(format!("com.vendor.App{i}")));
        }
        config
            .apply_update("dictionary_learning.excluded_bundle_ids", &json!(input))
            .unwrap();
        let items = config
            .get("dictionary_learning.excluded_bundle_ids")
            .as_array()
            .unwrap();
        assert_eq!(items.len(), 256);
        assert_eq!(items[0], json!("com.Example.Vault"));
        assert_eq!(items[1], json!("com.vendor.App0"));
        assert_eq!(items[255], json!("com.vendor.App254"));
    }

    #[test]
    fn icloud_sync_is_opt_in_and_round_trips_persisted_state() {
        let fresh = Config::default();
        assert_eq!(fresh.get("icloud_sync.enabled"), &json!(false));

        let legacy = Config::from_persisted(&json!({"api_key": "k"}));
        assert_eq!(legacy.get("icloud_sync.enabled"), &json!(false));

        let mut enabled = Config::default();
        enabled
            .apply_form(&json!({"icloud_sync": {"enabled": true}}))
            .unwrap();
        assert_eq!(enabled.get("icloud_sync.enabled"), &json!(true));
        let reloaded = Config::from_persisted(&enabled.0);
        assert_eq!(reloaded.get("icloud_sync.enabled"), &json!(true));
    }

    #[test]
    fn always_on_defaults_clamps_and_round_trips() {
        let fresh = Config::default();
        assert_eq!(fresh.get("always_on.enabled"), &json!(false));
        assert_eq!(fresh.get("always_on.retention_hours"), &json!(24));
        assert_eq!(fresh.get("always_on.max_storage_mb"), &json!(1024));
        assert_eq!(fresh.get("always_on.segment_seconds"), &json!(60));
        assert_eq!(fresh.get("always_on.preroll_ms"), &json!(150));

        let mut cfg = Config::default();
        cfg.apply_form(&json!({
            "always_on": {
                "enabled": true,
                "retention_hours": 500,
                "max_storage_mb": 10,
                "segment_seconds": 5,
                "preroll_ms": 900
            }
        }))
        .unwrap();
        assert_eq!(cfg.get("always_on.enabled"), &json!(true));
        assert_eq!(cfg.get("always_on.retention_hours"), &json!(168));
        assert_eq!(cfg.get("always_on.max_storage_mb"), &json!(64));
        assert_eq!(cfg.get("always_on.segment_seconds"), &json!(10));
        assert_eq!(cfg.get("always_on.preroll_ms"), &json!(500));

        let reloaded = Config::from_persisted(&cfg.0);
        assert_eq!(reloaded.0["always_on"], cfg.0["always_on"]);
    }
}
