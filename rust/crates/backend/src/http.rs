// SPDX-License-Identifier: GPL-3.0-only
use crate::{
    catalog::asr_model,
    provider::{MAX_TEXT_BYTES, Provider, safe_code},
    text::{self, PromptKind},
    wave::{WavDataUrl, WaveChunks, append_file_segment, wav_data_url},
};
use anyhow::{Context, Result, bail, ensure};
use futures_util::{StreamExt, stream};
use serde::{
    Deserialize, Serialize, Serializer,
    ser::{SerializeMap, SerializeSeq},
};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, VecDeque},
    ops::Range,
    path::Path,
    sync::{Arc, LazyLock, Mutex},
    time::Duration,
};
use tokio::time::{Instant, timeout_at};
use tokio_util::sync::CancellationToken;
use vocal_more_core::runtime::FINISH_OPERATION_BUDGET;

const MAX_EVENT_BYTES: usize = 1024 * 1024;
const MULTIMODAL: &str = "/api/v1/services/aigc/multimodal-generation/generation";
const COMPATIBLE_CHAT: &str = "/compatible-mode/v1/chat/completions";
pub const INLINE_REFINE_MODEL: &str = "deepseek-v4.1-flash-1214";
pub type TextCallback = Arc<dyn Fn(&str) + Send + Sync>;

pub(crate) fn semantic_memory_uses_low_reasoning(model: &str) -> bool {
    crate::catalog::llm_model(model).is_some_and(|m| m["supports_reasoning_effort"] == true)
        || model == "qwen4-max"
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Completion {
    pub text: String,
    pub model: String,
    pub usage: Value,
    pub inline_polished: bool,
    pub parts: Vec<Value>,
}

type ClientKey = (bool, Option<String>);

#[derive(Default)]
pub(crate) struct HttpClientPool(Mutex<VecDeque<(ClientKey, reqwest::Client)>>);

const MAX_HTTP_CLIENTS: usize = 16;
const TERMINAL_USAGE_WINDOW: Duration = Duration::from_millis(15);

impl HttpClientPool {
    pub(crate) fn shared() -> Arc<Self> {
        static POOL: LazyLock<Arc<HttpClientPool>> = LazyLock::new(Arc::default);
        POOL.clone()
    }

    fn client(&self, fixture: bool, proxy: Option<&str>) -> Result<reqwest::Client> {
        let key = (fixture, proxy.map(str::to_owned));
        if let Some(client) = Self::cached(&mut self.0.lock().unwrap(), &key) {
            return Ok(client);
        }
        let mut builder = reqwest::Client::builder()
            .use_preconfigured_tls(vocal_more_core::protocol::tls_config()?)
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(10))
            .read_timeout(Duration::from_secs(90))
            .timeout(Duration::from_secs(120))
            .pool_max_idle_per_host(4)
            .pool_idle_timeout(Duration::from_secs(90))
            .tcp_keepalive(Duration::from_secs(30));
        if fixture {
            builder = builder.no_proxy();
        } else if let Some(proxy) = proxy {
            builder = builder.proxy(reqwest::Proxy::all(proxy)?);
        }
        let client = builder.build()?;
        let mut clients = self.0.lock().unwrap();
        if let Some(existing) = Self::cached(&mut clients, &key) {
            return Ok(existing);
        }
        let evicted = (clients.len() == MAX_HTTP_CLIENTS).then(|| clients.pop_front());
        clients.push_back((key, client.clone()));
        drop(clients);
        drop(evicted);
        Ok(client)
    }

    fn cached(
        clients: &mut VecDeque<(ClientKey, reqwest::Client)>,
        key: &ClientKey,
    ) -> Option<reqwest::Client> {
        let position = clients.iter().position(|(cached, _)| cached == key)?;
        let entry = clients.remove(position).unwrap();
        let client = entry.1.clone();
        clients.push_back(entry);
        Some(client)
    }
}

#[derive(Clone, Copy)]
struct ResponseMode {
    streaming: bool,
    compatible: bool,
}

// Serialize the regular request envelope, streaming Base64 only at the
// designated audio field. Large audio strings never exist outside the body.
#[derive(Clone, Copy)]
struct FileRequest<'a> {
    value: &'a Value,
    audio_field: &'a Value,
    audio: &'a WavDataUrl<'a>,
}

impl Serialize for FileRequest<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        if std::ptr::eq(self.value, self.audio_field) {
            return serializer.collect_str(self.audio);
        }
        match self.value {
            Value::Object(fields) => {
                let mut map = serializer.serialize_map(Some(fields.len()))?;
                for (key, value) in fields {
                    map.serialize_entry(key, &Self { value, ..*self })?;
                }
                map.end()
            }
            Value::Array(values) => {
                let mut seq = serializer.serialize_seq(Some(values.len()))?;
                for value in values {
                    seq.serialize_element(&Self { value, ..*self })?;
                }
                seq.end()
            }
            value => value.serialize(serializer),
        }
    }
}

impl Provider {
    fn http_client(&self) -> Result<reqwest::Client> {
        self.http_pool.client(
            self.endpoints.fixture,
            self.config
                .get("network.proxy_url")
                .as_str()
                .filter(|value| !value.is_empty()),
        )
    }

    pub async fn probe_model(&self, model: &str, cancel: &CancellationToken) -> Result<()> {
        let client = self.http_client()?;
        let payload = json!({"model":model,"input":{"messages":[{"role":"user","content":[{"text":"Reply with OK."}]}]},
            "parameters":{"enable_thinking":false,"max_tokens":1}});
        let mut request = client
            .post(format!("{}{MULTIMODAL}", self.http_base_url()))
            .timeout(Duration::from_secs(10))
            .json(&payload);
        if let Some(key) = self.api_key()? {
            request = request.bearer_auth(key);
        }
        tokio::select! {
            _=cancel.cancelled()=>bail!("model check cancelled"),
            response=request.send()=>{
                let response=response.map_err(|_|anyhow::anyhow!("Model check connection or response timed out"))?;
                // Availability is an HTTP admission check. The intentional
                // one-token output may end with finish_reason=length.
                ensure!(response.status().is_success(),"provider HTTP {}",response.status().as_u16());Ok(())
            }
        }
    }
    pub fn fallback_model(&self) -> String {
        if self.model_info()["transport"] != "realtime_ws" {
            return self.model().into();
        }
        if let Some(model) = self.model().strip_suffix("-realtime")
            && asr_model(model).is_some_and(|m| m["transport"] == "omni_offline")
        {
            return model.into();
        }
        self.model_info()["fallback_model"]
            .as_str()
            .unwrap_or("qwen3-asr-flash")
            .into()
    }

    pub async fn transcribe_file(
        &self,
        path: &Path,
        model: &str,
        cancel: &CancellationToken,
        partial: Option<TextCallback>,
    ) -> Result<Completion> {
        self.transcribe_file_until(
            path,
            model,
            cancel,
            partial,
            None,
            Instant::now() + FINISH_OPERATION_BUDGET,
        )
        .await
    }

    pub(crate) async fn transcribe_file_until(
        &self,
        path: &Path,
        model: &str,
        cancel: &CancellationToken,
        partial: Option<TextCallback>,
        range: Option<Range<u64>>,
        deadline: Instant,
    ) -> Result<Completion> {
        ensure!(
            Instant::now() < deadline,
            "file transcription deadline exceeded"
        );
        tokio::select! {
            biased;
            _ = cancel.cancelled() => bail!("file transcription cancelled"),
            result = timeout_at(deadline, self.transcribe_chunks(path, model, cancel, partial, range, deadline)) =>
                result.context("file transcription deadline exceeded")?,
        }
    }

    async fn transcribe_chunks(
        &self,
        path: &Path,
        model: &str,
        cancel: &CancellationToken,
        partial: Option<TextCallback>,
        range: Option<Range<u64>>,
        deadline: Instant,
    ) -> Result<Completion> {
        let info = asr_model(model).context("unknown file transcription model")?;
        ensure!(
            info["transport"] == "omni_offline" || info["transport"] == "short_file",
            "model requires realtime transport"
        );
        let path = path.to_owned();
        let chunks = tokio::task::spawn_blocking(move || {
            let mut chunks = WaveChunks::open(&path)?;
            if let Some(range) = range {
                chunks.restrict_bytes(range)?;
            }
            Ok::<_, anyhow::Error>(chunks)
        })
        .await??;
        let mut result = Completion {
            model: model.into(),
            inline_polished: info["handles_inline_polish"] == true
                && self.config.get("enable_polish") == true,
            ..Default::default()
        };
        let omni = info["transport"] == "omni_offline";
        let provider = self.clone();
        let model_owned = model.to_owned();
        let read_cancel = cancel.clone();
        let payloads = stream::unfold(Some(chunks), move |state| {
            let provider = provider.clone();
            let model = model_owned.clone();
            let read_cancel = read_cancel.clone();
            async move {
                let mut chunks = state?;
                if read_cancel.is_cancelled() {
                    return None;
                }
                let next = tokio::task::spawn_blocking(move || {
                    let Some(pcm) = chunks.next_chunk()? else {
                        return Ok(None);
                    };
                    let seconds = pcm.len() as f64 / 32000.0;
                    let payload = provider.file_request_body(&model, &pcm, omni)?;
                    Ok::<_, anyhow::Error>(Some((seconds, payload, chunks)))
                })
                .await;
                match next {
                    Ok(Ok(Some((seconds, payload, chunks)))) => {
                        Some((Ok((seconds, payload)), Some(chunks)))
                    }
                    Ok(Ok(None)) => None,
                    Ok(Err(error)) => Some((Err(error), None)),
                    Err(error) => Some((Err(error.into()), None)),
                }
            }
        })
        .boxed();
        let callback = &partial;
        let responses = payloads
            .enumerate()
            .map(|(index, payload)| async move {
                let (seconds, payload) = payload?;
                let response = if omni {
                    // Only the first chunk streams live. Later chunks can complete
                    // out of order, so publish them when the ordered buffer yields.
                    self.request_body(
                        "/compatible-mode/v1/chat/completions",
                        payload,
                        ResponseMode {
                            streaming: true,
                            compatible: true,
                        },
                        cancel,
                        deadline,
                        if index == 0 { callback.clone() } else { None },
                    )
                    .await?
                } else {
                    self.request_body(
                        MULTIMODAL,
                        payload,
                        ResponseMode {
                            streaming: false,
                            compatible: false,
                        },
                        cancel,
                        deadline,
                        None,
                    )
                    .await?
                };
                Ok::<_, anyhow::Error>((index, seconds, response))
            })
            .buffer_unordered(2);
        let mut pending = BTreeMap::new();
        let mut next = 0;
        let mut text_bytes = 0;
        futures_util::pin_mut!(responses);
        while let Some(completed) = responses.next().await {
            let (index, seconds, completed) = completed?;
            text_bytes += completed.text.len();
            ensure!(
                text_bytes <= MAX_TEXT_BYTES,
                "transcription exceeds size limit"
            );
            pending.insert(index, (seconds, completed));
            while let Some((seconds, completed)) = pending.remove(&next) {
                result
                    .parts
                    .push(json!({"model":model,"audio_seconds":seconds,"usage":completed.usage}));
                result.usage = completed.usage;
                append_file_segment(&mut result.text, &completed.text);
                ensure!(
                    result.text.len() <= MAX_TEXT_BYTES,
                    "transcription exceeds size limit"
                );
                if omni
                    && next > 0
                    && let Some(callback) = &partial
                {
                    callback(&result.text);
                }
                next += 1;
            }
        }
        ensure!(!cancel.is_cancelled(), "file transcription cancelled");
        if result.inline_polished {
            result.text = text::structured(&result.text, &self.config);
        }
        ensure!(
            result.text.len() <= MAX_TEXT_BYTES,
            "transcription exceeds size limit"
        );
        Ok(result)
    }

    pub fn short_file_request(&self, model: &str, pcm: &[u8]) -> Result<Value> {
        Ok(self.short_file_payload(
            model,
            Value::String(wav_data_url("data:audio/wav;base64,", pcm)?),
        ))
    }

    fn short_file_payload(&self, model: &str, audio: Value) -> Value {
        let info = asr_model(model);
        if info.is_some_and(|m| m["protocol"] == "qwen_audio_http") {
            let mut messages = self.recognition_context_turns();
            let mut message = json!({"role":"user","content":[{"type":"input_audio","input_audio":{"data":null}}]});
            message["content"][0]["input_audio"]["data"] = audio;
            messages.push(message);
            let mut parameters = json!({
                "format": "wav",
                "sample_rate": 16000
            });
            let vocabulary =
                self.build_vocabulary(info.is_some_and(|m| m["supports_super_hotwords"] == true));
            if !vocabulary.is_empty() {
                parameters["vocabulary"] = Value::Object(vocabulary);
            }
            if self.config.get("asr.language") != "auto" {
                parameters["language_hints"] = json!([self.config.get("asr.language")]);
            }
            if info.is_some_and(|m| m["supports_native_disfluency_removal"] == true)
                && self.config.get("enable_polish") == true
                && !self.needs_second_stage_polish()
            {
                parameters["disfluency_removal_enabled"] = json!(true);
            }
            return json!({
                "model": model,
                "input": {"messages": messages},
                "parameters": parameters
            });
        }
        let corpus = self.corpus();
        let mut messages = Vec::new();
        let context = [self.scene.as_ref(), corpus.as_str()]
            .into_iter()
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>()
            .join("\n");
        if !context.is_empty() {
            messages.push(json!({"role":"system","content":[{"text":context}]}));
        }
        let mut message = json!({"role":"user","content":[{"audio":null}]});
        message["content"][0]["audio"] = audio;
        messages.push(message);
        let mut options = json!({"enable_itn":true});
        if self.config.get("asr.language") != "auto" {
            options["language"] = self.config.get("asr.language").clone();
        }
        json!({"model":model,"input":{"messages":messages},"parameters":{"result_format":"message","asr_options":options}})
    }

    pub fn omni_request(&self, model: &str, pcm: &[u8]) -> Result<Value> {
        Ok(self.omni_payload(model, Value::String(wav_data_url("data:;base64,", pcm)?)))
    }

    fn omni_payload(&self, model: &str, audio: Value) -> Value {
        let prompt = if self.config.get("enable_polish") == true {
            self.prompt(PromptKind::Inline)
        } else if !self.scene.is_empty()
            || !self.semantic_memory_block.is_empty()
            || self.cursor_context.is_some()
            || !self.recent_turns.is_empty()
        {
            self.prompt(PromptKind::Native)
        } else {
            "请将以下音频准确转录为文字，直接输出转录结果。".into()
        };
        let mut payload = json!({"model":model,"messages":[{"role":"system","content":prompt},{"role":"user","content":[{"type":"input_audio","input_audio":{"data":null,"format":"wav"}}]}],"modalities":["text"],"stream":true,"stream_options":{"include_usage":true}});
        payload["messages"][1]["content"][0]["input_audio"]["data"] = audio;
        payload
    }

    fn file_request_body(&self, model: &str, pcm: &[u8], omni: bool) -> Result<Vec<u8>> {
        let payload = if omni {
            self.omni_payload(model, Value::Null)
        } else {
            self.short_file_payload(model, Value::Null)
        };
        let (audio_field, prefix) = if omni {
            (
                payload.pointer("/messages/1/content/0/input_audio/data"),
                "data:;base64,",
            )
        } else {
            let content = payload["input"]["messages"]
                .as_array()
                .and_then(|messages| messages.last())
                .and_then(|message| message.pointer("/content/0"))
                .context("file ASR body has no user message")?;
            (
                content
                    .pointer("/input_audio/data")
                    .or_else(|| content.get("audio")),
                "data:audio/wav;base64,",
            )
        };
        let audio_field = audio_field.context("file ASR body has no audio field")?;
        let audio = WavDataUrl::new(prefix, pcm)?;
        let envelope_bytes = serde_json::to_vec(&payload)?.len();
        let mut body = Vec::with_capacity(audio.length() + envelope_bytes);
        serde_json::to_writer(
            &mut body,
            &FileRequest {
                value: &payload,
                audio_field,
                audio: &audio,
            },
        )?;
        Ok(body)
    }

    pub fn polish_request(&self, text: &str, _stream: bool) -> Value {
        let llm = &self.config.0["llm"];
        let system = self.prompt_with_transcript(PromptKind::System, Some(text));
        json!({"model":llm["model"],"input":{"messages":[{"role":"system","content":[{"text":system}]},{"role":"user","content":[{"text":text}]}]},
            "parameters":{"enable_thinking":llm["enable_thinking"],"temperature":llm["temperature"],"max_tokens":llm["max_tokens"],"incremental_output":true}})
    }

    pub fn inline_refine_request(&self, text: &str) -> Value {
        let llm = &self.config.0["llm"];
        let system = self.prompt_with_transcript(PromptKind::System, Some(text));
        json!({
            "model": INLINE_REFINE_MODEL,
            "messages": [
                {"role": "system", "content": system},
                {"role": "user", "content": text},
            ],
            "temperature": 0.0,
            "max_tokens": llm["max_tokens"],
            "enable_thinking": false,
            "stream": true,
            "stream_options": {"include_usage": true},
        })
    }

    pub(crate) async fn refine_inline_until(
        &self,
        normalized: &str,
        cancel: &CancellationToken,
        partial: Option<TextCallback>,
        deadline: Instant,
    ) -> Result<Completion> {
        if normalized.trim().is_empty() {
            return Ok(Completion {
                text: normalized.into(),
                ..Default::default()
            });
        }
        ensure!(
            Instant::now() < deadline,
            "text polishing deadline exceeded"
        );
        let body = serde_json::to_vec(&self.inline_refine_request(normalized))?;
        let mut response = timeout_at(
            deadline,
            self.request_body(
                COMPATIBLE_CHAT,
                body,
                ResponseMode {
                    streaming: true,
                    compatible: true,
                },
                cancel,
                deadline,
                partial,
            ),
        )
        .await
        .context("text polishing deadline exceeded")??;
        response.text = text::structured(&response.text, &self.config);
        ensure!(
            !response.text.trim().is_empty(),
            "provider returned empty polished text"
        );
        response.model = INLINE_REFINE_MODEL.into();
        Ok(response)
    }

    pub async fn polish(
        &self,
        text: &str,
        cancel: &CancellationToken,
        partial: Option<TextCallback>,
    ) -> Result<Completion> {
        let normalized = self.compiled_dict.normalize(text);
        self.polish_normalized(&normalized, cancel, partial).await
    }

    pub(crate) async fn polish_normalized(
        &self,
        normalized: &str,
        cancel: &CancellationToken,
        partial: Option<TextCallback>,
    ) -> Result<Completion> {
        self.polish_normalized_until(
            normalized,
            cancel,
            partial,
            Instant::now() + FINISH_OPERATION_BUDGET,
        )
        .await
    }

    pub(crate) async fn polish_normalized_until(
        &self,
        normalized: &str,
        cancel: &CancellationToken,
        partial: Option<TextCallback>,
        deadline: Instant,
    ) -> Result<Completion> {
        if normalized.trim().is_empty() {
            return Ok(Completion {
                text: normalized.into(),
                ..Default::default()
            });
        }
        ensure!(
            Instant::now() < deadline,
            "text polishing deadline exceeded"
        );
        let body = serde_json::to_vec(&self.polish_request(normalized, true))?;
        let mut response = timeout_at(
            deadline,
            self.request_body(
                MULTIMODAL,
                body,
                ResponseMode {
                    streaming: true,
                    compatible: false,
                },
                cancel,
                deadline,
                partial,
            ),
        )
        .await
        .context("text polishing deadline exceeded")??;
        response.text = text::structured(&response.text, &self.config);
        ensure!(
            !response.text.trim().is_empty(),
            "provider returned empty polished text"
        );
        response.model = self.config.get("llm.model").as_str().unwrap().into();
        Ok(response)
    }

    pub(crate) async fn call_semantic_memory_llm(
        &self,
        model: &str,
        messages: Vec<Value>,
        cancel: &CancellationToken,
    ) -> Result<Completion> {
        let use_low_reasoning = semantic_memory_uses_low_reasoning(model);
        let parameters = if use_low_reasoning {
            json!({
                "enable_thinking": true,
                "reasoning_effort": "low",
                "max_tokens": 2048,
                "result_format": "message",
            })
        } else {
            json!({
                "temperature": 0.1,
                "enable_thinking": false,
                "max_tokens": 1024,
                "result_format": "message",
            })
        };
        let payload = json!({
            "model": model,
            "input": {
                "messages": messages,
            },
            "parameters": parameters,
        });
        let body = serde_json::to_vec(&payload)?;
        let mut completion = self
            .request_body(
                MULTIMODAL,
                body,
                ResponseMode {
                    streaming: false,
                    compatible: false,
                },
                cancel,
                Instant::now() + Duration::from_secs(45),
                None,
            )
            .await?;
        completion.model = model.into();
        Ok(completion)
    }

    pub(crate) async fn call_embeddings(
        &self,
        texts: &[String],
        cancel: &CancellationToken,
    ) -> Result<Vec<Vec<f32>>> {
        if texts.is_empty() {
            return Ok(Vec::new());
        }
        let client = self.http_client()?;
        let key = self
            .api_key()?
            .context("DashScope API key is required for embeddings")?;
        let url = format!("{}/compatible-mode/v1/embeddings", self.http_base_url());
        let mut all = Vec::with_capacity(texts.len());
        for chunk in texts.chunks(crate::embedding::MAX_DASHSCOPE_EMBED_BATCH) {
            let payload = json!({
                "model": crate::embedding::EMBEDDING_MODEL,
                "input": chunk,
                "dimensions": crate::embedding::EMBEDDING_DIMS,
                "encoding_format": "float",
            });
            let response = tokio::select! {
                _ = cancel.cancelled() => bail!("embedding request cancelled"),
                res = client
                    .post(&url)
                    .bearer_auth(key)
                    .timeout(Duration::from_secs(15))
                    .json(&payload)
                    .send() => res.context("failed to request DashScope embeddings")?,
            };
            let status = response.status();
            let body: Value = tokio::select! {
                _ = cancel.cancelled() => bail!("embedding response cancelled"),
                res = response.json() => res.context("failed to decode embeddings JSON")?,
            };
            ensure!(
                status.is_success(),
                "DashScope embeddings returned HTTP {}",
                status.as_u16()
            );
            let vectors = crate::embedding::parse_embeddings_response(&body, chunk.len())?;
            all.extend(vectors);
        }
        Ok(all)
    }

    pub async fn request_json(
        &self,
        path: &str,
        payload: Value,
        stream: bool,
        compatible: bool,
        cancel: &CancellationToken,
        partial: Option<TextCallback>,
    ) -> Result<Completion> {
        self.request_body(
            path,
            serde_json::to_vec(&payload)?,
            ResponseMode {
                streaming: stream,
                compatible,
            },
            cancel,
            Instant::now() + FINISH_OPERATION_BUDGET,
            partial,
        )
        .await
    }

    async fn request_body(
        &self,
        path: &str,
        body: Vec<u8>,
        mode: ResponseMode,
        cancel: &CancellationToken,
        deadline: Instant,
        partial: Option<TextCallback>,
    ) -> Result<Completion> {
        ensure!(
            matches!(path, MULTIMODAL | "/compatible-mode/v1/chat/completions"),
            "unsupported provider API path"
        );
        ensure!(
            Instant::now() < deadline,
            "provider request deadline exceeded"
        );
        let client = self.http_client()?;
        let compatible = mode.compatible;
        let remaining = deadline.saturating_duration_since(Instant::now());
        ensure!(!remaining.is_zero(), "provider request deadline exceeded");
        let mut request = client
            .post(format!("{}{path}", self.http_base_url()))
            .timeout(remaining)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(body);
        if let Some(key) = self.api_key()? {
            request = request.bearer_auth(key);
        }
        if mode.streaming && !compatible {
            request = request.header("X-DashScope-SSE", "enable");
        }
        tokio::select! {
            biased;
            _ = cancel.cancelled() => bail!("provider request cancelled"),
            result = async {
                let response = request.send().await.map_err(|_|anyhow::anyhow!("provider connection or response timed out"))?;
                ensure!(response.status().is_success(),"provider HTTP {}",response.status().as_u16());
                let sse = response.headers().get("content-type").and_then(|v|v.to_str().ok()).is_some_and(|v| v.contains("text/event-stream"));
                let mut bytes = response.bytes_stream();
                let mut result = Completion::default();
                if !sse {
                    let mut body = Vec::new();
                    while let Some(chunk) = bytes.next().await {
                        let chunk = chunk.map_err(|_|anyhow::anyhow!("provider response interrupted"))?;
                        ensure!(body.len()+chunk.len() <= MAX_EVENT_BYTES,"provider response exceeds size limit"); body.extend_from_slice(&chunk);
                    }
                    let value: Value = serde_json::from_slice(&body).context("provider returned invalid JSON")?;
                    check_http_error(&value)?;
                    let choice = choices(&value,compatible);
                    completed_finish_reason(choice)?;
                    result.text = extract_content(&choice["message"]["content"]);
                    result.usage = value["usage"].clone();
                } else {
                    let mut decoder = SseDecoder::default();
                    let mut terminal = None;
                    'response: loop {
                        let next = if let Some(deadline) = terminal {
                            tokio::time::timeout_at(deadline, bytes.next()).await.ok().flatten()
                        } else {
                            bytes.next().await
                        };
                        let Some(chunk) = next else { break };
                        let chunk = match chunk {
                            Ok(chunk) => chunk,
                            Err(_) if terminal.is_some() => break,
                            Err(_) => bail!("provider stream interrupted"),
                        };
                        for line in chunk.split_inclusive(|byte| *byte == b'\n') {
                            let event = match decoder.push_line(line) {
                                Ok(Some(event)) => event,
                                Ok(None) => continue,
                                Err(_) if terminal.is_some() => break 'response,
                                Err(error) => return Err(error),
                            };
                            let Some(value) = event else {
                                terminal.get_or_insert_with(|| deadline.min(Instant::now() + TERMINAL_USAGE_WINDOW));
                                if !result.usage.is_null() {
                                    break 'response;
                                }
                                continue;
                            };
                            let choice = choices(&value, compatible);
                            if terminal.is_some() {
                                if choice.is_null() && value["code"].is_null()
                                    && let Some(usage) = value.get("usage").filter(|u| !u.is_null())
                                {
                                    result.usage = usage.clone();
                                    break 'response;
                                }
                                continue;
                            }
                            check_http_error(&value)?;
                            let text = extract_content(if compatible { &choice["delta"]["content"] } else { &choice["message"]["content"] });
                            ensure!(result.text.len()+text.len() <= MAX_TEXT_BYTES,"provider text exceeds size limit");
                            result.text.push_str(&text);
                            if !text.is_empty() && let Some(callback) = &partial { callback(&result.text); }
                            if let Some(usage) = value.get("usage").filter(|u| !u.is_null()) { result.usage = usage.clone(); }
                            if completed_finish_reason(choice)?
                                || (matches!(value["type"].as_str(), Some("response.completed" | "response.done" | "message_stop" | "message.completed"))
                                    && matches!(value["response"]["status"].as_str(), None | Some("completed")))
                            {
                                terminal = Some(deadline.min(Instant::now() + TERMINAL_USAGE_WINDOW));
                                if !result.usage.is_null() {
                                    break 'response;
                                }
                            }
                        }
                    }
                    if terminal.is_none() {
                        decoder.finish()?;
                        bail!("provider stream closed before completion");
                    }
                }
                ensure!(result.text.len() <= MAX_TEXT_BYTES,"provider text exceeds size limit");
                result.text = result.text.trim().into();
                Ok(result)
            } => result,
        }
    }
}

fn check_http_error(value: &Value) -> Result<()> {
    if value.get("error").is_some() {
        bail!("provider error: {}", safe_code(&value["error"]["code"]));
    }
    if value.get("code").is_some_and(|c| !c.is_null() && c != "") {
        bail!("provider error: {}", safe_code(&value["code"]));
    }
    Ok(())
}
fn choices(value: &Value, compatible: bool) -> &Value {
    if compatible {
        &value["choices"][0]
    } else {
        &value["output"]["choices"][0]
    }
}
fn completed_finish_reason(choice: &Value) -> Result<bool> {
    let Some(reason) = choice["finish_reason"]
        .as_str()
        .filter(|reason| !reason.is_empty() && *reason != "null")
    else {
        return Ok(false);
    };
    ensure!(
        reason == "stop",
        "provider output did not complete: {}",
        safe_code(&json!(reason))
    );
    Ok(true)
}
fn extract_content(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        Value::Array(items) => items
            .iter()
            .map(|item| {
                item.as_str()
                    .or_else(|| item["text"].as_str())
                    .unwrap_or("")
            })
            .collect(),
        _ => String::new(),
    }
}

#[derive(Default)]
pub struct SseDecoder {
    pending: Vec<u8>,
    event: String,
}
impl SseDecoder {
    pub fn push(&mut self, bytes: &[u8]) -> Result<Vec<Option<Value>>> {
        bytes
            .split_inclusive(|byte| *byte == b'\n')
            .filter_map(|line| self.push_line(line).transpose())
            .collect()
    }

    fn push_line(&mut self, chunk: &[u8]) -> Result<Option<Option<Value>>> {
        let complete = chunk.last() == Some(&b'\n');
        let content = &chunk[..chunk.len() - usize::from(complete)];
        ensure!(
            self.pending.len() + self.event.len() + content.len() <= MAX_EVENT_BYTES,
            "SSE event exceeds size limit"
        );
        self.pending.extend_from_slice(content);
        if !complete {
            return Ok(None);
        }
        let line = std::str::from_utf8(&self.pending)
            .context("invalid UTF-8 in SSE event")?
            .trim_end_matches('\r');
        let mut frame = None;
        if line.is_empty() {
            let data = self.event.trim();
            if data == "[DONE]" {
                frame = Some(None);
            } else if !data.is_empty() {
                frame = Some(Some(
                    serde_json::from_str(data).context("invalid SSE JSON")?,
                ));
            }
            self.event.clear();
        } else if let Some(data) = line.strip_prefix("data:") {
            self.event.push_str(data.strip_prefix(' ').unwrap_or(data));
            self.event.push('\n');
        }
        self.pending.clear();
        Ok(frame)
    }
    pub fn finish(&self) -> Result<()> {
        ensure!(
            self.pending.is_empty() && self.event.trim().is_empty(),
            "truncated SSE event"
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_client_pool_reuses_keys_and_keeps_proxy_and_fixture_separate() -> Result<()> {
        let pool = HttpClientPool::default();
        const PROXY: &str = "socks5://127.0.0.1:8080";
        for _ in 0..2 {
            pool.client(true, Some(PROXY))?;
            pool.client(false, Some(PROXY))?;
            pool.client(false, None)?;
        }
        assert_eq!(pool.0.lock().unwrap().len(), 3);
        assert!(Arc::ptr_eq(
            &HttpClientPool::shared(),
            &HttpClientPool::shared()
        ));
        Ok(())
    }

    #[test]
    fn client_pool_evicts_the_least_recently_used_configuration() -> Result<()> {
        let pool = HttpClientPool::default();
        let proxy = |port| format!("socks5://127.0.0.1:{port}");
        for port in 8000..8016 {
            pool.client(false, Some(&proxy(port)))?;
        }
        pool.client(false, Some(&proxy(8000)))?;
        pool.client(false, Some(&proxy(8016)))?;
        let clients = pool.0.lock().unwrap();
        assert_eq!(clients.len(), MAX_HTTP_CLIENTS);
        assert!(clients.iter().any(|(key, _)| key.1 == Some(proxy(8000))));
        assert!(clients.iter().all(|(key, _)| key.1 != Some(proxy(8001))));
        Ok(())
    }

    #[test]
    fn sse_keeps_partial_utf8_and_enforces_the_per_event_limit() -> Result<()> {
        let event = concat!(r#"data: {"text":"词"}"#, "\r\n\r\n").as_bytes();
        let split = event.iter().position(|&byte| byte >= 128).unwrap() + 1;
        let mut decoder = SseDecoder::default();
        assert!(decoder.push(&event[..split])?.is_empty());
        assert_eq!(
            decoder.push(&event[split..])?,
            vec![Some(json!({"text":"词"}))]
        );
        let mut comment = vec![b'x'; MAX_EVENT_BYTES + 1];
        comment[0] = b':';
        assert!(decoder.push(&comment[..MAX_EVENT_BYTES])?.is_empty());
        assert!(decoder.push(&comment[MAX_EVENT_BYTES..]).is_err());
        assert!(decoder.push(b"\n")?.is_empty());
        decoder.finish()
    }
}
