// SPDX-License-Identifier: GPL-3.0-only
//! DashScope wire protocols; no Python SDK and no process-global API key.
use crate::{
    catalog::asr_model,
    config::Config,
    context::CursorContext,
    dictionary::{self, CompiledDictionary, Entry},
    http::HttpClientPool,
    smart_context::{self, ContextAccess, ContextInput, PreparedContext, SmartContextEngine},
    text::{self, PromptKind},
};
use anyhow::{Context, Result, bail, ensure};
use bytes::Bytes;
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, VecDeque},
    ops::Range,
    sync::Arc,
    time::Duration,
};
use tokio::{
    sync::{mpsc, oneshot, watch},
    task::JoinSet,
    time::{Instant, timeout},
};
use tokio_tungstenite::tungstenite::Message;
use tokio_util::{sync::CancellationToken, task::AbortOnDropHandle};
use vocal_more_core::{
    protocol::{self, Socket},
    runtime::{
        ExternalAsr, NetworkInput, NetworkReporter, NetworkUpdateSender, NetworkUpdates, PcmSender,
        ScreenImage,
    },
};

pub const MAX_TEXT_BYTES: usize = 256 * 1024;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const SEND_TIMEOUT: Duration = Duration::from_secs(10);
const CURSOR_CONTEXT_STARTUP_WAIT: Duration = Duration::from_millis(60);

#[derive(Clone)]
pub struct Endpoints {
    pub(crate) http: String,
    realtime: Option<String>,
    recognition: String,
    pub(crate) fixture: bool,
    rollover_audio_bytes: Option<u64>,
}
impl Default for Endpoints {
    fn default() -> Self {
        Self {
            http: "https://dashscope.aliyuncs.com".into(),
            realtime: None,
            recognition: "wss://dashscope.aliyuncs.com/api-ws/v1/inference".into(),
            fixture: false,
            rollover_audio_bytes: None,
        }
    }
}
impl Endpoints {
    /// Test-only endpoint routing is explicit and never carries an API key.
    pub fn loopback(http: &str, websocket: &str) -> Result<Self> {
        for (raw, scheme) in [(http, "http"), (websocket, "ws")] {
            let url = url::Url::parse(raw)?;
            ensure!(
                url.scheme() == scheme
                    && matches!(url.host_str(), Some("127.0.0.1" | "[::1]"))
                    && url.username().is_empty()
                    && url.password().is_none()
                    && url.query().is_none()
                    && url.fragment().is_none(),
                "fixture endpoints must use literal loopback addresses"
            );
        }
        Ok(Self {
            http: http.trim_end_matches('/').into(),
            realtime: Some(websocket.into()),
            recognition: websocket.into(),
            fixture: true,
            rollover_audio_bytes: None,
        })
    }
    #[doc(hidden)]
    pub fn with_fixture_rollover_bytes(mut self, bytes: u64) -> Result<Self> {
        ensure!(self.fixture, "rollover override is fixture-only");
        ensure!(bytes >= 3_200, "rollover override is too small");
        self.rollover_audio_bytes = Some(bytes);
        Ok(self)
    }
}

#[derive(Clone)]
pub struct Provider {
    pub config: Arc<Config>,
    pub entries: Arc<[Entry]>,
    pub context: Arc<str>,
    pub(crate) compiled_dict: Arc<CompiledDictionary>,
    pub(crate) http_pool: Arc<HttpClientPool>,
    pub(crate) scene: Arc<str>,
    pub(crate) semantic_memory_block: Arc<str>,
    pub(crate) semantic_memory_hotwords: Arc<[String]>,
    pub(crate) prompt_dictionary_override: Option<Arc<str>>,
    pub(crate) vocabulary_entries_order: Option<Arc<[usize]>>,
    pub(crate) cursor_context: Option<Arc<CursorContext>>,
    pub(crate) prepared_context: Option<Arc<PreparedContext>>,
    pub(crate) recent_turns: Arc<Vec<String>>,
    pub(crate) await_cursor_context: bool,
    pub endpoints: Arc<Endpoints>,
    screen_context: bool,
    pub(crate) screen_image: Arc<std::sync::Mutex<Option<ScreenImage>>>,
    stage1_screen_sent: Arc<std::sync::atomic::AtomicBool>,
    key: Arc<str>,
}

impl Provider {
    pub fn new(
        config: Config,
        entries: Vec<Entry>,
        context: &str,
        endpoints: Endpoints,
        environment_key: Option<&str>,
    ) -> Self {
        let compiled = Arc::new(CompiledDictionary::new(&entries));
        Self::with_dictionary(
            config,
            entries.into(),
            compiled,
            context,
            endpoints,
            environment_key,
        )
    }

    pub(crate) fn with_dictionary(
        config: Config,
        entries: Arc<[Entry]>,
        compiled_dict: Arc<CompiledDictionary>,
        context: &str,
        endpoints: Endpoints,
        environment_key: Option<&str>,
    ) -> Self {
        let key = config
            .get("api_key")
            .as_str()
            .filter(|k| !k.is_empty())
            .or(environment_key)
            .unwrap_or("")
            .to_owned();
        Self {
            config: Arc::new(config),
            entries,
            compiled_dict,
            http_pool: HttpClientPool::shared(),
            context: Arc::from(context.trim()),
            scene: Arc::from(""),
            semantic_memory_block: Arc::from(""),
            semantic_memory_hotwords: Arc::default(),
            prompt_dictionary_override: None,
            vocabulary_entries_order: None,
            cursor_context: None,
            prepared_context: None,
            recent_turns: Arc::default(),
            await_cursor_context: false,
            endpoints: Arc::new(endpoints),
            screen_context: false,
            screen_image: Arc::new(std::sync::Mutex::new(None)),
            stage1_screen_sent: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            key: Arc::from(key),
        }
    }
    pub fn whisper_phonetic_hint_active(&self) -> bool {
        if crate::audio_profile::active_audio_preset(&self.config.0) == Some("whisper") {
            return true;
        }
        let gain_mode = self.config.get("audio.gain_mode").as_str().unwrap_or("");
        let gain = self.config.get("audio.gain").as_f64().unwrap_or(1.0);
        let highpass_freq = self
            .config
            .get("audio.highpass_freq")
            .as_f64()
            .unwrap_or(200.0);
        gain_mode == "manual" && gain >= 6.0 && highpass_freq < 260.0
    }
    pub fn model(&self) -> &str {
        self.config.get("asr.model").as_str().unwrap()
    }
    pub fn model_info(&self) -> &'static Value {
        asr_model(self.model()).expect("normalized ASR model")
    }
    pub fn workspace_host(&self) -> Option<String> {
        if self.endpoints.fixture {
            return None;
        }
        let raw = self
            .config
            .get("asr.realtime_url")
            .as_str()
            .filter(|s| !s.is_empty())?;
        let url = url::Url::parse(raw).ok()?;
        let host = url.host_str()?;
        host.ends_with(".maas.aliyuncs.com")
            .then(|| host.to_string())
    }
    pub fn recognition_url(&self) -> String {
        if let Some(host) = self.workspace_host() {
            format!("wss://{host}/api-ws/v1/inference")
        } else {
            self.endpoints.recognition.clone()
        }
    }
    pub fn http_base_url(&self) -> String {
        if let Some(host) = self.workspace_host() {
            format!("https://{host}")
        } else {
            self.endpoints.http.clone()
        }
    }
    /// Option B: Stage 1 is always faithful verbatim transcription; whenever
    /// polish is enabled, Stage 2 runs for every dictation turn.
    pub fn needs_second_stage_polish(&self) -> bool {
        self.config.get("enable_polish") == true
    }
    pub fn wants_response(&self) -> bool {
        self.model_info()["always_request_response"] == true
            || (self.model_info()["handles_inline_polish"] == true
                && (self.config.get("enable_polish") == true || !self.scene.is_empty()))
    }
    pub fn supports_screen_context(&self) -> bool {
        self.model_info()["supports_screen_context"] == true
    }
    pub fn llm_supports_vision(&self) -> bool {
        let model = self.config.get("llm.model").as_str().unwrap_or("");
        crate::catalog::llm_model(model).is_some_and(|m| m["supports_vision"] == true)
    }
    pub fn supports_stage2_screen_context(&self) -> bool {
        self.config.get("enable_polish") == true && self.llm_supports_vision()
    }
    pub fn supports_any_screen_context(&self) -> bool {
        self.supports_screen_context() || self.supports_stage2_screen_context()
    }
    pub fn enable_screen_context(&mut self) -> Result<()> {
        ensure!(
            self.supports_any_screen_context(),
            "selected model does not support screen context"
        );
        self.screen_context = true;
        Ok(())
    }
    pub fn disable_screen_context(&mut self) {
        self.screen_context = false;
        self.clear_screen_image();
    }
    pub fn set_screen_image(&self, image: Option<ScreenImage>) {
        if let Ok(mut guard) = self.screen_image.lock() {
            *guard = image;
        }
    }
    pub fn clear_screen_image(&self) {
        self.set_screen_image(None);
        self.stage1_screen_sent
            .store(false, std::sync::atomic::Ordering::Release);
    }
    pub(crate) fn mark_stage1_screen_sent(&self) {
        self.stage1_screen_sent
            .store(true, std::sync::atomic::Ordering::Release);
    }
    pub fn stage2_screen_image(&self) -> Option<ScreenImage> {
        if !self.screen_context
            || !self.supports_stage2_screen_context()
            || self.config.get("screen_context_enabled") != true
            || (self.supports_screen_context()
                && self
                    .stage1_screen_sent
                    .load(std::sync::atomic::Ordering::Acquire))
            || self
                .prepared_context
                .as_ref()
                .is_some_and(|p| p.access == ContextAccess::Revoked)
        {
            return None;
        }
        self.screen_image.lock().ok()?.clone()
    }
    pub fn set_cursor_context(&mut self, cursor: Option<CursorContext>) {
        self.cursor_context = cursor.map(Arc::new);
        self.prepared_context = None;
    }
    pub fn set_prepared_context(&mut self, prepared: Arc<PreparedContext>) {
        self.cursor_context = prepared
            .snapshot
            .as_ref()
            .map(|snapshot| Arc::new(snapshot.cursor.clone()));
        self.prepared_context = Some(prepared);
    }
    pub fn revoke_smart_context(&mut self) {
        self.screen_context = false;
        self.clear_screen_image();
        self.cursor_context = None;
        self.recent_turns = Arc::default();
        self.semantic_memory_block = Arc::from("");
        self.semantic_memory_hotwords = Arc::default();
        self.prompt_dictionary_override = None;
        self.vocabulary_entries_order = None;
        self.prepared_context = Some(Arc::new(SmartContextEngine::revoked(&self.config)));
    }
    pub(crate) fn append_rollover_turn(&mut self, tail: String) {
        Arc::make_mut(&mut self.recent_turns).push(tail);
        if let Some(existing) = self.prepared_context.as_deref() {
            if existing.access == ContextAccess::Revoked {
                return;
            }
            let preserved = existing
                .snapshot
                .as_ref()
                .map(smart_context::sanitized_snapshot_json);
            let next = SmartContextEngine::prepare(
                &self.config,
                ContextInput {
                    snapshot: preserved.as_ref(),
                    scene: &self.scene,
                    manual_context: &self.context,
                    semantic_memory: &self.semantic_memory_block,
                    recent_turns: &self.recent_turns,
                    entries: &self.entries,
                },
            );
            self.set_prepared_context(Arc::new(next));
        }
    }
    pub fn resolve_prepared_context(&self) -> Arc<PreparedContext> {
        if let Some(prepared) = &self.prepared_context {
            return Arc::clone(prepared);
        }
        let legacy_snapshot = self
            .cursor_context
            .as_deref()
            .and_then(|cursor| serde_json::to_value(cursor).ok());
        Arc::new(SmartContextEngine::prepare(
            &self.config,
            ContextInput {
                snapshot: legacy_snapshot.as_ref(),
                scene: &self.scene,
                manual_context: &self.context,
                semantic_memory: &self.semantic_memory_block,
                recent_turns: &self.recent_turns,
                entries: &self.entries,
            },
        ))
    }
    pub fn set_recent_turns(&mut self, turns: Vec<String>) {
        self.recent_turns = Arc::new(turns);
        self.prepared_context = None;
    }
    pub fn set_await_cursor_context(&mut self, value: bool) {
        self.await_cursor_context = value;
    }
    pub fn set_semantic_memory_block(&mut self, block: Arc<str>) {
        self.semantic_memory_block = block;
        self.prepared_context = None;
    }
    pub fn set_semantic_memory_hotwords(&mut self, hotwords: Vec<String>) {
        self.semantic_memory_hotwords = Arc::from(hotwords);
    }
    pub fn set_prompt_dictionary_override(&mut self, prompt: Option<Arc<str>>) {
        self.prompt_dictionary_override = prompt;
    }
    pub fn set_vocabulary_entries_order(&mut self, order: Option<Vec<usize>>) {
        self.vocabulary_entries_order = order.map(Arc::from);
    }
    fn apply_context_update(&mut self, value: &Value) -> bool {
        self.await_cursor_context = false;
        if let Some(obj) = value.as_object()
            && (obj.contains_key("snapshot")
                || obj.contains_key("cursor")
                || obj.contains_key("recent_turns")
                || obj.contains_key("semantic_memory_block")
                || obj.contains_key("context_config")
                || obj.get("disable_screen") == Some(&Value::Bool(true))
                || obj.get("excluded") == Some(&Value::Bool(true)))
        {
            let mut changed = false;
            let excluded = obj.get("excluded") == Some(&Value::Bool(true));
            if excluded {
                let was_revoked = self
                    .prepared_context
                    .as_ref()
                    .is_some_and(|p| p.access == ContextAccess::Revoked);
                if self.screen_context
                    || !self.semantic_memory_block.is_empty()
                    || !self.semantic_memory_hotwords.is_empty()
                    || self.prompt_dictionary_override.is_some()
                    || self.vocabulary_entries_order.is_some()
                    || self.cursor_context.is_some()
                    || !self.recent_turns.is_empty()
                    || !was_revoked
                {
                    changed = true;
                }
                self.revoke_smart_context();
                return changed;
            }
            if obj.get("disable_screen") == Some(&Value::Bool(true)) && self.screen_context {
                self.disable_screen_context();
                changed = true;
            }
            if let Some(patch) = obj.get("context_config").filter(|v| v.is_object()) {
                let before_policy = smart_context::ContextPolicy::from_config(&self.config);
                let _ = Arc::make_mut(&mut self.config).apply_form(patch);
                let after_policy = smart_context::ContextPolicy::from_config(&self.config);
                if before_policy != after_policy {
                    changed = true;
                }
                if !after_policy.screen_enabled && self.screen_context {
                    self.disable_screen_context();
                    changed = true;
                }
                if !after_policy.cursor_enabled && self.cursor_context.take().is_some() {
                    changed = true;
                }
                if !after_policy.semantic_memory_enabled {
                    if !self.semantic_memory_block.is_empty() {
                        self.semantic_memory_block = Arc::from("");
                        changed = true;
                    }
                    if !self.semantic_memory_hotwords.is_empty() {
                        self.semantic_memory_hotwords = Arc::default();
                        changed = true;
                    }
                    if !self.recent_turns.is_empty() {
                        self.recent_turns = Arc::default();
                        changed = true;
                    }
                }
            }
            if let Some(turns) = obj.get("recent_turns").and_then(Value::as_array) {
                let next: Vec<String> = turns
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect();
                if *self.recent_turns != next {
                    self.recent_turns = Arc::new(next);
                    changed = true;
                }
            }
            if let Some(block) = obj.get("semantic_memory_block").and_then(Value::as_str)
                && self.semantic_memory_block.as_ref() != block
            {
                self.semantic_memory_block = Arc::from(block);
                changed = true;
            }
            if let Some(hotwords) = obj
                .get("semantic_memory_hotwords")
                .and_then(Value::as_array)
            {
                let next: Vec<String> = hotwords
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect();
                if self.semantic_memory_hotwords.as_ref() != next.as_slice() {
                    self.semantic_memory_hotwords = Arc::from(next);
                    changed = true;
                }
            }
            if let Some(dict_val) = obj.get("prompt_dictionary") {
                let next = dict_val
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .map(Arc::<str>::from);
                if self.prompt_dictionary_override != next {
                    self.prompt_dictionary_override = next;
                    changed = true;
                }
            }
            if let Some(order_val) = obj.get("vocabulary_entries_order") {
                let next: Option<Arc<[usize]>> = order_val.as_array().map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_u64)
                        .map(|n| n as usize)
                        .collect::<Vec<_>>()
                        .into()
                });
                if self.vocabulary_entries_order != next {
                    self.vocabulary_entries_order = next;
                    changed = true;
                }
            }
            if let Some(snapshot_val) = obj.get("snapshot") {
                let next = SmartContextEngine::prepare(
                    &self.config,
                    ContextInput {
                        snapshot: (!snapshot_val.is_null()).then_some(snapshot_val),
                        scene: &self.scene,
                        manual_context: &self.context,
                        semantic_memory: &self.semantic_memory_block,
                        recent_turns: &self.recent_turns,
                        entries: &self.entries,
                    },
                );
                if next.access == ContextAccess::Revoked {
                    self.revoke_smart_context();
                    return true;
                }
                let metadata_changed = self.prepared_context.as_deref().is_none_or(|prev| {
                    prev.access != next.access
                        || prev.policy != next.policy
                        || prev.prediction != next.prediction
                        || prev.ranked_terms != next.ranked_terms
                        || prev.snapshot.as_ref().map(|s| &s.cursor)
                            != next.snapshot.as_ref().map(|s| &s.cursor)
                });
                if metadata_changed {
                    changed = true;
                }
                self.set_prepared_context(Arc::new(next));
                return changed;
            }
            if let Some(cursor_val) = obj.get("cursor") {
                if cursor_val.is_null() {
                    if self.cursor_context.take().is_some() {
                        changed = true;
                    }
                } else if let Ok(ctx) = serde_json::from_value::<CursorContext>(cursor_val.clone())
                {
                    let next = Some(Arc::new(ctx));
                    if self.cursor_context != next {
                        self.cursor_context = next;
                        changed = true;
                    }
                }
            }
            if changed {
                self.prepared_context = None;
            }
            return changed;
        }
        if let Ok(ctx) = serde_json::from_value::<CursorContext>(value.clone()) {
            let next = Some(Arc::new(ctx));
            if self.cursor_context != next {
                self.cursor_context = next;
                self.prepared_context = None;
                return true;
            }
            return false;
        }
        false
    }
    async fn wait_for_initial_context(
        &mut self,
        updates: &mut NetworkUpdates,
    ) -> Option<ScreenImage> {
        if let Some(ctx) = updates.take_context() {
            self.apply_context_update(&ctx);
            if !self.screen_context {
                let _ = updates.take_image();
            }
            self.await_cursor_context = false;
            return None;
        }
        if !self.await_cursor_context || self.cursor_context.is_some() {
            self.await_cursor_context = false;
            return None;
        }
        let mut pending_image = None;
        let deadline = Instant::now() + CURSOR_CONTEXT_STARTUP_WAIT;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            if timeout(remaining, updates.changed()).await.is_err() {
                break;
            }
            if let Some(ctx) = updates.take_context() {
                self.apply_context_update(&ctx);
                if !self.screen_context {
                    pending_image = None;
                    let _ = updates.take_image();
                }
                break;
            }
            if let Some(image) = updates.take_image()
                && self.screen_context
            {
                pending_image = Some(image);
            }
        }
        self.await_cursor_context = false;
        if !self.screen_context {
            let _ = updates.take_image();
            return None;
        }
        pending_image
    }
    fn live_context_message(
        &self,
        recognition: bool,
        conversation: bool,
        wants_response: bool,
        task: &str,
    ) -> Option<Value> {
        if recognition {
            self.recognition_continue_context(task)
        } else if conversation || wants_response {
            Some(self.session_update())
        } else {
            None
        }
    }
    pub fn corpus(&self) -> String {
        if self.config.get("asr.use_dictionary_corpus") != true {
            return String::new();
        }
        dictionary::corpus(
            &self.entries,
            self.config
                .get("asr.extra_corpus_terms")
                .as_array()
                .unwrap(),
        )
    }
    pub fn build_vocabulary(&self, allow_super: bool) -> serde_json::Map<String, Value> {
        let prepared = self.resolve_prepared_context();
        smart_context::build_vocabulary_with_overrides(
            &prepared,
            &self.config,
            &self.entries,
            allow_super,
            self.vocabulary_entries_order.as_deref(),
            &self.semantic_memory_hotwords,
        )
    }
    pub fn recognition_context_turns(&self) -> Vec<Value> {
        let prepared = self.resolve_prepared_context();
        smart_context::build_recognition_turns(&prepared)
    }
    pub fn recognition_continue_context(&self, task: &str) -> Option<Value> {
        if self.model_info()["supports_continue_context"] != true {
            return None;
        }
        let turns = self.recognition_context_turns();
        if turns.is_empty() {
            return None;
        }
        Some(json!({
            "header": {
                "action": "continue-task",
                "task_id": task,
                "streaming": "duplex"
            },
            "payload": {
                "input": {
                    "context": turns
                }
            }
        }))
    }
    pub(crate) fn api_key(&self) -> Result<Option<&str>> {
        if self.endpoints.fixture {
            return Ok(None);
        }
        ensure!(!self.key.is_empty(), "DashScope API key not configured");
        Ok(Some(&self.key))
    }
    pub fn external(self) -> Result<ExternalAsr> {
        ensure!(
            self.model_info()["transport"] == "realtime_ws",
            "selected model requires file transcription"
        );
        self.api_key()?;
        let model = self.model().to_string();
        // Context duration is a provider limitation; after the limit is reached
        // the application continues archiving and performs file-based recovery.
        let audio_limit_bytes = None;
        Ok(ExternalAsr {
            model,
            audio_limit_bytes,
            run: Box::new(move |input, cancel, reporter| {
                reporter.set_finish_budget(Duration::from_secs(120));
                Box::pin(self.realtime(input, cancel, reporter))
            }),
        })
    }

    pub(crate) fn prompt(&self, kind: PromptKind) -> String {
        self.prompt_with_transcript(kind, None)
    }

    pub(crate) fn prompt_with_transcript(
        &self,
        kind: PromptKind,
        transcript: Option<&str>,
    ) -> String {
        let prepared = self.resolve_prepared_context();
        if prepared.access == ContextAccess::Revoked {
            return text::build_prompt_with_scene(
                &self.config,
                kind,
                self.compiled_dict.prompt(),
                "",
                "",
            );
        }
        let appendix = smart_context::build_prompt_appendix(&prepared, transcript);
        let full_context = [
            prepared.manual_context.as_str(),
            prepared.semantic_memory.as_str(),
            appendix.as_str(),
        ]
        .into_iter()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n");
        let dictionary_prompt = self
            .prompt_dictionary_override
            .as_deref()
            .unwrap_or_else(|| self.compiled_dict.prompt());
        text::build_prompt_with_scene(
            &self.config,
            kind,
            dictionary_prompt,
            &full_context,
            &prepared.scene,
        )
    }

    pub(crate) fn polish_user_message(&self, transcript: &str) -> String {
        let whisper_hint = self.whisper_phonetic_hint_active();
        let prepared = self.resolve_prepared_context();
        if prepared.access == ContextAccess::Revoked {
            return text::build_polish_user_message_with_whisper_hint(
                transcript,
                self.compiled_dict.prompt(),
                "",
                "",
                whisper_hint,
            );
        }
        let appendix = smart_context::build_prompt_appendix(&prepared, Some(transcript));
        let full_context = [
            prepared.manual_context.as_str(),
            prepared.semantic_memory.as_str(),
            appendix.as_str(),
        ]
        .into_iter()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n");
        let dictionary_prompt = self
            .prompt_dictionary_override
            .as_deref()
            .unwrap_or_else(|| self.compiled_dict.prompt());
        text::build_polish_user_message_with_whisper_hint(
            transcript,
            dictionary_prompt,
            &full_context,
            &prepared.scene,
            whisper_hint,
        )
    }

    pub fn session_update(&self) -> Value {
        let info = self.model_info();
        let mut session = json!({"modalities":["text"], "voice":null,"input_audio_format":"pcm16", "output_audio_format":"pcm16", "input_audio_transcription":{"model":null},"turn_detection":null});
        if self.screen_context && self.supports_screen_context() {
            session["video"] = json!({"input":{"representation_compact":"normal"}});
        }
        if info["protocol"] == "realtime_conversation" {
            session["voice"] = info
                .get("voice")
                .cloned()
                .unwrap_or_else(|| json!("longanqian"));
            session["input_audio_transcription"] = Value::Null;
            session["instructions"] = json!(self.prompt(PromptKind::Native));
        } else if info
            .get("input_audio_transcription_model")
            .is_some_and(|m| !m.is_null())
        {
            session["voice"] = info.get("voice").cloned().unwrap_or_else(|| json!("Tina"));
            session["input_audio_transcription"] =
                json!({"model":info["input_audio_transcription_model"]});
            session["enable_search"] = json!(false);
            if self.wants_response() {
                session["instructions"] = json!(self.prompt(PromptKind::Native));
            }
        } else {
            let mut params = json!({});
            if self.config.get("asr.language") != "auto" {
                params["language"] = self.config.get("asr.language").clone();
            }
            let corpus = self.corpus();
            if !corpus.is_empty() {
                params["corpus"] = json!({"text":corpus});
            }
            session["input_audio_transcription"] = params;
            session["input_audio_format"] = json!("pcm");
            session["sample_rate"] = json!(16000);
        }
        json!({"event_id":event_id(),"type":"session.update","session":session})
    }

    pub fn recognition_start(&self, task: &str) -> Value {
        let info = self.model_info();
        let is_message_asr = info["supports_native_disfluency_removal"] == true;
        let mut parameters = if is_message_asr {
            // Stage 1 always returns faithful verbatim transcripts; Stage 2 LLM
            // handles 100% of disfluency removal and polishing when enabled.
            let mut params = json!({
                "format": "pcm",
                "sample_rate": 16000,
                "heartbeat": true,
                "intermediate_result_enabled": true,
                "disfluency_removal_enabled": false
            });
            if info["supports_vad_tuning"] == true {
                params["vad_model"] = json!("near_meeting_16k");
                let gain_mode = self.config.get("audio.gain_mode").as_str().unwrap_or("");
                let gain = self.config.get("audio.gain").as_f64().unwrap_or(1.0);
                let highpass_freq = self
                    .config
                    .get("audio.highpass_freq")
                    .as_f64()
                    .unwrap_or(200.0);
                let is_whisper_preset =
                    crate::audio_profile::active_audio_preset(&self.config.0) == Some("whisper");
                if highpass_freq >= 260.0 {
                    params["speech_noise_threshold"] = json!(0.2);
                } else if is_whisper_preset || (gain_mode == "manual" && gain >= 6.0) {
                    params["speech_noise_threshold"] = json!(-0.25);
                }
            }
            params
        } else {
            json!({
                "format": "pcm",
                "sample_rate": 16000,
                "semantic_punctuation_enabled": true,
                "heartbeat": true
            })
        };
        if info["supports_instant_hotwords"] == true {
            if !is_message_asr {
                parameters["semantic_punctuation_enabled"] = json!(false);
                parameters["punctuation_prediction_enabled"] = json!(true);
            }
            let vocabulary = self.build_vocabulary(info["supports_super_hotwords"] == true);
            if !vocabulary.is_empty() {
                parameters["vocabulary"] = Value::Object(vocabulary);
            }
        }
        if self.config.get("asr.language") != "auto" {
            parameters["language_hints"] = json!([self.config.get("asr.language")]);
        }
        let turns = self.recognition_context_turns();
        let input = if turns.is_empty() {
            json!({})
        } else {
            json!({"context": turns})
        };
        json!({"header":{"action":"run-task","task_id":task,"streaming":"duplex"},"payload":{"task_group":"audio","task":"asr","function":"recognition","model":self.model(),"parameters":parameters,"input":input}})
    }

    pub async fn probe_realtime_model(
        &self,
        model: &str,
        cancel: &CancellationToken,
    ) -> Result<()> {
        let mut provider = self.clone();
        Arc::make_mut(&mut provider.config).apply_update("asr.model", &json!(model))?;
        ensure!(
            provider.model_info()["transport"] == "realtime_ws",
            "model does not use realtime transport"
        );
        let recognition = provider.model_info()["protocol"] == "audio_recognition";
        let recognition_url = provider.recognition_url();
        let endpoint = if recognition {
            recognition_url.as_str()
        } else {
            provider.endpoints.realtime.as_deref().unwrap_or_else(|| {
                provider
                    .config
                    .get("asr.realtime_url")
                    .as_str()
                    .filter(|value| !value.is_empty())
                    .unwrap_or("wss://dashscope.aliyuncs.com/api-ws/v1/realtime")
            })
        };
        let mut url = url::Url::parse(endpoint)?;
        if !recognition {
            url.query_pairs_mut().append_pair("model", model);
        }
        let proxy = provider
            .config
            .get("network.proxy_url")
            .as_str()
            .filter(|value| !value.is_empty());
        let mut socket = tokio::select! {
            biased;
            _ = cancel.cancelled() => bail!("model check cancelled"),
            result = timeout(
                CONNECT_TIMEOUT,
                protocol::connect_url_with_proxy(url, provider.api_key()?, proxy),
            ) => result.context("model check timed out")??,
        };
        let task = uuid::Uuid::new_v4().simple().to_string();
        send_json(
            &mut socket,
            if recognition {
                provider.recognition_start(&task)
            } else {
                provider.session_update()
            },
        )
        .await?;
        tokio::select! {
            biased;
            _ = cancel.cancelled() => bail!("model check cancelled"),
            result = timeout(CONNECT_TIMEOUT, async {
                loop {
                    let event = protocol::receive(&mut socket).await?;
                    check_error(&event)?;
                    if (recognition
                        && event["header"]["event"] == "task-started"
                        && event["header"]["task_id"] == task)
                        || (!recognition && event["type"] == "session.updated")
                    {
                        break;
                    }
                }
                Ok::<_, anyhow::Error>(())
            }) => result.context("model check timed out")??,
        }
        let _ = socket.close(None).await;
        Ok(())
    }

    async fn realtime(
        self,
        input: mpsc::Receiver<NetworkInput>,
        cancel: CancellationToken,
        reporter: NetworkReporter,
    ) -> Result<String> {
        if self.model_info()["rollover_audio_seconds"]
            .as_u64()
            .is_some_and(|seconds| seconds > 0)
        {
            reporter.own_archive_recovery();
            self.realtime_segmented(input, cancel, reporter).await
        } else {
            let updates = reporter.updates();
            Ok(self
                .realtime_once(input, updates, cancel, reporter, false, None)
                .await?
                .text
                .trim()
                .to_owned())
        }
    }

    fn rollover_policy(&self) -> Result<RolloverPolicy> {
        if let Some(fixture_bytes) = self.endpoints.rollover_audio_bytes {
            return Ok(RolloverPolicy {
                hard_bytes: fixture_bytes,
                soft_window_start: fixture_bytes.saturating_sub(ROLLOVER_SILENCE_WINDOW_BYTES),
                vad_enabled: fixture_bytes >= ROLLOVER_VAD_MIN_LIMIT_BYTES,
                adaptive_silence_floor: false,
                max_silence_rms: ROLLOVER_SILENCE_RMS_THRESHOLD,
            });
        }
        if self.model() == "qwen3.8-omni-flash-realtime" {
            let manual_gain = if self.config.get("audio.gain_mode") == "manual" {
                self.config.get("audio.gain").as_f64().unwrap_or(2.0) as f32
            } else {
                2.0
            };
            return Ok(RolloverPolicy {
                hard_bytes: WHISPER_ROLLOVER_HARD_BYTES,
                soft_window_start: WHISPER_ROLLOVER_SOFT_BYTES,
                vad_enabled: true,
                adaptive_silence_floor: true,
                max_silence_rms: (ROLLOVER_SILENCE_RMS_THRESHOLD
                    * (manual_gain / 2.0).clamp(1.0, 4.5))
                .min(1000.0),
            });
        }
        let rollover_bytes = self.model_info()["rollover_audio_seconds"]
            .as_u64()
            .context("rollover duration missing")?
            * 32_000;
        Ok(RolloverPolicy {
            hard_bytes: rollover_bytes,
            soft_window_start: rollover_bytes.saturating_sub(ROLLOVER_SILENCE_WINDOW_BYTES),
            vad_enabled: rollover_bytes >= ROLLOVER_VAD_MIN_LIMIT_BYTES,
            adaptive_silence_floor: false,
            max_silence_rms: ROLLOVER_SILENCE_RMS_THRESHOLD,
        })
    }

    async fn realtime_segmented(
        mut self,
        mut input: mpsc::Receiver<NetworkInput>,
        cancel: CancellationToken,
        reporter: NetworkReporter,
    ) -> Result<String> {
        let policy = self.rollover_policy()?;
        let mut updates = reporter.updates();
        let mut segments = JoinSet::new();
        let mut results = BTreeMap::new();
        let mut ranges = Vec::<Range<u64>>::new();
        let mut cancelled_segments = std::collections::HashSet::new();
        let mut total_bytes = 0;
        let mut start = 0;
        let mut overlap_bytes = 0;
        let mut trailing_silence_bytes = 0;
        let mut noise_floor: Option<f32> = None;
        let mut overlap_ring = VecDeque::new();
        let mut latest_segment_tail: Option<(usize, String)> = None;
        let mut input_finished = false;
        let mut warm = None;
        let initial_image = tokio::select! {
            biased;
            _ = cancel.cancelled() => bail!("ASR cancelled"),
            image = self.wait_for_initial_context(&mut updates) => image,
        };
        let mut segment =
            SegmentFeed::spawn(&mut segments, self.clone(), &reporter, &cancel, 0, None);
        if self.screen_context
            && let Some(image) = initial_image
        {
            segment.updates.image(image);
        }

        let mut buffered_text = 0;
        let mut buffered_raw = 0;
        while !input_finished || !segments.is_empty() {
            tokio::select! {
                biased;
                _ = cancel.cancelled() => bail!("ASR cancelled"),
                completed = segments.join_next(), if !segments.is_empty() => {
                    let (index, result) = completed.unwrap().context("realtime segment worker failed")?;
                    if let Ok(result) = &result
                        && latest_segment_tail.as_ref().is_none_or(|(last, _)| index > *last)
                    {
                        let trimmed = result.text.trim();
                        let start = trimmed.char_indices().rev().nth(199).map_or(0, |(start, _)| start);
                        latest_segment_tail = Some((index, trimmed[start..].into()));
                    }
                    if let Ok(result) = &result {
                        buffered_text += result.text.len();
                        buffered_raw += result.raw.len();
                        ensure!(buffered_text <= MAX_TEXT_BYTES && buffered_raw <= MAX_TEXT_BYTES,
                            "ASR text exceeds size limit");
                    }
                    if let Ok(result) = &result && let Some(range) = ranges.get(index) {
                        reporter.commit_segment(range.clone(), &result.text);
                    }
                    results.insert(index, result);
                }
                next = input.recv(), if !input_finished => {
                    self.forward_segment_updates(&mut updates, &segment);
                    match next {
                        Some(NetworkInput::Pcm(pcm)) => {
                            let segment_bytes = total_bytes - start + overlap_bytes;
                            let rms = pcm_rms_i16(&pcm);
                            let silence_threshold = if policy.adaptive_silence_floor {
                                update_rollover_noise_floor(
                                    &mut noise_floor,
                                    rms,
                                    policy.max_silence_rms,
                                )
                            } else {
                                ROLLOVER_SILENCE_RMS_THRESHOLD
                            };
                            if policy.vad_enabled
                                && segment_bytes >= policy.soft_window_start
                                && rms < silence_threshold
                            {
                                trailing_silence_bytes += pcm.len() as u64;
                            } else {
                                trailing_silence_bytes = 0;
                            }
                            let soft = should_soft_rollover_at(
                                policy.vad_enabled,
                                segment_bytes,
                                policy.soft_window_start,
                                trailing_silence_bytes,
                            );
                            let hard = should_rollover(segment_bytes, pcm.len(), policy.hard_bytes);
                            if soft || hard {
                                segment.finish(&mut cancelled_segments);
                                ranges.push(start..total_bytes);
                                start = total_bytes;
                                trailing_silence_bytes = 0;
                                let mut provider = self.clone();
                                if let Some((_, tail)) = &latest_segment_tail {
                                    provider.append_rollover_turn(tail.clone());
                                }
                                segment = SegmentFeed::spawn(
                                    &mut segments, provider, &reporter, &cancel, ranges.len(), warm.take(),
                                );
                                overlap_bytes = 0;
                                if hard && !soft && !overlap_ring.is_empty() {
                                    let overlap = Bytes::copy_from_slice(overlap_ring.make_contiguous());
                                    overlap_bytes = overlap.len() as u64;
                                    segment.pcm(overlap, &mut cancelled_segments);
                                }
                                overlap_ring.clear();
                            }
                            if policy.vad_enabled {
                                push_overlap(&mut overlap_ring, &pcm, ROLLOVER_OVERLAP_BYTES);
                            }
                            total_bytes += pcm.len() as u64;
                            if policy.vad_enabled && warm.is_none()
                                && total_bytes - start + overlap_bytes >= policy.soft_window_start.saturating_sub(32_000)
                            {
                                let provider = self.clone();
                                warm = Some(AbortOnDropHandle::new(tokio::spawn(async move {
                                    provider.connect_realtime().await
                                })));
                            }
                            segment.pcm(pcm, &mut cancelled_segments);
                        }
                        Some(NetworkInput::Finish) => {
                            segment.finish(&mut cancelled_segments);
                            ranges.push(start..total_bytes);
                            input_finished = true;
                            drop(warm.take());
                        }
                        Some(NetworkInput::Image(jpeg)) => {
                            if self.screen_context {
                                segment.updates.image(jpeg);
                            }
                        }
                        Some(NetworkInput::Context(ctx)) => {
                            self.apply_context_update(&ctx);
                            let ctx = Arc::new(ctx);
                                segment.updates.context(ctx);
                        }
                        None => bail!("audio source closed before commit"),
                    }
                }
                _ = updates.changed(), if !input_finished => {
                    self.forward_segment_updates(&mut updates, &segment);
                }
            }
        }

        let mut text = String::new();
        let mut raw = String::new();
        let mut raw_complete = true;
        let mut usage = json!({});
        let mut failure = None;
        let final_reporter = reporter.segment(ranges.len());
        for (index, range) in ranges.into_iter().enumerate() {
            let result = results
                .remove(&index)
                .context("missing realtime segment outcome")?;
            let mut recovered_range = None;
            let result = match result {
                Ok(result) => result,
                Err(error)
                    if (cancelled_segments.contains(&index) || transient_ws_error(&error))
                        && !range.is_empty() =>
                {
                    let Some(finish) = reporter.wait_finish().await else {
                        return Err(error);
                    };
                    match self
                        .transcribe_file_until(
                            &finish.path,
                            &self.fallback_model(),
                            &cancel,
                            None,
                            Some(range.clone()),
                            finish.deadline,
                        )
                        .await
                    {
                        Ok(recovered) if !recovered.text.trim().is_empty() => {
                            recovered_range = Some(range);
                            RealtimeResult {
                                raw: recovered.text.clone(),
                                text: recovered.text,
                                usage: recovered.usage,
                            }
                        }
                        Ok(_) => {
                            failure
                                .get_or_insert_with(|| anyhow::anyhow!("empty recovered segment"));
                            continue;
                        }
                        Err(error) => {
                            failure.get_or_insert(error);
                            continue;
                        }
                    }
                }
                Err(error) => {
                    failure.get_or_insert(error);
                    continue;
                }
            };
            append_segment_text(&mut text, &result.text)?;
            if let Some(range) = recovered_range {
                reporter.commit_segment(range, &result.text);
            }
            if !result.text.trim().is_empty() && result.raw.trim().is_empty() {
                raw_complete = false;
            }
            if raw_complete {
                append_segment_text(&mut raw, &result.raw)?;
            }
            merge_usage(&mut usage, &result.usage);
        }
        final_reporter.usage(usage);
        if let Some(error) = failure {
            final_reporter.transcript(&text);
            return Err(error);
        }
        // A suffix-only reference looks like an expanded or fabricated answer
        // to the whole-dictation drift guard.
        final_reporter.transcript(if raw_complete { &raw } else { "" });
        ensure!(
            !text.trim().is_empty(),
            "ASR returned an empty segmented response"
        );
        Ok(text)
    }

    fn forward_segment_updates(&mut self, updates: &mut NetworkUpdates, segment: &SegmentFeed) {
        if let Some(context) = updates.take_context() {
            self.apply_context_update(&context);
            segment.updates.context(context);
        }
        if let Some(image) = updates.take_image()
            && self.screen_context
        {
            segment.updates.image(image);
        }
    }
}

#[derive(Clone, PartialEq, Eq)]
struct WarmSocketKey {
    url: String,
    proxy: Option<String>,
    model: String,
    key_fingerprint: u64,
}

struct WarmSocket {
    id: u64,
    key: WarmSocketKey,
    socket: Socket,
    created_at: Instant,
}

const WARM_SOCKET_TTL: Duration = Duration::from_secs(25);

static WARM_SOCKET_GEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
static WARM_SOCKET_POOL: std::sync::LazyLock<std::sync::Mutex<Option<WarmSocket>>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(None));

pub fn clear_warm_socket_pool() {
    if let Ok(mut guard) = WARM_SOCKET_POOL.lock() {
        *guard = None;
    }
}

fn fingerprint_key(api_key: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    api_key.hash(&mut hasher);
    hasher.finish()
}

impl Provider {
    pub fn prewarm_realtime(&self) -> Option<tokio::task::JoinHandle<()>> {
        if self.endpoints.fixture || self.api_key().is_err() {
            return None;
        }
        let provider = self.clone();
        Some(tokio::spawn(async move {
            let Ok((url, proxy, key)) = provider.realtime_connection_spec() else {
                return;
            };
            {
                let mut guard = WARM_SOCKET_POOL.lock().unwrap();
                if guard
                    .as_ref()
                    .is_some_and(|w| w.created_at.elapsed() >= WARM_SOCKET_TTL || w.key != key)
                {
                    *guard = None;
                }
                if guard.is_some() {
                    return;
                }
            }
            if let Ok(socket) = provider
                .connect_realtime_fresh(&url, proxy.as_deref())
                .await
            {
                let id = WARM_SOCKET_GEN.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                {
                    let mut guard = WARM_SOCKET_POOL.lock().unwrap();
                    *guard = Some(WarmSocket {
                        id,
                        key,
                        socket,
                        created_at: Instant::now(),
                    });
                }
                tokio::spawn(async move {
                    tokio::time::sleep(WARM_SOCKET_TTL).await;
                    let mut guard = WARM_SOCKET_POOL.lock().unwrap();
                    if guard.as_ref().is_some_and(|w| w.id == id) {
                        *guard = None;
                    }
                });
            }
        }))
    }

    fn realtime_connection_spec(&self) -> Result<(url::Url, Option<String>, WarmSocketKey)> {
        let recognition = self.model_info()["protocol"] == "audio_recognition";
        let recognition_url = self.recognition_url();
        let endpoint = if recognition {
            recognition_url.as_str()
        } else {
            self.endpoints.realtime.as_deref().unwrap_or_else(|| {
                self.config
                    .get("asr.realtime_url")
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .unwrap_or("wss://dashscope.aliyuncs.com/api-ws/v1/realtime")
            })
        };
        let mut url = url::Url::parse(endpoint)?;
        if !recognition {
            url.query_pairs_mut().append_pair("model", self.model());
        }
        let proxy = self
            .config
            .get("network.proxy_url")
            .as_str()
            .filter(|value| !value.is_empty())
            .map(str::to_owned);
        let key = WarmSocketKey {
            url: url.to_string(),
            proxy: proxy.clone(),
            model: self.model().to_owned(),
            key_fingerprint: fingerprint_key(self.api_key()?.unwrap_or("")),
        };
        Ok((url, proxy, key))
    }

    async fn connect_realtime_fresh(&self, url: &url::Url, proxy: Option<&str>) -> Result<Socket> {
        timeout(
            CONNECT_TIMEOUT,
            protocol::connect_url_with_proxy(url.clone(), self.api_key()?, proxy),
        )
        .await
        .context("ASR connection timed out")?
    }

    async fn connect_realtime(&self) -> Result<Socket> {
        let (url, proxy, key) = self.realtime_connection_spec()?;
        let cached = {
            let mut guard = WARM_SOCKET_POOL.lock().unwrap();
            match guard.take() {
                Some(w) if w.key == key && w.created_at.elapsed() < WARM_SOCKET_TTL => {
                    Some(w.socket)
                }
                _ => None,
            }
        };
        if let Some(socket) = cached {
            return Ok(socket);
        }
        self.connect_realtime_fresh(&url, proxy.as_deref()).await
    }

    async fn realtime_once(
        mut self,
        mut input: mpsc::Receiver<NetworkInput>,
        mut updates: NetworkUpdates,
        cancel: CancellationToken,
        reporter: NetworkReporter,
        retry_admission: bool,
        mut warm: Option<AbortOnDropHandle<Result<Socket>>>,
    ) -> Result<RealtimeResult> {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => bail!("ASR cancelled"),
            result = async {
                let mut retry = retry_admission;
                loop {
                    let (admitted, ready) = watch::channel(false);
                    let result = async {
                        let socket = match warm.take() {
                            Some(warm) => warm.await.context("ASR preconnection worker failed")??,
                            None => self.connect_realtime().await?,
                        };
                        self.realtime_socket(socket, &mut input, &mut updates, &reporter, admitted).await
                    }.await;
                    if retry && !*ready.borrow()
                        && result.as_ref().is_err_and(|error| {
                            transient_ws_error(error) || (self.endpoints.fixture
                                && error.downcast_ref::<ProviderFailure>()
                                    .is_some_and(|failure| failure.code == "FixtureAdmissionFailure"))
                        })
                    {
                        retry = false;
                        continue;
                    }
                    return result;
                }
            } => result,
        }
    }

    async fn realtime_socket(
        &mut self,
        socket: Socket,
        input: &mut mpsc::Receiver<NetworkInput>,
        updates: &mut NetworkUpdates,
        reporter: &NetworkReporter,
        admitted: watch::Sender<bool>,
    ) -> Result<RealtimeResult> {
        let initial_image = self.wait_for_initial_context(updates).await;
        let task = uuid::Uuid::new_v4().simple().to_string();
        let recognition = self.model_info()["protocol"] == "audio_recognition";
        let conversation = self.model_info()["protocol"] == "realtime_conversation";
        let wants_response = self.wants_response();
        let task_id = Value::String(task.clone());
        let (mut sink, mut stream) = socket.split();
        let (ready, ready_rx) = oneshot::channel();
        let (commit, mut committed) = watch::channel(None::<Instant>);
        let mut accumulator = RealtimeText::new(wants_response, recognition);
        let start = if recognition {
            self.recognition_start(&task)
        } else {
            self.session_update()
        };

        let reader = async {
            timeout(CONNECT_TIMEOUT, async {
                loop {
                    let event = protocol::receive_live(&mut stream).await?;
                    check_error(&event)?;
                    if (recognition
                        && event["header"]["event"] == "task-started"
                        && event["header"]["task_id"] == task_id)
                        || (!recognition && event["type"] == "session.updated")
                    {
                        break Ok::<_, anyhow::Error>(());
                    }
                }
            })
            .await
            .context("ASR session admission timed out")??;
            admitted.send_replace(true);
            let _ = ready.send(());
            let mut deadline = None;
            loop {
                if let Some(value) = *committed.borrow_and_update() {
                    deadline = Some(value);
                }
                let event = tokio::select! {
                    biased;
                    _ = async {
                        if let Some(deadline) = deadline {
                            tokio::time::sleep_until(deadline).await;
                        } else {
                            std::future::pending::<()>().await;
                        }
                    } => return Err(RealtimeDeadline.into()),
                    event = protocol::receive_live(&mut stream) => event?,
                    Ok(()) = committed.changed(), if deadline.is_none() => continue,
                };
                if recognition
                    && event["header"]
                        .get("task_id")
                        .is_some_and(|id| id != &task_id)
                {
                    continue;
                }
                let changes = accumulator.consume(&event, committed.borrow().is_some())?;
                if changes.partial {
                    reporter.partial(&accumulator.partial);
                }
                if changes.raw {
                    reporter.transcript(&accumulator.raw);
                }
                if changes.usage && !accumulator.usage.is_null() {
                    reporter.usage_ref(&accumulator.usage);
                }
                if accumulator.completed {
                    return Ok(RealtimeResult {
                        text: accumulator.result().to_owned(),
                        raw: std::mem::take(&mut accumulator.raw),
                        usage: std::mem::take(&mut accumulator.usage),
                    });
                }
            }
        };
        let writer = async {
            sink.send(Message::Text(start.to_string().into())).await?;
            ready_rx.await.context("ASR admission closed")?;
            reporter.ready();
            let mut pcm_frame = Vec::with_capacity(vocal_more_core::BLOCK_BYTES);
            let mut audio_sent = false;
            let stage1_screen = self.supports_screen_context();
            let mut pending_image = if self.screen_context
                && ((!recognition && stage1_screen) || self.supports_stage2_screen_context())
            {
                if self.supports_stage2_screen_context()
                    && let Some(ref image) = initial_image
                {
                    self.set_screen_image(Some(image.clone()));
                }
                if !recognition && stage1_screen {
                    initial_image
                } else {
                    None
                }
            } else {
                let _ = updates.take_image();
                None
            };
            let interval = Duration::from_secs(15);
            let mut heartbeat = tokio::time::interval_at(Instant::now() + interval, interval);
            let mut total_bytes = 0_u64;
            let mut finished = false;
            loop {
                let next = tokio::select! {
                    biased;
                    _ = heartbeat.tick() => {
                        sink.send(Message::Ping(Bytes::new())).await?;
                        continue;
                    }
                    next = input.recv(), if !finished => next,
                    _ = updates.changed(), if !finished => {
                        if let Some(ctx) = updates.take_context() {
                            let changed = self.apply_context_update(&ctx);
                            if !self.screen_context {
                                pending_image = None;
                                self.clear_screen_image();
                                let _ = updates.take_image();
                            }
                            if changed
                                && let Some(update) = self.live_context_message(
                                    recognition,
                                    conversation,
                                    wants_response,
                                    &task,
                                )
                            {
                                sink.send(Message::Text(update.to_string().into())).await?;
                            }
                        }
                        let stage2_screen = self.supports_stage2_screen_context();
                        if self.screen_context && ((!recognition && stage1_screen) || stage2_screen)
                        {
                            if let Some(image) = updates.take_image() {
                                if stage2_screen {
                                    self.set_screen_image(Some(image.clone()));
                                }
                                if !recognition && stage1_screen {
                                    if audio_sent {
                                        sink.send(protocol::image_message(&image.base64())?)
                                            .await?;
                                        self.mark_stage1_screen_sent();
                                    } else {
                                        pending_image = Some(image);
                                    }
                                }
                            } else if !recognition
                                && stage1_screen
                                && audio_sent
                                && let Some(image) = pending_image.take()
                            {
                                sink.send(protocol::image_message(&image.base64())?).await?;
                                self.mark_stage1_screen_sent();
                            }
                        } else {
                            pending_image = None;
                            let _ = updates.take_image();
                        }
                        continue;
                    }
                };
                match next {
                    Some(NetworkInput::Pcm(pcm)) => {
                        total_bytes += pcm.len() as u64;
                        if !self.endpoints.fixture
                            && (self.model().starts_with("qwen3.5-omni")
                                || self.model().starts_with("qwen3.8-omni"))
                        {
                            let seconds = if self.model() == "qwen3.5-omni-flash-realtime" {
                                480
                            } else {
                                600
                            };
                            ensure!(
                                total_bytes <= seconds * 32_000,
                                "ASR context duration exceeded; recover from recorded audio"
                            );
                        }
                        let mut remaining = pcm.as_ref();
                        while !remaining.is_empty() {
                            let count = remaining
                                .len()
                                .min(vocal_more_core::BLOCK_BYTES - pcm_frame.len());
                            pcm_frame.extend_from_slice(&remaining[..count]);
                            remaining = &remaining[count..];
                            if pcm_frame.len() == vocal_more_core::BLOCK_BYTES {
                                sink.send(pcm_message(&pcm_frame, recognition)).await?;
                                pcm_frame.clear();
                                if let Some(ctx) = updates.take_context() {
                                    let changed = self.apply_context_update(&ctx);
                                    if !self.screen_context {
                                        pending_image = None;
                                        self.clear_screen_image();
                                        let _ = updates.take_image();
                                    }
                                    if changed
                                        && let Some(update) = self.live_context_message(
                                            recognition,
                                            conversation,
                                            wants_response,
                                            &task,
                                        )
                                    {
                                        sink.send(Message::Text(update.to_string().into())).await?;
                                    }
                                }
                                if !audio_sent {
                                    let stage2_screen = self.supports_stage2_screen_context();
                                    if self.screen_context
                                        && ((!recognition && stage1_screen) || stage2_screen)
                                    {
                                        let fresh = updates.take_image();
                                        if stage2_screen
                                            && let Some(ref image) = fresh
                                        {
                                            self.set_screen_image(Some(image.clone()));
                                        }
                                        if !recognition
                                            && stage1_screen
                                            && let Some(image) = fresh.or(pending_image.take())
                                        {
                                            sink.send(protocol::image_message(&image.base64())?)
                                                .await?;
                                            self.mark_stage1_screen_sent();
                                        }
                                    } else {
                                        pending_image = None;
                                        let _ = updates.take_image();
                                    }
                                }
                                audio_sent = true;
                            }
                        }
                    }
                    Some(NetworkInput::Image(image)) => {
                        if self.screen_context {
                            if self.supports_stage2_screen_context() {
                                self.set_screen_image(Some(image.clone()));
                            }
                            if !recognition && stage1_screen {
                                pending_image = Some(image);
                            }
                        }
                    }
                    Some(NetworkInput::Context(ctx)) => {
                        let changed = self.apply_context_update(&ctx);
                        if !self.screen_context {
                            pending_image = None;
                            self.clear_screen_image();
                            let _ = updates.take_image();
                        }
                        if changed
                            && let Some(update) = self.live_context_message(
                                recognition,
                                conversation,
                                wants_response,
                                &task,
                            )
                        {
                            sink.send(Message::Text(update.to_string().into())).await?;
                        }
                    }
                    Some(NetworkInput::Finish) => {
                        if let Some(ctx) = updates.take_context() {
                            let changed = self.apply_context_update(&ctx);
                            if !self.screen_context {
                                pending_image = None;
                                self.clear_screen_image();
                                let _ = updates.take_image();
                            }
                            if changed
                                && let Some(update) = self.live_context_message(
                                    recognition,
                                    conversation,
                                    wants_response,
                                    &task,
                                )
                            {
                                sink.send(Message::Text(update.to_string().into())).await?;
                            }
                        }
                        if !pcm_frame.is_empty() {
                            if recognition && pcm_frame.len() < 1280 {
                                pcm_frame.resize(1280, 0);
                            }
                            sink.send(pcm_message(&pcm_frame, recognition)).await?;
                            audio_sent = true;
                        }
                        let stage2_screen = self.supports_stage2_screen_context();
                        if self.screen_context
                            && ((!recognition && stage1_screen && audio_sent) || stage2_screen)
                        {
                            if let Some(ctx) = updates.take_context() {
                                self.apply_context_update(&ctx);
                            }
                            if self.screen_context {
                                let fresh = updates.take_image();
                                if stage2_screen
                                    && let Some(ref image) = fresh
                                {
                                    self.set_screen_image(Some(image.clone()));
                                }
                                if !recognition
                                    && stage1_screen
                                    && audio_sent
                                    && let Some(image) = fresh.or(pending_image.take())
                                {
                                    sink.send(protocol::image_message(&image.base64())?).await?;
                                    self.mark_stage1_screen_sent();
                                }
                            } else {
                                pending_image = None;
                                self.clear_screen_image();
                                let _ = updates.take_image();
                            }
                        } else {
                            pending_image = None;
                            let _ = updates.take_image();
                        }
                        finished = true;
                        let completion_budget = Duration::from_secs_f64(
                            (30.0 + (total_bytes as f64 / 32_000.0 / 60.0 - 1.0).max(0.0) * 4.0)
                                .min(90.0),
                        );
                        let local_deadline = Instant::now() + completion_budget;
                        commit.send_replace(Some(
                            reporter
                                .try_finish()
                                .map_or(local_deadline, |f| f.deadline.min(local_deadline)),
                        ));
                        if recognition {
                            sink.send(Message::Text(json!({"header":{"action":"finish-task","task_id":task,"streaming":"duplex"},"payload":{"input":{}}}).to_string().into())).await?;
                        } else {
                            sink.feed(Message::Text(
                                protocol::command("input_audio_buffer.commit")
                                    .to_string()
                                    .into(),
                            ))
                            .await?;
                            if wants_response {
                                let mut response = protocol::command("response.create");
                                if conversation {
                                    response["response"] = json!({"modalities":["text"]});
                                }
                                sink.feed(Message::Text(response.to_string().into()))
                                    .await?;
                            }
                            sink.flush().await?;
                        }
                    }
                    None => bail!("audio source closed before commit"),
                }
            }
        };
        let result = protocol::complete_duplex(reader, writer).await;
        if result.is_ok() {
            tokio::spawn(async move {
                let _timing = vocal_more_core::diagnostics::Timing::new("provider_close");
                let _ = timeout(Duration::from_millis(250), sink.close()).await;
            });
        }
        result
    }
}

struct SegmentFeed {
    index: usize,
    tx: PcmSender,
    updates: NetworkUpdateSender,
    cancel: CancellationToken,
}

impl SegmentFeed {
    fn spawn(
        segments: &mut JoinSet<(usize, Result<RealtimeResult>)>,
        provider: Provider,
        reporter: &NetworkReporter,
        cancel: &CancellationToken,
        index: usize,
        warm: Option<AbortOnDropHandle<Result<Socket>>>,
    ) -> Self {
        let (tx, rx) = PcmSender::channel();
        let (updates, update_rx) = NetworkUpdateSender::channel();
        let cancel = cancel.child_token();
        let segment_cancel = cancel.clone();
        let reporter = reporter.segment(index);
        // Keep the mailbox alive until the segment has sent its final pending
        // update, even if the router has moved on to another segment.
        let keep_updates = updates.clone();
        segments.spawn(async move {
            let _keep_updates = keep_updates;
            (
                index,
                provider
                    .realtime_once(rx, update_rx, segment_cancel, reporter, true, warm)
                    .await,
            )
        });
        Self {
            index,
            tx,
            updates,
            cancel,
        }
    }

    fn pcm(&self, pcm: Bytes, cancelled: &mut std::collections::HashSet<usize>) {
        if self.cancel.is_cancelled() || self.tx.is_closed() {
            return;
        }
        // The incoming Bytes owns the outer FIFO permit. Release it before
        // charging the independent segment FIFO, including when it is full.
        let segment_pcm = Bytes::copy_from_slice(&pcm);
        drop(pcm);
        if let Err(error) = self.tx.try_send(segment_pcm)
            && error.to_string().contains("queue full")
        {
            cancelled.insert(self.index);
            self.cancel.cancel();
        }
    }

    fn finish(&self, cancelled: &mut std::collections::HashSet<usize>) {
        if !self.cancel.is_cancelled() && self.tx.try_finish().is_err() {
            // Closed indicates the reader already has the authoritative error.
            // A live, full queue is a recoverable transport stall.
            if !self.tx.is_closed() {
                cancelled.insert(self.index);
                self.cancel.cancel();
            }
        }
    }
}

#[derive(Debug)]
struct RealtimeDeadline;
impl std::fmt::Display for RealtimeDeadline {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ASR result deadline exceeded")
    }
}
impl std::error::Error for RealtimeDeadline {}

fn transient_ws_error(error: &anyhow::Error) -> bool {
    use tokio_tungstenite::tungstenite::Error;
    if let Some(status) = error.downcast_ref::<protocol::ProxyConnectStatus>() {
        return protocol::is_transient_http_status(status.0);
    }
    if let Some(err) = error.downcast_ref::<protocol::ConnectFailure>() {
        return err.is_transient();
    }
    if let Some(err) = error.downcast_ref::<Error>() {
        return match err {
            Error::Http(response) => protocol::is_transient_http_status(response.status().as_u16()),
            Error::Io(_)
            | Error::ConnectionClosed
            | Error::AlreadyClosed
            | Error::WriteBufferFull(_) => true,
            Error::Protocol(
                tokio_tungstenite::tungstenite::error::ProtocolError::ResetWithoutClosingHandshake,
            ) => true,
            _ => false,
        };
    }
    if let Some(err) = error.downcast_ref::<ProviderFailure>() {
        let code = err.code.to_ascii_lowercase();
        return matches!(
            code.as_str(),
            "408"
                | "429"
                | "500"
                | "502"
                | "503"
                | "504"
                | "throttling"
                | "internalerror"
                | "internal_error"
                | "serviceunavailable"
                | "service_unavailable"
                | "temporarily_unavailable"
                | "timeout"
                | "requesttimeout"
                | "request_timeout"
                | "server_error"
                | "rate_limit_exceeded"
        );
    }
    error.is::<tokio::time::error::Elapsed>()
        || error.is::<RealtimeDeadline>()
        || error.is::<std::io::Error>()
}

struct RealtimeResult {
    text: String,
    raw: String,
    usage: Value,
}

fn merge_usage(total: &mut Value, next: &Value) {
    let (Some(total), Some(next)) = (total.as_object_mut(), next.as_object()) else {
        return;
    };
    for (key, value) in next {
        if let Some(number) = value.as_u64() {
            let current = total.get(key).and_then(Value::as_u64).unwrap_or(0);
            total.insert(key.clone(), json!(current.saturating_add(number)));
        } else if value.is_object() {
            let target = total.entry(key.clone()).or_insert_with(|| json!({}));
            merge_usage(target, value);
        }
    }
}

const ROLLOVER_VAD_MIN_LIMIT_BYTES: u64 = 60 * 32_000;
const ROLLOVER_SILENCE_WINDOW_BYTES: u64 = 30 * 32_000;
const WHISPER_ROLLOVER_SOFT_BYTES: u64 = 18 * 32_000;
const WHISPER_ROLLOVER_HARD_BYTES: u64 = 30 * 32_000;
const ROLLOVER_SILENCE_MIN_BYTES: u64 = 9_600; // 300ms @ 16kHz 16-bit mono
const ROLLOVER_SILENCE_RMS_THRESHOLD: f32 = 220.0; // ~ -43.5 dBFS
const ROLLOVER_OVERLAP_BYTES: usize = 48_000; // 1.5s overlap on forced hard cut

#[derive(Clone, Copy, Debug, PartialEq)]
struct RolloverPolicy {
    hard_bytes: u64,
    soft_window_start: u64,
    vad_enabled: bool,
    adaptive_silence_floor: bool,
    max_silence_rms: f32,
}

fn update_rollover_noise_floor(floor: &mut Option<f32>, rms: f32, max_rms: f32) -> f32 {
    let updated = match *floor {
        None => rms,
        Some(prev) if rms < prev => prev * 0.7 + rms * 0.3,
        Some(prev) => prev * 0.998 + rms * 0.002,
    };
    *floor = Some(updated);
    (updated * 1.45).clamp(ROLLOVER_SILENCE_RMS_THRESHOLD, max_rms)
}

fn should_soft_rollover_at(
    vad_enabled: bool,
    current_bytes: u64,
    window_start: u64,
    silence_bytes: u64,
) -> bool {
    vad_enabled && current_bytes >= window_start && silence_bytes >= ROLLOVER_SILENCE_MIN_BYTES
}

fn pcm_rms_i16(pcm: &[u8]) -> f32 {
    let (samples, _) = pcm.as_chunks::<2>();
    if samples.is_empty() {
        return 0.0;
    }
    let sum_sq: f64 = samples
        .iter()
        .map(|pair| {
            let v = i16::from_le_bytes(*pair) as f64;
            v * v
        })
        .sum();
    (sum_sq / samples.len() as f64).sqrt() as f32
}

fn push_overlap(ring: &mut VecDeque<u8>, pcm: &[u8], cap: usize) {
    let pcm = &pcm[pcm.len().saturating_sub(cap)..];
    let excess = (ring.len() + pcm.len()).saturating_sub(cap);
    ring.drain(..excess);
    ring.extend(pcm);
}

fn should_rollover(current_bytes: u64, incoming_bytes: usize, limit_bytes: u64) -> bool {
    current_bytes > 0 && current_bytes.saturating_add(incoming_bytes as u64) > limit_bytes
}

#[cfg(test)]
fn should_soft_rollover(current_bytes: u64, limit_bytes: u64, silence_bytes: u64) -> bool {
    should_soft_rollover_at(
        limit_bytes >= ROLLOVER_VAD_MIN_LIMIT_BYTES,
        current_bytes,
        limit_bytes.saturating_sub(ROLLOVER_SILENCE_WINDOW_BYTES),
        silence_bytes,
    )
}

// The server does not reliably timestamp the recognized text within the
// overlap. Preserve ambiguous repetitions and never edit committed text.
pub(crate) fn append_segment_text(acc: &mut String, next: &str) -> Result<()> {
    if next.trim().is_empty() {
        return Ok(());
    }
    let separator = usize::from(!acc.is_empty());
    ensure!(
        acc.len() + separator + next.len() <= MAX_TEXT_BYTES,
        "ASR text exceeds size limit"
    );
    if separator != 0 {
        acc.push('\n');
    }
    acc.push_str(next);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        ROLLOVER_SILENCE_MIN_BYTES, append_segment_text, merge_usage, pcm_rms_i16, push_overlap,
        should_rollover, should_soft_rollover,
    };
    use serde_json::json;

    #[test]
    fn rollover_preserves_the_exact_safe_boundary() {
        assert!(!should_rollover(0, 1280, 17_280_000));
        assert!(!should_rollover(17_278_720, 1280, 17_280_000));
        assert!(should_rollover(17_280_000, 1280, 17_280_000));
    }

    #[test]
    fn soft_rollover_waits_for_window_and_silence() {
        let limit = 540 * 32_000;
        let window_start = 510 * 32_000;
        assert!(!should_soft_rollover(
            window_start - 1,
            limit,
            ROLLOVER_SILENCE_MIN_BYTES
        ));
        assert!(!should_soft_rollover(
            window_start,
            limit,
            ROLLOVER_SILENCE_MIN_BYTES - 1
        ));
        assert!(should_soft_rollover(
            window_start,
            limit,
            ROLLOVER_SILENCE_MIN_BYTES
        ));
        // Fixture small limits skip soft rollover so byte boundaries stay exact.
        assert!(!should_soft_rollover(
            5_000,
            6_400,
            ROLLOVER_SILENCE_MIN_BYTES
        ));
    }

    #[test]
    fn rms_and_overlap_ring_handle_pcm_bounds() {
        let silent = vec![0u8; 640];
        assert_eq!(pcm_rms_i16(&silent), 0.0);
        let loud: Vec<u8> = (0..320).flat_map(|_| 4000_i16.to_le_bytes()).collect();
        assert!((pcm_rms_i16(&loud) - 4000.0).abs() < 1.0);

        let mut ring = std::collections::VecDeque::new();
        push_overlap(&mut ring, &[1, 2, 3, 4], 6);
        push_overlap(&mut ring, &[5, 6, 7, 8], 6);
        assert_eq!(ring.into_iter().collect::<Vec<_>>(), [3, 4, 5, 6, 7, 8]);
    }

    #[test]
    fn segmented_stitching_preserves_ambiguous_repetitions() -> anyhow::Result<()> {
        for repeated in ["哈哈", "好的好的", "no no"] {
            let mut text = repeated.to_owned();
            append_segment_text(&mut text, repeated)?;
            assert_eq!(text, format!("{repeated}\n{repeated}"));
        }
        Ok(())
    }

    #[test]
    fn segmented_usage_is_summed_recursively() {
        let mut total = json!({});
        merge_usage(
            &mut total,
            &json!({"input_tokens":10,"input_tokens_details":{"audio_tokens":8}}),
        );
        merge_usage(
            &mut total,
            &json!({"input_tokens":12,"output_tokens":3,"input_tokens_details":{"audio_tokens":9}}),
        );
        assert_eq!(
            total,
            json!({"input_tokens":22,"output_tokens":3,"input_tokens_details":{"audio_tokens":17}})
        );
    }

    #[test]
    fn recognition_context_turns_keeps_per_app_memory_when_scene_is_400_chars() {
        use super::{Arc, Config, CursorContext, Endpoints, Provider};
        use crate::context;
        let mut provider = Provider::new(
            Config::default(),
            vec![],
            "手工上下文",
            Endpoints::default(),
            None,
        );
        provider.scene = Arc::from("场".repeat(400));
        let memory = "个人语义记忆：\n- 当前应用（Xcode）焦点：语义记忆开发\n- 当前应用（Xcode）记忆：Omni（易误听为欧米）";
        provider.set_semantic_memory_block(Arc::from(memory));
        provider.set_cursor_context(Some(CursorContext {
            window_title: "semantic_memory.rs".into(),
            ..Default::default()
        }));
        provider.set_recent_turns(vec!["t1".into(), "t2".into(), "t3".into()]);

        let turns = provider.recognition_context_turns();
        assert_eq!(turns.len(), context::MAX_CONTEXT_TURNS);
        let texts: Vec<&str> = turns
            .iter()
            .map(|t| t["content"][0]["text"].as_str().unwrap())
            .collect();
        assert_eq!(texts[0].chars().count(), context::MAX_CONTEXT_TURN_CHARS);
        assert_eq!(texts[1], memory);
        assert!(texts[2].contains("semantic_memory.rs"));
        assert_eq!(&texts[3..], &["t2", "t3"]);
    }

    #[test]
    fn unified_omni_verbatim_rollover_and_whisper_specific_stage2_phonetic_hint() {
        use super::{
            Config, Endpoints, Provider, WHISPER_ROLLOVER_HARD_BYTES, WHISPER_ROLLOVER_SOFT_BYTES,
            update_rollover_noise_floor,
        };
        use crate::text::{self, PromptKind};

        // Unified default: all dictation uses qwen3.8-omni-flash-realtime verbatim + 18s/30s pause rollover.
        let default_cfg = Config::default();
        let baseline = Provider::new(default_cfg.clone(), vec![], "", Endpoints::default(), None);
        assert_eq!(baseline.model(), "qwen3.8-omni-flash-realtime");
        assert!(baseline.needs_second_stage_polish());
        assert!(!baseline.whisper_phonetic_hint_active());
        let baseline_system = text::build_prompt(&baseline.config, PromptKind::System, "", "");
        assert!(!baseline.polish_user_message("测试文本").contains("音频特征提示"));

        // Whisper audio preset keeps the exact same Omni model while activating Stage-2 phonetic repair hints.
        let mut whisper_cfg = Config::default();
        for (k, v) in crate::audio_profile::audio_preset_updates("whisper") {
            whisper_cfg.apply_update(&k, &v).unwrap();
        }
        let whisper_provider =
            Provider::new(whisper_cfg.clone(), vec![], "", Endpoints::default(), None);
        assert_eq!(whisper_provider.model(), "qwen3.8-omni-flash-realtime");
        assert!(whisper_provider.whisper_phonetic_hint_active());
        assert!(whisper_provider.needs_second_stage_polish());
        let session = whisper_provider.session_update();
        assert!(session["session"]["turn_detection"].is_null());
        assert!(
            session["session"]["instructions"]
                .as_str()
                .unwrap()
                .contains("只输出听写文本")
        );

        let policy = whisper_provider.rollover_policy().unwrap();
        assert_eq!(policy.soft_window_start, WHISPER_ROLLOVER_SOFT_BYTES);
        assert_eq!(policy.hard_bytes, WHISPER_ROLLOVER_HARD_BYTES);
        assert!(policy.vad_enabled);
        assert!(policy.adaptive_silence_floor);
        assert!(policy.max_silence_rms >= 800.0);

        // Adaptive noise floor handles boosted cafe pause (~550 RMS) without cutting speech (~1800 RMS).
        let mut floor = None;
        let pause_thr = update_rollover_noise_floor(&mut floor, 550.0, policy.max_silence_rms);
        assert!(550.0 < pause_thr && pause_thr < 1200.0);
        assert!(1800.0 >= pause_thr);

        // Stage-2 KV cache invariant: system prompt is byte-for-byte identical, phonetic hint lives in user message.
        let whisper_system =
            text::build_prompt(&whisper_provider.config, PromptKind::System, "", "");
        assert_eq!(whisper_system, baseline_system);
        let user_msg = whisper_provider.polish_user_message("测试气声");
        assert!(user_msg.contains("<context>"));
        assert!(user_msg.contains("b/p、d/t、g/k、v/f、z/s"));
        assert!(user_msg.ends_with("<transcript>\n测试气声\n</transcript>"));

        // Non-3.8 Omni keeps its own contract rollover policy.
        let mut legacy_omni_cfg = Config::default();
        legacy_omni_cfg
            .apply_update("asr.model", &json!("qwen3.5-omni-plus-realtime"))
            .unwrap();
        let legacy_provider =
            Provider::new(legacy_omni_cfg, vec![], "", Endpoints::default(), None);
        assert!(legacy_provider.rollover_policy().is_err());
    }

    #[test]
    fn speech_noise_threshold_is_decoupled_for_whisper_and_preserves_noisy_highpass() {
        use super::{Config, Endpoints, Provider};

        // Whisper preset triggers -0.25 on 3.1 ASR recognition_start.
        let mut whisper_cfg = Config::default();
        whisper_cfg
            .apply_update("asr.model", &json!("qwen-audio-3.1-asr-flash-message"))
            .unwrap();
        for (k, v) in crate::audio_profile::audio_preset_updates("whisper") {
            whisper_cfg.apply_update(&k, &v).unwrap();
        }
        let p = Provider::new(whisper_cfg, vec![], "", Endpoints::default(), None);
        assert_eq!(
            p.recognition_start("t1")["payload"]["parameters"]["speech_noise_threshold"],
            json!(-0.25)
        );

        // Noisy preset (highpass >= 260 Hz) still preserves +0.2 even with gain >= 6.0.
        let mut noisy_cfg = Config::default();
        noisy_cfg
            .apply_update("asr.model", &json!("qwen-audio-3.1-asr-flash-message"))
            .unwrap();
        for (k, v) in crate::audio_profile::audio_preset_updates("noisy") {
            noisy_cfg.apply_update(&k, &v).unwrap();
        }
        let p_noisy = Provider::new(noisy_cfg, vec![], "", Endpoints::default(), None);
        assert_eq!(
            p_noisy.recognition_start("t2")["payload"]["parameters"]["speech_noise_threshold"],
            json!(0.2)
        );

        // Manual gain >= 6.0 with highpass < 260 Hz activates -0.25.
        let mut manual_high_gain = Config::default();
        manual_high_gain
            .apply_update("asr.model", &json!("qwen-audio-3.1-asr-flash-message"))
            .unwrap();
        manual_high_gain
            .apply_update("audio.gain_mode", &json!("manual"))
            .unwrap();
        manual_high_gain
            .apply_update("audio.gain", &json!(6.0))
            .unwrap();
        let p_manual = Provider::new(manual_high_gain, vec![], "", Endpoints::default(), None);
        assert_eq!(
            p_manual.recognition_start("t3")["payload"]["parameters"]["speech_noise_threshold"],
            json!(-0.25)
        );

        // Normal automatic gain without whisper flags omits speech_noise_threshold override.
        let mut normal_auto = Config::default();
        normal_auto
            .apply_update("asr.model", &json!("qwen-audio-3.1-asr-flash-message"))
            .unwrap();
        let p_default = Provider::new(normal_auto, vec![], "", Endpoints::default(), None);
        assert!(
            p_default.recognition_start("t4")["payload"]["parameters"]
                .get("speech_noise_threshold")
                .is_none()
        );
    }

    #[test]
    fn omni_stage1_and_stage2_vision_screen_context_are_not_mutually_exclusive()
    -> anyhow::Result<()> {
        use super::{Config, Endpoints, Provider};

        let mut cfg = Config::default();
        cfg.apply_update("asr.model", &json!("qwen3.8-omni-flash-realtime"))?;
        cfg.apply_update("enable_polish", &json!(true))?;
        cfg.apply_update("llm.model", &json!("deepseek-v4.1-flash-1214"))?;
        cfg.apply_update("screen_context_enabled", &json!(true))?;

        let mut provider = Provider::new(cfg, vec![], "", Endpoints::default(), None);
        assert!(provider.supports_screen_context());
        assert!(provider.supports_stage2_screen_context());
        assert!(provider.supports_any_screen_context());

        provider.enable_screen_context()?;
        let jpeg = vocal_more_core::runtime::ScreenImage::from_jpeg(bytes::Bytes::from_static(&[
            0xff, 0xd8, 0xff, 0xe0, 0x00, 0x10,
        ]))?;
        provider.set_screen_image(Some(jpeg));
        assert!(provider.stage2_screen_image().is_some());
        provider.mark_stage1_screen_sent();
        assert!(provider.stage2_screen_image().is_none());
        Ok(())
    }
}

fn event_id() -> String {
    format!("event_{}", uuid::Uuid::new_v4().simple())
}
async fn send_json(socket: &mut Socket, value: Value) -> Result<()> {
    timeout(SEND_TIMEOUT, protocol::send(socket, value))
        .await
        .context("ASR event send timed out")?
}
fn pcm_message(pcm: &[u8], binary: bool) -> Message {
    if binary {
        Message::Binary(Bytes::copy_from_slice(pcm))
    } else {
        Message::Text(protocol::append_event_text(pcm).into())
    }
}

pub(crate) fn safe_code(value: &Value) -> String {
    value
        .as_str()
        .unwrap_or("provider_error")
        .chars()
        .filter(|ch| ch.is_ascii_alphanumeric() || "_.-".contains(*ch))
        .take(80)
        .collect()
}
#[derive(Debug)]
struct ProviderFailure {
    code: String,
}
impl std::fmt::Display for ProviderFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "ASR provider error: {}", self.code)
    }
}
impl std::error::Error for ProviderFailure {}

fn check_error(event: &Value) -> Result<()> {
    let code = if event["type"] == "error"
        || event["type"] == "conversation.item.input_audio_transcription.failed"
    {
        &event["error"]["code"]
    } else if event["header"]["event"] == "task-failed" {
        &event["header"]["error_code"]
    } else {
        return Ok(());
    };
    Err(ProviderFailure {
        code: code
            .as_u64()
            .map_or_else(|| safe_code(code), |number| number.to_string()),
    }
    .into())
}

#[derive(Default)]
struct TextChanges {
    partial: bool,
    raw: bool,
    usage: bool,
}

fn update_partial(partial: &mut String, prefix: &str, suffix: &str) -> bool {
    if partial.strip_prefix(prefix) == Some(suffix) {
        return false;
    }
    partial.clear();
    partial.push_str(prefix);
    partial.push_str(suffix);
    true
}

fn update_usage(usage: &mut Value, next: &Value) -> bool {
    if usage == next {
        return false;
    }
    usage.clone_from(next);
    true
}

#[derive(Default)]
struct RealtimeText {
    raw: String,
    response: protocol::ResponseText,
    partial: String,
    usage: Value,
    wants_response: bool,
    recognition: bool,
    completed: bool,
    final_items: std::collections::HashSet<String>,
}
impl RealtimeText {
    fn new(wants_response: bool, recognition: bool) -> Self {
        Self {
            wants_response,
            recognition,
            ..Default::default()
        }
    }
    fn result(&self) -> &str {
        if self.wants_response && !self.recognition {
            self.response.text()
        } else {
            &self.raw
        }
    }
    fn consume(&mut self, event: &Value, committed: bool) -> Result<TextChanges> {
        check_error(event)?;
        let mut changes = TextChanges::default();
        if self.recognition {
            match event["header"]["event"].as_str().unwrap_or("") {
                "result-generated" => {
                    let sentence = &event["payload"]["output"]["sentence"];
                    if sentence["heartbeat"] == true {
                        return Ok(changes);
                    }
                    let text = sentence["text"].as_str().unwrap_or("");
                    if sentence["sentence_end"] == true {
                        let id = sentence
                            .get("sentence_id")
                            .or_else(|| sentence.get("begin_time"))
                            .map(Value::to_string);
                        if id.is_none_or(|id| self.final_items.insert(id)) {
                            self.raw.push_str(text);
                            changes.raw = !text.is_empty();
                        }
                        changes.partial = update_partial(&mut self.partial, &self.raw, "");
                    } else {
                        changes.partial = update_partial(&mut self.partial, &self.raw, text);
                    }
                    if let Some(usage) = event["payload"].get("usage") {
                        changes.usage = update_usage(&mut self.usage, usage);
                    }
                }
                "task-finished" => {
                    ensure!(committed, "ASR finished before audio commit");
                    if let Some(usage) = event["payload"].get("usage").filter(|u| !u.is_null()) {
                        changes.usage = update_usage(&mut self.usage, usage);
                    }
                    self.completed = true;
                }
                _ => {}
            }
        } else {
            match event["type"].as_str().unwrap_or("") {
                "conversation.item.input_audio_transcription.text"
                | "conversation.item.input_audio_transcription.delta" => {
                    changes.partial = update_partial(
                        &mut self.partial,
                        event["text"]
                            .as_str()
                            .unwrap_or_else(|| event["delta"].as_str().unwrap_or("")),
                        event["stash"].as_str().unwrap_or(""),
                    );
                }
                "conversation.item.input_audio_transcription.completed" => {
                    let id = event.get("item_id").map(Value::to_string);
                    if id.is_none_or(|id| self.final_items.insert(id)) {
                        let text = event["transcript"].as_str().unwrap_or("");
                        self.raw.push_str(text);
                        changes.raw = !text.is_empty();
                    }
                    changes.partial = update_partial(&mut self.partial, &self.raw, "");
                    if committed && !self.wants_response {
                        self.completed = true;
                    }
                }
                "session.finished" => {
                    if self.raw.is_empty() {
                        let text = event["transcript"].as_str().unwrap_or("");
                        self.raw.push_str(text);
                        changes.raw = !text.is_empty();
                    }
                    if committed && !self.wants_response {
                        self.completed = true;
                    }
                }
                kind if committed && self.wants_response && kind.starts_with("response.") => {
                    self.response.consume(event)?;
                    if kind == "response.done" {
                        let response = &event["response"];
                        ensure!(
                            response["status"] == "completed" || response["status"].is_null(),
                            "ASR response did not complete"
                        );
                        ensure!(
                            !self.response.text().is_empty(),
                            "ASR returned an empty response"
                        );
                        self.completed = true;
                        changes.usage = update_usage(&mut self.usage, &response["usage"]);
                    }
                    changes.partial = update_partial(&mut self.partial, self.response.text(), "");
                }
                _ => {}
            }
        }
        ensure!(
            self.raw.len() <= MAX_TEXT_BYTES && self.partial.len() <= MAX_TEXT_BYTES,
            "ASR text exceeds size limit"
        );
        Ok(changes)
    }
}
