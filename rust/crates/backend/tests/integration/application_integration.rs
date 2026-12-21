use anyhow::{Context, Result, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use std::{
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::{Notify, broadcast},
    time::{sleep, timeout},
};
use tokio_tungstenite::{
    accept_hdr_async,
    tungstenite::{
        Message,
        handshake::server::{Request, Response},
    },
};
use vocal_more_backend::{
    application::{Application, Options},
    catalog::CONTRACT,
    provider::Endpoints,
};

struct Fixture {
    http: String,
    ws: String,
    requests: Arc<Mutex<Vec<Value>>>,
    sessions: Arc<Mutex<Vec<Value>>>,
    ws_messages: Arc<Mutex<Vec<Value>>>,
    fail_ws: Arc<AtomicBool>,
    stream_sentence: Arc<AtomicBool>,
    stall: Arc<AtomicBool>,
    arrived: Arc<Notify>,
    classification_gate: Arc<Mutex<Option<Arc<Notify>>>>,
    classification_failures: Arc<AtomicUsize>,
    semantic_memory_gate: Arc<Mutex<Option<Arc<Notify>>>>,
    semantic_memory_dream_gate: Arc<Mutex<Option<Arc<Notify>>>>,
    semantic_memory_malformed: Arc<AtomicBool>,
    tasks: Vec<tokio::task::JoinHandle<()>>,
}
impl Drop for Fixture {
    fn drop(&mut self) {
        for task in &self.tasks {
            task.abort();
        }
    }
}
async fn request(stream: &mut TcpStream) -> Result<(String, Value)> {
    let mut bytes = vec![];
    let mut buffer = [0u8; 4096];
    let end;
    loop {
        let n = stream.read(&mut buffer).await?;
        ensure!(n > 0, "request closed");
        bytes.extend_from_slice(&buffer[..n]);
        ensure!(bytes.len() < 2 * 1024 * 1024, "oversized request");
        if let Some(index) = bytes.windows(4).position(|w| w == b"\r\n\r\n") {
            end = index + 4;
            break;
        }
    }
    let headers = String::from_utf8(bytes[..end].to_vec())?;
    ensure!(!headers.to_lowercase().contains("authorization:"));
    let length: usize = headers
        .lines()
        .find_map(|l| {
            l.to_lowercase()
                .strip_prefix("content-length:")
                .map(|s| s.trim().parse())
        })
        .context("missing content length")??;
    while bytes.len() < end + length {
        let n = stream.read(&mut buffer).await?;
        ensure!(n > 0);
        bytes.extend_from_slice(&buffer[..n]);
    }
    Ok((headers, serde_json::from_slice(&bytes[end..end + length])?))
}
impl Fixture {
    async fn new() -> Result<Self> {
        let http = TcpListener::bind("127.0.0.1:0").await?;
        let ws = TcpListener::bind("127.0.0.1:0").await?;
        let mut fixture = Self {
            http: format!("http://{}", http.local_addr()?),
            ws: format!("ws://{}", ws.local_addr()?),
            requests: Arc::new(Mutex::new(vec![])),
            sessions: Arc::new(Mutex::new(vec![])),
            ws_messages: Arc::new(Mutex::new(vec![])),
            fail_ws: Arc::new(AtomicBool::new(false)),
            stream_sentence: Arc::new(AtomicBool::new(false)),
            stall: Arc::new(AtomicBool::new(false)),
            arrived: Arc::new(Notify::new()),
            classification_gate: Arc::default(),
            classification_failures: Arc::default(),
            semantic_memory_gate: Arc::default(),
            semantic_memory_dream_gate: Arc::default(),
            semantic_memory_malformed: Arc::new(AtomicBool::new(false)),
            tasks: vec![],
        };
        let requests = fixture.requests.clone();
        let stall = fixture.stall.clone();
        let arrived = fixture.arrived.clone();
        let classification_gate = fixture.classification_gate.clone();
        let classification_failures = fixture.classification_failures.clone();
        let semantic_memory_gate = fixture.semantic_memory_gate.clone();
        let semantic_memory_dream_gate = fixture.semantic_memory_dream_gate.clone();
        let semantic_memory_malformed = fixture.semantic_memory_malformed.clone();
        fixture.tasks.push(tokio::spawn(async move {
            let mut clients=tokio::task::JoinSet::new();
            loop {tokio::select!{client=http.accept()=>{let Ok((mut stream,_))=client else{break};let requests=requests.clone();let stall=stall.clone();let arrived=arrived.clone();let classification_gate=classification_gate.clone();let classification_failures=classification_failures.clone();let semantic_memory_gate=semantic_memory_gate.clone();let semantic_memory_dream_gate=semantic_memory_dream_gate.clone();let semantic_memory_malformed=semantic_memory_malformed.clone();
                clients.spawn(async move {
                    let (headers,payload)=request(&mut stream).await.unwrap();requests.lock().unwrap().push(payload.clone());arrived.notify_one();
                    if stall.load(Ordering::Relaxed){let mut byte=[0];let _=stream.read(&mut byte).await;return}
                    let classify=payload["model"]==vocal_more_backend::learning::LEARNING_MODEL && payload["response_format"]["type"]=="json_object";
                    if classify && classification_failures.fetch_update(Ordering::Relaxed, Ordering::Relaxed,
                        |remaining| remaining.checked_sub(1)).is_ok()
                    {
                        let _=stream.write_all(b"HTTP/1.1 429 Too Many Requests\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
                        return;
                    }
                    let compatible=headers.contains("compatible-mode");
                    let system_text = payload["input"]["messages"][0]["content"][0]["text"]
                        .as_str()
                        .unwrap_or("");
                    let user_text = payload["input"]["messages"][1]["content"][0]["text"]
                        .as_str()
                        .unwrap_or("");
                    let is_micro = system_text.contains("应用记忆台账整理器");
                    let is_dream = system_text.contains("跨应用深度记忆整理器");
                    let is_semantic_memory = is_micro || is_dream;
                    let gate = if classify {
                        classification_gate.lock().unwrap().clone()
                    } else if is_dream {
                        semantic_memory_dream_gate
                            .lock()
                            .unwrap()
                            .clone()
                            .or_else(|| semantic_memory_gate.lock().unwrap().clone())
                    } else if is_micro {
                        semantic_memory_gate.lock().unwrap().clone()
                    } else {
                        None
                    };
                    if let Some(gate) = gate { gate.notified().await; }
                    let text=if classify {json!({"decision":"add","term":"GitHub","aliases":["github"],"term_type":"proper_name","confidence":0.02}).to_string()}
                        else if is_semantic_memory && semantic_memory_malformed.load(Ordering::Relaxed) {
                            "this is not valid json".into()
                        }
                        else if is_micro {
                            let parsed_input: Option<Value> = user_text
                                .find('{')
                                .and_then(|idx| serde_json::from_str(&user_text[idx..]).ok());
                            let signal_ids: Vec<String> = parsed_input
                                .as_ref()
                                .and_then(|v| v["signals"].as_array())
                                .map(|arr| {
                                    arr.iter()
                                        .filter_map(|s| s["id"].as_str().map(str::to_owned))
                                        .collect()
                                })
                                .unwrap_or_default();
                            if user_text.contains("com.app.beta") {
                                json!({
                                    "focus": [
                                        {"text": "Beta 应用专属焦点", "confidence": "high", "anchor": "window_title", "evidence_signal_ids": signal_ids}
                                    ],
                                    "durable": [
                                        {"kind": "term", "text": "BetaOnlyTerm", "confidence": "high", "anchor": "window_title", "evidence_signal_ids": signal_ids}
                                    ]
                                }).to_string()
                            } else if user_text.contains("com.app.unanchored") {
                                json!({
                                    "focus": [
                                        {"text": "Rust 文本生成调试", "confidence": "high", "anchor": "dictation_only", "evidence_signal_ids": signal_ids}
                                    ],
                                    "durable": [
                                        {"kind": "term", "text": "Rust 文本", "confidence": "high", "anchor": "dictation_only", "evidence_signal_ids": signal_ids}
                                    ]
                                }).to_string()
                            } else {
                                json!({
                                    "focus": [
                                        {"text": "Vocal More 语义记忆开发", "confidence": "high", "anchor": "window_title", "evidence_signal_ids": signal_ids},
                                        {"text": "未印证的中置信猜测话题", "confidence": "medium", "anchor": "dictation_only", "evidence_signal_ids": signal_ids}
                                    ],
                                    "durable": [
                                        {"kind": "correction_hint", "text": "Omni（易误听为欧米）", "confidence": "high", "anchor": "window_title", "evidence_signal_ids": signal_ids}
                                    ]
                                }).to_string()
                            }
                        }
                        else if is_dream {
                            let parsed_input: Option<Value> = user_text
                                .find('{')
                                .and_then(|idx| serde_json::from_str(&user_text[idx..]).ok());
                            let source_apps: Vec<String> = parsed_input
                                .as_ref()
                                .and_then(|v| v["apps"].as_array())
                                .into_iter()
                                .flatten()
                                .filter_map(|a| a["app_bundle_id"].as_str().map(str::to_owned))
                                .collect();
                            json!({
                                "global_profile": [
                                    {"kind": "domain", "text": "Rust 与 GPUI 桌面语音输入法开发", "source_apps": source_apps},
                                    {"kind": "style_preference", "text": "专有名词保留英文原文", "source_apps": source_apps}
                                ],
                                "retire_focus": []
                            }).to_string()
                        }
                        else if matches!(payload["model"].as_str(), Some("qwen3.5-plus" | "qwen3.8-flash" | "qwen3.8-max" | "qwen4-max" | "deepseek-v4.1-flash-1214")) {
                            let compat_user = payload["messages"][1]["content"].to_string();
                            if compat_user.contains("Rust") || user_text.contains("Rust") {
                                "润色后的Rust文本".into()
                            } else {
                                "润色后的rust文本".into()
                            }
                        }else{"文件里的rust文本".into()};
                    let usage = if is_semantic_memory {
                        json!({"input_tokens":1200,"output_tokens":200})
                    } else {
                        json!({"input_tokens":40,"output_tokens":8})
                    };
                    let (content_type, body) = if headers.contains("/embeddings") {
                        let count = payload["input"].as_array().map_or(1, Vec::len);
                        let data: Vec<Value> = (0..count)
                            .map(|index| json!({"index": index, "embedding": [1.0, 0.0, 0.0]}))
                            .collect();
                        ("application/json", json!({"data": data}).to_string())
                    } else if compatible && payload["stream"] == true {
                        let sse = format!(
                            "data: {}\r\n\r\ndata: {}\r\n\r\ndata: [DONE]\r\n\r\n",
                            json!({"choices":[{"delta":{"content":text},"finish_reason":"stop"}]}),
                            json!({"choices":[],"usage":usage}),
                        );
                        ("text/event-stream", sse)
                    } else if compatible {
                        (
                            "application/json",
                            json!({"choices":[{"message":{"content":text},"finish_reason":"stop"}],"usage":usage}).to_string(),
                        )
                    } else {
                        (
                            "application/json",
                            json!({"output":{"choices":[{"message":{"content":[{"text":text}]},"finish_reason":"stop"}]},"usage":usage}).to_string(),
                        )
                    };
                    let response=format!("HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",body.len());
                    let _=stream.write_all(response.as_bytes()).await;
                });},_=clients.join_next(),if !clients.is_empty()=>{}}
            }
        }));
        let broken = fixture.fail_ws.clone();
        let stream_sentence = fixture.stream_sentence.clone();
        let sessions = fixture.sessions.clone();
        let ws_messages = fixture.ws_messages.clone();
        fixture.tasks.push(tokio::spawn(async move {
            let mut clients=tokio::task::JoinSet::new();
            loop {tokio::select!{client=ws.accept()=>{let Ok((stream,_))=client else{break};let broken=broken.clone();let sessions=sessions.clone();let ws_messages=ws_messages.clone();
                let mut send_sentence = stream_sentence.load(Ordering::Relaxed);
                clients.spawn(async move {
                    let mut socket=accept_hdr_async(stream,|r:&Request,response:Response|{assert!(!r.headers().contains_key("authorization"));Ok(response)}).await.unwrap();
                    let first=socket.next().await.unwrap().unwrap();let first:Value=serde_json::from_str(first.to_text().unwrap()).unwrap();
                    sessions.lock().unwrap().push(first.clone());
                    ws_messages.lock().unwrap().push(first.clone());
                    let recognition=first["header"]["action"]=="run-task";let task=first["header"]["task_id"].clone();
                    let ready=if recognition {json!({"header":{"event":"task-started","task_id":task}})}else{json!({"type":"session.updated"})};
                    socket.send(Message::Text(ready.to_string().into())).await.unwrap();
                    while let Some(Ok(message))=socket.next().await {
                        if broken.load(Ordering::Relaxed) && (message.is_binary() || message.to_text().is_ok_and(|t|t.contains("input_audio_buffer.append"))) {
                            let _=socket.send(Message::Text(json!({"type":"error","error":{"code":"FixtureNetworkDown"}}).to_string().into())).await;break
                        }
                        if recognition && message.is_binary() && send_sentence {
                            send_sentence = false;
                            let sentence = json!({"header":{"event":"result-generated","task_id":task},"payload":{"output":{"sentence":{"sentence_end":true,"sentence_id":1,"text":"已识别的句子"}}}});
                            if socket.send(Message::Text(sentence.to_string().into())).await.is_err(){return}
                        }
                        let Ok(raw)=message.to_text() else{continue};let Ok(value)=serde_json::from_str::<Value>(raw) else{continue};
                        ws_messages.lock().unwrap().push(value.clone());
                        let replies=if value["type"]=="input_audio_buffer.commit" {vec![json!({"type":"conversation.item.input_audio_transcription.completed","item_id":"final","transcript":"原始的rust文本"})]}
                            else if value["type"]=="response.create" {vec![json!({"type":"response.done","response":{"status":"completed","output":[{"content":[{"type":"text","text":"生成的rust文本"}]}],"usage":{"input_tokens":20,"output_tokens":6}}})]}
                            else if value["header"]["action"]=="finish-task" {vec![json!({"header":{"event":"result-generated","task_id":task},"payload":{"output":{"sentence":{"sentence_end":true,"sentence_id":1,"text":"原始的rust文本"}}}}),json!({"header":{"event":"task-finished","task_id":task}})]}
                            else{vec![]};
                        for reply in replies {if socket.send(Message::Text(reply.to_string().into())).await.is_err(){return}}
                    }
                });},_=clients.join_next(),if !clients.is_empty()=>{}}
            }
        }));
        Ok(fixture)
    }
    fn options(&self, path: &Path) -> Result<Options> {
        let mut options = Options::new(path.into());
        options.endpoints = Endpoints::loopback(&self.http, &self.ws)?;
        options.allow_test_sources = true;
        options.environment_key = Some("synthetic-secret-must-never-leave-process".into());
        Ok(options)
    }
    async fn app(&self, path: &Path) -> Result<Application> {
        Application::open(self.options(path)?).await
    }
}
async fn event(events: &mut broadcast::Receiver<Value>, method: &str) -> Result<Value> {
    timeout(Duration::from_secs(5), async {
        loop {
            let event = events.recv().await?;
            if event["method"] == method {
                return Ok::<_, anyhow::Error>(event["params"].clone());
            }
        }
    })
    .await?
}
async fn idle(app: &Application) -> Result<()> {
    timeout(Duration::from_secs(4), async {
        loop {
            if app.call("status", json!({})).await?["state"] == "idle" {
                return Ok::<_, anyhow::Error>(());
            }
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await?
}
async fn audio(app: &Application) -> Result<Value> {
    let started = app
        .call("start", json!({"source":{"kind":"stream"}}))
        .await?;
    finish_stream(app, &started["generation"]).await?;
    Ok(started)
}

async fn finish_stream(app: &Application, generation: &Value) -> Result<()> {
    for _ in 0..5 {
        app.call(
            "append",
            json!({"generation":generation,"pcm_base64":STANDARD.encode(vec![1u8;1280])}),
        )
        .await?;
    }
    app.call("finish", json!({})).await?;
    Ok(())
}

#[tokio::test]
async fn every_shipped_model_runs_through_application_dictionary_history_and_paste() -> Result<()> {
    let fixture = Fixture::new().await?;
    let temp = tempfile::tempdir()?;
    let app = fixture.app(temp.path()).await?;
    let mut events = app.subscribe();
    app.call("add_dict_entry", json!({"term":"Rust","aliases":["rust"]}))
        .await?;
    for model in CONTRACT["all_asr_models"].as_array().unwrap() {
        app.call("set_config", json!({"key":"asr.model","value":model["id"]}))
            .await?;
        let started = audio(&app).await?;
        let result = event(&mut events, "final_result").await?;
        assert_eq!(result["generation"], started["generation"]);
        assert_eq!(result["audio_discontinuity"], false);
        assert_eq!(result["partial"], false);
        let text = result["text"].as_str().unwrap();
        assert!(text.contains("Rust"), "{model}: {result}");
        let paste = event(&mut events, "paste_requested").await?;
        assert_eq!(paste["text"], result["text"]);
        let claim = app
            .call("claim_paste", json!({"token":paste["token"]}))
            .await?;
        assert_eq!(claim["text"], result["text"]);
        assert_eq!(
            app.call("claim_paste", json!({"token":paste["token"]}))
                .await?["cancelled"],
            true
        );
        idle(&app).await?;
        let history = app.call("list_recordings", json!({})).await?;
        let record = &history[0];
        assert_eq!(record["status"], "success");
        assert_eq!(record["transcript"], result["text"]);
        assert_eq!(record["final_text"], result["text"]);
        assert_eq!(record["raw_text"], result["raw_text"]);
        assert_eq!(record["duration_seconds"], 0.2);
        assert!(record["billing"].is_object());
    }
    assert_eq!(
        app.call("list_recordings", json!({}))
            .await?
            .as_array()
            .unwrap()
            .len(),
        CONTRACT["all_asr_models"].as_array().unwrap().len()
    );
    app.call("shutdown", json!({})).await?;
    Ok(())
}

#[tokio::test]
async fn dictation_scene_is_persisted_and_snapshotted_for_realtime_and_fallback() -> Result<()> {
    let fixture = Fixture::new().await?;
    let temp = tempfile::tempdir()?;
    let app = fixture.app(temp.path()).await?;
    let mut events = app.subscribe();
    let description = "我在玩《巫师 3》，会提到杰洛特和昆特牌。";

    app.call(
        "set_asr_model",
        json!({"model":"qwen3.5-omni-flash-realtime"}),
    )
    .await?;
    app.call("set_config", json!({"key":"enable_polish","value":false}))
        .await?;
    app.call(
        "save_dictation_scene",
        json!({"name":"巫师 3","description":description}),
    )
    .await?;
    assert!(
        app.call(
            "save_dictation_scene",
            json!({"name":"无效","description":"词".repeat(401)})
        )
        .await
        .is_err()
    );
    let config = app.call("get_config", json!({})).await?;
    let scene_id = &config["asr"]["scenes"]["entries"][0]["id"];
    assert!(config["asr"]["scenes"]["active_id"].is_null());
    app.call("select_dictation_scene", json!({"id":scene_id}))
        .await?;
    assert_eq!(
        vocal_more_backend::config::ConfigRepository::open(&temp.path().join("config.yaml"))?
            .config
            .scenes()
            .active()
            .unwrap()
            .description,
        description
    );

    let started = app
        .call(
            "start",
            json!({"source":{"kind":"stream"},"context":"本地应用语境"}),
        )
        .await?;
    // The next selection must not affect the session in progress or its recovery.
    app.call("select_dictation_scene", json!({"id":null}))
        .await?;
    for _ in 0..5 {
        app.call("append", json!({"generation":started["generation"],"pcm_base64":STANDARD.encode(vec![1u8;1280])})).await?;
    }
    app.call("finish", json!({})).await?;
    let result = event(&mut events, "final_result").await?;
    assert_eq!(result["raw_text"], "生成的rust文本");
    let session = fixture.sessions.lock().unwrap()[0].clone();
    let instructions = session["session"]["instructions"].as_str().unwrap();
    assert!(instructions.contains(description));
    assert!(instructions.contains("本地应用语境"));
    assert!(instructions.contains("不要复述场景"));
    idle(&app).await?;

    audio(&app).await?;
    let result = event(&mut events, "final_result").await?;
    assert_eq!(result["raw_text"], "原始的rust文本");
    assert!(fixture.sessions.lock().unwrap()[1]["session"]["instructions"].is_null());
    idle(&app).await?;

    app.call(
        "set_asr_model",
        json!({"model":"qwen-audio-3.0-asr-flash-streaming"}),
    )
    .await?;
    app.call("select_dictation_scene", json!({"id":scene_id}))
        .await?;
    fixture.fail_ws.store(true, Ordering::Relaxed);
    audio(&app).await?;
    event(&mut events, "final_result").await?;
    assert_eq!(
        fixture.sessions.lock().unwrap()[2]["payload"]["input"]["context"][0]["content"][0]["text"],
        description
    );
    assert!(
        fixture.requests.lock().unwrap()[0]["input"]["messages"][0]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains(description)
    );
    idle(&app).await?;

    app.call("delete_dictation_scene", json!({"id":scene_id}))
        .await?;
    assert!(
        app.call("select_dictation_scene", json!({"id":scene_id}))
            .await
            .is_err()
    );
    let config = app.call("get_config", json!({})).await?;
    assert_eq!(
        config["asr"]["scenes"],
        json!({"entries":[],"active_id":null})
    );
    app.call("shutdown", json!({})).await?;
    Ok(())
}

#[tokio::test]
async fn broken_realtime_falls_back_without_losing_audio_and_retry_is_independent() -> Result<()> {
    let fixture = Fixture::new().await?;
    fixture.fail_ws.store(true, Ordering::Relaxed);
    let temp = tempfile::tempdir()?;
    let app = fixture.app(temp.path()).await?;
    app.call(
        "set_asr_model",
        json!({"model":"qwen-audio-3.1-asr-flash-message"}),
    )
    .await?;
    let mut events = app.subscribe();
    audio(&app).await?;
    let result = event(&mut events, "final_result").await?;
    assert!(result["raw_text"].as_str().unwrap().contains("文件"));
    idle(&app).await?;
    let record = app.call("list_recordings", json!({})).await?[0].clone();
    assert_eq!(
        app.call("retry_transcription", json!({"id":record["id"]}))
            .await?["status"],
        "accepted"
    );
    event(&mut events, "retry_completed").await?;
    {
        let requests = fixture.requests.lock().unwrap();
        assert_eq!(requests.len(), 3);
        assert!(
            requests[1]["messages"][1]["content"].is_string()
                || requests[1]["input"]["messages"][1]["content"][0]["text"].is_string(),
            "unpolished fallback needs the secondary polish stage"
        );
        assert_eq!(requests[2]["model"], "qwen3.5-omni-plus");
    }
    app.call("shutdown", json!({})).await?;
    Ok(())
}

#[tokio::test]
async fn fallback_file_transcription_runs_stage2_polish_under_option_b() -> Result<()> {
    let fixture = Fixture::new().await?;
    fixture.fail_ws.store(true, Ordering::Relaxed);
    let dir = tempfile::tempdir()?;
    let app = fixture.app(dir.path()).await?;
    app.call(
        "set_asr_model",
        json!({"model":"qwen3.5-omni-plus-realtime"}),
    )
    .await?;
    app.call("set_config", json!({"key":"enable_polish","value":true}))
        .await?;
    let mut events = app.subscribe();
    audio(&app).await?;
    let result = event(&mut events, "final_result").await?;
    assert!(!result["billing"]["polish"].is_null());
    let requests = fixture.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0]["model"], "qwen3.5-omni-plus");
    assert_eq!(requests[1]["model"], "deepseek-v4.1-flash-1214");
    app.close().await
}

#[tokio::test]
async fn result_delivery_skips_sync_commit_journal_and_persists_history_async() -> Result<()> {
    let fixture = Fixture::new().await?;
    let dir = tempfile::tempdir()?;
    let app = fixture.app(dir.path()).await?;
    let mut events = app.subscribe();
    let started = app
        .call("start", json!({"source":{"kind":"stream"}}))
        .await?;
    let id = started["recording_id"]
        .as_str()
        .context("missing recording ID")?;
    // Even if a pre-existing directory collides with the legacy commit journal path,
    // dictation delivers immediately and persists history asynchronously without error.
    std::fs::create_dir(
        dir.path()
            .join("recordings")
            .join(format!("{id}.commit.json")),
    )?;
    for _ in 0..5 {
        app.call(
            "append",
            json!({"generation":started["generation"],"pcm_base64":STANDARD.encode([7; 1280])}),
        )
        .await?;
    }
    app.call("finish", json!({})).await?;
    let result = event(&mut events, "final_result").await?;
    let paste = event(&mut events, "paste_requested").await?;
    assert_eq!(result["text"], paste["text"]);
    let durable = event(&mut events, "result_durable").await?;
    assert_eq!(durable["recording_id"], id);
    assert_eq!(durable["generation"], started["generation"]);
    assert_eq!(durable["durable"], true);
    app.close().await?;
    while let Ok(frame) = events.try_recv() {
        assert_ne!(frame["method"], "result_durable");
        assert_ne!(frame["method"], "paste_requested");
    }
    Ok(())
}

#[tokio::test]
async fn delete_rejects_active_offline_result_producer() -> Result<()> {
    let fixture = Fixture::new().await?;
    fixture.stall.store(true, Ordering::Relaxed);
    let dir = tempfile::tempdir()?;
    let app = fixture.app(dir.path()).await?;
    app.call("set_asr_model", json!({"model":"qwen3.5-omni-plus"}))
        .await?;
    let started = audio(&app).await?;
    timeout(Duration::from_secs(5), fixture.arrived.notified()).await?;
    let id = &started["recording_id"];
    let error = app
        .call("delete_recording", json!({"id":id}))
        .await
        .unwrap_err();
    assert!(error.to_string().contains("still processing"));
    app.call("cancel", json!({})).await?;
    idle(&app).await?;
    assert_eq!(
        app.call("delete_recording", json!({"id":id})).await?["ok"],
        true
    );
    app.close().await?;
    let app = fixture.app(dir.path()).await?;
    assert_eq!(app.call("list_recordings", json!({})).await?, json!([]));
    app.close().await
}

#[tokio::test]
async fn archive_overflow_reports_failed_history_without_fallback_or_paste() -> Result<()> {
    use tokio_util::sync::CancellationToken;
    use vocal_more_core::BLOCK_BYTES;

    const PREFIX_BYTES: usize = 3 * BLOCK_BYTES;
    let fixture = Fixture::new().await?;
    let temp = tempfile::tempdir()?;
    let release = CancellationToken::new();
    let _release_on_drop = release.clone().drop_guard();
    let mut options = fixture.options(temp.path())?;
    options.stall_first_archive_write_for_test(PREFIX_BYTES as u32, release.clone());
    let app = Application::open(options).await?;
    app.call("set_config", json!({"key":"auto_paste","value":true}))
        .await?;
    app.call(
        "set_asr_model",
        json!({"model":"qwen3-asr-flash-realtime-2026-02-10"}),
    )
    .await?;
    let mut events = app.subscribe();
    let started = app
        .call("start", json!({"source":{"kind":"stream"}}))
        .await?;
    let id = started["recording_id"].as_str().context("recording ID")?;
    for _ in 0..4 {
        app.call(
            "append",
            json!({"generation":started["generation"],"pcm_base64":STANDARD.encode([7; BLOCK_BYTES])}),
        )
        .await?;
    }
    let archive_error = timeout(Duration::from_secs(3), async {
        loop {
            let core = app.call("status", json!({})).await?["core"].clone();
            if let Some(error) = core["archive_error"].as_str() {
                assert_eq!(core["phase"], "finishing");
                assert_eq!(core["observed_pcm_bytes"], 4 * BLOCK_BYTES);
                assert_eq!(core["sealed_pcm_bytes"], 0);
                return Ok::<_, anyhow::Error>(error.to_owned());
            }
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await??;
    assert!(archive_error.contains("archive byte budget exhausted"));
    release.cancel();

    let failure = timeout(Duration::from_secs(5), async {
        loop {
            let message = events.recv().await?;
            match message["method"].as_str() {
                Some("final_result" | "paste_requested") => {
                    anyhow::bail!("truncated recording was delivered: {message}")
                }
                Some("error") => return Ok(message["params"].clone()),
                _ => {}
            }
        }
    })
    .await??;
    assert_eq!(failure["recording_id"], id);
    assert_eq!(failure["message"], archive_error);
    idle(&app).await?;
    app.call("flush_recording_saves", json!({})).await?;
    let core = app.call("status", json!({})).await?["core"].clone();
    assert_eq!(core["phase"], "failed");
    assert_eq!(core["sealed_pcm_bytes"], PREFIX_BYTES);
    assert_eq!(core["archive_error"], archive_error);
    let recordings = temp.path().join("recordings");
    let index: Value =
        serde_json::from_slice(&tokio::fs::read(recordings.join("history.json")).await?)?;
    let row = &index["recordings"][0];
    assert_eq!(row["id"], id);
    assert_eq!(row["status"], "failed");
    assert_eq!(row["error"], archive_error);
    assert!(row["transcript"].is_null());
    let wav = tokio::fs::read(recordings.join(format!("{id}.wav"))).await?;
    assert_eq!(&wav[44..], &[7; PREFIX_BYTES]);

    app.call("shutdown", json!({})).await?;
    while let Ok(message) = events.try_recv() {
        assert_ne!(message["method"], "final_result");
        assert_ne!(message["method"], "paste_requested");
    }
    assert!(fixture.requests.lock().unwrap().is_empty());
    Ok(())
}

#[tokio::test]
async fn application_close_waits_past_the_archive_progress_notice() -> Result<()> {
    use tokio_util::sync::CancellationToken;

    let fixture = Fixture::new().await?;
    let temp = tempfile::tempdir()?;
    let release = CancellationToken::new();
    let _release_on_drop = release.clone().drop_guard();
    let mut options = fixture.options(temp.path())?;
    options.stall_first_archive_write_for_test(1024, release.clone());
    let app = Application::open(options).await?;
    app.call("set_asr_model", json!({"model":"qwen3.5-omni-plus"}))
        .await?;
    let started = app
        .call("start", json!({"source":{"kind":"stream"}}))
        .await?;
    let pcm = [1, 0, 2, 0, 3, 0];
    app.call(
        "append",
        json!({"generation":started["generation"],"pcm_base64":STANDARD.encode(pcm)}),
    )
    .await?;
    timeout(Duration::from_secs(2), async {
        loop {
            let core = app.call("status", json!({})).await?["core"].clone();
            if core["observed_pcm_bytes"] == pcm.len() {
                assert_eq!(core["archived_pcm_bytes"], 0);
                return Ok::<_, anyhow::Error>(());
            }
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await??;

    let mut close = Box::pin(app.close());
    assert!(
        timeout(Duration::from_millis(5200), &mut close)
            .await
            .is_err()
    );
    release.cancel();
    timeout(Duration::from_secs(2), close).await??;
    let id = started["recording_id"].as_str().context("recording ID")?;
    let wav = tokio::fs::read(temp.path().join("recordings").join(format!("{id}.wav"))).await?;
    assert_eq!(&wav[44..], &pcm);
    Ok(())
}

#[tokio::test]
async fn archive_seal_failure_does_not_publish_a_final_paste() -> Result<()> {
    use vocal_more_core::BLOCK_BYTES;

    let fixture = Fixture::new().await?;
    fixture.stream_sentence.store(true, Ordering::Relaxed);
    let temp = tempfile::tempdir()?;
    let app = fixture.app(temp.path()).await?;
    app.call("set_mode", json!({"mode":"realtime_long"}))
        .await?;
    for key in ["auto_paste", "streaming_paste"] {
        app.call("set_config", json!({"key":key,"value":true}))
            .await?;
    }
    app.call(
        "set_asr_model",
        json!({"model":"qwen-audio-3.1-asr-flash-streaming"}),
    )
    .await?;
    let mut events = app.subscribe();
    let started = app
        .call("start", json!({"source":{"kind":"stream"}}))
        .await?;
    let generation = &started["generation"];
    for _ in 0..5 {
        app.call(
            "append",
            json!({"generation":generation,"pcm_base64":STANDARD.encode([7; BLOCK_BYTES])}),
        )
        .await?;
    }
    let partial = event(&mut events, "partial_result").await?;
    assert_eq!(partial["text"], "已识别的句子");
    assert_eq!(
        app.call("snapshot", json!({})).await?["pending_pastes"],
        json!([])
    );

    let id = started["recording_id"].as_str().context("recording ID")?;
    tokio::fs::create_dir(temp.path().join("recordings").join(format!("{id}.wav"))).await?;
    app.call("finish", json!({"generation":generation})).await?;
    let failed = event(&mut events, "error").await?;
    assert!(
        failed["message"]
            .as_str()
            .unwrap()
            .contains("recording seal failed")
    );
    idle(&app).await?;
    assert_eq!(
        app.call("status", json!({})).await?["core"]["archive_error"],
        failed["message"]
    );
    assert_eq!(
        app.call("snapshot", json!({})).await?["pending_pastes"],
        json!([])
    );
    while let Ok(frame) = events.try_recv() {
        assert_ne!(frame["method"], "paste_requested");
    }
    assert!(app.close().await.is_err());
    Ok(())
}

#[tokio::test]
async fn cancel_stalled_processing_keeps_commands_responsive_and_discards_paste() -> Result<()> {
    let fixture = Fixture::new().await?;
    fixture.stall.store(true, Ordering::Relaxed);
    let temp = tempfile::tempdir()?;
    let app = fixture.app(temp.path()).await?;
    let mut events = app.subscribe();
    app.call(
        "set_config",
        json!({"key":"asr.model","value":"qwen3.5-omni-plus"}),
    )
    .await?;
    let started = audio(&app).await?;
    timeout(Duration::from_secs(3), fixture.arrived.notified()).await?;
    timeout(
        Duration::from_millis(500),
        app.call("set_config", json!({"key":"ui.language","value":"en"})),
    )
    .await??;
    timeout(Duration::from_millis(500), app.call("cancel", json!({}))).await??;
    idle(&app).await?;
    assert!(
        app.call(
            "append",
            json!({"generation":started["generation"],"pcm_base64":STANDARD.encode([0,0])})
        )
        .await
        .is_err()
    );
    while let Ok(message) = events.try_recv() {
        assert_ne!(message["method"], "final_result");
        assert_ne!(message["method"], "paste_requested");
    }
    fixture.stall.store(false, Ordering::Relaxed);
    audio(&app).await?;
    event(&mut events, "final_result").await?;
    app.call("shutdown", json!({})).await?;
    Ok(())
}

#[tokio::test]
async fn settings_restart_model_check_and_learning_use_only_rust_services() -> Result<()> {
    let fixture = Fixture::new().await?;
    let temp = tempfile::tempdir()?;
    let app = fixture.app(temp.path()).await?;
    let mut events = app.subscribe();
    app.call(
        "ui_action",
        json!({"action":"setConfig","key":"api_key","value":"synthetic-key"}),
    )
    .await?;
    app.call("ui_action",json!({"action":"syncFormState","state":{"api_key":"","ui":{"language":"en"},"dictionary_learning":{"enabled":true}}})).await?;
    assert_eq!(app.call("get_config", json!({})).await?["api_key"], "");
    app.call("ui_action", json!({"action":"checkDashScopeModels"}))
        .await?;
    let models = event(&mut events, "model_check_complete").await?;
    let models = models.as_array().unwrap();
    assert_eq!(models.len(), 1);
    assert_eq!(models[0]["family"], "asr");
    assert_eq!(models[0]["model"], "qwen3.8-omni-flash-realtime");
    assert_eq!(models[0]["status"], "ok");
    // Prefiltered edits (filler deletion & numeric version bump) must resolve
    // locally without sending any HTTP request to the classifier model.
    let requests_before_prefilter = fixture.requests.lock().unwrap().len();
    app.call("submit_correction",json!({"evidence":{"raw_text":"嗯今天开会","pasted_text":"嗯今天开会","baseline_text":"嗯今天开会","edited_text":"今天开会","recording_id":"r-pre-1","observation_id":"o-pre-1","app_name":"Notes","app_bundle_id":"com.apple.Notes"}})).await?;
    app.call("submit_correction",json!({"evidence":{"raw_text":"qwen3.5","pasted_text":"qwen3.5","baseline_text":"qwen3.5","edited_text":"qwen3.7","recording_id":"r-pre-2","observation_id":"o-pre-2","app_name":"Notes","app_bundle_id":"com.apple.Notes"}})).await?;
    timeout(Duration::from_secs(4), async {
        loop {
            let records = app.call("get_dictionary_learning", json!({})).await?;
            let list = records.as_array().unwrap();
            if list.len() >= 2 && list.iter().all(|r| r["status"] == "ignored") {
                break;
            }
            sleep(Duration::from_millis(10)).await;
        }
        Ok::<_, anyhow::Error>(())
    })
    .await??;
    assert_eq!(
        fixture.requests.lock().unwrap().len(),
        requests_before_prefilter,
        "prefiltered filler/version edits must not call the remote model"
    );

    app.call("submit_correction",json!({"evidence":{"raw_text":"github","pasted_text":"github","baseline_text":"github","edited_text":"GitHub","recording_id":"r1","observation_id":"o1","app_name":"Cursor","app_bundle_id":"com.todesktop.230313mzl4w4u92"}})).await?;
    let summary = event(&mut events, "dictionary_learning_summary").await?;
    assert_eq!(
        summary["terms"],
        json!(["GitHub"]),
        "single-candidate auto-learning must emit summary notification"
    );
    timeout(Duration::from_secs(4), async {
        loop {
            if app
                .call("get_dictionary", json!({}))
                .await?
                .as_array()
                .unwrap()
                .iter()
                .any(|d| d["term"] == "GitHub")
            {
                break;
            }
            sleep(Duration::from_millis(10)).await;
        }
        Ok::<_, anyhow::Error>(())
    })
    .await??;
    let classify_req = fixture
        .requests
        .lock()
        .unwrap()
        .iter()
        .find(|req| req["model"] == vocal_more_backend::learning::LEARNING_MODEL)
        .cloned()
        .expect("classifier request sent");
    assert_eq!(classify_req["enable_thinking"], false);
    assert_eq!(classify_req["response_format"]["type"], "json_object");
    let user_payload: Value =
        serde_json::from_str(classify_req["messages"][1]["content"].as_str().unwrap())?;
    assert_eq!(user_payload["changed_before"], "gith");
    assert_eq!(user_payload["changed_after"], "GitH");
    assert_eq!(user_payload["raw_asr_text"], "github");
    assert_eq!(user_payload["app_name"], "Cursor");
    assert!(user_payload["related_dictionary_terms"].is_array());

    let records = app.call("get_dictionary_learning", json!({})).await?;
    let github_record = records
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["term"] == "GitHub")
        .expect("GitHub learning record");
    assert_eq!(github_record["app_name"], "Cursor");
    assert_eq!(github_record["term_type"], "proper_name");
    let id = github_record["id"].clone();
    assert_eq!(
        app.call(
            "ui_action",
            json!({"action":"undoDictionaryLearning","id":id})
        )
        .await?["ok"],
        true
    );
    app.call("shutdown", json!({})).await?;
    drop(app);
    let app = fixture.app(temp.path()).await?;
    assert_eq!(
        app.call("get_config", json!({})).await?["ui"]["language"],
        "en"
    );
    assert!(std::fs::read_to_string(temp.path().join("config.yaml"))?.contains("synthetic-key"));
    let persisted = app.call("get_dictionary_learning", json!({})).await?;
    let reverted = persisted
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["id"] == id)
        .expect("persisted reverted record");
    assert_eq!(reverted["status"], "reverted");
    app.call("shutdown", json!({})).await?;
    Ok(())
}

#[tokio::test]
async fn failed_durable_commit_preserves_single_optimistic_realtime_paste() -> Result<()> {
    failed_commit(false).await
}

#[tokio::test]
async fn failed_history_commit_preserves_single_optimistic_workflow_paste() -> Result<()> {
    failed_commit(true).await
}

async fn failed_commit(history_failure: bool) -> Result<()> {
    let fixture = Fixture::new().await?;
    let temp = tempfile::tempdir()?;
    let app = fixture.app(temp.path()).await?;
    let mut events = app.subscribe();
    app.call(
        "set_config",
        json!({"key":"enable_polish","value":history_failure}),
    )
    .await?;
    app.call(
        "set_asr_model",
        json!({"model":"qwen3-asr-flash-realtime-2026-02-10"}),
    )
    .await?;
    let started = app
        .call("start", json!({"source":{"kind":"stream"}}))
        .await?;
    for _ in 0..5 {
        app.call("append", json!({"generation":started["generation"],"pcm_base64":STANDARD.encode(vec![1u8;1280])})).await?;
    }
    let id = started["recording_id"].as_str().unwrap();
    let recordings = temp.path().join("recordings");
    let sidecar = recordings.join(format!("{id}.json"));
    timeout(Duration::from_secs(3), async {
        loop {
            let status = app.call("status", json!({})).await?;
            if status["core"]["pcm_bytes"].as_u64().unwrap() >= 6400 {
                return Ok::<_, anyhow::Error>(());
            }
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await??;
    assert!(sidecar.is_file());
    let failure = if history_failure {
        let path = recordings.join("history.json");
        std::fs::remove_file(&path)?;
        path
    } else {
        recordings.join(format!("{id}.json.tmp"))
    };

    // A FIFO holds the Unix core writer until the test releases it, and a
    // directory at the destination forces rename to fail on every platform.
    let blocked = cfg!(unix) && !history_failure;
    let saved_sidecar = sidecar.with_extension("json.backup");
    let fifo_reader = if blocked {
        std::fs::rename(&sidecar, &saved_sidecar)?;
        std::fs::create_dir(&sidecar)?;
        assert!(
            std::process::Command::new("mkfifo")
                .arg(&failure)
                .status()?
                .success()
        );
        let (release, wait) = std::sync::mpsc::channel();
        let fifo = failure.clone();
        let reader = tokio::task::spawn_blocking(move || {
            let _ = wait.recv_timeout(Duration::from_secs(7));
            std::fs::read(fifo)
        });
        Some((release, reader))
    } else {
        std::fs::create_dir(&failure)?;
        None
    };

    app.call("finish", json!({})).await?;
    let mut results = 0;
    let mut pastes = 0;
    let mut warnings = 0;
    let paste = timeout(Duration::from_secs(5), async {
        loop {
            let frame = events.recv().await?;
            let params = &frame["params"];
            match frame["method"].as_str() {
                Some("final_result") => {
                    results += 1;
                    assert_eq!(params["generation"], started["generation"]);
                    assert_eq!(params["recording_id"], id);
                }
                Some("paste_requested") => {
                    pastes += 1;
                    assert_eq!(params["generation"], started["generation"]);
                    assert_eq!(params["recording_id"], id);
                    return Ok::<_, anyhow::Error>(params.clone());
                }
                Some("warning") if params["message"].as_str().unwrap().contains("save failed") => {
                    warnings += 1;
                    assert_eq!(params["generation"], started["generation"]);
                    assert_eq!(params["recording_id"], id);
                }
                _ => {}
            }
        }
    })
    .await??;
    idle(&app).await?;
    let history = app.call("list_recordings", json!({})).await?;
    assert_eq!(history[0]["id"], id);
    assert_eq!(history[0]["status"], "success");
    let audio = app.call("play_recording", json!({"id":id})).await?;
    assert!(
        audio["path"]
            .as_str()
            .is_some_and(|path| Path::new(path).is_file())
    );
    app.call("cancel", json!({})).await?;
    assert_eq!(
        app.call("claim_paste", json!({"token":paste["token"]}))
            .await?["cancelled"],
        true
    );
    let (next, drain) = if let Some((release, reader)) = fifo_reader {
        assert_eq!(warnings, 0);
        let next = app
            .call("start", json!({"source":{"kind":"stream"}}))
            .await?;
        release.send(())?;
        (Some(next), Some(reader))
    } else {
        (None, None)
    };
    let expected_failure = if history_failure {
        "history save failed"
    } else {
        "metadata save failed"
    };
    if warnings == 0 {
        let warning = timeout(Duration::from_secs(5), async {
            loop {
                let frame = events.recv().await?;
                match frame["method"].as_str() {
                    Some("final_result") => results += 1,
                    Some("paste_requested") => pastes += 1,
                    Some("warning")
                        if frame["params"]["message"]
                            .as_str()
                            .unwrap()
                            .contains(expected_failure) =>
                    {
                        return Ok::<_, anyhow::Error>(frame["params"].clone());
                    }
                    _ => {}
                }
            }
        })
        .await??;
        assert_eq!(warning["generation"], started["generation"]);
        assert_eq!(warning["recording_id"], id);
    }
    assert!(app.call("flush_recording_saves", json!({})).await.is_err());
    if let Some(drain) = drain {
        assert!(!timeout(Duration::from_secs(5), drain).await???.is_empty());
        std::fs::remove_file(&failure)?;
        std::fs::remove_dir(&sidecar)?;
        std::fs::rename(saved_sidecar, sidecar)?;
    } else {
        std::fs::remove_dir(&failure)?;
    }
    if let Some(next) = next {
        let status = app.call("status", json!({})).await?;
        assert_eq!(status["core"]["recording_id"], next["recording_id"]);
        assert_ne!(status["state"], "idle");
        app.call("cancel", json!({})).await?;
    }
    let error = app.close().await.unwrap_err().to_string();
    assert_eq!(app.close().await.unwrap_err().to_string(), error);
    while let Ok(frame) = events.try_recv() {
        match frame["method"].as_str() {
            Some("final_result") => results += 1,
            Some("paste_requested") => pastes += 1,
            _ => {}
        }
    }
    assert_eq!((results, pastes), (1, 1));
    let requests = fixture.requests.lock().unwrap().clone();
    assert_eq!(
        requests.len(),
        usize::from(history_failure),
        "save failure must never trigger repeat ASR"
    );
    if let Some(polish) = requests.first() {
        assert!(
            polish["messages"][1]["content"].is_string()
                || polish["input"]["messages"][1]["content"][0]["text"].is_string()
        );
    }

    let reopened = fixture.app(temp.path()).await?;
    let row = reopened
        .call("list_recordings", json!({}))
        .await?
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == id)
        .unwrap()
        .clone();
    assert_eq!(row["status"], "success");
    if history_failure {
        assert!(!row["final_text"].as_str().unwrap().is_empty());
    }
    assert_eq!(
        std::fs::metadata(recordings.join(format!("{id}.wav")))?.len(),
        6444
    );
    reopened.close().await?;
    Ok(())
}

#[cfg(target_os = "macos")]
fn native_device_fixture(dir: &Path, body: &str) -> Result<vocal_more_core::audio::NativeAudio> {
    let core = Path::new(env!("CARGO_MANIFEST_DIR")).join("../core");
    let source = dir.join("device_fixture.c");
    let library = dir.join("device_fixture.dylib");
    std::fs::write(&source, body)?;
    let output = std::process::Command::new("cc")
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
        "device fixture compile failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    vocal_more_core::audio::NativeAudio::load(&library)
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn audio_route_change_preserves_partial_result_and_never_requests_paste() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let fixture = Fixture::new().await?;
    let data = temp.path().join("data");
    let mut options = fixture.options(&data)?;
    options.native = Some(native_device_fixture(
        temp.path(),
        r#"
#include "native_fixture.c"

uint32_t vm_audio_take_discontinuity(vm_audio_stream *s) {
    check(s);
    return s->blocks == 5 ? VM_AUDIO_DISCONTINUITY_CONFIG_CHANGE : 0;
}
"#,
    )?);
    let app = Application::open(options).await?;
    for (key, value) in [
        ("asr.whisper_omni_route", json!(false)),
        ("asr.model", json!("qwen-audio-3.1-asr-flash-message")),
        ("llm.level", json!("balanced")),
        ("auto_paste", json!(true)),
    ] {
        app.call("set_config", json!({"key":key,"value":value}))
            .await?;
    }
    let mut events = app.subscribe();
    let started = app
        .call("start", json!({"source":{"kind":"native"}}))
        .await?;
    let mut saw_paste = None;
    let mut final_result = None;
    let result = timeout(Duration::from_secs(5), async {
        loop {
            let frame = events.recv().await?;
            assert_ne!(frame["method"], "error", "{frame}");
            if frame["method"] == "paste_requested" {
                saw_paste = Some(frame["params"].clone());
            }
            if frame["method"] == "final_result" {
                final_result = Some(frame["params"].clone());
            }
            if let (Some(result), Some(_)) = (&final_result, &saw_paste) {
                break Ok::<_, anyhow::Error>(result.clone());
            }
        }
    })
    .await??;
    assert_eq!(result["generation"], started["generation"]);
    assert_eq!(result["recording_id"], started["recording_id"]);
    assert_eq!(result["audio_discontinuity"], true);
    assert_eq!(result["partial"], true);
    assert_eq!(result["raw_text"], "原始的rust文本");
    assert_eq!(result["text"], "润色后的 rust 文本");
    assert!(result["billing"].is_object());
    let paste = saw_paste.context("partial route-change transcript should still auto-paste")?;
    assert_eq!(paste["text"], "润色后的 rust 文本");
    let snapshot = app.call("snapshot", json!({})).await?;
    assert_eq!(snapshot["last_result"], result);
    assert_eq!(snapshot["pending_pastes"].as_array().map(Vec::len), Some(1));
    app.call("flush_recording_saves", json!({})).await?;
    let rows = app.call("list_recordings", json!({})).await?;
    let row = &rows[0];
    assert_eq!(row["status"], "partial");
    assert_eq!(row["raw_text"], result["raw_text"]);
    assert_eq!(row["final_text"], result["text"]);
    assert_eq!(row["billing"], result["billing"]);
    let filename = row["filename"].as_str().context("partial WAV filename")?;
    assert_eq!(
        std::fs::metadata(data.join("recordings").join(filename))?.len(),
        6444
    );
    app.close().await?;

    let reopened = fixture.app(&data).await?;
    assert_eq!(reopened.call("list_recordings", json!({})).await?, rows);
    assert_eq!(row["audio_discontinuity"], true);
    let id = row["id"].as_str().context("partial recording ID")?;
    let meta: Value = serde_json::from_str(&std::fs::read_to_string(
        data.join("recordings").join(format!("{id}.json")),
    )?)?;
    assert_eq!(meta["audio_discontinuity"], true);
    let copied = reopened.call("copy_transcript", json!({"id": id})).await?;
    assert_eq!(copied["text"], result["text"]);

    // Retrying a partial recording must never promote truncated audio to success.
    let mut retry_events = reopened.subscribe();
    reopened
        .call("retry_transcription", json!({"id": id}))
        .await?;
    let retried = timeout(Duration::from_secs(5), async {
        loop {
            let frame = retry_events.recv().await?;
            assert_ne!(frame["method"], "retry_failed", "{frame}");
            if frame["method"] == "retry_completed" {
                break Ok::<_, anyhow::Error>(frame["params"].clone());
            }
        }
    })
    .await??;
    assert_eq!(retried["id"], id);
    reopened.call("flush_recording_saves", json!({})).await?;
    let after_retry = reopened.call("list_recordings", json!({})).await?;
    assert_eq!(after_retry[0]["status"], "partial");
    assert_eq!(after_retry[0]["audio_discontinuity"], true);
    reopened.close().await?;

    // Rebuilding History solely from sealed core metadata (before any backend
    // commit journal exists) must still recover an interrupted take as partial.
    let _ = std::fs::remove_file(data.join("recordings").join("history.json"));
    let _ = std::fs::remove_file(data.join("recordings").join(format!("{id}.commit.json")));
    let mut raw_meta = meta;
    raw_meta["status"] = json!("completed");
    raw_meta["transcript"] = json!("原始的rust文本");
    raw_meta["audio_discontinuity"] = json!(true);
    std::fs::write(
        data.join("recordings").join(format!("{id}.json")),
        serde_json::to_vec(&raw_meta)?,
    )?;
    let recovered = fixture.app(&data).await?;
    let recovered_rows = recovered.call("list_recordings", json!({})).await?;
    assert_eq!(recovered_rows[0]["id"], id);
    assert_eq!(recovered_rows[0]["status"], "partial");
    assert_eq!(recovered_rows[0]["audio_discontinuity"], true);
    assert_eq!(recovered_rows[0]["transcript"], "原始的rust文本");
    recovered.close().await
}

#[cfg(target_os = "macos")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn repro_wave1_actor_stall_flips_short_tap_into_hold_and_delays_cancel() -> Result<()> {
    let temp = tempfile::tempdir()?;
    // Reuse the device-free ABI fixture, adding a delay only after startup.
    let native = native_device_fixture(
        temp.path(),
        r#"
#include <errno.h>
#define vm_audio_list_devices fixture_list_devices
#include "native_fixture.c"
#undef vm_audio_list_devices

int32_t vm_audio_list_devices(char *buffer, size_t capacity) {
    if (vm_test_enumerations() != 0) {
        struct timespec remaining = {0, 400000000};
        while (nanosleep(&remaining, &remaining) != 0) {
            if (errno != EINTR) return -1;
        }
    }
    return fixture_list_devices(buffer, capacity);
}
"#,
    )?;
    let fixture = Fixture::new().await?;
    let mut options = Options::new(temp.path().join("data"));
    options.endpoints = Endpoints::loopback(&fixture.http, &fixture.ws)?;
    options.environment_key = Some("synthetic-secret-must-never-leave-process".into());
    options.allow_test_sources = true;
    options.native = Some(native);
    let app = Application::open(options).await?;
    app.call("set_mode", json!({"mode":"realtime_long"}))
        .await?;
    app.call(
        "set_config",
        json!({"key":"asr.model","value":"qwen-audio-3.1-asr-flash-message"}),
    )
    .await?;
    let mut events = app.subscribe();
    if app.call("snapshot", json!({})).await?["devices_revision"] == 0 {
        event(&mut events, "devices_changed").await?;
    }
    let old_snapshot = app.call("snapshot", json!({})).await?;
    app.call(
        "hotkey_pressed",
        json!({"source":{"kind":"stream"},"edge_ms":1_000}),
    )
    .await?;
    let before = app.call("status", json!({})).await?;
    assert_eq!(before["current_mode"], "realtime_long");
    assert!(matches!(
        before["state"].as_str(),
        Some("starting" | "recording")
    ));

    // Enqueue refresh first, then send the release while the baseline actor
    // is occupied. The edge interval is independent of timer scheduling.
    let devices = app.call("refresh_devices", json!({}));
    tokio::pin!(devices);
    let after = timeout(Duration::from_secs(5), async {
        tokio::select! {
            biased;
            _ = &mut devices => anyhow::bail!("refresh finished before release and cancel could reply"),
            result = async {
                sleep(Duration::from_millis(200)).await;
                app.call("hotkey_released", json!({"edge_ms":1_200})).await?;
                let after = app.call("status", json!({})).await?;
                app.call("cancel", json!({})).await?;
                Ok(after)
            } => result,
        }
    })
    .await??;
    assert!(
        after["latched"] == true
            && matches!(after["state"].as_str(), Some("starting" | "recording")),
        "200 ms physical tap should stay latched after a 400 ms actor stall; latched={}, state={}",
        after["latched"],
        after["state"]
    );
    assert_eq!(devices.await?[0]["name"], "fixture mic");
    let refreshed = loop {
        let changed = event(&mut events, "devices_changed").await?;
        if changed["devices_revision"].as_u64() > old_snapshot["devices_revision"].as_u64() {
            break changed;
        }
    };
    let revision = refreshed["devices_revision"]
        .as_u64()
        .context("device enumeration event missing revision")?;
    assert!(revision > old_snapshot["devices_revision"].as_u64().unwrap());
    let new_snapshot = app.call("snapshot", json!({})).await?;
    assert_eq!(new_snapshot["devices_revision"], revision);
    assert_eq!(new_snapshot["devices"], refreshed["devices"]);
    app.close().await?;
    Ok(())
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn first_native_device_enumeration_does_not_hold_open_or_runtime_shutdown() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let entered = temp.path().join("entered");
    let release = temp.path().join("release");
    let native = native_device_fixture(
        temp.path(),
        &format!(
            r#"
#define vm_audio_list_devices fixture_list_devices
#include "native_fixture.c"
#undef vm_audio_list_devices

int32_t vm_audio_list_devices(char *buffer, size_t capacity) {{
    FILE *marker = fopen({entered:?}, "w");
    if (!marker) return -1;
    fclose(marker);
    while (access({release:?}, F_OK) != 0 && access({dir:?}, F_OK) == 0) usleep(1000);
    return fixture_list_devices(buffer, capacity);
}}
"#,
            dir = temp.path()
        ),
    )?;
    let mut options = Options::new(temp.path().join("data"));
    options.native = Some(native);
    // Reproduce the driver's runtime lifetime. Notify only after its runtime
    // is dropped, while the C call still waits for the release marker.
    let (ready, initialized) = tokio::sync::oneshot::channel();
    let (closed, shutdown) = tokio::sync::oneshot::channel();
    let driver = std::thread::spawn(move || {
        let result = (|| -> Result<()> {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?;
            runtime.block_on(async {
                let app = timeout(Duration::from_secs(5), Application::open(options))
                    .await
                    .context("open waited for the first device enumeration")??;
                timeout(Duration::from_secs(3), async {
                    while !entered.exists() {
                        sleep(Duration::from_millis(1)).await;
                    }
                })
                .await
                .context("native enumeration did not reach the barrier")?;
                let initial = app.call("initialize", json!({})).await?;
                assert_eq!(initial["devices_revision"], 0);
                assert_eq!(initial["devices"], json!([]));
                let _ = ready.send(());
                let error = timeout(Duration::from_millis(2450), app.close())
                    .await
                    .context("application close exceeded the device cleanup deadline")?
                    .unwrap_err();
                assert!(error.to_string().contains("blocking jobs did not finish"));
                Ok(())
            })
        })();
        let _ = closed.send(result);
    });
    let startup = timeout(Duration::from_secs(9), initialized).await;
    let result = timeout(Duration::from_millis(2700), shutdown).await;
    std::fs::write(release, [])?;
    result.context("driver runtime did not shut down within the cleanup deadline")???;
    startup??;
    driver.join().unwrap();
    Ok(())
}

#[tokio::test]
async fn hotkey_reconcile_released_does_not_latch_hands_free() -> Result<()> {
    let fixture = Fixture::new().await?;
    let temp = tempfile::tempdir()?;
    let app = fixture.app(temp.path()).await?;
    for (mode, recorded) in [
        ("realtime_long", false),
        ("realtime_long", true),
        ("walkie_talkie", true),
    ] {
        app.call("set_mode", json!({"mode":mode})).await?;
        let started = app
            .call(
                "hotkey_pressed",
                json!({"source":{"kind":"stream"},"edge_ms":1_000}),
            )
            .await?;
        if recorded {
            app.call("append", json!({"generation":started["generation"],"pcm_base64":STANDARD.encode([0u8; 1280])})).await?;
            timeout(Duration::from_secs(2), async {
                while app.call("status", json!({})).await?["core"]["startup_timing_ms"]["first_pcm_ms"].is_null() {
                    sleep(Duration::from_millis(5)).await;
                }
                Ok::<_, anyhow::Error>(())
            })
            .await??;
        }
        app.call("hotkey_reconcile_released", json!({"edge_ms":1_200}))
            .await?;
        let after = app.call("status", json!({})).await?;
        assert_eq!(after["latched"], false);
        let expected = if recorded { "processing" } else { "cancelling" };
        assert!(
            after["state"] == expected || after["state"] == "idle",
            "{after}"
        );
        idle(&app).await?;
    }
    app.call("hotkey_reconcile_released", json!({"edge_ms":1_400}))
        .await?;
    assert_eq!(app.call("status", json!({})).await?["latched"], false);
    app.close().await
}

#[tokio::test]
async fn immediate_release_with_long_physical_interval_finishes_as_hold() -> Result<()> {
    let fixture = Fixture::new().await?;
    let dir = tempfile::tempdir()?;
    let app = fixture.app(dir.path()).await?;
    app.call("set_mode", json!({"mode":"realtime_long"}))
        .await?;
    let mut events = app.subscribe();
    let started_at = std::time::Instant::now();
    let press = app
        .submit(
            "hotkey_pressed",
            json!({"source":{"kind":"stream"},"edge_ms":1_000}),
        )
        .await?;
    let release = app
        .submit("hotkey_released", json!({"edge_ms":1_400}))
        .await?;
    assert!(started_at.elapsed() < Duration::from_millis(20));
    timeout(Duration::from_millis(250), async {
        press.await??;
        release.await??;
        Ok::<_, anyhow::Error>(())
    })
    .await??;
    let status = app.call("status", json!({})).await?;
    assert_eq!(status["latched"], false);
    assert!(matches!(
        status["state"].as_str(),
        Some("processing" | "idle")
    ));
    loop {
        if event(&mut events, "state_changed").await?["state"] == "processing" {
            break;
        }
    }
    app.close().await
}

#[tokio::test]
async fn config_writer_preserves_monotonic_revision_order_under_rapid_edits() -> Result<()> {
    use vocal_more_backend::config::ConfigRepository;

    let fixture = Fixture::new().await?;
    let temp = tempfile::tempdir()?;
    let mut options = Options::new(temp.path().into());
    options.endpoints = Endpoints::loopback(&fixture.http, &fixture.ws)?;
    options.allow_test_sources = true;
    let entered = Arc::new(Notify::new());
    let (release, blocked) = std::sync::mpsc::channel();
    let blocked = Mutex::new(blocked);
    let started = entered.clone();
    let writes = Arc::new(Mutex::new(Vec::new()));
    let observed_writes = writes.clone();
    options.set_config_write_hook_for_test(move |revision| {
        observed_writes.lock().unwrap().push(revision);
        if revision == 1 {
            started.notify_one();
            blocked
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(5))
                .unwrap();
        }
    });
    let app = Application::open(options).await?;
    let path = temp.path().join("config.yaml");
    let mut calls = tokio::task::JoinSet::new();
    timeout(Duration::from_secs(3), async {
        for revision in 1..=20 {
            let value = json!(f64::from(revision) / 100.0);
            let writer = app.clone();
            let update = value.clone();
            calls.spawn(async move {
                let (method, params) = if revision % 2 == 1 {
                    (
                        "set_config",
                        json!({"key":"ui.capsule_custom_x","value":update}),
                    )
                } else {
                    (
                        "sync_form_state",
                        json!({"state":{"ui":{"capsule_custom_x":update}}}),
                    )
                };
                writer.call(method, params).await
            });
            if revision == 1 {
                entered.notified().await;
            }
            while app.call("get_config", json!({})).await?["ui"]["capsule_custom_x"] != value {
                tokio::task::yield_now().await;
            }
        }
        assert!(
            app.call("set_config", json!({"key":"unknown.setting","value":true}))
                .await
                .is_err()
        );
        assert!(
            ConfigRepository::open(&path)?
                .config
                .get("ui.capsule_custom_x")
                .is_null()
        );
        Ok::<_, anyhow::Error>(())
    })
    .await??;

    let closing = app.close();
    tokio::pin!(closing);
    assert!(
        timeout(Duration::from_millis(40), &mut closing)
            .await
            .is_err()
    );
    release.send(())?;
    closing.await?;
    while let Some(result) = calls.join_next().await {
        result??;
    }
    assert_eq!(*writes.lock().unwrap(), [1, 20]);
    assert_eq!(
        ConfigRepository::open(&path)?
            .config
            .get("ui.capsule_custom_x"),
        &json!(0.20)
    );
    Ok(())
}

#[tokio::test]
async fn configuration_io_error_reaches_the_caller_and_close() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let app = Application::open(Options::new(temp.path().into())).await?;
    app.call("set_config", json!({"key":"ui.language","value":"zh"}))
        .await?;
    let mut events = app.subscribe();
    let path = temp.path().join("config.yaml");
    std::fs::remove_file(&path)?;
    std::fs::create_dir(&path)?;
    let error = app
        .call(
            "set_config",
            json!({"key":"api_key","value":"rejected-synthetic-key"}),
        )
        .await
        .unwrap_err();
    assert!(error.to_string().contains("cannot save configuration"));
    let snapshot = app.call("snapshot", json!({})).await?;
    assert_eq!(snapshot["api_key_set"], false);
    assert_eq!(snapshot["config"]["api_key"], "");
    assert_eq!(snapshot["config"]["ui"]["language"], "zh");
    assert_eq!(
        event(&mut events, "config_changed").await?["api_key_set"],
        true
    );
    let reverted = event(&mut events, "config_changed").await?;
    assert_eq!(reverted["api_key_set"], false);
    assert_eq!(reverted["config"]["api_key"], "");
    let error = app.close().await.unwrap_err();
    assert!(error.to_string().contains("cannot save configuration"));
    Ok(())
}

#[tokio::test]
async fn failed_config_write_rolls_back_while_a_newer_revision_is_pending() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("config.yaml");
    let mut options = Options::new(temp.path().into());
    options.allow_test_sources = true;
    let entered = Arc::new(Notify::new());
    let started = entered.clone();
    let (release, blocked) = std::sync::mpsc::channel();
    let blocked = Mutex::new(blocked);
    options.set_config_write_hook_for_test(move |_| {
        started.notify_one();
        blocked
            .lock()
            .unwrap()
            .recv_timeout(Duration::from_secs(5))
            .unwrap();
    });
    let app = Application::open(options).await?;
    let first = app
        .submit(
            "set_config",
            json!({"key":"api_key","value":"synthetic-key"}),
        )
        .await?;
    timeout(Duration::from_secs(3), entered.notified()).await?;
    let later = app
        .submit("set_config", json!({"key":"ui.language","value":"zh"}))
        .await?;
    assert_eq!(
        app.call("get_config", json!({})).await?["ui"]["language"],
        "zh"
    );

    std::fs::remove_file(&path)?;
    std::fs::create_dir(&path)?;
    release.send(())?;
    timeout(Duration::from_secs(3), entered.notified()).await?;
    let failure = timeout(Duration::from_secs(3), first).await??.unwrap_err();
    assert!(failure.to_string().contains("cannot save configuration"));
    let rolled_back = timeout(Duration::from_secs(3), app.call("snapshot", json!({}))).await??;
    assert_eq!(rolled_back["api_key_set"], false);

    std::fs::remove_dir(&path)?;
    release.send(())?;
    timeout(Duration::from_secs(3), later).await???;
    let saved = app.call("snapshot", json!({})).await?;
    assert_eq!(saved["api_key_set"], false);
    assert_eq!(saved["config"]["api_key"], "");
    assert_eq!(saved["config"]["ui"]["language"], "zh");
    let persisted = vocal_more_backend::config::ConfigRepository::open(&path)?.config;
    assert_eq!(persisted.get("api_key"), "");
    assert_eq!(persisted.get("ui.language"), "zh");
    app.close().await
}

#[tokio::test]
async fn first_failed_config_write_preserves_startup_environment_key() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let mut options = Options::new(temp.path().into());
    options.environment_key = Some("synthetic-startup-key".into());
    let app = Application::open(options).await?;
    let path = temp.path().join("config.yaml");
    let initial = app.call("snapshot", json!({})).await?;
    assert_eq!(initial["api_key_set"], true);
    assert_eq!(
        vocal_more_backend::config::ConfigRepository::open(&path)?
            .config
            .get("api_key"),
        ""
    );

    std::fs::remove_file(&path)?;
    std::fs::create_dir(&path)?;
    let error = app
        .call("set_config", json!({"key":"ui.language","value":"zh"}))
        .await
        .unwrap_err();
    assert!(error.to_string().contains("cannot save configuration"));
    let reverted = app.call("snapshot", json!({})).await?;
    assert_eq!(reverted["api_key_set"], true);
    assert_eq!(reverted["config"]["api_key"], "");
    assert_eq!(
        reverted["config"]["ui"]["language"],
        initial["config"]["ui"]["language"]
    );
    let mut events = app.subscribe();
    app.call("reveal_api_key", json!({})).await?;
    assert_eq!(
        event(&mut events, "api_key_revealed").await?["value"],
        "synthetic-startup-key"
    );
    assert!(app.close().await.is_err());
    Ok(())
}

async fn prepare_observation(
    app: &Application,
    events: &mut broadcast::Receiver<Value>,
) -> Result<(Value, Value)> {
    app.call(
        "set_config",
        json!({"key":"dictionary_learning.enabled","value":true}),
    )
    .await?;
    audio(app).await?;
    let paste = event(events, "paste_requested").await?;
    let token = &paste["token"];
    app.call("claim_paste", json!({"token":token})).await?;
    let snapshot = |value: &str| {
        json!({
            "pid":42,"target_id":"editor","value":value,"app_bundle_id":"com.example.editor",
            "app_name":"Editor","is_secure":false,"selection_start":0,"selection_length":0
        })
    };
    let prepared = app
        .call(
            "prepare_paste_observation",
            json!({"token":token,"snapshot":snapshot("")}),
        )
        .await?;
    let observation_id = &prepared["observation_id"];
    assert!(observation_id.is_string());
    let poll = event(events, "observation_poll").await?;
    assert_eq!(poll["observation_id"], *observation_id);
    let stale = app
        .call(
            "poll_observation",
            json!({
                "observation_id":observation_id,"poll_seq":0,"focused":snapshot("")
            }),
        )
        .await?;
    assert_eq!(stale["stale"], true);
    let baseline = paste["text"].as_str().context("paste text missing")?;
    let edited = baseline.replace("rust", "Rust");
    assert_ne!(edited, baseline);
    app.call(
        "poll_observation",
        json!({
            "observation_id":observation_id,"poll_seq":poll["poll_seq"],"focused":snapshot(baseline)
        }),
    )
    .await?;
    Ok((observation_id.clone(), snapshot(&edited)))
}

#[tokio::test]
async fn observation_projection_rejects_stale_reads_and_enqueues_correction() -> Result<()> {
    let fixture = Fixture::new().await?;
    let temp = tempfile::tempdir()?;
    let app = fixture.app(temp.path()).await?;
    let mut events = app.subscribe();
    let (observation_id, edited) = prepare_observation(&app, &mut events).await?;
    app.call(
        "finish_observation",
        json!({"observation_id":observation_id,"focused":edited}),
    )
    .await?;
    assert_eq!(
        event(&mut events, "observation_ended").await?["observation_id"],
        observation_id
    );
    let stored = event(&mut events, "dictionary_learning_changed").await?;
    assert_eq!(stored["source"], "observation");
    assert_eq!(stored["records"][0]["observation_id"], observation_id);
    let revision = stored["learning_snapshot_revision"]
        .as_u64()
        .context("observation event missing learning revision")?;
    assert!(revision > 0);
    app.close().await
}

#[tokio::test]
async fn learning_reads_wait_for_observation_storage_without_delaying_cancel() -> Result<()> {
    let fixture = Fixture::new().await?;
    let temp = tempfile::tempdir()?;
    let mut options = fixture.options(temp.path())?;
    let (entered, release) = gate_observation_write(&mut options);
    let app = Application::open(options).await?;
    let mut events = app.subscribe();
    let (id, edited) = prepare_observation(&app, &mut events).await?;
    app.call(
        "finish_observation",
        json!({"observation_id":id,"focused":edited}),
    )
    .await?;
    timeout(Duration::from_secs(2), entered.notified()).await?;

    let mut snapshot = app.submit("snapshot", json!({})).await?;
    let mut records = app.submit("get_dictionary_learning", json!({})).await?;
    app.call("set_config", json!({"key":"ui.language","value":"en"}))
        .await?;
    let changed = event(&mut events, "config_changed").await?;
    let cancel = app.submit("cancel", json!({})).await?;
    timeout(Duration::from_millis(500), cancel)
        .await
        .context("cancel waited for the SQLite writer")???;
    assert!(matches!(
        snapshot.try_recv(),
        Err(tokio::sync::oneshot::error::TryRecvError::Empty)
    ));
    assert!(matches!(
        records.try_recv(),
        Err(tokio::sync::oneshot::error::TryRecvError::Empty)
    ));
    release.send(())?;
    let snapshot = snapshot.await??;
    assert!(snapshot["config_revision"].as_u64() < changed["config_revision"].as_u64());
    assert_eq!(snapshot["config"]["ui"]["language"], "zh");
    assert_eq!(changed["config"]["ui"]["language"], "en");
    assert!(
        snapshot["learning_snapshot_revision"]
            .as_u64()
            .is_some_and(|revision| revision > 0)
    );
    assert_eq!(
        snapshot["dictionary_learning_records"][0]["observation_id"],
        id
    );
    assert_eq!(records.await??[0]["observation_id"], id);
    app.close().await
}

fn gate_observation_write(options: &mut Options) -> (Arc<Notify>, std::sync::mpsc::Sender<()>) {
    let entered = Arc::new(Notify::new());
    let started = entered.clone();
    let (release, gate) = std::sync::mpsc::channel();
    let gate = Mutex::new(gate);
    options.set_observation_write_hook_for_test(move || {
        started.notify_one();
        let _ = gate.lock().unwrap().recv_timeout(Duration::from_secs(4));
    });
    (entered, release)
}

#[tokio::test]
async fn delayed_observation_records_cannot_restore_cleared_history() -> Result<()> {
    use vocal_more_backend::{learning, learning_store::LearningStore};

    let fixture = Fixture::new().await?;
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("dictionary-learning.sqlite3");
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_secs_f64();
    let old_id = {
        let mut store = LearningStore::open(&path, now)?;
        let evidence = learning::evidence(&json!({"raw_text":"github","pasted_text":"github",
            "baseline_text":"github","edited_text":"GitHub","app_name":"Editor"}))?;
        let mut jobs = store.enqueue(&learning::split(&evidence, "cleared-observation"), now)?;
        let job = jobs.pop().context("missing history fixture")?;
        store.finish(
            &job.id,
            "ignored",
            &learning::Decision::ignore("fixture"),
            None,
            now,
        )?;
        job.id
    };
    let mut options = fixture.options(temp.path())?;
    let (entered, release) = gate_observation_write(&mut options);
    let app = Application::open(options).await?;
    let mut events = app.subscribe();
    let initial = app.call("initialize", json!({})).await?;
    let (id, edited) = prepare_observation(&app, &mut events).await?;
    app.call(
        "finish_observation",
        json!({"observation_id":id,"focused":edited}),
    )
    .await?;
    timeout(Duration::from_secs(2), entered.notified()).await?;
    let snapshot = app.submit("snapshot", json!({})).await?;
    let clear = app
        .submit("clear_dictionary_learning_history", json!({}))
        .await?;
    timeout(Duration::from_millis(50), app.call("status", json!({}))).await??;
    release.send(())?;
    assert_eq!(clear.await??["cleared"], 1);
    let cleared = loop {
        let change = event(&mut events, "dictionary_learning_changed").await?;
        if change["source"] == "clear" {
            break change;
        }
    };
    assert_eq!(initial["learning_snapshot_revision"], 0);
    let snapshot = snapshot.await??;
    assert!(
        snapshot["dictionary_learning_records"]
            .as_array()
            .unwrap()
            .iter()
            .any(|record| record["id"] == old_id)
    );
    let previous_revision = snapshot["learning_snapshot_revision"]
        .as_u64()
        .context("deferred snapshot missing learning revision")?;
    let cleared_revision = cleared["learning_snapshot_revision"]
        .as_u64()
        .context("clear event missing learning revision")?;
    assert!(cleared_revision > previous_revision);
    assert!(
        cleared["records"]
            .as_array()
            .unwrap()
            .iter()
            .all(|record| record["id"] != old_id)
    );
    // Automatic processing can only publish after the observation receipt is handled.
    loop {
        let change = event(&mut events, "dictionary_learning_changed").await?;
        assert!(
            change["records"]
                .as_array()
                .unwrap()
                .iter()
                .all(|record| record["id"] != old_id)
        );
        if change["source"] == "automatic" {
            break;
        }
    }
    app.close().await
}

async fn release_and_cancel_while_storage_is_blocked(app: &Application) -> Result<()> {
    timeout(Duration::from_millis(50), async {
        app.call("hotkey_released", json!({"edge_ms":1_200}))
            .await?;
        assert_eq!(app.call("status", json!({})).await?["latched"], true);
        app.call("cancel", json!({})).await?;
        Ok::<_, anyhow::Error>(())
    })
    .await
    .context("release and cancel waited for storage")?
}

#[tokio::test]
async fn dictionary_fifo_behind_observation_write_does_not_delay_control() -> Result<()> {
    let fixture = Fixture::new().await?;
    let temp = tempfile::tempdir()?;
    let mut options = fixture.options(temp.path())?;
    let (entered, release) = gate_observation_write(&mut options);
    let app = Application::open(options).await?;
    let mut events = app.subscribe();
    let (id, edited) = prepare_observation(&app, &mut events).await?;
    app.call(
        "finish_observation",
        json!({"observation_id":id,"focused":edited}),
    )
    .await?;
    timeout(Duration::from_secs(2), entered.notified()).await?;
    idle(&app).await?;
    app.call("set_mode", json!({"mode":"realtime_long"}))
        .await?;
    app.call(
        "hotkey_pressed",
        json!({"source":{"kind":"stream"},"edge_ms":1_000}),
    )
    .await?;

    let add = json!({"action":"addDictEntry","term":"First","aliases":["one"]});
    assert!(Application::has_background_reply("ui_action", &add));
    let mut admitted = app.submit("ui_action", add).await?;
    let updated = app
        .submit(
            "update_dict_entry",
            json!({
                "old_term":"First","term":"Second","aliases":["two"],"expected_aliases":["one"]
            }),
        )
        .await?;
    release_and_cancel_while_storage_is_blocked(&app).await?;
    assert!(matches!(
        admitted.try_recv(),
        Err(tokio::sync::oneshot::error::TryRecvError::Empty)
    ));

    // Shutdown drains both admitted edits and their replies in FIFO order.
    let close = app.close();
    tokio::pin!(close);
    assert!(
        timeout(Duration::from_millis(25), &mut close)
            .await
            .is_err()
    );
    release.send(())?;
    assert_eq!(admitted.await??["ok"], true);
    assert_eq!(updated.await??["ok"], true);
    close.await?;
    let dictionary =
        vocal_more_backend::dictionary::Dictionary::open(&temp.path().join("dictionary.yaml"))?;
    assert_eq!(
        serde_json::to_value(dictionary.entries.as_ref())?,
        json!([{"term":"Second","aliases":["two"]}])
    );
    Ok(())
}

#[tokio::test]
async fn recording_deletion_fifo_does_not_delay_control() -> Result<()> {
    use vocal_more_backend::history::History;

    let fixture = Fixture::new().await?;
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("recordings");
    let history = History::open_directory(&path).await?;
    let mut writer = history.store().create(1, "fixture").await?;
    writer.append(&[1, 0, 2, 0]).await?;
    let record = writer
        .finish("completed", "fixture transcript".into(), None)
        .await?;
    history.register_completed(
        &record,
        "realtime_long",
        "auto",
        "fixture transcript",
        Value::Null,
    )?;
    history.close().await?;
    drop(history);

    let mut options = fixture.options(temp.path())?;
    let entered = Arc::new(Notify::new());
    let started = entered.clone();
    let (release, gate) = std::sync::mpsc::channel();
    let gate = Mutex::new(gate);
    let first_write = AtomicBool::new(true);
    options.set_history_write_hook_for_test(move || {
        if first_write.swap(false, Ordering::Relaxed) {
            started.notify_one();
            let _ = gate.lock().unwrap().recv_timeout(Duration::from_secs(4));
        }
    });
    let app = Application::open(options).await?;
    app.call("set_mode", json!({"mode":"realtime_long"}))
        .await?;
    app.call(
        "hotkey_pressed",
        json!({"source":{"kind":"stream"},"edge_ms":1_000}),
    )
    .await?;
    let params = json!({"id":record.id});
    assert!(Application::has_background_reply(
        "delete_recording",
        &params
    ));
    let mut deleted = app.submit("delete_recording", params.clone()).await?;
    timeout(Duration::from_secs(2), entered.notified()).await?;
    let mut duplicate = app.submit("delete_recording", params).await?;
    release_and_cancel_while_storage_is_blocked(&app).await?;
    assert!(matches!(
        deleted.try_recv(),
        Err(tokio::sync::oneshot::error::TryRecvError::Empty)
    ));
    assert!(matches!(
        duplicate.try_recv(),
        Err(tokio::sync::oneshot::error::TryRecvError::Empty)
    ));

    let close = app.close();
    tokio::pin!(close);
    assert!(
        timeout(Duration::from_millis(25), &mut close)
            .await
            .is_err()
    );
    release.send(())?;
    assert_eq!(deleted.await??["ok"], true);
    assert_eq!(duplicate.await??["ok"], false);
    close.await?;
    let reopened = History::open_directory(&path).await?;
    assert!(reopened.get(&record.id.to_string()).is_none());
    assert!(!path.join(&record.filename).exists());
    reopened.close().await
}

#[test]
fn bridge_can_dispatch_control_while_all_storage_mutation_receipts_are_pending() {
    // Keep this matrix independent of the classifier used by handle_command.
    for method in [
        "add_dict_entry",
        "update_dict_entry",
        "batch_add_dict_entries",
        "remove_dict_entry",
        "restore_dict_entries",
        "reload_dict",
        "submit_correction",
        "approve_dictionary_learning",
        "reject_dictionary_learning",
        "undo_dictionary_learning",
        "reject_all_dictionary_learning",
        "clear_dictionary_learning_history",
        "delete_recording",
        "flush_recording_saves",
    ] {
        assert!(
            Application::has_background_reply(method, &json!({})),
            "{method}"
        );
    }
    for action in [
        "addDictEntry",
        "updateDictEntry",
        "batchAddDictEntries",
        "removeDictEntry",
        "restoreDictEntries",
        "reloadDict",
        "approveDictionaryLearning",
        "rejectDictionaryLearning",
        "rejectAllDictionaryLearning",
        "undoDictionaryLearning",
        "clearDictionaryLearningHistory",
        "deleteRecording",
    ] {
        assert!(
            Application::has_background_reply("ui_action", &json!({"action":action})),
            "{action}"
        );
    }
}

#[tokio::test]
async fn config_revision_advances_on_optimistic_edit_rollback_and_later_edit() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let app = Application::open(Options::new(temp.path().into())).await?;
    // The bridge forwards the initialize reply as the initialized event.
    let initialized = app.call("initialize", json!({})).await?;
    assert_eq!(initialized["config_revision"], 1);
    assert_eq!(app.call("snapshot", json!({})).await?["config_revision"], 1);
    let mut events = app.subscribe();
    app.call("set_config", json!({"key":"ui.language","value":"en"}))
        .await?;
    let saved = event(&mut events, "config_changed").await?;
    let path = temp.path().join("config.yaml");
    std::fs::remove_file(&path)?;
    std::fs::create_dir(&path)?;
    assert!(
        app.call("set_api_key", json!({"api_key":"synthetic-rejected-key"}))
            .await
            .is_err()
    );
    let optimistic = event(&mut events, "config_changed").await?;
    let rollback = event(&mut events, "config_changed").await?;
    assert_eq!(optimistic["api_key_set"], true);
    assert_eq!(rollback["api_key_set"], false);
    let snapshot = app.call("snapshot", json!({})).await?;
    for field in ["config_revision", "api_key_set", "config"] {
        assert_eq!(snapshot[field], rollback[field]);
    }
    std::fs::remove_dir(&path)?;
    app.call("set_config_batch", json!({"updates":{"ui.language":"zh"}}))
        .await?;
    let edited = event(&mut events, "config_changed").await?;
    assert_eq!(edited["config"]["ui"]["language"], "zh");
    let revisions = [&initialized, &saved, &optimistic, &rollback, &edited]
        .map(|payload| payload["config_revision"].as_u64().unwrap());
    assert!(revisions.windows(2).all(|pair| pair[0] < pair[1]));
    assert_eq!(
        app.call("snapshot", json!({})).await?["config_revision"],
        revisions[4]
    );
    app.close().await
}

#[tokio::test]
async fn prompt_category_replay_excludes_rejected_category_from_yaml() -> Result<()> {
    use vocal_more_backend::config::ConfigRepository;

    let temp = tempfile::tempdir()?;
    let path = temp.path().join("config.yaml");
    let mut options = Options::new(temp.path().into());
    options.allow_test_sources = true;
    let entered = Arc::new(Notify::new());
    let started = entered.clone();
    let (release, gate) = std::sync::mpsc::channel();
    let gate = Mutex::new(gate);
    options.set_config_write_hook_for_test(move |revision| {
        if revision <= 2 {
            started.notify_one();
            let _ = gate.lock().unwrap().recv_timeout(Duration::from_secs(4));
        }
    });
    let app = Application::open(options).await?;
    let rejected = app
        .submit(
            "set_config",
            json!({
                "key":"llm.prompt_overrides.tone","value":"Rejected prompt"
            }),
        )
        .await?;
    timeout(Duration::from_secs(2), entered.notified()).await?;
    let saved = app
        .submit(
            "set_config_batch",
            json!({"updates":{
                "llm.prompt_overrides.persona":"Accepted prompt"
            }}),
        )
        .await?;
    let optimistic = app.call("get_config", json!({})).await?;
    assert_eq!(
        optimistic["llm"]["prompt_overrides"]["tone"]["enabled"],
        true
    );
    assert_eq!(
        optimistic["llm"]["prompt_overrides"]["persona"]["enabled"],
        true
    );
    std::fs::remove_file(&path)?;
    std::fs::create_dir(&path)?;
    release.send(())?;
    timeout(Duration::from_secs(2), entered.notified()).await?;
    assert!(rejected.await?.is_err());
    std::fs::remove_dir(&path)?;
    release.send(())?;
    saved.await??;

    let config = ConfigRepository::open(&path)?.config;
    assert_eq!(
        config.get("llm.prompt_overrides"),
        &json!({
            "persona":{"enabled":true,"prompt":"Accepted prompt"}
        })
    );
    assert_eq!(app.call("get_config", json!({})).await?, config.public());

    // Explicit whole-object writes and disabled drafts remain compatible.
    app.call(
        "set_config",
        json!({"key":"llm.prompt_overrides","value":{
            "persona":{"enabled":false,"prompt":"Stored draft"},
            "tone":{"enabled":true,"prompt":"A tone"}
        }}),
    )
    .await?;
    app.call(
        "set_config_batch",
        json!({"updates":[
            {"key":"llm.prompt_overrides.tone","value":""},
            {"key":"llm.prompt_overrides.level","value":"Another prompt"}
        ]}),
    )
    .await?;
    app.call(
        "set_config",
        json!({"key":"llm.prompt_overrides.level","value":null}),
    )
    .await?;
    assert_eq!(
        ConfigRepository::open(&path)?
            .config
            .get("llm.prompt_overrides"),
        &json!({"persona":{"enabled":false,"prompt":"Stored draft"}})
    );
    app.close().await
}

#[tokio::test]
async fn post_rename_sync_failure_keeps_published_config_and_reports_uncertain_durability()
-> Result<()> {
    use std::sync::atomic::AtomicUsize;
    use vocal_more_backend::config::ConfigRepository;

    let temp = tempfile::tempdir()?;
    let path = temp.path().join("config.yaml");
    let mut options = Options::new(temp.path().into());
    options.allow_test_sources = true;
    let attempts = Arc::new(AtomicUsize::new(0));
    let counted = attempts.clone();
    let published_path = path.clone();
    options.set_config_directory_sync_hook_for_test(move || {
        assert_eq!(
            ConfigRepository::open(&published_path)
                .unwrap()
                .config
                .get("api_key"),
            "synthetic-published-key"
        );
        if counted.fetch_add(1, Ordering::Relaxed) < 3 {
            Err(std::io::Error::other("injected post-rename failure"))
        } else {
            Ok(())
        }
    });
    let app = Application::open(options).await?;
    let mut events = app.subscribe();
    let receipt = app
        .call("set_api_key", json!({"value":"synthetic-published-key"}))
        .await?;
    assert_eq!(
        receipt,
        json!({"ok":true,"durability":"directory_sync_failed"})
    );
    assert_eq!(attempts.load(Ordering::Relaxed), 2);
    let change = event(&mut events, "config_changed").await?;
    let snapshot = app.call("snapshot", json!({})).await?;
    assert_eq!(snapshot["config_revision"], change["config_revision"]);
    assert_eq!(snapshot["api_key_set"], true);
    assert_eq!(
        snapshot["config"],
        ConfigRepository::open(&path)?.config.public()
    );
    assert_eq!(
        event(&mut events, "warning").await?["durability"],
        "directory_sync_failed"
    );
    app.call("reveal_api_key", json!({})).await?;
    assert_eq!(
        event(&mut events, "api_key_revealed").await?["value"],
        "synthetic-published-key"
    );

    // A later write must replay against the already-published document. The
    // next sync attempt fails once and succeeds on retry.
    let receipt = app
        .call("set_config", json!({"key":"ui.language","value":"zh"}))
        .await?;
    assert_eq!(receipt, json!({"ok":true}));
    assert_eq!(attempts.load(Ordering::Relaxed), 4);
    app.close().await?;
    let reopened = ConfigRepository::open(&path)?.config;
    assert_eq!(reopened.get("api_key"), "synthetic-published-key");
    assert_eq!(reopened.get("ui.language"), "zh");
    Ok(())
}

#[tokio::test]
async fn fixture_session_emits_ordered_content_free_trace() -> Result<()> {
    const CHILD: &str = "VOCAL_MORE_TRACE_FIXTURE_CHILD";
    if std::env::var_os(CHILD).is_some() {
        let fixture = Fixture::new().await?;
        let temp = tempfile::tempdir()?;
        let app = fixture.app(temp.path()).await?;
        app.call("list_devices", json!({})).await?;
        let mut events = app.subscribe();
        let (id, edited) = prepare_observation(&app, &mut events).await?;
        app.call("flush_recording_saves", json!({})).await?;
        app.call(
            "finish_observation",
            json!({"observation_id":id,"focused":edited}),
        )
        .await?;
        app.close().await?;
        // Keep the process and trace worker alive until the parent reads the trace.
        let mut ack = String::new();
        std::io::stdin().read_line(&mut ack)?;
        assert_eq!(ack, "trace received\n");
        return Ok(());
    }

    use std::process::Stdio;
    use tokio::io::{AsyncBufReadExt, BufReader};
    let mut child = tokio::process::Command::new(std::env::current_exe()?)
        .args([
            "--exact",
            "application_integration::fixture_session_emits_ordered_content_free_trace",
            "--nocapture",
        ])
        .env(CHILD, "1")
        .env("VOCAL_MORE_TRACE_TIMINGS", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;
    let mut stdin = child.stdin.take().context("missing fixture stdin")?;
    let mut lines = BufReader::new(child.stderr.take().context("missing fixture stderr")?).lines();
    let required: &[&[&str]] = &[
        &["device_enum"],
        &["config_write"],
        &["accepted_generation"],
        &["first_pcm"],
        &["last_pcm"],
        // Provider finalization and the durable WAV seal run concurrently.
        &["wav_sealed", "provider_final"],
        &["result_durable"],
        &["ax_projection"],
    ];
    let mut index = 0;
    let mut remaining = required[index].to_vec();
    let mut last = 0;
    timeout(Duration::from_secs(10), async {
        while let Some(line) = lines.next_line().await? {
            for content in [
                "rust文本",
                "Rust文本",
                "synthetic-secret-must-never-leave-process",
            ] {
                assert!(!line.contains(content), "trace leaked fixture content");
            }
            let Some(stage) = line.strip_prefix("vocal_more_timing stage=") else {
                continue;
            };
            let fields = stage.split_ascii_whitespace().collect::<Vec<_>>();
            assert_eq!(fields.len(), 3, "{line}");
            assert!(
                fields[0]
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c == '_')
            );
            let elapsed: f64 = fields[1]
                .strip_prefix("elapsed_ms=")
                .context("elapsed")?
                .parse()?;
            assert!(elapsed.is_finite() && elapsed >= 0.0);
            let timestamp: u64 = fields[2]
                .strip_prefix("timestamp_ms=")
                .context("timestamp")?
                .parse()?;
            assert!(timestamp >= last, "{line}");
            last = timestamp;
            remaining.retain(|stage| *stage != fields[0]);
            if remaining.is_empty() && index < required.len() {
                index += 1;
                if let Some(stages) = required.get(index) {
                    remaining.extend_from_slice(stages);
                } else {
                    stdin.write_all(b"trace received\n").await?;
                }
            }
        }
        Ok::<_, anyhow::Error>(())
    })
    .await
    .with_context(|| format!("waiting for trace stages {remaining:?}"))??;
    assert_eq!(index, required.len(), "missing trace stages {remaining:?}");
    assert!(child.wait().await?.success());
    Ok(())
}

/// Offline latency control: generated PCM, loopback provider, disposable history.
/// Prints only elapsed milliseconds; no provider text, settings or credentials.
#[tokio::test]
async fn offline_dictation_latency_probe() -> Result<()> {
    let fixture = Fixture::new().await?;
    let temp = tempfile::tempdir()?;
    let app = fixture.app(temp.path()).await?;
    app.call(
        "set_config",
        json!({"key":"default_mode","value":"walkie_talkie"}),
    )
    .await?;
    let mut events = app.subscribe();
    let mut start_ms = Vec::new();
    let mut paste_ms = Vec::new();
    let mut durable_ms = Vec::new();
    let mut claim_ms = Vec::new();
    for _ in 0..8 {
        let start = std::time::Instant::now();
        let session = app
            .call("hotkey_pressed", json!({"source":{"kind":"stream"}}))
            .await?;
        start_ms.push(start.elapsed().as_secs_f64() * 1000.0);
        for _ in 0..5 {
            app.call("append",json!({"generation":session["generation"],"pcm_base64":STANDARD.encode(vec![0u8;1280])})).await?;
        }
        let finish = std::time::Instant::now();
        app.call("hotkey_released", json!({})).await?;
        let result = event(&mut events, "final_result").await?;
        assert_eq!(result["generation"], session["generation"]);
        let paste = event(&mut events, "paste_requested").await?;
        paste_ms.push(finish.elapsed().as_secs_f64() * 1000.0);
        app.call("flush_recording_saves", json!({})).await?;
        durable_ms.push(finish.elapsed().as_secs_f64() * 1000.0);
        let claim = std::time::Instant::now();
        let claimed = app
            .call("claim_paste", json!({"token":paste["token"]}))
            .await?;
        assert_ne!(claimed["cancelled"], true);
        assert_eq!(claimed["token"], paste["token"]);
        app.call(
            "prepare_paste_observation",
            json!({"token":paste["token"],"snapshot":null}),
        )
        .await?;
        claim_ms.push(claim.elapsed().as_secs_f64() * 1000.0);
        idle(&app).await?;
    }
    for (stage, mut values) in [
        ("start_rpc", start_ms),
        ("stop_to_paste_ready", paste_ms),
        ("stop_to_durable_save", durable_ms),
        ("claim_prepare", claim_ms),
    ] {
        values.sort_by(f64::total_cmp);
        let p95_idx = ((values.len() as f64) * 0.95).ceil() as usize;
        let p95_idx = p95_idx.saturating_sub(1).min(values.len() - 1);
        println!(
            "offline_latency stage={stage} samples={} min_ms={:.3} median_ms={:.3} p95_ms={:.3} max_ms={:.3}",
            values.len(),
            values[0],
            values[values.len() / 2],
            values[p95_idx],
            values[values.len() - 1]
        );
    }
    app.call("shutdown", json!({})).await?;
    Ok(())
}

#[tokio::test]
async fn message_asr_dual_track_and_cross_turn_context_work_end_to_end() -> Result<()> {
    let fixture = Fixture::new().await?;
    let temp = tempfile::tempdir()?;
    let app = fixture.app(temp.path()).await?;
    app.call(
        "set_asr_model",
        json!({"model":"qwen-audio-3.1-asr-flash-message"}),
    )
    .await?;
    let mut events = app.subscribe();

    // Turn 1: Option B runs faithful Stage 1 ASR + always-on Stage 2 polish (deepseek-v4.1-flash-1214).
    let started = app
        .call(
            "start",
            json!({
                "source": {"kind": "stream"},
                "cursor_context": {
                    "app_name": "Cursor",
                    "app_bundle_id": "com.todesktop.230313mzl4w4u92",
                    "window_title": "provider.rs — vocal-more",
                    "before_cursor": "let route = needs_second_stage_polish(&config);",
                    "after_cursor": "",
                    "selected_text": "ButterworthHighpass4"
                }
            }),
        )
        .await?;
    for _ in 0..5 {
        app.call(
            "append",
            json!({"generation": started["generation"], "pcm_base64": STANDARD.encode(vec![1u8; 1280])}),
        )
        .await?;
    }
    app.call("finish", json!({})).await?;
    let first = event(&mut events, "final_result").await?;
    assert_eq!(first["text"], "润色后的 rust 文本");
    let requests_1 = fixture.requests.lock().unwrap().clone();
    assert_eq!(requests_1.len(), 1);
    assert_eq!(requests_1[0]["model"], "deepseek-v4.1-flash-1214");
    let session_1 = fixture.sessions.lock().unwrap()[0].clone();
    assert_eq!(
        session_1["payload"]["model"],
        "qwen-audio-3.1-asr-flash-message"
    );
    assert_eq!(
        session_1["payload"]["parameters"]["disfluency_removal_enabled"],
        false
    );
    let vocab = session_1["payload"]["parameters"]["vocabulary"]
        .as_object()
        .unwrap();
    assert_eq!(
        vocab.get("ButterworthHighpass4"),
        Some(&json!(50)),
        "selected identifier must be promoted as dynamic super hotword: {vocab:?}"
    );
    idle(&app).await?;

    // Turn 2: switch to balanced polish; Stage 2 still runs deepseek-v4.1-flash-1214 and carries turn 1 in recent history.
    app.call(
        "set_config",
        json!({"key": "llm.level", "value": "balanced"}),
    )
    .await?;
    let started_2 = app
        .call(
            "start",
            json!({
                "source": {"kind": "stream"},
                "cursor_context": {
                    "app_name": "Cursor",
                    "app_bundle_id": "com.todesktop.230313mzl4w4u92",
                    "window_title": "provider.rs — vocal-more",
                    "before_cursor": "",
                    "after_cursor": "",
                    "selected_text": ""
                }
            }),
        )
        .await?;
    for _ in 0..5 {
        app.call(
            "append",
            json!({"generation": started_2["generation"], "pcm_base64": STANDARD.encode(vec![1u8; 1280])}),
        )
        .await?;
    }
    app.call("finish", json!({})).await?;
    let second = event(&mut events, "final_result").await?;
    assert_eq!(second["text"], "润色后的 rust 文本");
    let requests = fixture.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[1]["model"], "deepseek-v4.1-flash-1214");
    let session_2 = fixture.sessions.lock().unwrap()[1].clone();
    let turns = session_2["payload"]["input"]["context"].as_array().unwrap();
    assert!(
        turns.iter().any(|t| {
            t["content"][0]["text"]
                .as_str()
                .is_some_and(|s| s.contains("润色后的 rust 文本"))
        }),
        "turn 2 must carry recent dictation history for the same app: {turns:?}"
    );
    idle(&app).await?;

    // Turn 3: disabling cursor_context_enabled drops cursor/title text (PrivacyOnly mode) while
    // keeping per-app semantic memory turns; disabling semantic_memory as well sends no context.
    app.call(
        "set_config",
        json!({"key": "cursor_context_enabled", "value": false}),
    )
    .await?;
    let ws_before_3 = fixture.ws_messages.lock().unwrap().len();
    let started_3 = app
        .call("start", json!({"source": {"kind": "stream"}}))
        .await?;
    let privacy_only = app
        .call(
            "update_session_context",
            json!({
                "generation": started_3["generation"],
                "snapshot": {
                    "app_name": "Cursor",
                    "app_bundle_id": "com.todesktop.230313mzl4w4u92",
                    "window_title": "provider.rs",
                    "before_cursor": "let secret_cursor_var = 1;"
                }
            }),
        )
        .await?;
    assert_eq!(privacy_only["accepted"], true);
    for _ in 0..5 {
        app.call(
            "append",
            json!({"generation": started_3["generation"], "pcm_base64": STANDARD.encode(vec![1u8; 1280])}),
        )
        .await?;
    }
    app.call("finish", json!({})).await?;
    let _ = event(&mut events, "final_result").await?;
    let ws_turn_3: String = fixture.ws_messages.lock().unwrap()[ws_before_3..]
        .iter()
        .map(Value::to_string)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        !ws_turn_3.contains("secret_cursor_var") && !ws_turn_3.contains("provider.rs"),
        "disabled cursor_context_enabled must never send cursor/window text: {ws_turn_3}"
    );
    assert!(
        ws_turn_3.contains("润色后的 rust 文本"),
        "PrivacyOnly mode still provides per-app persisted recent turns: {ws_turn_3}"
    );
    idle(&app).await?;

    // Turn 4: disabling semantic_memory as well rejects late context updates and sends no context.
    app.call(
        "set_config",
        json!({"key": "semantic_memory.enabled", "value": false}),
    )
    .await?;
    let started_4 = app
        .call("start", json!({"source": {"kind": "stream"}}))
        .await?;
    let rejected = app
        .call(
            "update_session_context",
            json!({
                "generation": started_4["generation"],
                "snapshot": {
                    "app_name": "Cursor",
                    "app_bundle_id": "com.todesktop.230313mzl4w4u92",
                    "window_title": "provider.rs",
                    "before_cursor": "let x = 1;"
                }
            }),
        )
        .await?;
    assert_eq!(rejected["accepted"], false);
    for _ in 0..5 {
        app.call(
            "append",
            json!({"generation": started_4["generation"], "pcm_base64": STANDARD.encode(vec![1u8; 1280])}),
        )
        .await?;
    }
    app.call("finish", json!({})).await?;
    let _ = event(&mut events, "final_result").await?;
    let session_4 = fixture.sessions.lock().unwrap()[3].clone();
    assert!(
        session_4["payload"]["input"].get("context").is_none(),
        "disabling both cursor_context and semantic_memory must send no input.context: {session_4}"
    );
    idle(&app).await?;

    app.call("shutdown", json!({})).await?;
    Ok(())
}

#[tokio::test]
async fn excluded_and_unverified_dictations_do_not_enter_recent_context() -> Result<()> {
    let fixture = Fixture::new().await?;
    let temp = tempfile::tempdir()?;
    let app = fixture.app(temp.path()).await?;
    app.call(
        "set_asr_model",
        json!({"model":"qwen-audio-3.1-asr-flash-message"}),
    )
    .await?;
    let mut events = app.subscribe();
    let allowed = "com.example.allowed";
    let private = "com.example.private";
    app.call(
        "set_config",
        json!({"key":"dictionary_learning.excluded_bundle_ids","value":[private]}),
    )
    .await?;
    app.call("set_config", json!({"key":"llm.level","value":"balanced"}))
        .await?;

    let listed = json!({"app_bundle_id":private,"before_cursor":"ExcludedCursorToken"});
    let flagged =
        json!({"app_bundle_id":allowed,"excluded":true,"before_cursor":"ExcludedCursorToken"});
    let initial_allowed = json!({"app_bundle_id":allowed,"before_cursor":"BeforeExclusionToken"});
    let unverified = json!({"before_cursor":"UnverifiedCursorToken"});
    let cases = [
        (listed.clone(), None),
        (flagged.clone(), None),
        (initial_allowed.clone(), Some(listed)),
        (initial_allowed, Some(flagged)),
        (unverified, None),
        (Value::Null, None),
    ];
    let mut previous_text = Value::Null;
    for (initial, late) in cases {
        let started = app
            .call(
                "start",
                json!({"source":{"kind":"stream"},"cursor_context":initial}),
            )
            .await?;
        if let Some(snapshot) = late {
            let update = app
                .call(
                    "update_session_context",
                    json!({"generation":started["generation"],"snapshot":snapshot}),
                )
                .await?;
            assert_eq!(update["accepted"], false);
        }
        finish_stream(&app, &started["generation"]).await?;
        let result = event(&mut events, "final_result").await?;
        previous_text = result["text"].clone();
        let prompt = fixture.requests.lock().unwrap().last().unwrap().to_string();
        assert!(!prompt.contains("ExcludedCursorToken"), "{prompt}");
        assert!(!prompt.contains("BeforeExclusionToken"), "{prompt}");
        idle(&app).await?;
    }

    // Re-admit the private bundle to check whether any of its prior turns were saved.
    app.call(
        "set_config",
        json!({"key":"dictionary_learning.excluded_bundle_ids","value":[]}),
    )
    .await?;
    for bundle in [allowed, private] {
        let started = app
            .call(
                "start",
                json!({"source":{"kind":"stream"},"cursor_context":{
                    "app_bundle_id":bundle,"window_title":"Allowed document"
                }}),
            )
            .await?;
        finish_stream(&app, &started["generation"]).await?;
        let _ = event(&mut events, "final_result").await?;
        let prompt = fixture.requests.lock().unwrap().last().unwrap().to_string();
        assert!(
            !prompt.contains(previous_text.as_str().unwrap()),
            "{prompt}"
        );
        let session = fixture.sessions.lock().unwrap().last().unwrap().to_string();
        assert!(
            !session.contains(previous_text.as_str().unwrap()),
            "{session}"
        );
        idle(&app).await?;
    }

    let started = app
        .call("start", json!({"source":{"kind":"stream"}}))
        .await?;
    let update = app
        .call(
            "update_session_context",
            json!({"generation":started["generation"],"snapshot":{
                "app_bundle_id":allowed,"window_title":"Allowed document"
            }}),
        )
        .await?;
    assert_eq!(update["accepted"], true);
    finish_stream(&app, &started["generation"]).await?;
    let _ = event(&mut events, "final_result").await?;
    let prompt = fixture.requests.lock().unwrap().last().unwrap().to_string();
    assert!(prompt.contains(previous_text.as_str().unwrap()), "{prompt}");
    app.close().await
}

#[tokio::test]
async fn dictionary_learning_requires_a_nonexcluded_bundle() -> Result<()> {
    let fixture = Fixture::new().await?;
    let temp = tempfile::tempdir()?;
    let app = fixture.app(temp.path()).await?;
    app.call(
        "set_config",
        json!({"key":"dictionary_learning.enabled","value":true}),
    )
    .await?;
    app.call(
        "set_config",
        json!({"key":"dictionary_learning.excluded_bundle_ids","value":["com.example.private"]}),
    )
    .await?;
    // Explicitly excluded bundles or excluded origins remain rejected.
    for origin in [
        json!({"app_bundle_id":" com.example.private "}),
        json!({"app_bundle_id":"com.example.allowed","excluded":true}),
    ] {
        let mut evidence = origin;
        evidence["raw_text"] = json!("github");
        evidence["pasted_text"] = json!("github");
        evidence["baseline_text"] = json!("github");
        evidence["edited_text"] = json!("GitHub");
        let error = app
            .call("submit_correction", json!({"evidence":evidence}))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("excluded"), "{error:#}");
    }
    assert_eq!(
        app.call("get_dictionary_learning", json!({})).await?,
        json!([])
    );
    assert!(fixture.requests.lock().unwrap().is_empty());
    // Unbundled CLI apps (empty or missing bundle ID) are allowed when not excluded.
    for origin in [
        json!({}),
        json!({"app_bundle_id":null}),
        json!({"app_bundle_id":""}),
        json!({"app_bundle_id":" "}),
    ] {
        let mut evidence = origin;
        evidence["raw_text"] = json!("github");
        evidence["pasted_text"] = json!("github");
        evidence["baseline_text"] = json!("github");
        evidence["edited_text"] = json!("GitHub");
        app.call("submit_correction", json!({"evidence":evidence}))
            .await?;
    }
    app.close().await
}

#[tokio::test]
async fn dictionary_edit_batch_restore_reload_and_learning_clear_work_end_to_end() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let app = Application::open(Options::new(temp.path().into())).await?;

    let initial = app.call("snapshot", json!({})).await?;
    assert_eq!(
        initial["dictionary_path"].as_str(),
        Some(
            temp.path()
                .join("dictionary.yaml")
                .to_string_lossy()
                .as_ref()
        )
    );

    // Batch add: 2 new entries + 1 merge + 1 empty skipped.
    let batch = app
        .call(
            "ui_action",
            json!({
                "action": "batchAddDictEntries",
                "entries": [
                    {"term": "Kubernetes", "aliases": ["k8s", "库伯内蒂斯"]},
                    {"term": "GPUI", "aliases": ["gp ui"]},
                    {"term": "Kubernetes", "aliases": ["k8s", "K8S"]},
                    {"term": "   ", "aliases": ["ignored"]}
                ]
            }),
        )
        .await?;
    assert_eq!(batch["summary"]["added_terms"], 2);
    assert_eq!(batch["summary"]["updated_terms"], 1);
    assert_eq!(batch["summary"]["added_aliases"], 4);
    assert_eq!(batch["summary"]["skipped"], 1);

    // Update in place with expected_aliases precondition and rename conflict rejection.
    assert!(
        app.call(
            "ui_action",
            json!({
                "action": "updateDictEntry",
                "old_term": "GPUI",
                "term": "GPUI Kit",
                "aliases": ["gp ui", "gpui kit"],
                "expected_aliases": ["stale alias"]
            })
        )
        .await
        .is_err()
    );
    assert!(
        app.call(
            "ui_action",
            json!({
                "action": "updateDictEntry",
                "old_term": "GPUI",
                "term": "Kubernetes",
                "aliases": ["gp ui"]
            })
        )
        .await
        .is_err()
    );
    app.call(
        "ui_action",
        json!({
            "action": "updateDictEntry",
            "old_term": "GPUI",
            "term": "GPUI Kit",
            "aliases": ["gp ui", "gpui kit"],
            "expected_aliases": ["gp ui"]
        }),
    )
    .await?;
    let entries = app.call("get_dictionary", json!({})).await?;
    assert_eq!(entries[0]["term"], "Kubernetes");
    assert_eq!(entries[1]["term"], "GPUI Kit");
    assert_eq!(entries[1]["aliases"], json!(["gp ui", "gpui kit"]));

    // Immediate remove returns authoritative removed metadata; restore puts it back at original index.
    let removed = app
        .call(
            "ui_action",
            json!({"action": "removeDictEntry", "term": "Kubernetes"}),
        )
        .await?;
    assert_eq!(removed["removed"][0]["index"], 0);
    assert_eq!(
        app.call("get_dictionary", json!({})).await?[0]["term"],
        "GPUI Kit"
    );

    app.call(
        "ui_action",
        json!({"action": "restoreDictEntries", "entries": removed["removed"]}),
    )
    .await?;
    let restored = app.call("get_dictionary", json!({})).await?;
    assert_eq!(restored[0]["term"], "Kubernetes");
    assert_eq!(restored[1]["term"], "GPUI Kit");

    // Strict reload rejects malformed YAML without emptying live memory, and accepts valid edits & empty list.
    let dict_path = temp.path().join("dictionary.yaml");
    std::fs::write(&dict_path, "not_entries: []\n")?;
    assert!(
        app.call("ui_action", json!({"action": "reloadDict"}))
            .await
            .is_err()
    );
    std::fs::write(&dict_path, "entries:\n  - term: {unexpected: value}\n")?;
    assert!(
        app.call("ui_action", json!({"action": "reloadDict"}))
            .await
            .is_err()
    );
    std::fs::write(
        &dict_path,
        "entries:\n  - term: Valid\n    aliases:\n      - {unexpected: value}\n",
    )?;
    assert!(
        app.call("ui_action", json!({"action": "reloadDict"}))
            .await
            .is_err()
    );
    assert_eq!(
        app.call("get_dictionary", json!({}))
            .await?
            .as_array()
            .unwrap()
            .len(),
        2
    );
    std::fs::write(
        &dict_path,
        "entries:\n  - term: Vocal More\n    aliases:\n      - vocalmore\n",
    )?;
    let reloaded = app
        .call("ui_action", json!({"action": "reloadDict"}))
        .await?;
    assert_eq!(reloaded["count"], 1);
    assert_eq!(
        app.call("get_dictionary", json!({})).await?[0]["term"],
        "Vocal More"
    );

    std::fs::write(&dict_path, "entries: []\n")?;
    let emptied = app
        .call("ui_action", json!({"action": "reloadDict"}))
        .await?;
    assert_eq!(emptied["count"], 0);

    std::fs::remove_file(&dict_path)?;
    assert!(
        app.call("ui_action", json!({"action": "reloadDict"}))
            .await
            .is_err()
    );

    // Clear learning history RPC succeeds cleanly even when empty.
    let cleared = app
        .call(
            "ui_action",
            json!({"action": "clearDictionaryLearningHistory"}),
        )
        .await?;
    assert_eq!(cleared["cleared"], 0);

    app.call("shutdown", json!({})).await?;
    Ok(())
}

#[tokio::test]
async fn manual_rename_during_classification_does_not_recreate_the_old_term() -> Result<()> {
    let fixture = Fixture::new().await?;
    let dir = tempfile::tempdir()?;
    let app = fixture.app(dir.path()).await?;
    app.call(
        "ui_action",
        json!({"action":"setConfig","key":"dictionary_learning.enabled","value":true}),
    )
    .await?;
    app.call("add_dict_entry", json!({"term":"GitHub","aliases":[]}))
        .await?;
    let gate = Arc::new(Notify::new());
    *fixture.classification_gate.lock().unwrap() = Some(gate.clone());
    let mut events = app.subscribe();
    app.call("submit_correction", json!({"evidence":{
        "raw_text":"github","pasted_text":"github","baseline_text":"github","edited_text":"GitHub",
        "recording_id":"rename-r1","observation_id":"rename-o1","app_bundle_id":"com.example.editor"
    }})).await?;
    timeout(Duration::from_secs(5), fixture.arrived.notified()).await?;
    app.call(
        "update_dict_entry",
        json!({"old_term":"GitHub","term":"Forge","aliases":[]}),
    )
    .await?;
    gate.notify_one();
    timeout(Duration::from_secs(5), async {
        loop {
            let records = app.call("get_dictionary_learning", json!({})).await?;
            if records[0]["status"] == "ignored" {
                assert_eq!(records[0]["reason_code"], "dictionary_conflict");
                break;
            }
            event(&mut events, "dictionary_learning_changed").await?;
        }
        Ok::<_, anyhow::Error>(())
    })
    .await??;
    assert_eq!(
        app.call("get_dictionary", json!({})).await?,
        json!([{"term":"Forge","aliases":[]}])
    );
    app.close().await?;
    Ok(())
}

#[tokio::test]
async fn learning_wakes_again_after_structured_transient_http_failure() -> Result<()> {
    let fixture = Fixture::new().await?;
    fixture.classification_failures.store(1, Ordering::Relaxed);
    let dir = tempfile::tempdir()?;
    let app = fixture.app(dir.path()).await?;
    app.call(
        "set_config",
        json!({"key":"dictionary_learning.enabled","value":true}),
    )
    .await?;
    let mut events = app.subscribe();
    app.call("submit_correction", json!({"evidence":{
        "raw_text":"github","pasted_text":"github","baseline_text":"github","edited_text":"GitHub",
        "recording_id":"retry-r","observation_id":"retry-o","app_bundle_id":"com.example.editor"
    }})).await?;
    let (retry, applied) = timeout(Duration::from_secs(8), async {
        let mut saw_retry = false;
        loop {
            let update = event(&mut events, "dictionary_learning_changed").await?;
            if update["source"] != "automatic" {
                continue;
            }
            match update["status"].as_str() {
                Some("retry") => saw_retry = true,
                Some("applied") => break Ok::<_, anyhow::Error>((saw_retry, update)),
                other => panic!("unexpected learning state {other:?}"),
            }
        }
    })
    .await??;
    assert!(retry);
    assert_eq!(applied["term"], "GitHub");
    assert_eq!(fixture.requests.lock().unwrap().len(), 2);
    app.close().await?;
    Ok(())
}

#[tokio::test]
async fn async_cursor_context_populates_first_run_task_super_hotwords_and_context() -> Result<()> {
    let fixture = Fixture::new().await?;
    let temp = tempfile::tempdir()?;
    let app = fixture.app(temp.path()).await?;
    app.call(
        "set_asr_model",
        json!({"model":"qwen-audio-3.1-asr-flash-message"}),
    )
    .await?;
    let mut events = app.subscribe();

    let started = app
        .call(
            "start",
            json!({
                "source": {"kind": "stream"},
                "await_cursor_context": true
            }),
        )
        .await?;
    // Simulate async macOS AX read completing 12ms after recording started.
    tokio::time::sleep(Duration::from_millis(12)).await;
    let update = app
        .call(
            "update_session_context",
            json!({
                "generation": started["generation"],
                "snapshot": {
                    "app_name": "Cursor",
                    "app_bundle_id": "com.todesktop.230313mzl4w4u92",
                    "window_title": "声学滤波设计 — provider.rs",
                    "before_cursor": "检查 `ButterworthHighpass4` 与 「百炼」 在 Rust 中的表现",
                    "after_cursor": "",
                    "selected_text": "SpeechAnalyzer"
                }
            }),
        )
        .await?;
    assert_eq!(update["accepted"], true);

    finish_stream(&app, &started["generation"]).await?;
    let _ = event(&mut events, "final_result").await?;

    let first_run_task = fixture.sessions.lock().unwrap()[0].clone();
    assert_eq!(
        first_run_task["payload"]["model"],
        "qwen-audio-3.1-asr-flash-message"
    );
    let vocab = first_run_task["payload"]["parameters"]["vocabulary"]
        .as_object()
        .expect("first run-task must include dynamic vocabulary");
    assert_eq!(vocab.get("SpeechAnalyzer"), Some(&json!(50)));
    assert_eq!(vocab.get("ButterworthHighpass4"), Some(&json!(50)));
    assert_eq!(vocab.get("百炼"), Some(&json!(50)));
    assert_eq!(vocab.get("Rust"), Some(&json!(50)));

    let turns = first_run_task["payload"]["input"]["context"]
        .as_array()
        .expect("first run-task must include input.context");
    assert!(
        turns.iter().any(|turn| {
            turn["content"][0]["text"]
                .as_str()
                .is_some_and(|t| t.contains("ButterworthHighpass4") && t.contains("声学滤波设计"))
        }),
        "first run-task missing async cursor context: {turns:?}"
    );

    idle(&app).await?;
    app.close().await?;
    Ok(())
}

#[tokio::test]
async fn async_cursor_context_null_snapshot_wakes_immediately_without_timeout() -> Result<()> {
    let fixture = Fixture::new().await?;
    let temp = tempfile::tempdir()?;
    let app = fixture.app(temp.path()).await?;
    let mut events = app.subscribe();

    let started_at = std::time::Instant::now();
    let started = app
        .call(
            "start",
            json!({
                "source": {"kind": "stream"},
                "await_cursor_context": true
            }),
        )
        .await?;
    let update = app
        .call(
            "update_session_context",
            json!({
                "generation": started["generation"],
                "snapshot": null
            }),
        )
        .await?;
    assert_eq!(update["accepted"], false);

    timeout(Duration::from_secs(2), async {
        while fixture.sessions.lock().unwrap().is_empty() {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await?;
    let elapsed = started_at.elapsed();
    assert!(
        elapsed < Duration::from_millis(45),
        "null snapshot should wake wait_for_initial_context immediately instead of waiting 60ms (took {elapsed:?})"
    );

    finish_stream(&app, &started["generation"]).await?;
    let _ = event(&mut events, "final_result").await?;
    idle(&app).await?;
    app.close().await?;
    Ok(())
}

#[tokio::test]
async fn semantic_memory_manual_notes_delete_clear_and_restart_persistence() -> Result<()> {
    let fixture = Fixture::new().await?;
    let temp = tempfile::tempdir()?;
    let app = fixture.app(temp.path()).await?;

    let initial = app.call("snapshot", json!({})).await?;
    assert_eq!(initial["semantic_memory"]["schema_version"], 2);
    assert_eq!(initial["semantic_memory"]["enabled"], true);
    assert_eq!(initial["semantic_memory"]["model"], "qwen4-max");
    assert_eq!(initial["semantic_memory"]["long_term"], json!([]));
    assert_eq!(initial["semantic_memory"]["apps"], json!([]));

    let added = app
        .call(
            "add_semantic_memory_note",
            json!({"text": "产品名称统一写作 Vocal More"}),
        )
        .await?;
    assert_eq!(added["ok"], true);
    let rev1 = added["semantic_memory"]["view_rev"].as_u64().unwrap();
    assert!(rev1 >= 1);
    let note_id = added["item"]["id"]
        .as_str()
        .context("manual note ID missing")?
        .to_owned();
    assert_eq!(added["item"]["manual"], true);

    let added_camel = app
        .call(
            "addSemanticMemoryNote",
            json!({"text": "技术栈以 Rust + GPUI Kit 为主"}),
        )
        .await?;
    assert!(added_camel["semantic_memory"]["view_rev"].as_u64().unwrap() > rev1);
    let note2_id = added_camel["item"]["id"]
        .as_str()
        .context("second manual note ID missing")?
        .to_owned();

    // Restart and verify persistence.
    app.close().await?;
    let reopened = fixture.app(temp.path()).await?;
    let loaded = reopened.call("getSemanticMemory", json!({})).await?;
    assert_eq!(loaded["long_term"].as_array().unwrap().len(), 2);
    assert!(
        loaded["long_term"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["id"] == note_id)
    );

    // Delete one item and verify persistence across restart.
    let deleted = reopened
        .call(
            "delete_semantic_memory_item",
            json!({"layer": "long_term", "id": note_id}),
        )
        .await?;
    assert_eq!(deleted["deleted"], true);
    reopened.close().await?;

    let reopened2 = fixture.app(temp.path()).await?;
    let after_delete = reopened2.call("get_semantic_memory", json!({})).await?;
    assert_eq!(after_delete["long_term"].as_array().unwrap().len(), 1);
    assert_eq!(after_delete["long_term"][0]["id"], note2_id);

    // Clear all and verify persistence across restart.
    let cleared = reopened2
        .call("clearSemanticMemory", json!({"scope": "all"}))
        .await?;
    assert_eq!(cleared["ok"], true);
    assert_eq!(cleared["semantic_memory"]["long_term"], json!([]));
    reopened2.close().await?;

    let reopened3 = fixture.app(temp.path()).await?;
    let after_clear = reopened3.call("get_semantic_memory", json!({})).await?;
    assert_eq!(after_clear["long_term"], json!([]));
    assert_eq!(after_clear["apps"], json!([]));
    assert_eq!(after_clear["pending_count"], 0);
    reopened3.close().await?;
    Ok(())
}

#[tokio::test]
async fn semantic_memory_refresh_digests_with_qwen4_max_and_injects_high_confidence_only()
-> Result<()> {
    let fixture = Fixture::new().await?;
    let temp = tempfile::tempdir()?;
    let app = fixture.app(temp.path()).await?;
    let mut events = app.subscribe();

    // Run one anchored dictation in Cursor to generate a pending semantic memory signal.
    let started = app
        .call(
            "start",
            json!({
                "source": {"kind": "stream"},
                "cursor_context": {
                    "app_name": "Cursor",
                    "app_bundle_id": "com.todesktop.230313mzl4w4u92",
                    "window_title": "Vocal More 语义记忆开发 — Omni",
                    "before_cursor": "pub struct SemanticMemoryState"
                }
            }),
        )
        .await?;
    finish_stream(&app, &started["generation"]).await?;
    let _ = event(&mut events, "final_result").await?;
    let recorded_ev = event(&mut events, "semantic_memory_changed").await?;
    assert_eq!(recorded_ev["pending_count"], 1);
    assert_eq!(recorded_ev["digesting"], false);
    assert_eq!(recorded_ev["apps"].as_array().unwrap().len(), 1);
    assert_eq!(recorded_ev["apps"][0]["recent_count"], 1);
    idle(&app).await?;

    let before_refresh = app.call("get_semantic_memory", json!({})).await?;
    assert_eq!(before_refresh["pending_count"], 1);

    // Manual refresh ignores 45s debounce and runs Stage 1 (per-app micro-compaction) + Stage 2 (deep dream).
    let refreshing = app.call("refresh_semantic_memory", json!({})).await?;
    assert_eq!(refreshing["digesting"], true);
    assert_eq!(refreshing["started"], true);

    let started_ev = event(&mut events, "semantic_memory_changed").await?;
    assert_eq!(started_ev["digesting"], true);

    let updated = event(&mut events, "semantic_memory_changed").await?;
    assert_eq!(updated["digesting"], false);
    assert_eq!(updated["pending_count"], 0);
    assert_eq!(updated["total_digest_runs"], 2);
    assert!(
        updated["total_digest_cost_cny"]
            .as_f64()
            .is_some_and(|cost| cost > 0.0),
        "expected positive CNY digest cost: {updated}"
    );
    assert!(updated["last_error"].is_null());
    assert_eq!(updated["apps"].as_array().unwrap().len(), 1);
    assert_eq!(updated["apps"][0]["focus"].as_array().unwrap().len(), 2);
    assert_eq!(updated["apps"][0]["durable"].as_array().unwrap().len(), 1);
    assert_eq!(updated["long_term"].as_array().unwrap().len(), 2);

    // Verify DashScope multimodal HTTP requests used qwen4-max with low reasoning effort.
    let requests: Vec<Value> = fixture
        .requests
        .lock()
        .unwrap()
        .iter()
        .filter(|req| req["model"] == "qwen4-max")
        .cloned()
        .collect();
    assert_eq!(
        requests.len(),
        2,
        "expected micro-compaction and deep dream calls"
    );
    for req in &requests {
        assert_eq!(req["model"], "qwen4-max");
        assert_eq!(req["parameters"]["enable_thinking"], true);
        assert_eq!(req["parameters"]["reasoning_effort"], "low");
        assert_eq!(req["parameters"]["result_format"], "message");
    }

    // Subsequent Omni Realtime dictation in Cursor injects Cursor's high-confidence focus/durable
    // + global profile while omitting medium-confidence items.
    app.call(
        "set_asr_model",
        json!({"model": "qwen3.8-omni-flash-realtime"}),
    )
    .await?;
    let sessions_before = fixture.sessions.lock().unwrap().len();
    let started2 = app
        .call(
            "start",
            json!({
                "source": {"kind": "stream"},
                "cursor_context": {
                    "app_name": "Cursor",
                    "app_bundle_id": "com.todesktop.230313mzl4w4u92"
                }
            }),
        )
        .await?;
    finish_stream(&app, &started2["generation"]).await?;
    let _ = event(&mut events, "final_result").await?;
    idle(&app).await?;

    let session_update = fixture.sessions.lock().unwrap()[sessions_before].clone();
    assert_eq!(session_update["type"], "session.update");
    let instructions = session_update["session"]["instructions"]
        .as_str()
        .context("Omni Realtime session.update missing instructions")?;
    assert!(
        instructions.contains("Omni（易误听为欧米）"),
        "high-confidence correction hint missing: {instructions}"
    );
    assert!(
        instructions.contains("Vocal More 语义记忆开发"),
        "high-confidence focus missing: {instructions}"
    );
    assert!(
        instructions.contains("Rust 与 GPUI 桌面语音输入法开发"),
        "global profile missing: {instructions}"
    );
    assert!(
        !instructions.contains("未印证的中置信猜测话题"),
        "medium-confidence item must NOT be injected into dictation prompt: {instructions}"
    );

    // Dictation in an unrelated app gets global profile ONLY — never Cursor's app-specific items.
    let sessions_before_other = fixture.sessions.lock().unwrap().len();
    let started_other = app
        .call(
            "start",
            json!({
                "source": {"kind": "stream"},
                "cursor_context": {
                    "app_name": "Notes",
                    "app_bundle_id": "com.apple.Notes"
                }
            }),
        )
        .await?;
    finish_stream(&app, &started_other["generation"]).await?;
    let _ = event(&mut events, "final_result").await?;
    idle(&app).await?;
    let other_session = fixture.sessions.lock().unwrap()[sessions_before_other].clone();
    let other_instructions = other_session["session"]["instructions"]
        .as_str()
        .unwrap_or("");
    assert!(other_instructions.contains("Rust 与 GPUI 桌面语音输入法开发"));
    assert!(!other_instructions.contains("Omni（易误听为欧米）"));
    assert!(!other_instructions.contains("Vocal More 语义记忆开发"));

    // Disabling semantic_memory stops prompt injection while keeping saved memory intact.
    app.call(
        "set_config",
        json!({"key": "semantic_memory.enabled", "value": false}),
    )
    .await?;
    let sessions_before_disabled = fixture.sessions.lock().unwrap().len();
    let started3 = app
        .call(
            "start",
            json!({
                "source": {"kind": "stream"},
                "cursor_context": {"app_bundle_id": "com.todesktop.230313mzl4w4u92"}
            }),
        )
        .await?;
    finish_stream(&app, &started3["generation"]).await?;
    let _ = event(&mut events, "final_result").await?;
    idle(&app).await?;

    let disabled_update = fixture.sessions.lock().unwrap()[sessions_before_disabled].clone();
    let disabled_instructions = disabled_update["session"]["instructions"]
        .as_str()
        .unwrap_or("");
    assert!(!disabled_instructions.contains("Omni（易误听为欧米）"));
    assert!(!disabled_instructions.contains("Rust 与 GPUI 桌面语音输入法开发"));
    let still_saved = app.call("get_semantic_memory", json!({})).await?;
    assert_eq!(still_saved["enabled"], false);
    assert_eq!(still_saved["long_term"].as_array().unwrap().len(), 2);

    app.close().await?;
    Ok(())
}

#[tokio::test]
async fn excluded_bundles_block_semantic_memory_signals_and_screen_frames() -> Result<()> {
    let fixture = Fixture::new().await?;
    let temp = tempfile::tempdir()?;
    let app = fixture.app(temp.path()).await?;
    let mut events = app.subscribe();

    let private = "com.1password.1password";
    app.call(
        "set_config",
        json!({"key": "dictionary_learning.excluded_bundle_ids", "value": [private]}),
    )
    .await?;
    app.call(
        "add_semantic_memory_note",
        json!({"text": "私密应用绝不应看到的记忆条目"}),
    )
    .await?;

    let jpeg = STANDARD.encode([0xff, 0xd8, 0xff, 0xdb, 1, 2, 3, 0xff, 0xd9]);

    // Case 1: Excluded bundle known at start().
    let started = app
        .call(
            "start",
            json!({
                "source": {"kind": "stream"},
                "screen_context": true,
                "cursor_context": {
                    "app_name": "1Password",
                    "app_bundle_id": private,
                    "window_title": "Vault"
                }
            }),
        )
        .await?;
    let frame_resp = app
        .call(
            "append_screen_frame",
            json!({"generation": started["generation"], "jpeg_base64": jpeg}),
        )
        .await?;
    assert_eq!(frame_resp["accepted"], false);
    finish_stream(&app, &started["generation"]).await?;
    let _ = event(&mut events, "final_result").await?;
    idle(&app).await?;

    let session = fixture.sessions.lock().unwrap()[0].clone();
    assert!(
        session["session"].get("video").is_none(),
        "excluded app must not enable screen video: {session}"
    );
    assert!(
        !session["session"]["instructions"]
            .as_str()
            .unwrap_or("")
            .contains("私密应用绝不应看到的记忆条目"),
        "excluded app must not receive semantic memory"
    );
    assert_eq!(
        app.call("get_semantic_memory", json!({})).await?["pending_count"],
        0
    );

    // Case 2: Excluded bundle discovered asynchronously via update_session_context.
    let started2 = app
        .call(
            "start",
            json!({
                "source": {"kind": "stream"},
                "screen_context": true
            }),
        )
        .await?;
    let late = app
        .call(
            "update_session_context",
            json!({
                "generation": started2["generation"],
                "snapshot": {
                    "app_name": "1Password",
                    "app_bundle_id": private,
                    "window_title": "Vault"
                }
            }),
        )
        .await?;
    assert_eq!(late["accepted"], false);
    let late_frame = app
        .call(
            "append_screen_frame",
            json!({"generation": started2["generation"], "jpeg_base64": jpeg}),
        )
        .await?;
    assert_eq!(late_frame["accepted"], false);
    finish_stream(&app, &started2["generation"]).await?;
    let _ = event(&mut events, "final_result").await?;
    idle(&app).await?;
    assert_eq!(
        app.call("get_semantic_memory", json!({})).await?["pending_count"],
        0
    );

    app.close().await?;
    Ok(())
}

#[tokio::test]
async fn default_option_b_routes_screen_frames_to_stage2_vision_and_omni_keeps_native_video()
-> Result<()> {
    let fixture = Fixture::new().await?;
    let temp = tempfile::tempdir()?;
    let app = fixture.app(temp.path()).await?;
    let mut events = app.subscribe();

    let cfg = app.call("get_config", json!({})).await?;
    assert_eq!(cfg["asr"]["model"], "qwen-audio-3.1-asr-flash-message");
    assert_eq!(cfg["asr"]["whisper_omni_route"], true);
    assert_eq!(cfg["llm"]["model"], "deepseek-v4.1-flash-1214");
    assert_eq!(cfg["screen_context_enabled"], true);

    let jpeg = STANDARD.encode([0xff, 0xd8, 0xff, 0xdb, 1, 2, 3, 0xff, 0xd9]);

    // 1. Option B (message ASR + DeepSeek vision Stage 2 when whisper_omni_route=false) forwards screen frames to Stage 2.
    app.call(
        "set_config",
        json!({"key": "asr.whisper_omni_route", "value": false}),
    )
    .await?;
    let started_option_b = app
        .call(
            "start",
            json!({"source": {"kind": "stream"}, "screen_context": true}),
        )
        .await?;
    let accepted = app
        .call(
            "append_screen_frame",
            json!({"generation": started_option_b["generation"], "jpeg_base64": jpeg}),
        )
        .await?;
    assert_eq!(accepted["accepted"], true);
    finish_stream(&app, &started_option_b["generation"]).await?;
    let _ = event(&mut events, "final_result").await?;
    idle(&app).await?;
    let session_asr = fixture.sessions.lock().unwrap()[0].clone();
    assert_eq!(session_asr["header"]["action"], "run-task");
    assert_eq!(
        session_asr["payload"]["model"],
        "qwen-audio-3.1-asr-flash-message"
    );
    let stage2_req = fixture.requests.lock().unwrap()[0].clone();
    assert_eq!(stage2_req["model"], "deepseek-v4.1-flash-1214");
    assert!(
        stage2_req["messages"][1]["content"]
            .as_array()
            .is_some_and(|parts| parts.iter().any(|p| p["type"] == "image_url")),
        "expected captured ROI frame to attach to Stage 2 multimodal request: {stage2_req}"
    );

    // 2. Switching to Omni realtime starts cleanly with/without screen_context and sends native video config.
    app.call(
        "set_asr_model",
        json!({"model": "qwen3.8-omni-flash-realtime"}),
    )
    .await?;
    let started_no_screen = app
        .call(
            "start",
            json!({"source": {"kind": "stream"}, "screen_context": false}),
        )
        .await?;
    finish_stream(&app, &started_no_screen["generation"]).await?;
    let _ = event(&mut events, "final_result").await?;
    idle(&app).await?;
    assert!(
        fixture.sessions.lock().unwrap()[1]["session"]
            .get("video")
            .is_none()
    );

    let started_with_screen = app
        .call(
            "start",
            json!({"source": {"kind": "stream"}, "screen_context": true}),
        )
        .await?;
    let accepted = app
        .call(
            "append_screen_frame",
            json!({"generation": started_with_screen["generation"], "jpeg_base64": jpeg}),
        )
        .await?;
    assert_eq!(accepted["accepted"], true);
    finish_stream(&app, &started_with_screen["generation"]).await?;
    let _ = event(&mut events, "final_result").await?;
    idle(&app).await?;
    assert_eq!(
        fixture.sessions.lock().unwrap()[2]["session"]["video"]["input"]["representation_compact"],
        "normal"
    );

    // 3. With polish disabled on message ASR, no model in the pipeline supports vision -> append_screen_frame is rejected.
    app.call(
        "set_asr_model",
        json!({"model": "qwen-audio-3.1-asr-flash-message"}),
    )
    .await?;
    app.call(
        "set_config",
        json!({"key": "enable_polish", "value": false}),
    )
    .await?;
    let started_no_vision = app
        .call(
            "start",
            json!({"source": {"kind": "stream"}, "screen_context": true}),
        )
        .await?;
    assert!(
        app.call(
            "append_screen_frame",
            json!({"generation": started_no_vision["generation"], "jpeg_base64": jpeg}),
        )
        .await
        .is_err()
    );
    finish_stream(&app, &started_no_vision["generation"]).await?;
    let _ = event(&mut events, "final_result").await?;
    idle(&app).await?;

    app.close().await?;
    Ok(())
}

#[tokio::test]
async fn secure_field_blocks_semantic_memory_and_screen_even_without_cursor_context() -> Result<()>
{
    let fixture = Fixture::new().await?;
    let temp = tempfile::tempdir()?;
    let app = fixture.app(temp.path()).await?;
    let mut events = app.subscribe();

    app.call(
        "set_config",
        json!({"key": "cursor_context_enabled", "value": false}),
    )
    .await?;
    app.call(
        "add_semantic_memory_note",
        json!({"text": "密码框绝不能收到此记忆"}),
    )
    .await?;

    let jpeg = STANDARD.encode([0xff, 0xd8, 0xff, 0xdb, 1, 2, 3, 0xff, 0xd9]);

    // Case 1: is_secure: true known at start() with cursor_context_enabled == false.
    let started = app
        .call(
            "start",
            json!({
                "source": {"kind": "stream"},
                "screen_context": true,
                "cursor_context": {
                    "app_bundle_id": "com.apple.Notes",
                    "is_secure": true
                }
            }),
        )
        .await?;
    let frame_resp = app
        .call(
            "append_screen_frame",
            json!({"generation": started["generation"], "jpeg_base64": jpeg}),
        )
        .await?;
    assert_eq!(frame_resp["accepted"], false);
    finish_stream(&app, &started["generation"]).await?;
    let _ = event(&mut events, "final_result").await?;
    idle(&app).await?;

    let session = fixture.sessions.lock().unwrap()[0].clone();
    assert!(session["session"].get("video").is_none());
    assert!(
        !session["session"]["instructions"]
            .as_str()
            .unwrap_or("")
            .contains("密码框绝不能收到此记忆")
    );
    assert_eq!(
        app.call("get_semantic_memory", json!({})).await?["pending_count"],
        0
    );

    // Case 2: Late is_secure: true via update_session_context STILL applies when cursor_context_enabled == false.
    let ws_before = fixture.ws_messages.lock().unwrap().len();
    let started2 = app
        .call(
            "start",
            json!({
                "source": {"kind": "stream"},
                "screen_context": true,
                "screen_frame_base64": jpeg
            }),
        )
        .await?;
    let late = app
        .call(
            "update_session_context",
            json!({
                "generation": started2["generation"],
                "snapshot": {
                    "app_bundle_id": "com.apple.Notes",
                    "is_secure": true
                }
            }),
        )
        .await?;
    assert_eq!(late["accepted"], false);
    let late_frame = app
        .call(
            "append_screen_frame",
            json!({"generation": started2["generation"], "jpeg_base64": jpeg}),
        )
        .await?;
    assert_eq!(late_frame["accepted"], false);
    finish_stream(&app, &started2["generation"]).await?;
    let _ = event(&mut events, "final_result").await?;
    idle(&app).await?;

    let ws_slice = fixture.ws_messages.lock().unwrap()[ws_before..].to_vec();
    assert!(
        !ws_slice
            .iter()
            .any(|msg| msg["type"] == "input_image_buffer.append"),
        "queued screen frame must be dropped once is_secure exclusion arrives: {ws_slice:?}"
    );
    assert_eq!(
        app.call("get_semantic_memory", json!({})).await?["pending_count"],
        0
    );

    app.close().await?;
    Ok(())
}

#[tokio::test]
async fn late_case_insensitive_exclusion_drops_queued_frames_and_invalidates_inflight_digest()
-> Result<()> {
    let fixture = Fixture::new().await?;
    let temp = tempfile::tempdir()?;
    let app = fixture.app(temp.path()).await?;
    let mut events = app.subscribe();

    let jpeg = STANDARD.encode([0xff, 0xd8, 0xff, 0xdb, 1, 2, 3, 0xff, 0xd9]);

    // 1. Configure uppercase excluded bundle; lowercase snapshot must match case-insensitively
    // and drop any already-queued initial screen frame.
    app.call(
        "set_config",
        json!({"key": "dictionary_learning.excluded_bundle_ids", "value": ["COM.1PASSWORD.1PASSWORD"]}),
    )
    .await?;
    let ws_before = fixture.ws_messages.lock().unwrap().len();
    let started = app
        .call(
            "start",
            json!({
                "source": {"kind": "stream"},
                "screen_context": true,
                "await_cursor_context": true,
                "screen_frame_base64": jpeg
            }),
        )
        .await?;
    let late = app
        .call(
            "update_session_context",
            json!({
                "generation": started["generation"],
                "snapshot": {
                    "app_name": "1Password",
                    "app_bundle_id": "com.1password.1password",
                    "window_title": "Vault"
                }
            }),
        )
        .await?;
    assert_eq!(late["accepted"], false);
    finish_stream(&app, &started["generation"]).await?;
    let _ = event(&mut events, "final_result").await?;
    idle(&app).await?;

    let ws_slice = fixture.ws_messages.lock().unwrap()[ws_before..].to_vec();
    assert!(
        !ws_slice
            .iter()
            .any(|msg| msg["type"] == "input_image_buffer.append"),
        "case-insensitive late exclusion must drop queued screen frame: {ws_slice:?}"
    );
    assert_eq!(
        app.call("get_semantic_memory", json!({})).await?["pending_count"],
        0
    );

    // 2. Adding an excluded bundle mid-recording transitions the active session to Excluded.
    let started_live = app
        .call(
            "start",
            json!({
                "source": {"kind": "stream"},
                "screen_context": true,
                "cursor_context": {
                    "app_bundle_id": "com.example.vault",
                    "window_title": "Secrets"
                }
            }),
        )
        .await?;
    app.call(
        "set_config",
        json!({"key": "dictionary_learning.excluded_bundle_ids", "value": ["COM.EXAMPLE.VAULT"]}),
    )
    .await?;
    let rejected_frame = app
        .call(
            "append_screen_frame",
            json!({"generation": started_live["generation"], "jpeg_base64": jpeg}),
        )
        .await?;
    assert_eq!(rejected_frame["accepted"], false);
    finish_stream(&app, &started_live["generation"]).await?;
    let _ = event(&mut events, "final_result").await?;
    idle(&app).await?;
    assert_eq!(
        app.call("get_semantic_memory", json!({})).await?["pending_count"],
        0
    );

    // 3. Adding an excluded bundle mid-digest invalidates the in-flight digest and purges excluded signals.
    for bundle in ["com.example.secret", "com.apple.Notes"] {
        let s = app
            .call(
                "start",
                json!({
                    "source": {"kind": "stream"},
                    "cursor_context": {
                        "app_bundle_id": bundle,
                        "window_title": "Doc"
                    }
                }),
            )
            .await?;
        finish_stream(&app, &s["generation"]).await?;
        let _ = event(&mut events, "final_result").await?;
        idle(&app).await?;
    }
    assert_eq!(
        app.call("get_semantic_memory", json!({})).await?["pending_count"],
        2
    );

    let requests_before_refresh = fixture.requests.lock().unwrap().len();
    let gate = Arc::new(Notify::new());
    *fixture.semantic_memory_gate.lock().unwrap() = Some(gate.clone());
    let refreshing = app.call("refresh_semantic_memory", json!({})).await?;
    assert_eq!(refreshing["started"], true);
    assert_eq!(refreshing["digesting"], true);
    timeout(Duration::from_secs(3), fixture.arrived.notified()).await?;

    // Exclude com.example.secret while the multi-app compaction batch is in flight:
    // the batch must cancel immediately so queued com.example.secret is NEVER sent to the LLM.
    let refresh_rev = refreshing["view_rev"].as_u64().unwrap();
    app.call(
        "set_config",
        json!({"key": "dictionary_learning.excluded_bundle_ids", "value": ["COM.EXAMPLE.SECRET"]}),
    )
    .await?;
    *fixture.semantic_memory_gate.lock().unwrap() = None;
    gate.notify_waiters();

    // Wait for cancelled batch completion with view_rev > refresh_rev and digesting == false.
    let done = timeout(Duration::from_secs(5), async {
        loop {
            let ev = event(&mut events, "semantic_memory_changed").await?;
            if ev["view_rev"].as_u64().unwrap_or(0) > refresh_rev && ev["digesting"] == false {
                return Ok::<_, anyhow::Error>(ev);
            }
        }
    })
    .await??;
    let remaining_bundles: Vec<&str> = done["apps"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|a| a["app_bundle_id"].as_str())
        .collect();
    assert_eq!(remaining_bundles, vec!["com.apple.notes"]);
    assert_eq!(done["pending_count"], 1);
    let sent_after_refresh = fixture.requests.lock().unwrap()[requests_before_refresh..].to_vec();
    assert!(
        sent_after_refresh
            .iter()
            .all(|req| !req.to_string().contains("com.example.secret")),
        "queued excluded app must NEVER be sent to LLM after exclusion: {sent_after_refresh:?}"
    );

    // A subsequent clean refresh compacts com.apple.notes and drains pending_count to 0.
    let clean_refresh = app.call("refresh_semantic_memory", json!({})).await?;
    assert_eq!(clean_refresh["started"], true);
    let clean_rev = clean_refresh["view_rev"].as_u64().unwrap();
    let drained = timeout(Duration::from_secs(5), async {
        loop {
            let ev = event(&mut events, "semantic_memory_changed").await?;
            if ev["view_rev"].as_u64().unwrap_or(0) > clean_rev
                && ev["digesting"] == false
                && ev["pending_count"] == 0
            {
                return Ok::<_, anyhow::Error>(ev);
            }
        }
    })
    .await??;
    assert_eq!(drained["pending_count"], 0);

    // 4. Startup filtering purges any excluded ledgers & sole-source global promotions already on disk.
    app.close().await?;
    let mut cfg =
        vocal_more_backend::config::ConfigRepository::open(&temp.path().join("config.yaml"))?;
    cfg.update(
        "dictionary_learning.excluded_bundle_ids",
        &json!(["COM.APPLE.NOTES"]),
    )?;
    let reopened = fixture.app(temp.path()).await?;
    let after_startup = reopened.call("get_semantic_memory", json!({})).await?;
    assert_eq!(after_startup["pending_count"], 0);
    assert_eq!(after_startup["apps"], json!([]));
    assert_eq!(after_startup["long_term"], json!([]));
    reopened.close().await?;
    Ok(())
}

#[tokio::test]
async fn deleting_or_clearing_during_inflight_digest_prevents_resurrection_and_emits_idle()
-> Result<()> {
    let fixture = Fixture::new().await?;
    let temp = tempfile::tempdir()?;
    let app = fixture.app(temp.path()).await?;
    let mut events = app.subscribe();

    // Seed com.apple.notes with one compacted focus item so we can test deleting it mid-Stage 1.
    let s0 = app
        .call(
            "start",
            json!({
                "source": {"kind": "stream"},
                "cursor_context": {"app_bundle_id": "com.apple.Notes", "window_title": "Test"}
            }),
        )
        .await?;
    finish_stream(&app, &s0["generation"]).await?;
    let _ = event(&mut events, "final_result").await?;
    idle(&app).await?;

    let initial_refresh = app.call("refresh_semantic_memory", json!({})).await?;
    assert_eq!(initial_refresh["started"], true);
    let initial_rev = initial_refresh["view_rev"].as_u64().unwrap();
    let seeded = timeout(Duration::from_secs(5), async {
        loop {
            let ev = event(&mut events, "semantic_memory_changed").await?;
            if ev["view_rev"].as_u64().unwrap_or(0) > initial_rev
                && ev["digesting"] == false
                && !ev["apps"][0]["focus"].as_array().unwrap().is_empty()
            {
                return Ok::<_, anyhow::Error>(ev);
            }
        }
    })
    .await??;
    let focus_id = seeded["apps"][0]["focus"][0]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let note = app
        .call("add_semantic_memory_note", json!({"text": "初始备注"}))
        .await?;
    let note_id = note["item"]["id"].as_str().unwrap().to_owned();

    // Queue another dictation in com.apple.notes, pause Stage 1 in flight, then delete the focus item.
    let s1 = app
        .call(
            "start",
            json!({
                "source": {"kind": "stream"},
                "cursor_context": {"app_bundle_id": "com.apple.Notes", "window_title": "Test"}
            }),
        )
        .await?;
    finish_stream(&app, &s1["generation"]).await?;
    let _ = event(&mut events, "final_result").await?;
    idle(&app).await?;

    let gate = Arc::new(Notify::new());
    *fixture.semantic_memory_gate.lock().unwrap() = Some(gate.clone());
    let refreshing = app.call("refresh_semantic_memory", json!({})).await?;
    assert_eq!(refreshing["digesting"], true);
    timeout(Duration::from_secs(3), fixture.arrived.notified()).await?;

    let deleted_focus = app
        .call(
            "delete_semantic_memory_item",
            json!({"layer": "focus", "id": focus_id, "app_bundle_id": "com.apple.Notes"}),
        )
        .await?;
    assert_eq!(deleted_focus["deleted"], true);

    // Also arm dream gate so we can delete the manual note during Stage 2 deep dreaming!
    let dream_gate = Arc::new(Notify::new());
    *fixture.semantic_memory_dream_gate.lock().unwrap() = Some(dream_gate.clone());
    *fixture.semantic_memory_gate.lock().unwrap() = None;
    gate.notify_waiters();

    // Stage 1 finishes (focus patch discarded due to ledger.revision mismatch, signal restored),
    // and Stage 2 starts and blocks on dream_gate.
    timeout(Duration::from_secs(3), fixture.arrived.notified()).await?;
    let deleted_note = app
        .call(
            "delete_semantic_memory_item",
            json!({"layer": "long_term", "id": note_id}),
        )
        .await?;
    assert_eq!(deleted_note["deleted"], true);
    let deleted_note_rev = deleted_note["semantic_memory"]["view_rev"]
        .as_u64()
        .unwrap();
    *fixture.semantic_memory_dream_gate.lock().unwrap() = None;
    dream_gate.notify_waiters();

    let after_delete = timeout(Duration::from_secs(5), async {
        loop {
            let ev = event(&mut events, "semantic_memory_changed").await?;
            if ev["view_rev"].as_u64().unwrap_or(0) > deleted_note_rev && ev["digesting"] == false {
                return Ok::<_, anyhow::Error>(ev);
            }
        }
    })
    .await??;
    assert!(
        !after_delete["apps"][0]["focus"]
            .as_array()
            .unwrap()
            .iter()
            .any(|f| f["id"] == focus_id),
        "deleted focus item must not resurrect after stale Stage 1: {after_delete}"
    );
    assert!(
        !after_delete["long_term"]
            .as_array()
            .unwrap()
            .iter()
            .any(|i| i["id"] == note_id),
        "deleted manual note must not resurrect after stale Stage 2: {after_delete}"
    );
    assert_eq!(after_delete["pending_count"], 1);

    // Pause digest in flight again, then clear("all") and confirm zero resurrection.
    let gate2 = Arc::new(Notify::new());
    *fixture.semantic_memory_gate.lock().unwrap() = Some(gate2.clone());
    let refreshing2 = app.call("refresh_semantic_memory", json!({})).await?;
    assert_eq!(refreshing2["digesting"], true);
    timeout(Duration::from_secs(3), fixture.arrived.notified()).await?;

    let cleared = app
        .call("clear_semantic_memory", json!({"scope": "all"}))
        .await?;
    let cleared_rev = cleared["semantic_memory"]["view_rev"].as_u64().unwrap();
    *fixture.semantic_memory_gate.lock().unwrap() = None;
    gate2.notify_waiters();

    let after_clear = timeout(Duration::from_secs(5), async {
        loop {
            let ev = event(&mut events, "semantic_memory_changed").await?;
            if ev["view_rev"].as_u64().unwrap_or(0) > cleared_rev
                && ev["digesting"] == false
                && ev["pending_count"] == 0
                && ev["apps"] == json!([])
                && ev["long_term"] == json!([])
            {
                return Ok::<_, anyhow::Error>(ev);
            }
        }
    })
    .await??;
    assert_eq!(after_clear["digesting"], false);
    assert_eq!(after_clear["pending_count"], 0);
    assert_eq!(after_clear["apps"], json!([]));
    assert_eq!(after_clear["long_term"], json!([]));

    app.close().await?;
    Ok(())
}

#[tokio::test]
async fn default_semantic_memory_keeps_observe_correction_off_and_bills_malformed_digest()
-> Result<()> {
    let fixture = Fixture::new().await?;
    let temp = tempfile::tempdir()?;
    let app = fixture.app(temp.path()).await?;
    let mut events = app.subscribe();

    // Default config has semantic_memory.enabled == true and dictionary_learning.enabled == true:
    // paste_requested has observe_correction == true (post-paste async observation adds 0ms to paste).
    let started = app
        .call(
            "start",
            json!({
                "source": {"kind": "stream"},
                "cursor_context": {"app_bundle_id": "com.apple.Notes", "app_name": "Notes"}
            }),
        )
        .await?;
    finish_stream(&app, &started["generation"]).await?;
    let _ = event(&mut events, "final_result").await?;
    let paste = event(&mut events, "paste_requested").await?;
    assert_eq!(paste["generation"], started["generation"]);
    assert_eq!(paste["observe_correction"], true);
    idle(&app).await?;

    // Disabling dictionary_learning turns observe_correction off.
    app.call(
        "set_config",
        json!({"key": "dictionary_learning.enabled", "value": false}),
    )
    .await?;
    let started2 = app
        .call(
            "start",
            json!({
                "source": {"kind": "stream"},
                "cursor_context": {"app_bundle_id": "com.apple.Notes", "app_name": "Notes"}
            }),
        )
        .await?;
    finish_stream(&app, &started2["generation"]).await?;
    let _ = event(&mut events, "final_result").await?;
    let paste2 = event(&mut events, "paste_requested").await?;
    assert_eq!(paste2["generation"], started2["generation"]);
    assert_eq!(paste2["observe_correction"], false);
    idle(&app).await?;

    // Malformed JSON response from digest LLM must still record billed API cost and surface last_error.
    fixture
        .semantic_memory_malformed
        .store(true, Ordering::Relaxed);
    let refreshed = app.call("refresh_semantic_memory", json!({})).await?;
    assert_eq!(refreshed["started"], true);
    let failed_ev = timeout(Duration::from_secs(5), async {
        loop {
            let ev = event(&mut events, "semantic_memory_changed").await?;
            if ev["digesting"] == false && ev["last_error"].is_string() {
                return Ok::<_, anyhow::Error>(ev);
            }
        }
    })
    .await??;
    assert!(
        failed_ev["total_digest_cost_cny"]
            .as_f64()
            .is_some_and(|cost| cost > 0.0),
        "malformed JSON digest must still bill API usage: {failed_ev}"
    );
    assert_eq!(failed_ev["pending_count"], 2);

    // Flush any queued background semantic-memory persist via a sync barrier before
    // replacing semantic-memory.json with a directory to force a synchronous write error.
    app.call("clear_semantic_memory", json!({"scope": "long_term"}))
        .await?;
    let mem_path = temp.path().join("semantic-memory.json");
    let _ = std::fs::remove_file(&mem_path);
    std::fs::create_dir(&mem_path)?;
    let write_err = app
        .call("add_semantic_memory_note", json!({"text": "不应假成功"}))
        .await;
    assert!(write_err.is_err(), "expected disk write failure error");
    let mem_after = app.call("get_semantic_memory", json!({})).await?;
    assert_eq!(mem_after["long_term"], json!([]));
    std::fs::remove_dir(&mem_path)?;

    // Once writable again, a subsequent explicit edit succeeds and clears persist errors.
    let recovered = app
        .call(
            "add_semantic_memory_note",
            json!({"text": "恢复后写入成功"}),
        )
        .await?;
    assert_eq!(recovered["ok"], true);
    assert_eq!(
        recovered["semantic_memory"]["long_term"]
            .as_array()
            .unwrap()
            .len(),
        1
    );

    app.close().await?;
    Ok(())
}

#[tokio::test]
async fn per_app_ledger_isolation_and_blank_window_continuity_across_restart() -> Result<()> {
    let fixture = Fixture::new().await?;
    let temp = tempfile::tempdir()?;
    let app = fixture.app(temp.path()).await?;
    app.call(
        "set_asr_model",
        json!({"model": "qwen3.8-omni-flash-realtime"}),
    )
    .await?;
    app.call(
        "set_config",
        json!({"key": "enable_polish", "value": false}),
    )
    .await?;
    let mut events = app.subscribe();

    // Dictate in App Alpha and App Beta (with grounded window titles as anchors).
    for (bundle, name, title) in [
        (
            "com.app.alpha",
            "AlphaApp",
            "Vocal More 语义记忆开发 — Omni",
        ),
        (
            "com.app.beta",
            "BetaApp",
            "Beta 应用专属焦点 — BetaOnlyTerm",
        ),
    ] {
        let s = app
            .call(
                "start",
                json!({
                    "source": {"kind": "stream"},
                    "cursor_context": {
                        "app_bundle_id": bundle,
                        "app_name": name,
                        "window_title": title
                    }
                }),
            )
            .await?;
        finish_stream(&app, &s["generation"]).await?;
        let _ = event(&mut events, "final_result").await?;
        idle(&app).await?;
    }

    // Compact both ledgers and run deep dream.
    let refreshed = app.call("refresh_semantic_memory", json!({})).await?;
    assert_eq!(refreshed["started"], true);
    let refreshed_rev = refreshed["view_rev"].as_u64().unwrap();
    timeout(Duration::from_secs(5), async {
        loop {
            let ev = event(&mut events, "semantic_memory_changed").await?;
            if ev["view_rev"].as_u64().unwrap_or(0) > refreshed_rev
                && ev["digesting"] == false
                && ev["pending_count"] == 0
            {
                return Ok::<_, anyhow::Error>(ev);
            }
        }
    })
    .await??;

    // Restart application to verify persisted per-app ledgers + recent_turns survive restart.
    app.close().await?;
    let reopened = fixture.app(temp.path()).await?;
    reopened
        .call(
            "set_asr_model",
            json!({"model": "qwen3.8-omni-flash-realtime"}),
        )
        .await?;
    let mut events2 = reopened.subscribe();

    // Case 1: Full mode, blank new window in App Alpha (uppercase bundle ID, empty title/cursor)
    // delivered via await_cursor_context + update_session_context.
    let sessions_before = fixture.sessions.lock().unwrap().len();
    let s_blank = reopened
        .call(
            "start",
            json!({
                "source": {"kind": "stream"},
                "await_cursor_context": true
            }),
        )
        .await?;
    let late_blank = reopened
        .call(
            "update_session_context",
            json!({
                "generation": s_blank["generation"],
                "snapshot": {
                    "app_bundle_id": "COM.APP.ALPHA",
                    "app_name": "AlphaApp",
                    "window_title": "",
                    "before_cursor": ""
                }
            }),
        )
        .await?;
    assert_eq!(late_blank["accepted"], true);
    finish_stream(&reopened, &s_blank["generation"]).await?;
    let _ = event(&mut events2, "final_result").await?;
    idle(&reopened).await?;

    let alpha_session = fixture.sessions.lock().unwrap()[sessions_before].clone();
    let alpha_instructions = alpha_session["session"]["instructions"]
        .as_str()
        .context("missing Omni instructions for blank Alpha window")?;
    assert!(
        alpha_instructions.contains("Vocal More 语义记忆开发"),
        "Alpha focus missing in blank window after restart: {alpha_instructions}"
    );
    assert!(
        alpha_instructions.contains("Omni（易误听为欧米）"),
        "Alpha durable missing in blank window after restart: {alpha_instructions}"
    );
    assert!(
        alpha_instructions.contains("Rust 与 GPUI 桌面语音输入法开发"),
        "Global profile missing in blank window after restart: {alpha_instructions}"
    );
    assert!(
        alpha_instructions.contains("生成的 rust 文本"),
        "Alpha persisted recent_turns missing in blank window after restart: {alpha_instructions}"
    );
    assert!(
        !alpha_instructions.contains("BetaOnlyTerm")
            && !alpha_instructions.contains("Beta 应用专属焦点"),
        "Beta memory must never leak into Alpha: {alpha_instructions}"
    );

    // Case 2: PrivacyOnly mode (cursor_context_enabled == false) still injects Alpha memory +
    // recent turns via late update_session_context while sending ZERO cursor/window text.
    reopened
        .call(
            "set_config",
            json!({"key": "cursor_context_enabled", "value": false}),
        )
        .await?;
    let sessions_before_priv = fixture.sessions.lock().unwrap().len();
    let s_priv = reopened
        .call(
            "start",
            json!({
                "source": {"kind": "stream"},
                "await_cursor_context": true
            }),
        )
        .await?;
    let late_priv = reopened
        .call(
            "update_session_context",
            json!({
                "generation": s_priv["generation"],
                "snapshot": {
                    "app_bundle_id": "COM.APP.ALPHA",
                    "app_name": "AlphaApp",
                    "window_title": "PrivateTitleShouldNotLeak",
                    "before_cursor": "PrivateCursorShouldNotLeak"
                }
            }),
        )
        .await?;
    assert_eq!(late_priv["accepted"], true);
    finish_stream(&reopened, &s_priv["generation"]).await?;
    let _ = event(&mut events2, "final_result").await?;
    idle(&reopened).await?;

    let priv_session = fixture.sessions.lock().unwrap()[sessions_before_priv].clone();
    let priv_instructions = priv_session["session"]["instructions"]
        .as_str()
        .context("missing Omni instructions in PrivacyOnly mode")?;
    assert!(priv_instructions.contains("Omni（易误听为欧米）"));
    assert!(priv_instructions.contains("生成的 rust 文本"));
    assert!(!priv_instructions.contains("PrivateTitleShouldNotLeak"));
    assert!(!priv_instructions.contains("PrivateCursorShouldNotLeak"));

    reopened.close().await?;
    Ok(())
}

#[tokio::test]
async fn evidence_gate_schema_v1_migration_and_sole_source_retraction_end_to_end() -> Result<()> {
    let fixture = Fixture::new().await?;
    let temp = tempfile::tempdir()?;

    // Pre-populate a Schema v1 semantic-memory.json before opening Application.
    std::fs::write(
        temp.path().join("semantic-memory.json"),
        serde_json::to_vec_pretty(&json!({
            "schema_version": 1,
            "short_term": [
                {"id": "v1-st", "kind": "topic", "text": "旧版短期记忆应被丢弃", "confidence": "high", "updated_at": 1_000_000_000, "mentions": 2}
            ],
            "long_term": [
                {"id": "v1-manual-id", "kind": "user_note", "text": "用户手工保留备注", "updated_at": 100, "manual": true}
            ],
            "pending_signals": [
                {"id": "v1-p", "timestamp": 100, "kind": "dictation", "app_bundle_id": "", "app_name": "", "window_title": "", "raw_text": "无归属", "final_text": "无归属", "cursor_snippet": ""}
            ],
            "total_digest_cost_cny": 0.015,
            "total_digest_runs": 3
        }))?,
    )?;

    let app = fixture.app(temp.path()).await?;
    let mut events = app.subscribe();

    let migrated = app.call("get_semantic_memory", json!({})).await?;
    assert_eq!(migrated["schema_version"], 2);
    assert_eq!(migrated["pending_count"], 0);
    assert_eq!(migrated["apps"], json!([]));
    assert_eq!(migrated["long_term"].as_array().unwrap().len(), 1);
    assert_eq!(migrated["long_term"][0]["id"], "v1-manual-id");

    // 1. Single unanchored dictation (no window_title, no cursor_snippet, no correction):
    // Deterministic Evidence Gate downgrades LLM's "high" to "medium" -> NOT injected into prompts!
    let s1 = app
        .call(
            "start",
            json!({
                "source": {"kind": "stream"},
                "cursor_context": {"app_bundle_id": "com.app.unanchored", "app_name": "Unanchored"}
            }),
        )
        .await?;
    finish_stream(&app, &s1["generation"]).await?;
    let _ = event(&mut events, "final_result").await?;
    idle(&app).await?;

    let r1 = app.call("refresh_semantic_memory", json!({})).await?;
    let r1_rev = r1["view_rev"].as_u64().unwrap();
    let after_first = timeout(Duration::from_secs(5), async {
        loop {
            let ev = event(&mut events, "semantic_memory_changed").await?;
            if ev["view_rev"].as_u64().unwrap_or(0) > r1_rev
                && ev["digesting"] == false
                && ev["pending_count"] == 0
            {
                return Ok::<_, anyhow::Error>(ev);
            }
        }
    })
    .await??;
    assert_eq!(after_first["apps"][0]["focus"][0]["confidence"], "medium");
    assert_eq!(after_first["apps"][0]["durable"][0]["confidence"], "medium");
    assert_eq!(
        after_first["long_term"].as_array().unwrap().len(),
        1,
        "medium-only app must never promote into global profile: {after_first}"
    );

    let sessions_before_med = fixture.sessions.lock().unwrap().len();
    let s2 = app
        .call(
            "start",
            json!({
                "source": {"kind": "stream"},
                "cursor_context": {"app_bundle_id": "com.app.unanchored", "app_name": "Unanchored"}
            }),
        )
        .await?;
    finish_stream(&app, &s2["generation"]).await?;
    let _ = event(&mut events, "final_result").await?;
    idle(&app).await?;

    let med_session = fixture.sessions.lock().unwrap()[sessions_before_med].clone();
    let med_instructions = med_session["session"]["instructions"]
        .as_str()
        .unwrap_or("");
    assert!(
        !med_instructions.contains("Rust 文本生成调试") && !med_instructions.contains("Rust 文本"),
        "single unanchored item must stay medium and NOT inject: {med_instructions}"
    );

    // 2. Second compaction corroborates mentions == 2 -> promotes to High and injects!
    let r2 = app.call("refresh_semantic_memory", json!({})).await?;
    let r2_rev = r2["view_rev"].as_u64().unwrap();
    let after_second = timeout(Duration::from_secs(5), async {
        loop {
            let ev = event(&mut events, "semantic_memory_changed").await?;
            if ev["view_rev"].as_u64().unwrap_or(0) > r2_rev
                && ev["digesting"] == false
                && ev["pending_count"] == 0
            {
                return Ok::<_, anyhow::Error>(ev);
            }
        }
    })
    .await??;
    assert_eq!(after_second["apps"][0]["focus"][0]["confidence"], "high");
    assert_eq!(after_second["apps"][0]["durable"][0]["confidence"], "high");
    // Deep dream promoted global items sourced solely from com.app.unanchored alongside v1 manual note.
    assert!(after_second["long_term"].as_array().unwrap().len() >= 2);

    // 3. Excluding com.app.unanchored purges its ledger and retracts sole-source auto promotions
    // while keeping the migrated v1 manual note untouched!
    app.call(
        "set_config",
        json!({"key": "dictionary_learning.excluded_bundle_ids", "value": ["COM.APP.UNANCHORED"]}),
    )
    .await?;
    let after_exclude = app.call("get_semantic_memory", json!({})).await?;
    assert_eq!(after_exclude["apps"], json!([]));
    assert_eq!(after_exclude["long_term"].as_array().unwrap().len(), 1);
    assert_eq!(after_exclude["long_term"][0]["id"], "v1-manual-id");
    assert_eq!(after_exclude["long_term"][0]["manual"], true);

    app.close().await?;
    Ok(())
}

#[tokio::test]
async fn concurrent_append_during_inflight_compaction_survives_and_refresh_defers_while_recording()
-> Result<()> {
    let fixture = Fixture::new().await?;
    let temp = tempfile::tempdir()?;
    let app = fixture.app(temp.path()).await?;
    let mut events = app.subscribe();

    // 1. Seed 1 signal in com.app.alpha and pause Stage 1 compaction in flight.
    let s1 = app
        .call(
            "start",
            json!({
                "source": {"kind": "stream"},
                "cursor_context": {
                    "app_bundle_id": "com.app.alpha",
                    "app_name": "Alpha",
                    "window_title": "Doc"
                }
            }),
        )
        .await?;
    finish_stream(&app, &s1["generation"]).await?;
    let _ = event(&mut events, "final_result").await?;
    idle(&app).await?;

    let gate = Arc::new(Notify::new());
    *fixture.semantic_memory_gate.lock().unwrap() = Some(gate.clone());
    let refreshing = app.call("refresh_semantic_memory", json!({})).await?;
    assert_eq!(refreshing["started"], true);
    assert_eq!(refreshing["digesting"], true);
    timeout(Duration::from_secs(3), fixture.arrived.notified()).await?;

    // 2. Complete a brand-new dictation in the SAME app while Stage 1 is in flight!
    let s2 = app
        .call(
            "start",
            json!({
                "source": {"kind": "stream"},
                "cursor_context": {
                    "app_bundle_id": "com.app.alpha",
                    "app_name": "Alpha",
                    "window_title": "Doc"
                }
            }),
        )
        .await?;
    finish_stream(&app, &s2["generation"]).await?;
    let _ = event(&mut events, "final_result").await?;
    idle(&app).await?;

    let during_flight = app.call("get_semantic_memory", json!({})).await?;
    let during_rev = during_flight["view_rev"].as_u64().unwrap();
    assert_eq!(during_flight["pending_count"], 2);

    // Release Stage 1 (and Stage 2): old signal is consumed, new signal MUST survive!
    *fixture.semantic_memory_gate.lock().unwrap() = None;
    gate.notify_waiters();

    let after_compaction = timeout(Duration::from_secs(5), async {
        loop {
            let ev = event(&mut events, "semantic_memory_changed").await?;
            if ev["view_rev"].as_u64().unwrap_or(0) > during_rev && ev["digesting"] == false {
                return Ok::<_, anyhow::Error>(ev);
            }
        }
    })
    .await??;
    assert_eq!(
        after_compaction["pending_count"], 1,
        "newly appended dictation during in-flight compaction must survive: {after_compaction}"
    );
    assert_eq!(after_compaction["apps"][0]["recent_count"], 2);

    // 3. Calling refresh_semantic_memory while a recording is active defers and runs automatically on idle.
    let s3 = app
        .call(
            "start",
            json!({
                "source": {"kind": "stream"},
                "cursor_context": {
                    "app_bundle_id": "com.app.alpha",
                    "app_name": "Alpha",
                    "window_title": "Doc"
                }
            }),
        )
        .await?;
    let deferred = app.call("refresh_semantic_memory", json!({})).await?;
    assert_eq!(deferred["started"], false);
    let deferred_rev = deferred["view_rev"].as_u64().unwrap();

    finish_stream(&app, &s3["generation"]).await?;
    let _ = event(&mut events, "final_result").await?;
    idle(&app).await?;

    // Deferred forced refresh should automatically run and drain all pending signals to 0.
    let auto_drained = timeout(Duration::from_secs(5), async {
        loop {
            let ev = event(&mut events, "semantic_memory_changed").await?;
            if ev["view_rev"].as_u64().unwrap_or(0) > deferred_rev
                && ev["digesting"] == false
                && ev["pending_count"] == 0
            {
                return Ok::<_, anyhow::Error>(ev);
            }
        }
    })
    .await??;
    assert_eq!(auto_drained["pending_count"], 0);

    app.close().await?;
    Ok(())
}

#[tokio::test]
async fn excluding_app_a_while_recording_in_app_b_retracts_global_promotion_live() -> Result<()> {
    let fixture = Fixture::new().await?;
    let temp = tempfile::tempdir()?;
    let app = fixture.app(temp.path()).await?;
    app.call(
        "set_asr_model",
        json!({"model": "qwen3.8-omni-flash-realtime"}),
    )
    .await?;
    app.call(
        "set_config",
        json!({"key": "enable_polish", "value": false}),
    )
    .await?;
    let mut events = app.subscribe();

    // 1. Seed App A (sole source of global profile promotions) and compact + deep dream.
    let s_a = app
        .call(
            "start",
            json!({
                "source": {"kind": "stream"},
                "cursor_context": {
                    "app_bundle_id": "com.app.secret_a",
                    "app_name": "SecretA",
                    "window_title": "Vocal More 语义记忆开发 — Omni (SecretDoc)"
                }
            }),
        )
        .await?;
    finish_stream(&app, &s_a["generation"]).await?;
    let _ = event(&mut events, "final_result").await?;
    idle(&app).await?;

    let r_a = app.call("refresh_semantic_memory", json!({})).await?;
    let r_a_rev = r_a["view_rev"].as_u64().unwrap();
    timeout(Duration::from_secs(5), async {
        loop {
            let ev = event(&mut events, "semantic_memory_changed").await?;
            if ev["view_rev"].as_u64().unwrap_or(0) > r_a_rev
                && ev["digesting"] == false
                && !ev["long_term"].as_array().unwrap().is_empty()
            {
                return Ok::<_, anyhow::Error>(ev);
            }
        }
    })
    .await??;

    // 2. Seed App B with a dictation so App B has its own recent turn (do NOT dream App B).
    let s_b0 = app
        .call(
            "start",
            json!({
                "source": {"kind": "stream"},
                "cursor_context": {
                    "app_bundle_id": "com.app.public_b",
                    "app_name": "PublicB",
                    "window_title": "PublicB.rs"
                }
            }),
        )
        .await?;
    finish_stream(&app, &s_b0["generation"]).await?;
    let _ = event(&mut events, "final_result").await?;
    idle(&app).await?;

    // 3. Start a live recording in App B; wait for the initial WS session.update.
    let sessions_before = fixture.sessions.lock().unwrap().len();
    let s_b1 = app
        .call(
            "start",
            json!({
                "source": {"kind": "stream"},
                "cursor_context": {
                    "app_bundle_id": "com.app.public_b",
                    "app_name": "PublicB",
                    "window_title": "PublicB.rs"
                }
            }),
        )
        .await?;
    // Append one PCM chunk so the WS connection completes session.update before we exclude App A.
    app.call(
        "append",
        json!({
            "generation": s_b1["generation"],
            "pcm_base64": STANDARD.encode(vec![1u8; 1280])
        }),
    )
    .await?;
    timeout(Duration::from_secs(3), async {
        while fixture.sessions.lock().unwrap().len() <= sessions_before {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await?;
    let initial_instructions =
        fixture.sessions.lock().unwrap()[sessions_before]["session"]["instructions"]
            .as_str()
            .unwrap_or("")
            .to_owned();
    assert!(
        initial_instructions.contains("Rust 与 GPUI 桌面语音输入法开发"),
        "expected App A's global promotion initially in App B: {initial_instructions}"
    );
    assert!(initial_instructions.contains("PublicB.rs"));

    // 4. Exclude App A while STILL recording in App B!
    let ws_msgs_after_initial = fixture.ws_messages.lock().unwrap().len();
    app.call(
        "set_config",
        json!({"key": "dictionary_learning.excluded_bundle_ids", "value": ["COM.APP.SECRET_A"]}),
    )
    .await?;
    finish_stream(&app, &s_b1["generation"]).await?;
    let _ = event(&mut events, "final_result").await?;
    idle(&app).await?;

    let post_exclude_msgs = fixture.ws_messages.lock().unwrap()[ws_msgs_after_initial..].to_vec();
    let refreshed_instructions = post_exclude_msgs
        .iter()
        .filter(|m| m["type"] == "session.update")
        .filter_map(|m| m["session"]["instructions"].as_str())
        .next_back()
        .context("expected live session.update refreshing App B after App A exclusion")?;
    assert!(
        !refreshed_instructions.contains("Rust 与 GPUI 桌面语音输入法开发"),
        "retracted App A global promotion must be removed live from App B: {refreshed_instructions}"
    );
    assert!(
        refreshed_instructions.contains("PublicB.rs"),
        "App B cursor context must be preserved on live semantic memory refresh: {refreshed_instructions}"
    );
    assert!(
        refreshed_instructions.contains("生成的 rust 文本"),
        "App B recent_turns must be preserved on live semantic memory refresh: {refreshed_instructions}"
    );

    app.close().await?;
    Ok(())
}

#[tokio::test]
async fn deferred_manual_refresh_while_busy_and_recording_runs_after_both_finish() -> Result<()> {
    let fixture = Fixture::new().await?;
    let temp = tempfile::tempdir()?;
    let app = fixture.app(temp.path()).await?;
    let mut events = app.subscribe();

    // 1. Seed 1 signal in App Alpha and pause a prior digest in flight (busy == true).
    let s1 = app
        .call(
            "start",
            json!({
                "source": {"kind": "stream"},
                "cursor_context": {
                    "app_bundle_id": "com.app.alpha",
                    "app_name": "Alpha",
                    "window_title": "Doc"
                }
            }),
        )
        .await?;
    finish_stream(&app, &s1["generation"]).await?;
    let _ = event(&mut events, "final_result").await?;
    idle(&app).await?;

    let gate = Arc::new(Notify::new());
    *fixture.semantic_memory_gate.lock().unwrap() = Some(gate.clone());
    let first = app.call("refresh_semantic_memory", json!({})).await?;
    assert_eq!(first["started"], true);
    assert_eq!(first["digesting"], true);
    timeout(Duration::from_secs(3), fixture.arrived.notified()).await?;

    // 2. While prior digest is STILL busy, start recording AND request manual refresh!
    let s2 = app
        .call(
            "start",
            json!({
                "source": {"kind": "stream"},
                "cursor_context": {
                    "app_bundle_id": "com.app.alpha",
                    "app_name": "Alpha",
                    "window_title": "Doc"
                }
            }),
        )
        .await?;
    let deferred = app.call("refresh_semantic_memory", json!({})).await?;
    assert_eq!(deferred["started"], false);
    let deferred_rev = deferred["view_rev"].as_u64().unwrap();

    // 3. Finish recording while prior digest is STILL busy (idle() sees busy == true,
    //    must NOT drop semantic_memory_deferred_force!).
    finish_stream(&app, &s2["generation"]).await?;
    let _ = event(&mut events, "final_result").await?;
    idle(&app).await?;
    let still_busy = app.call("get_semantic_memory", json!({})).await?;
    assert_eq!(still_busy["digesting"], true);
    assert_eq!(still_busy["pending_count"], 2);

    // 4. Release the prior digest: once it finishes, the deferred manual refresh MUST automatically
    //    start and drain the newly recorded signal (s2) to pending_count == 0!
    *fixture.semantic_memory_gate.lock().unwrap() = None;
    gate.notify_waiters();

    let fully_drained = timeout(Duration::from_secs(5), async {
        loop {
            let ev = event(&mut events, "semantic_memory_changed").await?;
            if ev["view_rev"].as_u64().unwrap_or(0) > deferred_rev
                && ev["digesting"] == false
                && ev["pending_count"] == 0
            {
                return Ok::<_, anyhow::Error>(ev);
            }
        }
    })
    .await??;
    assert_eq!(fully_drained["pending_count"], 0);

    app.close().await?;
    Ok(())
}

#[tokio::test]
async fn smart_context_prediction_boundary_delivery_and_diagnostics_clear_end_to_end() -> Result<()>
{
    let fixture = Fixture::new().await?;
    let temp = tempfile::tempdir()?;
    let app = fixture.app(temp.path()).await?;
    let mut events = app.subscribe();

    // Disable semantic memory to also verify excluded-app diagnostic clearing works independently
    // of semantic memory ledgers (P1-4).
    app.call(
        "set_config",
        json!({"key": "semantic_memory.enabled", "value": false}),
    )
    .await?;

    // Fixture realtime response normalizes to "生成的 rust 文本". Placing exact cursor after
    // "生成的 rust " in a Markdown document (prose overrides Cursor's Code app prior) triggers
    // conservative echo boundary adjustment on paste_text while keeping final_result.text standalone.
    let started = app
        .call(
            "start",
            json!({
                "source": {"kind": "stream"},
                "cursor_context": {
                    "app_bundle_id": "com.todesktop.230313mzl4w4u92",
                    "app_name": "Cursor",
                    "window_title": "README.md — vocal-more",
                    "before_cursor": "ghp_SecretTokenValue1234567890 润色后的 rust ",
                    "after_cursor": "",
                    "selected_text": "",
                    "field_role": "AXTextArea",
                    "field_kind": "editor",
                    "range_quality": "exact",
                    "capture_elapsed_ms": 9
                }
            }),
        )
        .await?;
    let diag = event(&mut events, "smart_context_updated").await?;
    assert_eq!(diag["access"], "allowed");
    assert_eq!(diag["domain"], "document");
    assert_eq!(diag["ax_elapsed_ms"], 9);
    assert!(diag["redacted_count"].as_u64().unwrap_or(0) >= 1);
    assert!(
        !diag.to_string().contains("SecretTokenValue"),
        "diagnostics must never leak raw secrets: {diag}"
    );
    assert!(
        !diag.to_string().contains("润色后的 rust"),
        "diagnostics must never expose raw cursor text: {diag}"
    );

    finish_stream(&app, &started["generation"]).await?;
    let final_res = event(&mut events, "final_result").await?;
    let paste = event(&mut events, "paste_requested").await?;
    assert_eq!(final_res["text"], "润色后的 rust 文本");
    assert_eq!(paste["delivery_kind"], "complete_adjusted");
    assert_eq!(paste["boundary_adjusted"], true);
    assert_eq!(paste["text"], "文本");

    // Excluding Cursor while semantic_memory is disabled must still immediately clear diagnostics.
    app.call(
        "set_config",
        json!({
            "key": "dictionary_learning.excluded_bundle_ids",
            "value": ["com.todesktop.230313mzl4w4u92"]
        }),
    )
    .await?;
    let cleared_on_exclude = event(&mut events, "smart_context_cleared").await?;
    assert_eq!(cleared_on_exclude["empty"], true);

    // Next dictation in a non-excluded app populates diagnostics, and explicit clear works cleanly.
    let s2 = app
        .call(
            "start",
            json!({
                "source": {"kind": "stream"},
                "cursor_context": {
                    "app_bundle_id": "com.apple.Notes",
                    "app_name": "Notes",
                    "window_title": "规划",
                    "before_cursor": "待办事项",
                    "range_quality": "exact",
                    "capture_elapsed_ms": 4
                }
            }),
        )
        .await?;
    let diag2 = event(&mut events, "smart_context_updated").await?;
    let before_clear_rev = diag2["view_rev"].as_u64().unwrap();
    finish_stream(&app, &s2["generation"]).await?;
    let _ = event(&mut events, "final_result").await?;
    idle(&app).await?;

    let cleared = app
        .call("clear_smart_context_diagnostics", json!({}))
        .await?;
    assert_eq!(cleared["ok"], true);
    assert_eq!(cleared["smart_context"]["empty"], true);
    assert!(cleared["smart_context"]["view_rev"].as_u64().unwrap() > before_clear_rev);

    let cleared_ev = event(&mut events, "smart_context_cleared").await?;
    assert_eq!(cleared_ev["empty"], true);

    app.close().await?;
    Ok(())
}

#[tokio::test]
async fn post_paste_observation_tracks_edits_rejects_excluded_bundle_and_lost_focus_on_poll1()
-> Result<()> {
    let fixture = Fixture::new().await?;
    let temp = tempfile::tempdir()?;
    let app = fixture.app(temp.path()).await?;
    let mut events = app.subscribe();
    app.call(
        "set_config",
        json!({"key": "dictionary_learning.enabled", "value": true}),
    )
    .await?;
    app.call(
        "set_config",
        json!({
            "key": "dictionary_learning.excluded_bundle_ids",
            "value": ["com.example.excluded"]
        }),
    )
    .await?;

    // 1. Legacy compatibility: snapshot == null without post_paste == true returns observation_id: null.
    audio(&app).await?;
    let paste = event(&mut events, "paste_requested").await?;
    app.call("claim_paste", json!({"token": paste["token"]}))
        .await?;
    let legacy_null = app
        .call(
            "prepare_paste_observation",
            json!({"token": paste["token"], "snapshot": null}),
        )
        .await?;
    assert!(legacy_null["observation_id"].is_null());
    idle(&app).await?;

    // 2. Post-paste mode: Poll #1 with excluded bundle ID is rejected immediately before any edit.
    audio(&app).await?;
    let paste = event(&mut events, "paste_requested").await?;
    let pasted_text = paste["text"].as_str().context("paste text")?.to_owned();
    app.call("claim_paste", json!({"token": paste["token"]}))
        .await?;
    let prepared = app
        .call(
            "prepare_paste_observation",
            json!({"token": paste["token"], "snapshot": null, "post_paste": true}),
        )
        .await?;
    let obs_excluded = prepared["observation_id"].clone();
    assert!(obs_excluded.is_string());
    let poll = event(&mut events, "observation_poll").await?;
    assert_eq!(poll["observation_id"], obs_excluded);
    app.call(
        "poll_observation",
        json!({
            "observation_id": obs_excluded,
            "poll_seq": poll["poll_seq"],
            "focused_matches_target": true,
            "focused": {
                "pid": 42,
                "target_id": "secret-field",
                "value": pasted_text,
                "app_bundle_id": "com.example.excluded",
                "app_name": "Excluded",
                "is_secure": false,
                "selection_start": pasted_text.chars().count(),
                "selection_length": 0
            }
        }),
    )
    .await?;
    let ended = event(&mut events, "observation_ended").await?;
    assert_eq!(ended["observation_id"], obs_excluded);
    idle(&app).await?;

    // 3. Post-paste mode: focus lost before Poll #1 (focused_matches_target == false) fails closed.
    audio(&app).await?;
    let paste = event(&mut events, "paste_requested").await?;
    let pasted_text = paste["text"].as_str().context("paste text")?.to_owned();
    app.call("claim_paste", json!({"token": paste["token"]}))
        .await?;
    let prepared = app
        .call(
            "prepare_paste_observation",
            json!({"token": paste["token"], "snapshot": null, "post_paste": true}),
        )
        .await?;
    let obs_lost = prepared["observation_id"].clone();
    let poll = event(&mut events, "observation_poll").await?;
    app.call(
        "poll_observation",
        json!({
            "observation_id": obs_lost,
            "poll_seq": poll["poll_seq"],
            "focused_matches_target": false,
            "focused": {
                "pid": 42,
                "target_id": "other-field",
                "value": pasted_text,
                "app_bundle_id": "com.example.editor",
                "app_name": "Editor",
                "is_secure": false,
                "selection_start": pasted_text.chars().count(),
                "selection_length": 0
            }
        }),
    )
    .await?;
    let ended = event(&mut events, "observation_ended").await?;
    assert_eq!(ended["observation_id"], obs_lost);
    idle(&app).await?;

    // 4. Post-paste mode: happy path locks baseline on Poll #1 and learns correction on finish.
    audio(&app).await?;
    let paste = event(&mut events, "paste_requested").await?;
    let pasted_text = paste["text"].as_str().context("paste text")?.to_owned();
    let edited_text = pasted_text.replace("rust", "Rust");
    assert_ne!(edited_text, pasted_text);
    app.call("claim_paste", json!({"token": paste["token"]}))
        .await?;
    let prepared = app
        .call(
            "prepare_paste_observation",
            json!({"token": paste["token"], "snapshot": null, "post_paste": true}),
        )
        .await?;
    let obs_ok = prepared["observation_id"].clone();
    let poll = event(&mut events, "observation_poll").await?;
    let prefix = "前文 ";
    let suffix = " 后文";
    let baseline_full = format!("{prefix}{pasted_text}{suffix}");
    let caret = prefix.chars().count() + pasted_text.chars().count();
    app.call(
        "poll_observation",
        json!({
            "observation_id": obs_ok,
            "poll_seq": poll["poll_seq"],
            "focused_matches_target": true,
            "focused": {
                "pid": 42,
                "target_id": "editor",
                "value": baseline_full,
                "app_bundle_id": "com.example.editor",
                "app_name": "Editor",
                "is_secure": false,
                "selection_start": caret,
                "selection_length": 0
            }
        }),
    )
    .await?;
    app.call(
        "finish_observation",
        json!({
            "observation_id": obs_ok,
            "focused": {
                "pid": 42,
                "target_id": "editor",
                "value": format!("{prefix}{edited_text}{suffix}"),
                "app_bundle_id": "com.example.editor",
                "app_name": "Editor",
                "is_secure": false,
                "selection_start": caret,
                "selection_length": 0
            }
        }),
    )
    .await?;
    let ended = event(&mut events, "observation_ended").await?;
    assert_eq!(ended["observation_id"], obs_ok);
    let stored = event(&mut events, "dictionary_learning_changed").await?;
    assert_eq!(stored["source"], "observation");
    assert_eq!(stored["records"][0]["observation_id"], obs_ok);

    app.close().await
}

#[tokio::test]
async fn rapid_back_to_back_dictation_flushes_prior_observation_and_stale_cancel_preserves_new_one()
-> Result<()> {
    let fixture = Fixture::new().await?;
    let temp = tempfile::tempdir()?;
    let app = fixture.app(temp.path()).await?;
    let mut events = app.subscribe();
    app.call(
        "set_config",
        json!({"key": "dictionary_learning.enabled", "value": true}),
    )
    .await?;

    // Dictation #1 -> post-paste observation locks baseline and sees an edit.
    audio(&app).await?;
    let paste1 = event(&mut events, "paste_requested").await?;
    let text1 = paste1["text"].as_str().context("paste1 text")?.to_owned();
    let edited1 = text1.replace("rust", "Rust");
    assert_ne!(edited1, text1);
    app.call("claim_paste", json!({"token": paste1["token"]}))
        .await?;
    let obs1 = app
        .call(
            "prepare_paste_observation",
            json!({"token": paste1["token"], "snapshot": null, "post_paste": true}),
        )
        .await?["observation_id"]
        .clone();
    assert!(obs1.is_string());
    let poll1 = event(&mut events, "observation_poll").await?;
    app.call(
        "poll_observation",
        json!({
            "observation_id": obs1,
            "poll_seq": poll1["poll_seq"],
            "focused_matches_target": true,
            "focused": {
                "pid": 42,
                "target_id": "editor",
                "value": text1,
                "app_bundle_id": "com.example.editor",
                "app_name": "Editor",
                "is_secure": false,
                "selection_start": text1.chars().count(),
                "selection_length": 0
            }
        }),
    )
    .await?;
    let poll2 = event(&mut events, "observation_poll").await?;
    app.call(
        "poll_observation",
        json!({
            "observation_id": obs1,
            "poll_seq": poll2["poll_seq"],
            "focused_matches_target": true,
            "focused": {
                "pid": 42,
                "target_id": "editor",
                "value": edited1,
                "app_bundle_id": "com.example.editor",
                "app_name": "Editor",
                "is_secure": false,
                "selection_start": edited1.chars().count(),
                "selection_length": 0
            }
        }),
    )
    .await?;
    idle(&app).await?;

    // Immediately start Dictation #2 before obs1 reaches idle commit!
    // start() must asynchronously flush obs1, emit observation_ended(obs1),
    // enqueue obs1's correction, and NEVER feed Paste #2 into obs1.
    let started2 = app
        .call("start", json!({"source": {"kind": "stream"}}))
        .await?;
    let ended1 = event(&mut events, "observation_ended").await?;
    assert_eq!(ended1["observation_id"], obs1);
    let stored1 = event(&mut events, "dictionary_learning_changed").await?;
    assert_eq!(stored1["source"], "observation");
    assert_eq!(stored1["records"][0]["observation_id"], obs1);

    // Finish Dictation #2 and prepare Observation #2.
    finish_stream(&app, &started2["generation"]).await?;
    let paste2 = event(&mut events, "paste_requested").await?;
    let text2 = paste2["text"].as_str().context("paste2 text")?.to_owned();
    app.call("claim_paste", json!({"token": paste2["token"]}))
        .await?;
    let obs2 = app
        .call(
            "prepare_paste_observation",
            json!({"token": paste2["token"], "snapshot": null, "post_paste": true}),
        )
        .await?["observation_id"]
        .clone();
    assert!(obs2.is_string());
    assert_ne!(obs2, obs1);

    // A stale cancel_observation referencing obs1 MUST NOT drop active obs2.
    app.call("cancel_observation", json!({"observation_id": obs1}))
        .await?;
    let poll_obs2 = event(&mut events, "observation_poll").await?;
    assert_eq!(poll_obs2["observation_id"], obs2);
    let poll_reply = app
        .call(
            "poll_observation",
            json!({
                "observation_id": obs2,
                "poll_seq": poll_obs2["poll_seq"],
                "focused_matches_target": true,
                "focused": {
                    "pid": 42,
                    "target_id": "editor",
                    "value": text2,
                    "app_bundle_id": "com.example.editor",
                    "app_name": "Editor",
                    "is_secure": false,
                    "selection_start": text2.chars().count(),
                    "selection_length": 0
                }
            }),
        )
        .await?;
    assert_ne!(poll_reply["stale"], true);

    // Matching cancel_observation with obs2 DOES end obs2 cleanly.
    app.call("cancel_observation", json!({"observation_id": obs2}))
        .await?;
    let ended2 = event(&mut events, "observation_ended").await?;
    assert_eq!(ended2["observation_id"], obs2);

    app.close().await
}

#[tokio::test]
async fn small_dictionary_with_learning_enabled_skips_embedding_sync() -> Result<()> {
    let fixture = Fixture::new().await?;
    let temp = tempfile::tempdir()?;
    let batches = Arc::new(Mutex::new(Vec::<Vec<String>>::new()));
    let recorded = batches.clone();
    let mut options = fixture.options(temp.path())?;
    options.set_embedding_sync_hook_for_test(move |missing| {
        recorded.lock().unwrap().push(missing.to_vec());
    });
    let app = Application::open(options).await?;

    // Disable semantic_memory; enable cursor_context so start() triggers schedule_embedding_sync
    // with the cursor query, letting us verify whether dictionary entries are included.
    app.call(
        "set_config",
        json!({"key": "semantic_memory.enabled", "value": false}),
    )
    .await?;
    app.call(
        "set_config",
        json!({"key": "cursor_context_enabled", "value": true}),
    )
    .await?;
    app.call(
        "set_config",
        json!({"key": "dictionary_learning.enabled", "value": true}),
    )
    .await?;

    // Add 35 dictionary entries (at the <= 35 threshold).
    for i in 1..=35 {
        app.call("add_dict_entry", json!({"term": format!("TermSmall{i}")}))
            .await?;
    }
    let started1 = app
        .call(
            "start",
            json!({
                "source": {"kind": "stream"},
                "cursor_context": {
                    "app_bundle_id": "com.apple.Notes",
                    "app_name": "Notes",
                    "window_title": "SmallDictCheck",
                    "before_cursor": "small dict query",
                    "range_quality": "exact"
                }
            }),
        )
        .await?;
    assert!(started1["generation"].is_u64());
    timeout(Duration::from_secs(3), async {
        loop {
            if !batches.lock().unwrap().is_empty() {
                return Ok::<_, anyhow::Error>(());
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await??;
    {
        let captured = batches.lock().unwrap();
        assert_eq!(captured.len(), 1);
        assert!(
            !captured[0].iter().any(|s| s.contains("TermSmall")),
            "dictionary with <= 35 entries must not be sent to /embeddings: {:?}",
            captured[0]
        );
    }
    app.call("cancel", json!({})).await?;
    idle(&app).await?;
    // Allow the fixture's failed call_embeddings task to clear embedding_sync_inflight.
    sleep(Duration::from_millis(30)).await;

    // Adding the 36th entry crosses > 35 and includes dictionary entries in embedding sync.
    app.call("add_dict_entry", json!({"term": "TermOverflow36"}))
        .await?;
    let started2 = app
        .call(
            "start",
            json!({
                "source": {"kind": "stream"},
                "cursor_context": {
                    "app_bundle_id": "com.apple.Notes",
                    "app_name": "Notes",
                    "window_title": "LargeDictCheck",
                    "before_cursor": "large dict query",
                    "range_quality": "exact"
                }
            }),
        )
        .await?;
    assert!(started2["generation"].is_u64());
    timeout(Duration::from_secs(3), async {
        loop {
            let has_dict_entry = batches
                .lock()
                .unwrap()
                .iter()
                .any(|batch| batch.iter().any(|s| s.contains("TermSmall")));
            if has_dict_entry {
                return Ok::<_, anyhow::Error>(());
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await??;
    app.call("cancel", json!({})).await?;
    idle(&app).await?;

    app.close().await
}

#[cfg(target_os = "macos")]
fn native_file_backed_devices_fixture(
    dir: &Path,
    devices_file: &Path,
    barrier: Option<(&Path, &Path)>,
) -> Result<vocal_more_core::audio::NativeAudio> {
    let wait_block = match barrier {
        Some((entered, release)) => format!(
            r#"
    if (access({release:?}, F_OK) != 0) {{
        FILE *marker = fopen({entered:?}, "w");
        if (!marker) return -1;
        fclose(marker);
        while (access({release:?}, F_OK) != 0 && access({dir:?}, F_OK) == 0) usleep(1000);
    }}
"#
        ),
        None => String::new(),
    };
    native_device_fixture(
        dir,
        &format!(
            r#"
#define vm_audio_list_devices fixture_list_devices
#include "native_fixture.c"
#undef vm_audio_list_devices

int32_t vm_audio_list_devices(char *buffer, size_t capacity) {{
    atomic_fetch_add(&enumerations, 1);
    {wait_block}
    FILE *file = fopen({devices_file:?}, "rb");
    if (!file) return -1;
    size_t read = fread(buffer, 1, capacity > 0 ? capacity - 1 : 0, file);
    int failed = ferror(file);
    fclose(file);
    if (failed || capacity == 0 || read >= capacity) return -1;
    buffer[read] = '\0';
    return 0;
}}
"#
        ),
    )
}

#[cfg(target_os = "macos")]
async fn wait_for_devices_revision(app: &Application, min_revision: u64) -> Result<Value> {
    timeout(Duration::from_secs(5), async {
        loop {
            let snapshot = app.call("snapshot", json!({})).await?;
            if snapshot["devices_revision"].as_u64().unwrap_or(0) >= min_revision {
                return Ok::<_, anyhow::Error>(snapshot);
            }
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await?
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn fresh_install_builtin_mic_auto_applies_whisper_and_persists_across_reopen() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let devices_file = temp.path().join("devices.json");
    std::fs::write(&devices_file, "[]")?;
    let native = native_file_backed_devices_fixture(temp.path(), &devices_file, None)?;

    let data = temp.path().join("data");
    let mut options = Options::new(data.clone());
    options.native = Some(native);
    let app = Application::open(options).await?;

    // Empty initial device enumeration must not prematurely burn the one-shot flag.
    let empty_snapshot = wait_for_devices_revision(&app, 1).await?;
    assert_eq!(empty_snapshot["devices"], json!([]));
    let before = app.call("get_config", json!({})).await?;
    assert_eq!(before["audio"]["auto_preset_applied"], false);
    assert_eq!(before["audio"]["gain_mode"], "automatic");
    assert_eq!(before["audio"]["gain"], 2.0);

    // First non-empty enumeration with a BuiltIn mic applies whisper and emits config_changed.
    let mut events = app.subscribe();
    std::fs::write(
        &devices_file,
        json!([{
            "name": "MacBook Pro Microphone",
            "uid": "builtin-mic",
            "manufacturer": "Apple Inc.",
            "transport": "built_in",
            "is_default": true,
            "max_input_channels": 1
        }])
        .to_string(),
    )?;
    app.call("refresh_devices", json!({})).await?;
    let changed = event(&mut events, "config_changed").await?;
    assert_eq!(changed["config"]["audio"]["gain_mode"], "manual");
    assert_eq!(changed["config"]["audio"]["gain"], 8.0);
    assert_eq!(changed["config"]["audio"]["highpass_filter"], true);
    assert_eq!(changed["config"]["audio"]["highpass_freq"], 220);
    assert_eq!(changed["config"]["audio"]["soft_limiter"], true);
    assert_eq!(changed["config"]["audio"]["noise_gate"], false);
    assert_eq!(changed["config"]["audio"]["auto_preset_applied"], true);
    app.close().await?;

    // Reopening with a different default device keeps the persisted whisper preset.
    std::fs::write(
        &devices_file,
        json!([{
            "name": "Razer Seiren X",
            "uid": "seiren-x",
            "manufacturer": "Razer Inc.",
            "transport": "usb",
            "is_default": true,
            "max_input_channels": 1
        }])
        .to_string(),
    )?;
    let reopen_dir = temp.path().join("reopen_fixture");
    std::fs::create_dir_all(&reopen_dir)?;
    let mut reopen_options = Options::new(data);
    reopen_options.native = Some(native_file_backed_devices_fixture(
        &reopen_dir,
        &devices_file,
        None,
    )?);
    let reopened = Application::open(reopen_options).await?;
    wait_for_devices_revision(&reopened, 1).await?;
    let persisted = reopened.call("get_config", json!({})).await?;
    assert_eq!(persisted["audio"]["gain_mode"], "manual");
    assert_eq!(persisted["audio"]["gain"], 8.0);
    assert_eq!(persisted["audio"]["highpass_freq"], 220);
    assert_eq!(persisted["audio"]["noise_gate"], false);
    assert_eq!(persisted["audio"]["auto_preset_applied"], true);
    reopened.close().await
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn fresh_install_cardioid_usb_mic_auto_applies_cardioid_preset() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let devices_file = temp.path().join("devices.json");
    std::fs::write(
        &devices_file,
        json!([{
            "name": "Razer Seiren X",
            "uid": "seiren-x",
            "manufacturer": "Razer Inc.",
            "transport": "usb",
            "is_default": true,
            "max_input_channels": 1,
            "input_muted": false,
            "input_volume": 0.75
        }])
        .to_string(),
    )?;
    let mut options = Options::new(temp.path().join("data"));
    options.native = Some(native_file_backed_devices_fixture(
        temp.path(),
        &devices_file,
        None,
    )?);
    let app = Application::open(options).await?;
    let snapshot = wait_for_devices_revision(&app, 1).await?;
    let cfg = app.call("get_config", json!({})).await?;
    assert_eq!(cfg["audio"]["gain_mode"], "manual");
    assert_eq!(cfg["audio"]["gain"], 1.41);
    assert_eq!(cfg["audio"]["highpass_filter"], true);
    assert_eq!(cfg["audio"]["highpass_freq"], 120);
    assert_eq!(cfg["audio"]["soft_limiter"], true);
    assert_eq!(cfg["audio"]["noise_gate"], true);
    assert_eq!(cfg["audio"]["noise_gate_threshold_db"], -38.0);
    assert_eq!(cfg["audio"]["capture_backend"], "low_latency");
    assert_eq!(cfg["audio"]["auto_preset_applied"], true);
    assert_eq!(
        snapshot["audio_input_status"]["device_profile"],
        "cardioid_usb"
    );
    assert_eq!(
        snapshot["audio_input_status"]["profile_advisory"],
        Value::Null
    );
    app.close().await
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn fresh_install_bluetooth_mic_auto_applies_normal_preset() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let devices_file = temp.path().join("devices.json");
    std::fs::write(
        &devices_file,
        json!([{
            "name": "AirPods Pro",
            "uid": "airpods-pro",
            "manufacturer": "Apple Inc.",
            "transport": "bluetooth",
            "is_default": true,
            "max_input_channels": 1
        }])
        .to_string(),
    )?;
    let mut options = Options::new(temp.path().join("data"));
    options.native = Some(native_file_backed_devices_fixture(
        temp.path(),
        &devices_file,
        None,
    )?);
    let app = Application::open(options).await?;
    let snapshot = wait_for_devices_revision(&app, 1).await?;
    let cfg = app.call("get_config", json!({})).await?;
    assert_eq!(cfg["audio"]["gain_mode"], "manual");
    assert_eq!(cfg["audio"]["gain"], 4.0);
    assert_eq!(cfg["audio"]["highpass_filter"], true);
    assert_eq!(cfg["audio"]["highpass_freq"], 200);
    assert_eq!(cfg["audio"]["soft_limiter"], true);
    assert_eq!(cfg["audio"]["noise_gate"], false);
    assert_eq!(cfg["audio"]["auto_preset_applied"], true);
    assert_eq!(
        snapshot["audio_input_status"]["device_profile"],
        "bluetooth"
    );
    app.close().await
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn existing_persisted_config_never_overwrites_audio_even_when_onboarding_reset() -> Result<()>
{
    let temp = tempfile::tempdir()?;
    let data = temp.path().join("data");
    std::fs::create_dir_all(&data)?;
    std::fs::write(
        data.join("config.yaml"),
        "audio:\n  gain_mode: manual\n  gain: 3.25\n  highpass_freq: 160\n  noise_gate: true\nui:\n  onboarding_completed: true\n",
    )?;
    let devices_file = temp.path().join("devices.json");
    std::fs::write(
        &devices_file,
        json!([
            {
                "name": "MacBook Pro Microphone",
                "uid": "builtin-mic",
                "manufacturer": "Apple Inc.",
                "transport": "built_in",
                "is_default": true,
                "max_input_channels": 1
            },
            {
                "name": "Razer Seiren X",
                "uid": "seiren-x",
                "manufacturer": "Razer Inc.",
                "transport": "usb",
                "is_default": false,
                "max_input_channels": 1
            }
        ])
        .to_string(),
    )?;
    let mut options = Options::new(data);
    options.native = Some(native_file_backed_devices_fixture(
        temp.path(),
        &devices_file,
        None,
    )?);
    let app = Application::open(options).await?;
    wait_for_devices_revision(&app, 1).await?;

    let initial = app.call("get_config", json!({})).await?;
    assert_eq!(initial["audio"]["auto_preset_applied"], true);
    assert_eq!(initial["audio"]["gain_mode"], "manual");
    assert_eq!(initial["audio"]["gain"], 3.25);
    assert_eq!(initial["audio"]["highpass_freq"], 160);
    assert_eq!(initial["audio"]["noise_gate"], true);

    // Re-running onboarding on an established config must still protect user audio DSP settings.
    app.call(
        "set_config",
        json!({"key": "ui.onboarding_completed", "value": false}),
    )
    .await?;
    app.call("refresh_devices", json!({})).await?;
    app.call("set_device", json!({"device": "Razer Seiren X"}))
        .await?;
    let after = app.call("get_config", json!({})).await?;
    assert_eq!(after["audio"]["input_device"], "Razer Seiren X");
    assert_eq!(after["audio"]["gain_mode"], "manual");
    assert_eq!(after["audio"]["gain"], 3.25);
    assert_eq!(after["audio"]["highpass_freq"], 160);
    assert_eq!(after["audio"]["noise_gate"], true);
    app.close().await
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn manual_audio_edit_before_device_enumeration_disarms_auto_preset_across_entrypoints()
-> Result<()> {
    let cases = [
        (
            "set_config",
            "set_config",
            json!({"key": "audio.gain", "value": 5.25}),
            "gain",
            json!(5.25),
        ),
        (
            "set_config_batch",
            "set_config_batch",
            json!({"updates": {"audio.highpass_freq": 175}}),
            "highpass_freq",
            json!(175),
        ),
        (
            "set_config_batch_with_stale_flag",
            "set_config_batch",
            json!({"updates": {"audio.highpass_freq": 175, "audio.auto_preset_applied": false}}),
            "highpass_freq",
            json!(175),
        ),
        (
            "sync_form_state",
            "sync_form_state",
            json!({"state": {"audio": {"noise_gate": true}}}),
            "noise_gate",
            json!(true),
        ),
        (
            "onboarding_completed",
            "set_config",
            json!({"key": "ui.onboarding_completed", "value": true}),
            "gain",
            json!(2.0),
        ),
    ];

    for (label, method, params, field, expected) in cases {
        let temp = tempfile::tempdir()?;
        let entered = temp.path().join("entered");
        let release = temp.path().join("release");
        let devices_file = temp.path().join("devices.json");
        std::fs::write(
            &devices_file,
            json!([{
                "name": "MacBook Pro Microphone",
                "uid": "builtin-mic",
                "manufacturer": "Apple Inc.",
                "transport": "built_in",
                "is_default": true,
                "max_input_channels": 1
            }])
            .to_string(),
        )?;
        let mut options = Options::new(temp.path().join("data"));
        options.native = Some(native_file_backed_devices_fixture(
            temp.path(),
            &devices_file,
            Some((&entered, &release)),
        )?);
        let app = Application::open(options).await?;
        timeout(Duration::from_secs(3), async {
            while !entered.exists() {
                sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .with_context(|| format!("{label}: enumeration did not reach barrier"))?;
        assert_eq!(
            app.call("snapshot", json!({})).await?["devices_revision"],
            0
        );

        app.call(method, params).await?;
        let before_devices = app.call("get_config", json!({})).await?;
        assert_eq!(
            before_devices["audio"]["auto_preset_applied"], true,
            "{label}: edit should set audio.auto_preset_applied = true atomically"
        );

        std::fs::write(&release, [])?;
        wait_for_devices_revision(&app, 1).await?;

        let after_devices = app.call("get_config", json!({})).await?;
        assert_eq!(
            after_devices["audio"][field], expected,
            "{label}: slow device enumeration must not clobber edit"
        );
        assert_ne!(
            after_devices["audio"]["gain"], 8.0,
            "{label}: whisper auto-preset must stay disarmed"
        );
        app.close().await?;
    }
    Ok(())
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn onboarding_device_switch_rematches_until_manual_dsp_edit_or_completion() -> Result<()> {
    let devices = json!([
        {
            "name": "MacBook Pro Microphone",
            "uid": "builtin-mic",
            "manufacturer": "Apple Inc.",
            "transport": "built_in",
            "is_default": true,
            "max_input_channels": 1
        },
        {
            "name": "Razer Seiren X",
            "uid": "seiren-x",
            "manufacturer": "Razer Inc.",
            "transport": "usb",
            "is_default": false,
            "max_input_channels": 1
        },
        {
            "name": "AirPods Pro",
            "uid": "airpods-pro",
            "manufacturer": "Apple Inc.",
            "transport": "bluetooth",
            "is_default": false,
            "max_input_channels": 1
        }
    ]);

    // Part A: device switching re-matches during onboarding, then locks after manual DSP edit.
    {
        let temp = tempfile::tempdir()?;
        let devices_file = temp.path().join("devices.json");
        std::fs::write(&devices_file, devices.to_string())?;
        let mut options = Options::new(temp.path().join("data"));
        options.native = Some(native_file_backed_devices_fixture(
            temp.path(),
            &devices_file,
            None,
        )?);
        let app = Application::open(options).await?;
        wait_for_devices_revision(&app, 1).await?;

        let initial = app.call("get_config", json!({})).await?;
        assert_eq!(initial["audio"]["gain"], 8.0);
        assert_eq!(initial["audio"]["highpass_freq"], 220);
        assert_eq!(initial["audio"]["auto_preset_applied"], true);

        app.call("set_device", json!({"device": "Razer Seiren X"}))
            .await?;
        let cardioid = app.call("get_config", json!({})).await?;
        assert_eq!(cardioid["audio"]["input_device"], "Razer Seiren X");
        assert_eq!(cardioid["audio"]["gain"], 1.41);
        assert_eq!(cardioid["audio"]["highpass_freq"], 120);
        assert_eq!(cardioid["audio"]["noise_gate"], true);
        assert_eq!(cardioid["audio"]["capture_backend"], "low_latency");
        assert_eq!(cardioid["audio"]["auto_preset_applied"], true);

        app.call(
            "set_config",
            json!({"key": "audio.input_device", "value": "AirPods Pro"}),
        )
        .await?;
        let normal = app.call("get_config", json!({})).await?;
        assert_eq!(normal["audio"]["input_device"], "AirPods Pro");
        assert_eq!(normal["audio"]["gain"], 4.0);
        assert_eq!(normal["audio"]["highpass_freq"], 200);
        assert_eq!(normal["audio"]["noise_gate"], false);

        app.call("set_device", json!({"device": Value::Null}))
            .await?;
        let builtin = app.call("get_config", json!({})).await?;
        assert_eq!(builtin["audio"]["input_device"], Value::Null);
        assert_eq!(builtin["audio"]["gain"], 8.0);
        assert_eq!(builtin["audio"]["highpass_freq"], 220);

        // Once the user manually edits any audio DSP setting, switching devices stops overwriting.
        app.call("set_config", json!({"key": "audio.gain", "value": 6.25}))
            .await?;
        app.call("set_device", json!({"device": "Razer Seiren X"}))
            .await?;
        let locked = app.call("get_config", json!({})).await?;
        assert_eq!(locked["audio"]["input_device"], "Razer Seiren X");
        assert_eq!(locked["audio"]["gain"], 6.25);
        assert_eq!(locked["audio"]["highpass_freq"], 220);
        assert_eq!(locked["audio"]["noise_gate"], false);
        app.close().await?;
    }

    // Part B: once onboarding completes, device switches never overwrite DSP (even if reset later).
    {
        let temp = tempfile::tempdir()?;
        let devices_file = temp.path().join("devices.json");
        std::fs::write(&devices_file, devices.to_string())?;
        let mut options = Options::new(temp.path().join("data"));
        options.native = Some(native_file_backed_devices_fixture(
            temp.path(),
            &devices_file,
            None,
        )?);
        let app = Application::open(options).await?;
        wait_for_devices_revision(&app, 1).await?;
        assert_eq!(
            app.call("get_config", json!({})).await?["audio"]["gain"],
            8.0
        );

        app.call(
            "set_config",
            json!({"key": "ui.onboarding_completed", "value": true}),
        )
        .await?;
        app.call("set_device", json!({"device": "Razer Seiren X"}))
            .await?;
        let after_complete = app.call("get_config", json!({})).await?;
        assert_eq!(after_complete["audio"]["input_device"], "Razer Seiren X");
        assert_eq!(after_complete["audio"]["gain"], 8.0);
        assert_eq!(after_complete["audio"]["highpass_freq"], 220);
        assert_eq!(after_complete["audio"]["noise_gate"], false);

        // Even resetting onboarding_completed in the same session must not re-enable overwriting.
        app.call(
            "set_config",
            json!({"key": "ui.onboarding_completed", "value": false}),
        )
        .await?;
        app.call("set_device", json!({"device": "AirPods Pro"}))
            .await?;
        let after_reset = app.call("get_config", json!({})).await?;
        assert_eq!(after_reset["audio"]["input_device"], "AirPods Pro");
        assert_eq!(after_reset["audio"]["gain"], 8.0);
        assert_eq!(after_reset["audio"]["highpass_freq"], 220);
        app.close().await?;
    }
    Ok(())
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn full_form_manual_dsp_edit_with_stale_auto_preset_flag_survives_restart() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let data = temp.path().join("data");
    let devices_file = temp.path().join("devices.json");
    std::fs::write(&devices_file, "[]")?;

    let mut options = Options::new(data.clone());
    options.native = Some(native_file_backed_devices_fixture(
        temp.path(),
        &devices_file,
        None,
    )?);
    let app = Application::open(options).await?;
    wait_for_devices_revision(&app, 1).await?;

    let mut form = app.call("get_config", json!({})).await?;
    assert_eq!(form["audio"]["auto_preset_applied"], false);
    assert_eq!(form["ui"]["onboarding_completed"], false);

    // Full-form submit changing only ui.language must not falsely mark manual DSP customization.
    form["ui"]["language"] = json!("en");
    app.call("sync_form_state", json!({"state": form.clone()}))
        .await?;
    let after_lang = app.call("get_config", json!({})).await?;
    assert_eq!(after_lang["ui"]["language"], "en");
    assert_eq!(after_lang["audio"]["auto_preset_applied"], false);

    // Full-form manual DSP edit carrying stale auto_preset_applied: false must persist true.
    form["audio"]["gain"] = json!(5.25);
    assert_eq!(form["audio"]["auto_preset_applied"], false);
    app.call("sync_form_state", json!({"state": form})).await?;
    let after_edit = app.call("get_config", json!({})).await?;
    assert_eq!(after_edit["audio"]["gain"], 5.25);
    assert_eq!(after_edit["audio"]["auto_preset_applied"], true);
    assert_eq!(after_edit["ui"]["onboarding_completed"], false);
    app.close().await?;

    // Reopen before onboarding completes with a BuiltIn MacBook mic: must never overwrite gain to 8.0.
    std::fs::write(
        &devices_file,
        json!([{
            "name": "MacBook Pro Microphone",
            "uid": "builtin-mic",
            "manufacturer": "Apple Inc.",
            "transport": "built_in",
            "is_default": true,
            "max_input_channels": 1
        }])
        .to_string(),
    )?;
    let reopen_dir = temp.path().join("reopen_fixture");
    std::fs::create_dir_all(&reopen_dir)?;
    let mut reopen_options = Options::new(data);
    reopen_options.native = Some(native_file_backed_devices_fixture(
        &reopen_dir,
        &devices_file,
        None,
    )?);
    let reopened = Application::open(reopen_options).await?;
    wait_for_devices_revision(&reopened, 1).await?;
    let persisted = reopened.call("get_config", json!({})).await?;
    assert_eq!(persisted["audio"]["gain"], 5.25);
    assert_eq!(persisted["audio"]["auto_preset_applied"], true);
    assert_eq!(persisted["ui"]["onboarding_completed"], false);
    reopened.close().await
}

fn icloud_test_options(data_dir: std::path::PathBuf, sync_dir: std::path::PathBuf) -> Options {
    let mut options = Options::new(data_dir);
    options.endpoints =
        Endpoints::loopback("http://127.0.0.1:1", "ws://127.0.0.1:1").expect("loopback endpoints");
    options.icloud_sync_dir = Some(sync_dir);
    options
}

async fn wait_for_icloud_sync_terminal(events: &mut broadcast::Receiver<Value>) -> Result<Value> {
    timeout(Duration::from_secs(5), async {
        loop {
            let event = events.recv().await.context("event stream closed")?;
            if event["method"] == "icloud_sync_changed"
                && event["params"]["status"].as_str() != Some("syncing")
            {
                return Ok::<Value, anyhow::Error>(event["params"].clone());
            }
        }
    })
    .await
    .context("timed out waiting for icloud_sync_changed terminal status")?
}

async fn sync_icloud_and_wait(app: &Application) -> Result<Value> {
    let mut events = app.subscribe();
    let res = app
        .call("sync_icloud_now", json!({"reason": "manual"}))
        .await?;
    ensure!(
        res["started"] == true,
        "expected manual sync_icloud_now to start, got {res}"
    );
    wait_for_icloud_sync_terminal(&mut events).await
}

async fn enable_icloud_sync_and_wait(app: &Application) -> Result<Value> {
    let mut events = app.subscribe();
    app.call(
        "set_config",
        json!({"key": "icloud_sync.enabled", "value": true}),
    )
    .await?;
    wait_for_icloud_sync_terminal(&mut events).await
}

#[tokio::test]
async fn icloud_sync_disabled_by_default_and_merges_dictionary_aliases_and_tombstones_across_two_macs()
-> Result<()> {
    let root = tempfile::tempdir()?;
    let shared_sync_dir = root.path().join("icloud-sync");
    let data_a = root.path().join("mac-a");
    let data_b = root.path().join("mac-b");

    let mac_a =
        Application::open(icloud_test_options(data_a.clone(), shared_sync_dir.clone())).await?;
    let mac_b =
        Application::open(icloud_test_options(data_b.clone(), shared_sync_dir.clone())).await?;

    // Disabled by default: never probes iCloud or creates sidecar/device files while disabled.
    for (label, app, dir) in [("mac_a", &mac_a, &data_a), ("mac_b", &mac_b, &data_b)] {
        let snap = app.call("snapshot", json!({})).await?;
        assert_eq!(snap["config"]["icloud_sync"]["enabled"], false, "{label}");
        assert_eq!(
            snap["icloud_sync"],
            json!({
                "enabled": false,
                "available": true,
                "status": "disabled",
                "device_count": 0,
                "last_synced_at": null,
                "pending_downloads": 0,
                "last_error": null
            }),
            "{label}"
        );
        assert!(
            !dir.join("icloud-sync-state.json").exists(),
            "{label}: sidecar must not exist before enabling sync"
        );
        let noop = app.call("sync_icloud_now", json!({})).await?;
        assert_eq!(noop["started"], false, "{label}");
        assert_eq!(noop["status"]["status"], "disabled", "{label}");
    }
    assert!(
        !shared_sync_dir.join("devices").exists(),
        "devices dir must not be touched while disabled"
    );

    // Pre-existing terms on both Macs before enabling sync.
    mac_a
        .call(
            "add_dict_entry",
            json!({"term": "GitHub", "aliases": ["github", "git hub"]}),
        )
        .await?;
    mac_a
        .call(
            "add_dict_entry",
            json!({"term": "AlphaTerm", "aliases": ["alpha"]}),
        )
        .await?;
    mac_b
        .call(
            "add_dict_entry",
            json!({"term": "GitHub", "aliases": ["gh"]}),
        )
        .await?;
    mac_b
        .call(
            "add_dict_entry",
            json!({"term": "BetaTerm", "aliases": ["beta"]}),
        )
        .await?;

    // Enable sync on both Macs and converge.
    let status_a1 = enable_icloud_sync_and_wait(&mac_a).await?;
    assert_eq!(status_a1["status"], "synced");
    assert_eq!(status_a1["device_count"], 1);
    assert!(status_a1["last_synced_at"].as_u64().is_some());

    let status_b1 = enable_icloud_sync_and_wait(&mac_b).await?;
    assert_eq!(status_b1["status"], "synced");
    assert_eq!(status_b1["device_count"], 2);

    let status_a2 = sync_icloud_and_wait(&mac_a).await?;
    assert_eq!(status_a2["status"], "synced");
    assert_eq!(status_a2["device_count"], 2);

    for (label, app) in [("mac_a", &mac_a), ("mac_b", &mac_b)] {
        let dict = app.call("get_dictionary", json!({})).await?;
        let entries = dict.as_array().context("dictionary array")?;
        let terms: std::collections::BTreeSet<&str> =
            entries.iter().filter_map(|e| e["term"].as_str()).collect();
        assert_eq!(
            terms,
            std::collections::BTreeSet::from(["AlphaTerm", "BetaTerm", "GitHub"]),
            "{label}: converged terms mismatch"
        );
        let github = entries
            .iter()
            .find(|e| e["term"] == "GitHub")
            .context("missing GitHub")?;
        let aliases: std::collections::BTreeSet<&str> = github["aliases"]
            .as_array()
            .context("aliases array")?
            .iter()
            .filter_map(Value::as_str)
            .collect();
        assert_eq!(
            aliases,
            std::collections::BTreeSet::from(["gh", "git hub", "github"]),
            "{label}: GitHub aliases must include case-variant 'github' and union of both Macs"
        );
    }

    // Mac A deletes BetaTerm and removes alias "git hub" from GitHub.
    mac_a
        .call("remove_dict_entry", json!({"term": "BetaTerm"}))
        .await?;
    mac_a
        .call(
            "update_dict_entry",
            json!({
                "old_term": "GitHub",
                "term": "GitHub",
                "aliases": ["github", "gh"]
            }),
        )
        .await?;

    let status_a3 = sync_icloud_and_wait(&mac_a).await?;
    assert_eq!(status_a3["status"], "synced");

    let status_b2 = sync_icloud_and_wait(&mac_b).await?;
    assert_eq!(status_b2["status"], "synced");

    // Sync back B -> A -> B to ensure tombstones NEVER resurrect deleted term or alias.
    let _ = sync_icloud_and_wait(&mac_b).await?;
    let _ = sync_icloud_and_wait(&mac_a).await?;
    let _ = sync_icloud_and_wait(&mac_b).await?;

    for (label, app) in [("mac_a", &mac_a), ("mac_b", &mac_b)] {
        let dict = app.call("get_dictionary", json!({})).await?;
        let entries = dict.as_array().context("dictionary array")?;
        let terms: std::collections::BTreeSet<&str> =
            entries.iter().filter_map(|e| e["term"].as_str()).collect();
        assert_eq!(
            terms,
            std::collections::BTreeSet::from(["AlphaTerm", "GitHub"]),
            "{label}: BetaTerm must remain deleted"
        );
        let github = entries
            .iter()
            .find(|e| e["term"] == "GitHub")
            .context("missing GitHub")?;
        let aliases: std::collections::BTreeSet<&str> = github["aliases"]
            .as_array()
            .context("aliases array")?
            .iter()
            .filter_map(Value::as_str)
            .collect();
        assert_eq!(
            aliases,
            std::collections::BTreeSet::from(["gh", "github"]),
            "{label}: removed alias 'git hub' must not resurrect"
        );
    }

    mac_a.close().await?;
    mac_b.close().await?;
    Ok(())
}

#[tokio::test]
async fn icloud_sync_privacy_exclusion_propagates_and_purges_semantic_memory_across_macs()
-> Result<()> {
    let root = tempfile::tempdir()?;
    let shared_sync_dir = root.path().join("icloud-sync");
    let data_a = root.path().join("mac-a");
    let data_b = root.path().join("mac-b");
    std::fs::create_dir_all(&data_b)?;

    let now_secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();

    // Seed Mac B with semantic memory for com.secret.notes (app ledger + sole-source auto long_term)
    // and a manual user note that must survive privacy exclusion and sync to Mac A.
    let seeded_sm = json!({
        "schema_version": 2,
        "profile_revision": 1,
        "long_term": [
            {
                "id": "lt-secret-auto",
                "kind": "domain",
                "text": "机密笔记专属自动记忆",
                "updated_at": now_secs,
                "manual": false,
                "source_apps": ["com.secret.notes"]
            }
        ],
        "apps": {
            "com.secret.notes": {
                "incarnation": "inc-secret",
                "app_bundle_id": "com.secret.notes",
                "app_name": "Secret Notes",
                "last_used_at": now_secs,
                "last_compacted_at": now_secs,
                "revision": 1,
                "recent_turns": [],
                "pending_signals": [],
                "focus": [
                    {
                        "id": "f-secret-1",
                        "kind": "focus",
                        "text": "绝密草案评审",
                        "confidence": "high",
                        "updated_at": now_secs,
                        "mentions": 2
                    }
                ],
                "durable": [
                    {
                        "id": "d-secret-1",
                        "kind": "term",
                        "text": "SecretVaultCodename",
                        "confidence": "high",
                        "updated_at": now_secs,
                        "mentions": 3
                    }
                ]
            }
        },
        "working_thread": [
            {
                "recording_id": "rec-secret",
                "app_bundle_id": "com.secret.notes",
                "app_name": "Secret Notes",
                "window_title": "Vault",
                "text": "secret working turn",
                "timestamp": now_secs
            }
        ],
        "compacted_since_dream": 0,
        "last_compacted_at": now_secs,
        "last_dream_at": null,
        "last_error": null,
        "total_digest_cost_cny": 0.0,
        "total_digest_runs": 1,
        "daily_budget": {"utc_day": now_secs / 86400, "micro_runs": 1, "dream_runs": 0}
    });
    std::fs::write(
        data_b.join("semantic-memory.json"),
        serde_json::to_vec_pretty(&seeded_sm)?,
    )?;

    let mac_a =
        Application::open(icloud_test_options(data_a.clone(), shared_sync_dir.clone())).await?;
    let mac_b =
        Application::open(icloud_test_options(data_b.clone(), shared_sync_dir.clone())).await?;

    mac_b
        .call(
            "add_semantic_memory_note",
            json!({"text": "手工备注：保留英文专有名词"}),
        )
        .await?;

    let initial_b = mac_b.call("get_semantic_memory", json!({})).await?;
    assert!(
        initial_b["apps"]
            .as_array()
            .unwrap()
            .iter()
            .any(|app| app["app_bundle_id"] == "com.secret.notes")
    );

    // Mac A adds com.secret.notes to excluded_bundle_ids and syncs.
    enable_icloud_sync_and_wait(&mac_a).await?;
    mac_a
        .call(
            "set_config",
            json!({
                "key": "dictionary_learning.excluded_bundle_ids",
                "value": ["com.secret.notes"]
            }),
        )
        .await?;
    let status_a = sync_icloud_and_wait(&mac_a).await?;
    assert_eq!(status_a["status"], "synced");

    // Mac B enables sync -> Stage 2 excludes com.secret.notes FIRST, purges its semantic memory,
    // and preserves Mac B's manual user note.
    let status_b = enable_icloud_sync_and_wait(&mac_b).await?;
    assert_eq!(status_b["status"], "synced");

    let cfg_b = mac_b.call("get_config", json!({})).await?;
    assert_eq!(
        cfg_b["dictionary_learning"]["excluded_bundle_ids"],
        json!(["com.secret.notes"])
    );
    let sm_b = mac_b.call("get_semantic_memory", json!({})).await?;
    assert!(
        !sm_b["apps"]
            .as_array()
            .unwrap()
            .iter()
            .any(|app| app["app_bundle_id"] == "com.secret.notes"),
        "Mac B semantic memory for com.secret.notes must be purged"
    );
    let lt_b: Vec<&str> = sm_b["long_term"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|item| item["text"].as_str())
        .collect();
    assert_eq!(lt_b, vec!["手工备注：保留英文专有名词"]);

    // Verify persisted semantic-memory.json on Mac B has zero com.secret.notes leakage.
    let disk_b = std::fs::read_to_string(data_b.join("semantic-memory.json"))?;
    assert!(!disk_b.contains("com.secret.notes"));
    assert!(!disk_b.contains("SecretVaultCodename"));
    assert!(disk_b.contains("手工备注：保留英文专有名词"));

    // Mac A syncs -> receives Mac B's surviving manual user note and zero excluded data.
    let status_a2 = sync_icloud_and_wait(&mac_a).await?;
    assert_eq!(status_a2["status"], "synced");
    let sm_a = mac_a.call("get_semantic_memory", json!({})).await?;
    let lt_a: Vec<&str> = sm_a["long_term"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|item| item["text"].as_str())
        .collect();
    assert_eq!(lt_a, vec!["手工备注：保留英文专有名词"]);
    assert!(sm_a["apps"].as_array().unwrap().is_empty());

    mac_a.close().await?;
    mac_b.close().await?;
    Ok(())
}

#[tokio::test]
async fn icloud_sync_semantic_memory_notes_and_empty_app_clear_converge_without_wiping_local_state()
-> Result<()> {
    let root = tempfile::tempdir()?;
    let shared_sync_dir = root.path().join("icloud-sync");
    let data_a = root.path().join("mac-a");
    let data_b = root.path().join("mac-b");
    std::fs::create_dir_all(&data_b)?;

    let now_secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();

    // Seed Mac B with Slack durable memory plus device-local working_thread & daily_budget.
    let seeded_b = json!({
        "schema_version": 2,
        "profile_revision": 2,
        "long_term": [],
        "apps": {
            "com.slack.slack": {
                "incarnation": "inc-slack",
                "app_bundle_id": "com.slack.slack",
                "app_name": "Slack",
                "last_used_at": now_secs,
                "last_compacted_at": now_secs,
                "revision": 1,
                "recent_turns": [
                    {
                        "recording_id": "rec-slack-local",
                        "text": "local recent slack turn",
                        "timestamp": now_secs
                    }
                ],
                "pending_signals": [],
                "focus": [
                    {
                        "id": "slack-focus-1",
                        "kind": "focus",
                        "text": "Slack 发布排查",
                        "confidence": "high",
                        "updated_at": now_secs,
                        "mentions": 1
                    }
                ],
                "durable": [
                    {
                        "id": "slack-durable-1",
                        "kind": "term",
                        "text": "SlackOnlyProject",
                        "confidence": "high",
                        "updated_at": now_secs,
                        "mentions": 4
                    }
                ]
            }
        },
        "working_thread": [
            {
                "recording_id": "rec-local-thread",
                "app_bundle_id": "com.apple.dt.xcode",
                "app_name": "Xcode",
                "window_title": "application.rs",
                "text": "Mac B local working thread turn",
                "timestamp": now_secs
            }
        ],
        "compacted_since_dream": 3,
        "last_compacted_at": now_secs,
        "last_dream_at": null,
        "last_error": null,
        "total_digest_cost_cny": 0.12,
        "total_digest_runs": 5,
        "daily_budget": {
            "utc_day": now_secs / 86400,
            "micro_runs": 5,
            "dream_runs": 2
        }
    });
    std::fs::write(
        data_b.join("semantic-memory.json"),
        serde_json::to_vec_pretty(&seeded_b)?,
    )?;

    let mac_a =
        Application::open(icloud_test_options(data_a.clone(), shared_sync_dir.clone())).await?;
    let mac_b =
        Application::open(icloud_test_options(data_b.clone(), shared_sync_dir.clone())).await?;

    enable_icloud_sync_and_wait(&mac_a).await?;
    enable_icloud_sync_and_wait(&mac_b).await?;

    // Mac A adds manual note #1, Mac B adds manual note #2.
    mac_a
        .call(
            "add_semantic_memory_note",
            json!({"text": "Mac A 手工笔记一号"}),
        )
        .await?;
    mac_b
        .call(
            "add_semantic_memory_note",
            json!({"text": "Mac B 手工笔记二号"}),
        )
        .await?;

    // Before Mac A pulls Slack, Mac A clears com.slack.Slack even though Mac A has never used it locally.
    assert!(
        mac_a.call("get_semantic_memory", json!({})).await?["apps"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    sleep(Duration::from_millis(5)).await;
    mac_a
        .call(
            "clear_semantic_memory",
            json!({"scope": "app", "app_bundle_id": "com.slack.Slack"}),
        )
        .await?;

    // Converge A -> B -> A.
    let _ = sync_icloud_and_wait(&mac_a).await?;
    let _ = sync_icloud_and_wait(&mac_b).await?;
    let _ = sync_icloud_and_wait(&mac_a).await?;

    for (label, app) in [("mac_a", &mac_a), ("mac_b", &mac_b)] {
        let sm = app.call("get_semantic_memory", json!({})).await?;
        let notes: std::collections::BTreeSet<&str> = sm["long_term"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|item| item["text"].as_str())
            .collect();
        assert_eq!(
            notes,
            std::collections::BTreeSet::from(["Mac A 手工笔记一号", "Mac B 手工笔记二号"]),
            "{label}: both manual notes must converge"
        );
        let slack_durable_count: usize = sm["apps"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|a| a["app_bundle_id"] == "com.slack.slack")
            .map(|a| a["durable"].as_array().unwrap().len() + a["focus"].as_array().unwrap().len())
            .sum();
        assert_eq!(
            slack_durable_count, 0,
            "{label}: Slack durable/focus items must be cleared by Mac A's empty-app clear"
        );
    }

    // Verify Mac B's device-local working_thread & daily_budget are completely preserved on disk.
    let persisted_b: Value =
        serde_json::from_slice(&std::fs::read(data_b.join("semantic-memory.json"))?)?;
    assert_eq!(
        persisted_b["working_thread"][0]["text"],
        "Mac B local working thread turn"
    );
    assert_eq!(persisted_b["daily_budget"]["micro_runs"], 5);
    assert_eq!(persisted_b["daily_budget"]["dream_runs"], 2);

    mac_a.close().await?;
    mac_b.close().await?;
    Ok(())
}

#[tokio::test]
async fn icloud_sync_manual_and_throttled_activate_trigger_and_corrupt_remote_safety() -> Result<()>
{
    let root = tempfile::tempdir()?;
    let shared_sync_dir = root.path().join("icloud-sync");
    let devices_dir = shared_sync_dir.join("devices");
    std::fs::create_dir_all(&devices_dir)?;

    let corrupt_id = uuid::Uuid::new_v4().to_string();
    let evicted_id = uuid::Uuid::new_v4().to_string();
    std::fs::write(
        devices_dir.join(format!("{corrupt_id}.json")),
        b"{not-valid-json",
    )?;
    let placeholder_path = devices_dir.join(format!(".{evicted_id}.json.icloud"));
    std::fs::write(&placeholder_path, b"evicted-placeholder")?;

    let data_a = root.path().join("mac-a");
    let mac_a =
        Application::open(icloud_test_options(data_a.clone(), shared_sync_dir.clone())).await?;

    // Verify open_files_and_folders_settings RPC and ui_action alias emit Privacy_FilesAndFolders URL.
    {
        let mut events = mac_a.subscribe();
        let direct = mac_a
            .call("open_files_and_folders_settings", json!({}))
            .await?;
        assert_eq!(direct["ok"], true);
        let ev1 = timeout(Duration::from_secs(2), async {
            loop {
                let ev = events.recv().await?;
                if ev["method"] == "open_url" {
                    return Ok::<Value, anyhow::Error>(ev);
                }
            }
        })
        .await??;
        assert_eq!(
            ev1["params"]["url"],
            "x-apple.systempreferences:com.apple.preference.security?Privacy_FilesAndFolders"
        );

        let via_ui = mac_a
            .call(
                "ui_action",
                json!({"action": "openFilesAndFoldersSettings"}),
            )
            .await?;
        assert_eq!(via_ui["ok"], true);
        let ev2 = timeout(Duration::from_secs(2), async {
            loop {
                let ev = events.recv().await?;
                if ev["method"] == "open_url" {
                    return Ok::<Value, anyhow::Error>(ev);
                }
            }
        })
        .await??;
        assert_eq!(
            ev2["params"]["url"],
            "x-apple.systempreferences:com.apple.preference.security?Privacy_FilesAndFolders"
        );
    }

    // Add local term before enabling sync.
    mac_a
        .call(
            "add_dict_entry",
            json!({"term": "LocalKeep", "aliases": ["localkeep"]}),
        )
        .await?;

    // Enabling sync with malformed + evicted remote files must succeed in "downloading" state
    // without deleting LocalKeep.
    let status = enable_icloud_sync_and_wait(&mac_a).await?;
    assert_eq!(status["enabled"], true);
    assert_eq!(status["available"], true);
    assert_eq!(status["status"], "downloading");
    assert_eq!(status["pending_downloads"], 1);
    assert_eq!(status["device_count"], 1);
    assert_eq!(status["last_error"], Value::Null);

    let dict = mac_a.call("get_dictionary", json!({})).await?;
    assert!(
        dict.as_array()
            .unwrap()
            .iter()
            .any(|entry| entry["term"] == "LocalKeep"),
        "corrupt/evicted remote files must never delete local dictionary items"
    );

    // Activate trigger within 30s of last completed sync is throttled (started: false).
    let throttled = mac_a
        .call("sync_icloud_now", json!({"reason": "activate"}))
        .await?;
    assert_eq!(throttled["started"], false);
    assert_eq!(throttled["status"]["status"], "downloading");
    assert_eq!(throttled["status"]["pending_downloads"], 1);

    // Manual trigger via ui_action alias bypasses the 30s activate throttle.
    std::fs::remove_file(&placeholder_path)?;
    {
        let mut events = mac_a.subscribe();
        let manual = mac_a
            .call(
                "ui_action",
                json!({"action": "syncIcloudNow", "reason": "manual"}),
            )
            .await?;
        assert_eq!(manual["started"], true);
        let done = wait_for_icloud_sync_terminal(&mut events).await?;
        assert_eq!(done["status"], "synced");
        assert_eq!(done["pending_downloads"], 0);
        assert_eq!(done["device_count"], 1);
    }

    // Rollback/read-only resilience: a second Mac with a future-schema semantic-memory.json
    // must still sync dictionary terms without overwriting its future-schema semantic memory file.
    let data_c = root.path().join("mac-c");
    std::fs::create_dir_all(&data_c)?;
    let future_sm_bytes = br#"{"schema_version":99,"future_payload":"keep-intact"}"#;
    std::fs::write(data_c.join("semantic-memory.json"), future_sm_bytes)?;
    let mac_c =
        Application::open(icloud_test_options(data_c.clone(), shared_sync_dir.clone())).await?;
    let status_c = enable_icloud_sync_and_wait(&mac_c).await?;
    assert_eq!(status_c["status"], "synced");
    assert_eq!(status_c["device_count"], 2);
    let dict_c = mac_c.call("get_dictionary", json!({})).await?;
    assert!(
        dict_c
            .as_array()
            .unwrap()
            .iter()
            .any(|entry| entry["term"] == "LocalKeep")
    );
    assert_eq!(
        std::fs::read(data_c.join("semantic-memory.json"))?,
        future_sm_bytes,
        "future-schema semantic-memory.json must remain untouched"
    );

    // Disabling sync drops back to disabled status cleanly.
    {
        let mut events = mac_a.subscribe();
        mac_a
            .call(
                "set_config",
                json!({"key": "icloud_sync.enabled", "value": false}),
            )
            .await?;
        let disabled = wait_for_icloud_sync_terminal(&mut events).await?;
        assert_eq!(disabled["enabled"], false);
        assert_eq!(disabled["status"], "disabled");
    }

    mac_a.close().await?;
    mac_c.close().await?;
    Ok(())
}

#[tokio::test]
async fn icloud_sync_concurrent_edits_rollback_resilience_and_startup_convergence() -> Result<()> {
    let root = tempfile::tempdir()?;
    let shared_sync_dir = root.path().join("icloud-sync");
    let data_a = root.path().join("mac-a");
    let data_b = root.path().join("mac-b");

    let mac_a =
        Application::open(icloud_test_options(data_a.clone(), shared_sync_dir.clone())).await?;
    let mac_b =
        Application::open(icloud_test_options(data_b.clone(), shared_sync_dir.clone())).await?;

    enable_icloud_sync_and_wait(&mac_a).await?;
    enable_icloud_sync_and_wait(&mac_b).await?;

    // 1. Concurrent-edit safety: submit dictionary edits right alongside manual sync_icloud_now
    // and verify the FIFO LearningWorker + coalesced pending rerun never drops an edit.
    let mut events_a = mac_a.subscribe();
    let (sync_res, add1, add2) = tokio::join!(
        mac_a.call("sync_icloud_now", json!({"reason": "manual"})),
        mac_a.call(
            "add_dict_entry",
            json!({"term": "ConcurrentOne", "aliases": ["c1"]})
        ),
        mac_a.call(
            "add_dict_entry",
            json!({"term": "ConcurrentTwo", "aliases": ["c2"]})
        ),
    );
    let _ = sync_res?;
    add1?;
    add2?;
    let _ = wait_for_icloud_sync_terminal(&mut events_a).await?;
    // Ensure any coalesced rerun completes and Mac B converges to both concurrent edits.
    let _ = sync_icloud_and_wait(&mac_a).await?;
    let _ = sync_icloud_and_wait(&mac_b).await?;
    let dict_b = mac_b.call("get_dictionary", json!({})).await?;
    let terms_b: std::collections::BTreeSet<&str> = dict_b
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|e| e["term"].as_str())
        .collect();
    assert!(terms_b.contains("ConcurrentOne"));
    assert!(terms_b.contains("ConcurrentTwo"));

    // 2. Rollback resilience: Mac A adds a manual note and syncs; on Mac B we block
    // semantic-memory.json atomic replace by placing a non-empty directory at the target path.
    // Stage 4 must roll back semantic_memory and emit status="error" without advancing ledger;
    // once unblocked, the next sync must converge cleanly!
    mac_a
        .call(
            "add_semantic_memory_note",
            json!({"text": "回滚恢复测试笔记"}),
        )
        .await?;
    let _ = sync_icloud_and_wait(&mac_a).await?;

    let sm_path_b = data_b.join("semantic-memory.json");
    if sm_path_b.exists() {
        std::fs::remove_file(&sm_path_b)?;
    }
    std::fs::create_dir_all(sm_path_b.join("blocker"))?;

    let failed = sync_icloud_and_wait(&mac_b).await?;
    assert_eq!(failed["status"], "error");
    assert!(failed["last_error"].as_str().is_some());
    // In-memory semantic_memory on Mac B was rolled back cleanly (note not leaked before save).
    let sm_b_rolled_back = mac_b.call("get_semantic_memory", json!({})).await?;
    assert!(
        sm_b_rolled_back["long_term"].as_array().unwrap().is_empty(),
        "failed save must roll back projected semantic memory"
    );

    // Unblock semantic-memory.json and retry sync -> must recover and converge!
    std::fs::remove_dir_all(&sm_path_b)?;
    let recovered = sync_icloud_and_wait(&mac_b).await?;
    assert_eq!(recovered["status"], "synced");
    let sm_b_after = mac_b.call("get_semantic_memory", json!({})).await?;
    let lt_b: Vec<&str> = sm_b_after["long_term"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|item| item["text"].as_str())
        .collect();
    assert_eq!(lt_b, vec!["回滚恢复测试笔记"]);

    // 3. Startup sync when icloud_sync.enabled == true across restart:
    // Close Mac A, have Mac B add a new term and sync, then reopen Mac A -> startup sync pulls it!
    mac_a.close().await?;
    mac_b
        .call(
            "add_dict_entry",
            json!({"term": "OfflineAddedTerm", "aliases": ["offline"]}),
        )
        .await?;
    let _ = sync_icloud_and_wait(&mac_b).await?;

    let mac_a_reopened =
        Application::open(icloud_test_options(data_a.clone(), shared_sync_dir.clone())).await?;
    timeout(Duration::from_secs(5), async {
        loop {
            let dict = mac_a_reopened.call("get_dictionary", json!({})).await?;
            if dict
                .as_array()
                .unwrap()
                .iter()
                .any(|entry| entry["term"] == "OfflineAddedTerm")
            {
                return Ok::<(), anyhow::Error>(());
            }
            sleep(Duration::from_millis(25)).await;
        }
    })
    .await??;

    mac_a_reopened.close().await?;
    mac_b.close().await?;
    Ok(())
}

fn read_all_device_json_contents(sync_dir: &std::path::Path) -> Result<Vec<(String, String)>> {
    let devices_dir = sync_dir.join("devices");
    if !devices_dir.is_dir() {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    for entry in std::fs::read_dir(&devices_dir)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.ends_with(".json") && !name.starts_with('.') {
            out.push((name, std::fs::read_to_string(entry.path())?));
        }
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(out)
}

fn seeded_app_semantic_memory_json(bundle_id: &str, app_name: &str, secret_text: &str) -> Value {
    let now_secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    json!({
        "schema_version": 2,
        "profile_revision": 1,
        "long_term": [],
        "apps": {
            bundle_id: {
                "incarnation": format!("inc-{bundle_id}"),
                "app_bundle_id": bundle_id,
                "app_name": app_name,
                "last_used_at": now_secs,
                "last_compacted_at": now_secs,
                "revision": 1,
                "recent_turns": [],
                "pending_signals": [],
                "focus": [
                    {
                        "id": format!("focus-{bundle_id}"),
                        "kind": "focus",
                        "text": secret_text,
                        "confidence": "high",
                        "updated_at": now_secs,
                        "mentions": 2
                    }
                ],
                "durable": [
                    {
                        "id": format!("durable-{bundle_id}"),
                        "kind": "term",
                        "text": format!("{secret_text}_DURABLE"),
                        "confidence": "high",
                        "updated_at": now_secs,
                        "mentions": 3
                    }
                ]
            }
        },
        "working_thread": [],
        "compacted_since_dream": 0,
        "last_compacted_at": now_secs,
        "last_dream_at": null,
        "last_error": null,
        "total_digest_cost_cny": 0.0,
        "total_digest_runs": 1,
        "daily_budget": {"utc_day": now_secs / 86400, "micro_runs": 1, "dream_runs": 0}
    })
}

#[tokio::test]
async fn icloud_sync_p0_1_first_enable_bootstrap_never_replays_pre_enable_clear_or_delete()
-> Result<()> {
    let root = tempfile::tempdir()?;
    let shared_sync_dir = root.path().join("icloud-sync");
    let data_a = root.path().join("mac-a");
    let data_b = root.path().join("mac-b");

    let mac_a =
        Application::open(icloud_test_options(data_a.clone(), shared_sync_dir.clone())).await?;
    let mac_b =
        Application::open(icloud_test_options(data_b.clone(), shared_sync_dir.clone())).await?;

    // Mac A enables sync and publishes a manual note and a dictionary term.
    enable_icloud_sync_and_wait(&mac_a).await?;
    mac_a
        .call(
            "add_semantic_memory_note",
            json!({"text": "Mac A 重要长期笔记"}),
        )
        .await?;
    mac_a
        .call(
            "add_dict_entry",
            json!({"term": "MacASharedTerm", "aliases": ["shared_a"]}),
        )
        .await?;
    let status_a1 = sync_icloud_and_wait(&mac_a).await?;
    assert_eq!(status_a1["status"], "synced");

    // Mac B (sync OFF, never enabled) adds a note + clears ALL semantic memory,
    // and adds + deletes MacASharedTerm locally before enabling sync in the SAME process.
    sleep(Duration::from_millis(5)).await;
    mac_b
        .call(
            "add_semantic_memory_note",
            json!({"text": "Mac B 临时笔记"}),
        )
        .await?;
    mac_b
        .call("clear_semantic_memory", json!({"scope": "all"}))
        .await?;
    mac_b
        .call(
            "add_dict_entry",
            json!({"term": "MacASharedTerm", "aliases": ["shared_a"]}),
        )
        .await?;
    mac_b
        .call("remove_dict_entry", json!({"term": "MacASharedTerm"}))
        .await?;

    // Mac B enables sync for the first time -> pre-enable destructive ops must be discarded!
    let status_b1 = enable_icloud_sync_and_wait(&mac_b).await?;
    assert_eq!(status_b1["status"], "synced");
    let status_a2 = sync_icloud_and_wait(&mac_a).await?;
    assert_eq!(status_a2["status"], "synced");

    for (label, app) in [("mac_a", &mac_a), ("mac_b", &mac_b)] {
        let sm = app.call("get_semantic_memory", json!({})).await?;
        let notes: Vec<&str> = sm["long_term"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|item| item["text"].as_str())
            .collect();
        assert_eq!(
            notes,
            vec!["Mac A 重要长期笔记"],
            "{label}: Mac A's manual note must survive Mac B's pre-enable clear_all"
        );
        let dict = app.call("get_dictionary", json!({})).await?;
        let terms: Vec<&str> = dict
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|entry| entry["term"].as_str())
            .collect();
        assert_eq!(
            terms,
            vec!["MacASharedTerm"],
            "{label}: Mac A's term must survive Mac B's pre-enable remove"
        );
    }

    mac_a.close().await?;
    mac_b.close().await?;
    Ok(())
}

#[tokio::test]
async fn icloud_sync_p0_2_deleted_sensitive_note_plaintext_never_leaks_to_uploaded_device_json()
-> Result<()> {
    let root = tempfile::tempdir()?;
    let shared_sync_dir = root.path().join("icloud-sync");
    let data_a = root.path().join("mac-a");
    let data_b = root.path().join("mac-b");

    let mac_a =
        Application::open(icloud_test_options(data_a.clone(), shared_sync_dir.clone())).await?;

    // Part A: Pre-enable sensitive note added and deleted before enabling sync.
    let added_pre = mac_a
        .call(
            "add_semantic_memory_note",
            json!({"text": "SECRET_TOKEN_999"}),
        )
        .await?;
    let pre_id = added_pre["item"]["id"]
        .as_str()
        .context("missing note id")?
        .to_owned();
    let del_pre = mac_a
        .call(
            "delete_semantic_memory_item",
            json!({"layer": "long_term", "id": pre_id}),
        )
        .await?;
    assert_eq!(del_pre["deleted"], true);

    let status_a1 = enable_icloud_sync_and_wait(&mac_a).await?;
    assert_eq!(status_a1["status"], "synced");

    let uploaded_after_pre = read_all_device_json_contents(&shared_sync_dir)?;
    assert_eq!(uploaded_after_pre.len(), 1);
    for (name, raw) in &uploaded_after_pre {
        assert!(
            !raw.contains("SECRET_TOKEN_999"),
            "uploaded device file {name} leaked pre-enable deleted plaintext"
        );
    }

    // Part B: Post-bootstrap sensitive note synced to Mac B, then deleted on Mac A.
    let mac_b =
        Application::open(icloud_test_options(data_b.clone(), shared_sync_dir.clone())).await?;
    enable_icloud_sync_and_wait(&mac_b).await?;

    let added_post = mac_a
        .call(
            "add_semantic_memory_note",
            json!({"text": "SECRET_TOKEN_999_POST"}),
        )
        .await?;
    let post_id = added_post["item"]["id"]
        .as_str()
        .context("missing post note id")?
        .to_owned();
    sync_icloud_and_wait(&mac_a).await?;
    sync_icloud_and_wait(&mac_b).await?;

    mac_a
        .call(
            "delete_semantic_memory_item",
            json!({"layer": "long_term", "id": post_id}),
        )
        .await?;
    sync_icloud_and_wait(&mac_a).await?;
    sync_icloud_and_wait(&mac_b).await?;

    let sm_b = mac_b.call("get_semantic_memory", json!({})).await?;
    assert!(
        sm_b["long_term"].as_array().unwrap().is_empty(),
        "post-bootstrap delete tombstone must propagate to Mac B"
    );

    let uploaded_after_post = read_all_device_json_contents(&shared_sync_dir)?;
    assert_eq!(uploaded_after_post.len(), 2);
    for (name, raw) in &uploaded_after_post {
        assert!(
            !raw.contains("SECRET_TOKEN_999"),
            "uploaded device file {name} leaked deleted note plaintext"
        );
    }

    mac_a.close().await?;
    mac_b.close().await?;
    Ok(())
}

#[tokio::test]
async fn icloud_sync_p1_3_two_level_uncreated_vocal_more_sync_dir_succeeds_first_sync() -> Result<()>
{
    let root = tempfile::tempdir()?;
    let cloud_root = root.path().join("iCloudDocs");
    std::fs::create_dir_all(&cloud_root)?;
    let nested_sync_dir = cloud_root.join("Vocal More").join("sync");
    assert!(
        !cloud_root.join("Vocal More").exists(),
        "two-level Vocal More/sync must not pre-exist"
    );

    let data_a = root.path().join("mac-a");
    let data_b = root.path().join("mac-b");

    let mut opts_a = Options::new(data_a.clone());
    opts_a.endpoints =
        Endpoints::loopback("http://127.0.0.1:1", "ws://127.0.0.1:1").expect("loopback");
    opts_a.set_icloud_cloud_and_sync_root_for_test(cloud_root.clone(), nested_sync_dir.clone());

    let mut opts_b = Options::new(data_b.clone());
    opts_b.endpoints =
        Endpoints::loopback("http://127.0.0.1:1", "ws://127.0.0.1:1").expect("loopback");
    opts_b.set_icloud_cloud_and_sync_root_for_test(cloud_root.clone(), nested_sync_dir.clone());

    let mac_a = Application::open(opts_a).await?;
    let mac_b = Application::open(opts_b).await?;

    mac_a
        .call(
            "add_dict_entry",
            json!({"term": "FreshCloudTerm", "aliases": ["freshcloud"]}),
        )
        .await?;

    let status_a = enable_icloud_sync_and_wait(&mac_a).await?;
    assert_eq!(status_a["status"], "synced");
    assert_eq!(status_a["available"], true);
    let device_files = read_all_device_json_contents(&nested_sync_dir)?;
    assert_eq!(
        device_files.len(),
        1,
        "first sync must create Vocal More/sync/devices/<uuid>.json"
    );

    let status_b = enable_icloud_sync_and_wait(&mac_b).await?;
    assert_eq!(status_b["status"], "synced");
    assert_eq!(status_b["device_count"], 2);
    let dict_b = mac_b.call("get_dictionary", json!({})).await?;
    assert!(
        dict_b
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["term"] == "FreshCloudTerm"),
        "Mac B must converge via two-level created Vocal More/sync"
    );

    mac_a.close().await?;
    mac_b.close().await?;
    Ok(())
}

#[tokio::test]
async fn icloud_sync_p1_4_edit_time_ledger_persistence_survives_immediate_close_and_disabled_restart()
-> Result<()> {
    let root = tempfile::tempdir()?;
    let shared_sync_dir = root.path().join("icloud-sync");
    let data_a = root.path().join("mac-a");
    let data_b = root.path().join("mac-b");

    let mac_a =
        Application::open(icloud_test_options(data_a.clone(), shared_sync_dir.clone())).await?;
    let mac_b =
        Application::open(icloud_test_options(data_b.clone(), shared_sync_dir.clone())).await?;

    enable_icloud_sync_and_wait(&mac_a).await?;
    enable_icloud_sync_and_wait(&mac_b).await?;

    // Part 1: Edit term + manual note and close IMMEDIATELY (well before 2s debounce!).
    mac_a
        .call(
            "add_dict_entry",
            json!({"term": "FastQuitTerm", "aliases": ["fastquit"]}),
        )
        .await?;
    let note_res = mac_a
        .call("add_semantic_memory_note", json!({"text": "FastQuitNote"}))
        .await?;
    let fast_quit_note_id = note_res["item"]["id"]
        .as_str()
        .context("missing FastQuitNote id")?
        .to_owned();
    mac_a.close().await?;

    // Reopen Mac A -> startup sync pushes persisted edit-time CRDT state -> Mac B converges.
    let mac_a2 =
        Application::open(icloud_test_options(data_a.clone(), shared_sync_dir.clone())).await?;
    timeout(Duration::from_secs(5), async {
        loop {
            let snap = mac_a2.call("snapshot", json!({})).await?;
            if snap["icloud_sync"]["status"] == "synced" {
                return Ok::<(), anyhow::Error>(());
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await??;
    sync_icloud_and_wait(&mac_b).await?;

    let dict_b = mac_b.call("get_dictionary", json!({})).await?;
    assert!(
        dict_b
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["term"] == "FastQuitTerm"),
        "dictionary term added right before close must survive and sync to Mac B"
    );
    let sm_b = mac_b.call("get_semantic_memory", json!({})).await?;
    assert!(
        sm_b["long_term"]
            .as_array()
            .unwrap()
            .iter()
            .any(|n| n["text"] == "FastQuitNote"),
        "manual note added right before close must survive and sync to Mac B"
    );

    // Part 2: Disable sync -> edit dictionary & notes (including delete) -> restart -> re-enable.
    mac_a2
        .call(
            "set_config",
            json!({"key": "icloud_sync.enabled", "value": false}),
        )
        .await?;
    sleep(Duration::from_millis(5)).await;
    mac_a2
        .call(
            "add_dict_entry",
            json!({"term": "DisabledEditTerm", "aliases": ["disablededit"]}),
        )
        .await?;
    mac_a2
        .call(
            "add_semantic_memory_note",
            json!({"text": "DisabledEditNote"}),
        )
        .await?;
    mac_a2
        .call(
            "delete_semantic_memory_item",
            json!({"layer": "long_term", "id": fast_quit_note_id}),
        )
        .await?;
    mac_a2.close().await?;

    let mac_a3 =
        Application::open(icloud_test_options(data_a.clone(), shared_sync_dir.clone())).await?;
    assert_eq!(
        mac_a3.call("snapshot", json!({})).await?["icloud_sync"]["status"],
        "disabled"
    );
    let status_a3 = enable_icloud_sync_and_wait(&mac_a3).await?;
    assert_eq!(status_a3["status"], "synced");
    sync_icloud_and_wait(&mac_b).await?;

    let dict_b2 = mac_b.call("get_dictionary", json!({})).await?;
    assert!(
        dict_b2
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["term"] == "DisabledEditTerm"),
        "dictionary edit made while disabled + restarted must survive and sync"
    );
    let sm_b2 = mac_b.call("get_semantic_memory", json!({})).await?;
    let notes_b2: Vec<&str> = sm_b2["long_term"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|n| n["text"].as_str())
        .collect();
    assert_eq!(
        notes_b2,
        vec!["DisabledEditNote"],
        "edits & deletes made while disabled + restarted must converge to Mac B"
    );

    mac_a3.close().await?;
    mac_b.close().await?;
    Ok(())
}

#[tokio::test]
async fn icloud_sync_p1_5_mid_sync_exclusion_aborts_stale_stage4_and_reruns_cleanly() -> Result<()>
{
    let root = tempfile::tempdir()?;
    let shared_sync_dir = root.path().join("icloud-sync");
    let data_a = root.path().join("mac-a");
    let data_b = root.path().join("mac-b");
    std::fs::create_dir_all(&data_b)?;

    // Seed Mac B with semantic memory for com.mid.sync.secret and publish it.
    std::fs::write(
        data_b.join("semantic-memory.json"),
        serde_json::to_vec_pretty(&seeded_app_semantic_memory_json(
            "com.mid.sync.secret",
            "MidSyncSecretApp",
            "MID_SYNC_SECRET_PAYLOAD",
        ))?,
    )?;
    let mac_b =
        Application::open(icloud_test_options(data_b.clone(), shared_sync_dir.clone())).await?;
    enable_icloud_sync_and_wait(&mac_b).await?;

    // Bootstrap Mac A first (with empty sync dir? No, bootstrap before Mac B OR disable & reopen).
    // Here we bootstrap Mac A against an isolated empty dir first? Easier: bootstrap Mac A BEFORE Mac B syncs!
    // Actually Mac B already synced, so let's open Mac A with Stage 3 hook armed right from first enable!
    let entered = Arc::new(tokio::sync::Notify::new());
    let entered_hook = entered.clone();
    let armed = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let release_rx = Arc::new(std::sync::Mutex::new(release_rx));

    let mut opts_a = icloud_test_options(data_a.clone(), shared_sync_dir.clone());
    opts_a.set_icloud_stage3_hook_for_test(move || {
        if armed.swap(false, std::sync::atomic::Ordering::SeqCst) {
            entered_hook.notify_one();
            let _ = release_rx
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(5));
        }
    });

    let mac_a = Application::open(opts_a).await?;
    let mut events_a = mac_a.subscribe();
    mac_a
        .call(
            "set_config",
            json!({"key": "icloud_sync.enabled", "value": true}),
        )
        .await?;

    // Wait until Mac A has completed Stage 2 (without exclusion) and is paused in Stage 3!
    timeout(Duration::from_secs(5), entered.notified()).await?;

    // User excludes com.mid.sync.secret mid-sync BEFORE Stage 4 runs!
    mac_a
        .call(
            "set_config",
            json!({
                "key": "dictionary_learning.excluded_bundle_ids",
                "value": ["com.mid.sync.secret"]
            }),
        )
        .await?;

    // Release Stage 3 -> actor must abort stale Stage 4/5 and rerun cleanly with exclusion!
    release_tx.send(())?;
    let terminal = wait_for_icloud_sync_terminal(&mut events_a).await?;
    assert_eq!(terminal["status"], "synced");

    let sm_a = mac_a.call("get_semantic_memory", json!({})).await?;
    assert!(
        sm_a["apps"].as_array().unwrap().is_empty(),
        "mid-sync excluded app must NEVER enter Mac A's semantic memory"
    );
    if data_a.join("semantic-memory.json").exists() {
        let disk_a = std::fs::read_to_string(data_a.join("semantic-memory.json"))?;
        assert!(
            !disk_a.contains("MID_SYNC_SECRET_PAYLOAD"),
            "mid-sync excluded app memory must NEVER be written to local disk"
        );
    }

    // Verify Mac A's uploaded device file does NOT contain MID_SYNC_SECRET_PAYLOAD.
    let ledger_a = vocal_more_backend::sync::LocalSyncLedger::load_or_init(&data_a)?;
    let mac_a_device_json = std::fs::read_to_string(
        shared_sync_dir
            .join("devices")
            .join(format!("{}.json", ledger_a.device_id)),
    )?;
    assert!(
        !mac_a_device_json.contains("MID_SYNC_SECRET_PAYLOAD"),
        "mid-sync excluded app memory must NEVER be uploaded to Mac A's device JSON"
    );
    assert!(ledger_a.state.excluded.is_excluded("com.mid.sync.secret"));

    mac_a.close().await?;
    mac_b.close().await?;
    Ok(())
}

#[tokio::test]
async fn icloud_sync_p1_6_quick_exclude_and_unexclude_preserves_barrier_and_suppresses_older_remote_memory()
-> Result<()> {
    let root = tempfile::tempdir()?;
    let shared_sync_dir = root.path().join("icloud-sync");
    let data_a = root.path().join("mac-a");
    let data_b = root.path().join("mac-b");
    std::fs::create_dir_all(&data_b)?;

    // Seed Mac B with semantic memory for com.ephemeral.app.
    std::fs::write(
        data_b.join("semantic-memory.json"),
        serde_json::to_vec_pretty(&seeded_app_semantic_memory_json(
            "com.ephemeral.app",
            "EphemeralApp",
            "EPHEMERAL_OLD_MEMORY",
        ))?,
    )?;

    let mac_a =
        Application::open(icloud_test_options(data_a.clone(), shared_sync_dir.clone())).await?;
    let mac_b =
        Application::open(icloud_test_options(data_b.clone(), shared_sync_dir.clone())).await?;

    // Bootstrap Mac A first (so Mac A is bootstrapped before seeing Mac B's file).
    enable_icloud_sync_and_wait(&mac_a).await?;
    // Now Mac B enables sync and publishes its older com.ephemeral.app memory.
    enable_icloud_sync_and_wait(&mac_b).await?;

    // Wait a few ms so Mac A's exclude/unexclude barrier is strictly newer than Mac B's bootstrap stamp.
    sleep(Duration::from_millis(10)).await;

    // Mac A excludes and IMMEDIATELY unexcludes com.ephemeral.app within <100ms (before 2s debounce!).
    mac_a
        .call(
            "set_config",
            json!({
                "key": "dictionary_learning.excluded_bundle_ids",
                "value": ["com.ephemeral.app"]
            }),
        )
        .await?;
    mac_a
        .call(
            "set_config",
            json!({
                "key": "dictionary_learning.excluded_bundle_ids",
                "value": []
            }),
        )
        .await?;

    // Now Mac A syncs -> preserved barrier_at MUST suppress Mac B's older com.ephemeral.app memory!
    sync_icloud_and_wait(&mac_a).await?;
    sync_icloud_and_wait(&mac_b).await?;

    for (label, app) in [("mac_a", &mac_a), ("mac_b", &mac_b)] {
        let cfg = app.call("get_config", json!({})).await?;
        assert_eq!(
            cfg["dictionary_learning"]["excluded_bundle_ids"],
            json!([]),
            "{label}: app was unexcluded"
        );
        let sm = app.call("get_semantic_memory", json!({})).await?;
        assert!(
            !sm["apps"]
                .as_array()
                .unwrap()
                .iter()
                .any(|a| a["app_bundle_id"] == "com.ephemeral.app"),
            "{label}: older com.ephemeral.app memory must be suppressed by preserved barrier_at"
        );
    }

    mac_a.close().await?;
    mac_b.close().await?;
    Ok(())
}

#[tokio::test]
async fn icloud_sync_p1_7_more_than_256_excluded_apps_across_two_macs_manufactures_zero_tombstones()
-> Result<()> {
    let root = tempfile::tempdir()?;
    let shared_sync_dir = root.path().join("icloud-sync");
    let data_a = root.path().join("mac-a");
    let data_b = root.path().join("mac-b");

    let mac_a =
        Application::open(icloud_test_options(data_a.clone(), shared_sync_dir.clone())).await?;
    let mac_b =
        Application::open(icloud_test_options(data_b.clone(), shared_sync_dir.clone())).await?;

    let list_a: Vec<String> = (0..150).map(|i| format!("com.mac-a.app{i:03}")).collect();
    let list_b: Vec<String> = (0..150).map(|i| format!("com.mac-b.app{i:03}")).collect();

    mac_a
        .call(
            "set_config",
            json!({"key": "dictionary_learning.excluded_bundle_ids", "value": list_a}),
        )
        .await?;
    mac_b
        .call(
            "set_config",
            json!({"key": "dictionary_learning.excluded_bundle_ids", "value": list_b}),
        )
        .await?;

    enable_icloud_sync_and_wait(&mac_a).await?;
    enable_icloud_sync_and_wait(&mac_b).await?;

    // Sync back and forth 3 full rounds across both Macs.
    for _ in 0..3 {
        sync_icloud_and_wait(&mac_a).await?;
        sync_icloud_and_wait(&mac_b).await?;
    }

    for (label, dir) in [("mac_a", &data_a), ("mac_b", &data_b)] {
        let ledger = vocal_more_backend::sync::LocalSyncLedger::load_or_init(dir)?;
        assert_eq!(
            ledger.state.excluded.entries.len(),
            300,
            "{label}: CRDT must retain all 300 distinct excluded apps"
        );
        let tombstoned: Vec<&String> = ledger
            .state
            .excluded
            .entries
            .iter()
            .filter(|(_, rec)| rec.removed_at.is_some() || !rec.is_alive())
            .map(|(k, _)| k)
            .collect();
        assert!(
            tombstoned.is_empty(),
            "{label}: 256-cap config projection must NEVER manufacture fake removed_at tombstones: {tombstoned:?}"
        );
    }

    let cfg_a = mac_a.call("get_config", json!({})).await?;
    assert_eq!(
        cfg_a["dictionary_learning"]["excluded_bundle_ids"]
            .as_array()
            .unwrap()
            .len(),
        256
    );

    mac_a.close().await?;
    mac_b.close().await?;
    Ok(())
}

#[tokio::test]
async fn icloud_sync_p1_8_offline_alias_edit_never_resurrects_remotely_renamed_term() -> Result<()>
{
    let root = tempfile::tempdir()?;
    let shared_sync_dir = root.path().join("icloud-sync");
    let data_a = root.path().join("mac-a");
    let data_b = root.path().join("mac-b");

    let mac_a =
        Application::open(icloud_test_options(data_a.clone(), shared_sync_dir.clone())).await?;
    let mac_b =
        Application::open(icloud_test_options(data_b.clone(), shared_sync_dir.clone())).await?;

    mac_a
        .call(
            "add_dict_entry",
            json!({"term": "OldTerm", "aliases": ["old_a"]}),
        )
        .await?;
    enable_icloud_sync_and_wait(&mac_a).await?;
    enable_icloud_sync_and_wait(&mac_b).await?;

    // Mac B disables sync (goes offline).
    mac_b
        .call(
            "set_config",
            json!({"key": "icloud_sync.enabled", "value": false}),
        )
        .await?;

    // Mac A renames OldTerm -> NewTerm and syncs.
    mac_a
        .call(
            "update_dict_entry",
            json!({
                "old_term": "OldTerm",
                "term": "NewTerm",
                "aliases": ["old_a"]
            }),
        )
        .await?;
    sync_icloud_and_wait(&mac_a).await?;

    // Wait so Mac B's offline alias edit has a strictly LATER timestamp than Mac A's rename.
    sleep(Duration::from_millis(10)).await;
    mac_b
        .call(
            "update_dict_entry",
            json!({
                "old_term": "OldTerm",
                "term": "OldTerm",
                "aliases": ["old_a", "offline_edited_alias"]
            }),
        )
        .await?;
    mac_b
        .call(
            "add_dict_entry",
            json!({"term": "OldTerm", "aliases": ["offline_added_alias"]}),
        )
        .await?;

    // Mac B re-enables sync and converges with Mac A.
    enable_icloud_sync_and_wait(&mac_b).await?;
    sync_icloud_and_wait(&mac_a).await?;
    sync_icloud_and_wait(&mac_b).await?;

    for (label, app) in [("mac_a", &mac_a), ("mac_b", &mac_b)] {
        let dict = app.call("get_dictionary", json!({})).await?;
        let terms: Vec<&str> = dict
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|e| e["term"].as_str())
            .collect();
        assert_eq!(
            terms,
            vec!["NewTerm"],
            "{label}: offline alias edit must NEVER resurrect renamed OldTerm"
        );
    }

    mac_a.close().await?;
    mac_b.close().await?;
    Ok(())
}

#[tokio::test]
async fn icloud_sync_p1_9_disable_and_rapid_reenable_blocks_stale_stage5_overwrite() -> Result<()> {
    let root = tempfile::tempdir()?;
    let shared_sync_dir = root.path().join("icloud-sync");
    let data_a = root.path().join("mac-a");

    // Bootstrap Mac A first and close it with icloud_sync.enabled == true.
    {
        let mac_a_init =
            Application::open(icloud_test_options(data_a.clone(), shared_sync_dir.clone())).await?;
        mac_a_init
            .call(
                "add_dict_entry",
                json!({"term": "InitialTerm", "aliases": ["init"]}),
            )
            .await?;
        enable_icloud_sync_and_wait(&mac_a_init).await?;
        mac_a_init.close().await?;
    }

    // Reopen Mac A with a Stage 5 hook that stalls ONLY the first epoch (epoch == 0)
    // right before acquiring icloud_write_lock!
    let entered = Arc::new(tokio::sync::Notify::new());
    let entered_hook = entered.clone();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let release_rx = Arc::new(std::sync::Mutex::new(release_rx));

    let mut opts_a = icloud_test_options(data_a.clone(), shared_sync_dir.clone());
    opts_a.set_icloud_stage5_before_write_hook_for_test(move |epoch| {
        if epoch == 0 {
            entered_hook.notify_one();
            let _ = release_rx
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(5));
        }
    });

    let mac_a = Application::open(opts_a).await?;
    // Wait until startup sync (epoch 0) is paused right at Stage 5!
    timeout(Duration::from_secs(5), entered.notified()).await?;

    // Disable sync (bumps epoch -> 1), add a new term, and immediately re-enable sync!
    mac_a
        .call(
            "set_config",
            json!({"key": "icloud_sync.enabled", "value": false}),
        )
        .await?;
    mac_a
        .call(
            "add_dict_entry",
            json!({"term": "NewAfterReenable", "aliases": ["after"]}),
        )
        .await?;
    let status2 = enable_icloud_sync_and_wait(&mac_a).await?;
    assert_eq!(status2["status"], "synced");

    // Release the stalled old Stage 5 (epoch 0), then close() to guarantee it finishes running!
    release_tx.send(())?;
    mac_a.close().await?;

    // Inspect BOTH the uploaded cloud device JSON AND local icloud-sync-state.json:
    // neither may have been overwritten by the stale epoch-0 Stage 5!
    let ledger = vocal_more_backend::sync::LocalSyncLedger::load_or_init(&data_a)?;
    assert!(
        ledger
            .state
            .dictionary
            .terms
            .contains_key("newafterreenable"),
        "local icloud-sync-state.json must retain NewAfterReenable after stale Stage 5 exits"
    );
    let device_json = std::fs::read_to_string(
        shared_sync_dir
            .join("devices")
            .join(format!("{}.json", ledger.device_id)),
    )?;
    assert!(
        device_json.contains("NewAfterReenable"),
        "cloud devices/<uuid>.json must retain NewAfterReenable after stale Stage 5 exits"
    );
    Ok(())
}

#[tokio::test]
async fn icloud_sync_p1_5_stage5_exclusion_blocks_stale_upload_and_reruns() -> Result<()> {
    let root = tempfile::tempdir()?;
    let shared_sync_dir = root.path().join("icloud-sync");
    let data_a = root.path().join("mac-a");
    std::fs::create_dir_all(&data_a)?;

    // Seed Mac A with semantic memory for com.stage5.secret before first enable.
    std::fs::write(
        data_a.join("semantic-memory.json"),
        serde_json::to_vec_pretty(&seeded_app_semantic_memory_json(
            "com.stage5.secret",
            "Stage5SecretApp",
            "STAGE5_SECRET_PAYLOAD",
        ))?,
    )?;

    let entered = Arc::new(tokio::sync::Notify::new());
    let entered_hook = entered.clone();
    let stage5_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let stage5_calls_hook = stage5_calls.clone();
    let saw_cloud_file_before_second_run = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let saw_cloud_file_hook = saw_cloud_file_before_second_run.clone();
    let shared_sync_dir_hook = shared_sync_dir.clone();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let release_rx = Arc::new(std::sync::Mutex::new(release_rx));

    let mut opts_a = icloud_test_options(data_a.clone(), shared_sync_dir.clone());
    opts_a.set_icloud_stage5_before_write_hook_for_test(move |_epoch| {
        let call = stage5_calls_hook.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if call == 0 {
            entered_hook.notify_one();
            let _ = release_rx
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(5));
        } else {
            // If the first (stale) Stage 5 aborted cleanly before writing, no device
            // JSON file should exist yet when the rerun reaches Stage 5!
            let devices_dir = shared_sync_dir_hook.join("devices");
            if let Ok(rd) = std::fs::read_dir(&devices_dir) {
                for entry in rd.flatten() {
                    if let Ok(content) = std::fs::read_to_string(entry.path())
                        && content.contains("STAGE5_SECRET_PAYLOAD")
                    {
                        saw_cloud_file_hook.store(true, std::sync::atomic::Ordering::SeqCst);
                    }
                }
            }
        }
    });

    let mac_a = Application::open(opts_a).await?;
    let mut events_a = mac_a.subscribe();
    mac_a
        .call(
            "set_config",
            json!({"key": "icloud_sync.enabled", "value": true}),
        )
        .await?;

    // Wait until Stage 5 is paused right before write_lock (with stale Stage 4 snapshot containing com.stage5.secret).
    timeout(Duration::from_secs(5), entered.notified()).await?;

    // Exclude com.stage5.secret WHILE Stage 5 is paused!
    mac_a
        .call(
            "set_config",
            json!({
                "key": "dictionary_learning.excluded_bundle_ids",
                "value": ["com.stage5.secret"]
            }),
        )
        .await?;

    // Release stalled Stage 5 -> MUST abort without writing stale cloud file and rerun!
    release_tx.send(())?;
    let terminal = wait_for_icloud_sync_terminal(&mut events_a).await?;
    assert_eq!(terminal["status"], "synced");
    assert!(
        stage5_calls.load(std::sync::atomic::Ordering::SeqCst) >= 2,
        "expected aborted Stage 5 followed by coalesced rerun"
    );
    assert!(
        !saw_cloud_file_before_second_run.load(std::sync::atomic::Ordering::SeqCst),
        "aborted Stage 5 must NEVER have written excluded app payload to cloud"
    );

    let ledger_a = vocal_more_backend::sync::LocalSyncLedger::load_or_init(&data_a)?;
    assert!(ledger_a.state.excluded.is_excluded("com.stage5.secret"));
    let cloud_json = std::fs::read_to_string(
        shared_sync_dir
            .join("devices")
            .join(format!("{}.json", ledger_a.device_id)),
    )?;
    assert!(
        !cloud_json.contains("STAGE5_SECRET_PAYLOAD"),
        "cloud device JSON must NEVER contain Stage 5 excluded app payload"
    );
    let sidecar_json = std::fs::read_to_string(data_a.join("icloud-sync-state.json"))?;
    assert!(
        !sidecar_json.contains("STAGE5_SECRET_PAYLOAD"),
        "local sidecar must NOT retain Stage 5 excluded app payload"
    );

    mac_a.close().await?;
    Ok(())
}

#[tokio::test]
async fn icloud_sync_p1_6_quick_exclude_unexclude_during_first_bootstrap_preserves_barrier()
-> Result<()> {
    let root = tempfile::tempdir()?;
    let shared_sync_dir = root.path().join("icloud-sync");
    let data_a = root.path().join("mac-a");
    let data_b = root.path().join("mac-b");
    std::fs::create_dir_all(&data_b)?;

    // Seed Mac B with semantic memory for com.bootstrap.ephemeral and publish it first.
    std::fs::write(
        data_b.join("semantic-memory.json"),
        serde_json::to_vec_pretty(&seeded_app_semantic_memory_json(
            "com.bootstrap.ephemeral",
            "BootstrapEphemeralApp",
            "BOOTSTRAP_EPHEMERAL_OLD_MEMORY",
        ))?,
    )?;
    let mac_b =
        Application::open(icloud_test_options(data_b.clone(), shared_sync_dir.clone())).await?;
    enable_icloud_sync_and_wait(&mac_b).await?;

    // Ensure Mac A's exclusion barrier stamp is strictly newer than Mac B's bootstrap stamp.
    sleep(Duration::from_millis(10)).await;

    // Open unbootstrapped Mac A with Stage 3 hook armed on the FIRST bootstrap run!
    let entered = Arc::new(tokio::sync::Notify::new());
    let entered_hook = entered.clone();
    let armed = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let release_rx = Arc::new(std::sync::Mutex::new(release_rx));

    let mut opts_a = icloud_test_options(data_a.clone(), shared_sync_dir.clone());
    opts_a.set_icloud_stage3_hook_for_test(move || {
        if armed.swap(false, std::sync::atomic::Ordering::SeqCst) {
            entered_hook.notify_one();
            let _ = release_rx
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(5));
        }
    });

    let mac_a = Application::open(opts_a).await?;
    let mut events_a = mac_a.subscribe();
    mac_a
        .call(
            "set_config",
            json!({"key": "icloud_sync.enabled", "value": true}),
        )
        .await?;

    // Wait until Mac A is paused inside Stage 3 of first-enable bootstrap (!bootstrapped).
    timeout(Duration::from_secs(5), entered.notified()).await?;

    // Quick exclude + unexclude during first-enable bootstrap!
    mac_a
        .call(
            "set_config",
            json!({
                "key": "dictionary_learning.excluded_bundle_ids",
                "value": ["com.bootstrap.ephemeral"]
            }),
        )
        .await?;
    mac_a
        .call(
            "set_config",
            json!({
                "key": "dictionary_learning.excluded_bundle_ids",
                "value": []
            }),
        )
        .await?;

    // Resume bootstrap -> rerun must preserve barrier_at and block Mac B's older remote memory!
    release_tx.send(())?;
    let terminal = wait_for_icloud_sync_terminal(&mut events_a).await?;
    assert_eq!(terminal["status"], "synced");
    sync_icloud_and_wait(&mac_b).await?;

    let ledger_a = vocal_more_backend::sync::LocalSyncLedger::load_or_init(&data_a)?;
    let rec = ledger_a
        .state
        .excluded
        .entries
        .get("com.bootstrap.ephemeral")
        .expect("barrier record must be preserved across first-enable bootstrap");
    assert!(rec.barrier_at.is_some());
    assert!(rec.removed_at.is_some());
    assert!(!rec.is_alive());

    for (label, app) in [("mac_a", &mac_a), ("mac_b", &mac_b)] {
        let cfg = app.call("get_config", json!({})).await?;
        assert_eq!(
            cfg["dictionary_learning"]["excluded_bundle_ids"],
            json!([]),
            "{label}: app was unexcluded"
        );
        let sm = app.call("get_semantic_memory", json!({})).await?;
        assert!(
            !sm["apps"]
                .as_array()
                .unwrap()
                .iter()
                .any(|a| a["app_bundle_id"] == "com.bootstrap.ephemeral"),
            "{label}: older remote memory must be suppressed by preserved first-bootstrap barrier"
        );
    }

    mac_a.close().await?;
    mac_b.close().await?;
    Ok(())
}

#[tokio::test]
async fn icloud_sync_new_p1_2_failed_config_sync_rollback_never_manufactures_unexclusion()
-> Result<()> {
    let root = tempfile::tempdir()?;
    let shared_sync_dir = root.path().join("icloud-sync");
    let data_a = root.path().join("mac-a");
    let data_b = root.path().join("mac-b");

    let mac_a =
        Application::open(icloud_test_options(data_a.clone(), shared_sync_dir.clone())).await?;
    let mac_b =
        Application::open(icloud_test_options(data_b.clone(), shared_sync_dir.clone())).await?;

    enable_icloud_sync_and_wait(&mac_a).await?;
    enable_icloud_sync_and_wait(&mac_b).await?;

    // Mac B excludes com.remote.vault and publishes it.
    mac_b
        .call(
            "set_config",
            json!({
                "key": "dictionary_learning.excluded_bundle_ids",
                "value": ["com.remote.vault"]
            }),
        )
        .await?;
    sync_icloud_and_wait(&mac_b).await?;

    // Block Mac A's config.yaml write by replacing config.yaml with a directory so
    // ConfigWriter fails and triggers reconcile_config_write rollback!
    let config_path = data_a.join("config.yaml");
    let config_backup = data_a.join("config.yaml.bak");
    std::fs::rename(&config_path, &config_backup)?;
    std::fs::create_dir(&config_path)?;

    let failed = sync_icloud_and_wait(&mac_a).await?;
    assert_eq!(failed["status"], "error");

    // Trigger actor select cycle so config_writes.changed() rollback runs.
    let cfg_a = mac_a.call("get_config", json!({})).await?;
    assert_eq!(
        cfg_a["dictionary_learning"]["excluded_bundle_ids"],
        json!([]),
        "failed config write must roll back live config to persisted state"
    );

    // Local sidecar must NOT have manufactured a removed_at tombstone for com.remote.vault!
    let ledger_a_after_fail = vocal_more_backend::sync::LocalSyncLedger::load_or_init(&data_a)?;
    assert!(
        ledger_a_after_fail
            .state
            .excluded
            .entries
            .get("com.remote.vault")
            .is_none_or(|rec| rec.removed_at.is_none()),
        "rollback after failed synced-config write must NEVER emit removed_at"
    );

    // Restore config.yaml and resync both Macs -> com.remote.vault MUST stay excluded everywhere!
    std::fs::remove_dir(&config_path)?;
    std::fs::rename(&config_backup, &config_path)?;

    let recovered = sync_icloud_and_wait(&mac_a).await?;
    assert_eq!(recovered["status"], "synced");
    sync_icloud_and_wait(&mac_b).await?;

    for (label, app, dir) in [("mac_a", &mac_a, &data_a), ("mac_b", &mac_b, &data_b)] {
        let cfg = app.call("get_config", json!({})).await?;
        assert_eq!(
            cfg["dictionary_learning"]["excluded_bundle_ids"],
            json!(["com.remote.vault"]),
            "{label}: com.remote.vault must remain excluded after recovery"
        );
        let ledger = vocal_more_backend::sync::LocalSyncLedger::load_or_init(dir)?;
        let rec = ledger
            .state
            .excluded
            .entries
            .get("com.remote.vault")
            .expect("com.remote.vault must exist in ledger");
        assert_eq!(
            rec.removed_at, None,
            "{label}: rollback must never manufacture removed_at"
        );
        assert!(rec.is_alive());
    }

    mac_a.close().await?;
    mac_b.close().await?;
    Ok(())
}

#[tokio::test]
async fn icloud_sync_new_p1_3_more_than_256_excluded_apps_all_enforced_at_runtime() -> Result<()> {
    let fixture = Fixture::new().await?;
    let root = tempfile::tempdir()?;
    let shared_sync_dir = root.path().join("icloud-sync");
    let data_a = root.path().join("mac-a");
    let data_b = root.path().join("mac-b");

    let mut opts_a = fixture.options(&data_a)?;
    opts_a.icloud_sync_dir = Some(shared_sync_dir.clone());
    let mac_a = Application::open(opts_a).await?;
    let mac_b =
        Application::open(icloud_test_options(data_b.clone(), shared_sync_dir.clone())).await?;

    let list_a: Vec<String> = (0..150).map(|i| format!("com.mac-a.app{i:03}")).collect();
    let list_b: Vec<String> = (0..150).map(|i| format!("com.mac-b.app{i:03}")).collect();

    mac_a
        .call(
            "set_config",
            json!({"key": "dictionary_learning.excluded_bundle_ids", "value": list_a}),
        )
        .await?;
    mac_b
        .call(
            "set_config",
            json!({"key": "dictionary_learning.excluded_bundle_ids", "value": list_b}),
        )
        .await?;

    enable_icloud_sync_and_wait(&mac_a).await?;
    enable_icloud_sync_and_wait(&mac_b).await?;
    sync_icloud_and_wait(&mac_a).await?;

    let cfg_a = mac_a.call("get_config", json!({})).await?;
    let config_excluded: std::collections::HashSet<String> =
        cfg_a["dictionary_learning"]["excluded_bundle_ids"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|v| v.as_str().map(str::to_owned))
            .collect();
    assert_eq!(config_excluded.len(), 256);

    let ledger_a = vocal_more_backend::sync::LocalSyncLedger::load_or_init(&data_a)?;
    let all_active = ledger_a.state.excluded.all_active_bundle_ids_lower();
    assert_eq!(all_active.len(), 300);

    // Pick an excluded app that is beyond the 256 config cap (in CRDT, NOT in config.yaml).
    let mut overflow_apps: Vec<String> = all_active.difference(&config_excluded).cloned().collect();
    overflow_apps.sort();
    assert_eq!(overflow_apps.len(), 44);
    let overflow_app = overflow_apps[20].clone();
    assert!(!config_excluded.contains(&overflow_app));

    mac_a
        .call(
            "add_semantic_memory_note",
            json!({"text": "OVERFLOW_EXCLUDED_APP_MUST_NOT_SEE_THIS"}),
        )
        .await?;

    let mut events_a = mac_a.subscribe();
    let jpeg = STANDARD.encode([0xff, 0xd8, 0xff, 0xdb, 1, 2, 3, 0xff, 0xd9]);

    // Case 1: start() with cursor_context from overflow_app (>256) MUST reject screen & memory!
    let started = mac_a
        .call(
            "start",
            json!({
                "source": {"kind": "stream"},
                "screen_context": true,
                "cursor_context": {
                    "app_name": "OverflowSecret",
                    "app_bundle_id": overflow_app,
                    "window_title": "Private"
                }
            }),
        )
        .await?;
    let frame_resp = mac_a
        .call(
            "append_screen_frame",
            json!({"generation": started["generation"], "jpeg_base64": jpeg}),
        )
        .await?;
    assert_eq!(
        frame_resp["accepted"], false,
        "excluded app beyond 256 cap must block screen context at start()"
    );
    finish_stream(&mac_a, &started["generation"]).await?;
    let _ = event(&mut events_a, "final_result").await?;
    idle(&mac_a).await?;

    let session = fixture.sessions.lock().unwrap()[0].clone();
    assert!(
        !session["session"]["instructions"]
            .as_str()
            .unwrap_or("")
            .contains("OVERFLOW_EXCLUDED_APP_MUST_NOT_SEE_THIS"),
        "excluded app beyond 256 cap must not receive semantic memory"
    );
    assert_eq!(
        mac_a.call("get_semantic_memory", json!({})).await?["pending_count"],
        0,
        "excluded app beyond 256 cap must not record semantic memory signals"
    );

    // Case 2: update_session_context with overflow_app MUST return accepted == false!
    let started2 = mac_a
        .call(
            "start",
            json!({
                "source": {"kind": "stream"},
                "screen_context": true
            }),
        )
        .await?;
    let late = mac_a
        .call(
            "update_session_context",
            json!({
                "generation": started2["generation"],
                "snapshot": {
                    "app_name": "OverflowSecret",
                    "app_bundle_id": overflow_app,
                    "window_title": "Private"
                }
            }),
        )
        .await?;
    assert_eq!(
        late["accepted"], false,
        "excluded app beyond 256 cap must be rejected by update_session_context"
    );
    finish_stream(&mac_a, &started2["generation"]).await?;
    let _ = event(&mut events_a, "final_result").await?;
    idle(&mac_a).await?;

    // Control check: an allowed app is still accepted.
    let started3 = mac_a
        .call(
            "start",
            json!({
                "source": {"kind": "stream"},
                "await_cursor_context": true
            }),
        )
        .await?;
    let allowed = mac_a
        .call(
            "update_session_context",
            json!({
                "generation": started3["generation"],
                "snapshot": {
                    "app_name": "AllowedEditor",
                    "app_bundle_id": "com.allowed.editor",
                    "window_title": "main.rs"
                }
            }),
        )
        .await?;
    assert_eq!(allowed["accepted"], true);
    finish_stream(&mac_a, &started3["generation"]).await?;
    let _ = event(&mut events_a, "final_result").await?;
    idle(&mac_a).await?;

    mac_a.close().await?;
    mac_b.close().await?;
    Ok(())
}

#[tokio::test]
async fn icloud_sync_new_p1_4_exclusion_while_sync_disabled_immediately_scrubs_local_ledger_plaintext()
-> Result<()> {
    let root = tempfile::tempdir()?;
    let shared_sync_dir = root.path().join("icloud-sync");
    let data_a = root.path().join("mac-a");
    std::fs::create_dir_all(&data_a)?;

    // Seed Mac A with BOTH an app ledger AND a sole-source auto long-term item from com.disabled.bank,
    // plus an unrelated manual note.
    let now_secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let mut seeded = seeded_app_semantic_memory_json(
        "com.disabled.bank",
        "DisabledBankApp",
        "DISABLED_BANK_APP_SECRET",
    );
    seeded["long_term"] = json!([
        {
            "id": "lt-auto-bank",
            "kind": "domain",
            "text": "DISABLED_BANK_AUTO_LT_SECRET",
            "updated_at": now_secs,
            "manual": false,
            "source_apps": ["com.disabled.bank"]
        },
        {
            "id": "lt-manual-keep",
            "kind": "user_note",
            "text": "KEEP_UNRELATED_MANUAL_NOTE",
            "updated_at": now_secs,
            "manual": true,
            "source_apps": []
        }
    ]);
    std::fs::write(
        data_a.join("semantic-memory.json"),
        serde_json::to_vec_pretty(&seeded)?,
    )?;

    let mac_a =
        Application::open(icloud_test_options(data_a.clone(), shared_sync_dir.clone())).await?;

    // Bootstrap sync -> local sidecar now contains the plaintext.
    enable_icloud_sync_and_wait(&mac_a).await?;
    let sidecar_path = data_a.join("icloud-sync-state.json");
    let before_raw = std::fs::read_to_string(&sidecar_path)?;
    assert!(before_raw.contains("DISABLED_BANK_APP_SECRET"));
    assert!(before_raw.contains("DISABLED_BANK_AUTO_LT_SECRET"));

    // Disable sync!
    mac_a
        .call(
            "set_config",
            json!({"key": "icloud_sync.enabled", "value": false}),
        )
        .await?;

    // Exclude com.disabled.bank while sync is DISABLED.
    mac_a
        .call(
            "set_config",
            json!({
                "key": "dictionary_learning.excluded_bundle_ids",
                "value": ["com.disabled.bank"]
            }),
        )
        .await?;

    // Immediately inspect raw sidecar bytes on disk (WITHOUT re-enabling sync or closing!).
    let after_raw = std::fs::read_to_string(&sidecar_path)?;
    assert!(
        !after_raw.contains("DISABLED_BANK_APP_SECRET"),
        "app memory plaintext must be scrubbed from local sidecar immediately even when sync is disabled"
    );
    assert!(
        !after_raw.contains("DISABLED_BANK_AUTO_LT_SECRET"),
        "sole-source auto long-term plaintext must be scrubbed from local sidecar immediately even when sync is disabled"
    );
    assert!(
        !after_raw.contains("DisabledBankApp"),
        "excluded app display name must be scrubbed from local sidecar immediately"
    );
    assert!(
        after_raw.contains("KEEP_UNRELATED_MANUAL_NOTE"),
        "unrelated manual note must remain intact"
    );

    mac_a.close().await?;
    Ok(())
}

#[tokio::test]
async fn icloud_sync_p1_4_sidecar_save_failure_retains_unacknowledged_deltas() -> Result<()> {
    let root = tempfile::tempdir()?;
    let shared_sync_dir = root.path().join("icloud-sync");
    let data_a = root.path().join("mac-a");
    let data_b = root.path().join("mac-b");

    let mac_a =
        Application::open(icloud_test_options(data_a.clone(), shared_sync_dir.clone())).await?;
    let mac_b =
        Application::open(icloud_test_options(data_b.clone(), shared_sync_dir.clone())).await?;

    enable_icloud_sync_and_wait(&mac_a).await?;
    enable_icloud_sync_and_wait(&mac_b).await?;

    // Force local sidecar save to fail by replacing icloud-sync-state.json with a directory!
    let sidecar_path = data_a.join("icloud-sync-state.json");
    std::fs::remove_file(&sidecar_path)?;
    std::fs::create_dir(&sidecar_path)?;

    // Edit dictionary -> dictionary.yaml succeeds, but sidecar save MUST fail and surface last_error!
    mac_a
        .call(
            "add_dict_entry",
            json!({"term": "UnackedDeltaTerm", "aliases": ["unacked"]}),
        )
        .await?;

    let snap = mac_a.call("snapshot", json!({})).await?;
    assert!(
        snap["icloud_sync"]["last_error"]
            .as_str()
            .is_some_and(|msg| msg.contains("Failed to persist local iCloud sync ledger")),
        "sidecar save failure must be surfaced in icloud_sync.last_error, got: {}",
        snap["icloud_sync"]
    );
    assert!(
        sidecar_path.is_dir(),
        "blocking directory should still be intact while save failed"
    );

    // Clear the disk failure and close Mac A -> close() MUST retry saving the dirty ledger!
    std::fs::remove_dir(&sidecar_path)?;
    mac_a.close().await?;

    let persisted_ledger = vocal_more_backend::sync::LocalSyncLedger::load_or_init(&data_a)?;
    assert!(
        persisted_ledger
            .state
            .dictionary
            .terms
            .contains_key("unackeddeltaterm"),
        "close() retry must persist the dirty ledger with UnackedDeltaTerm once disk recovers"
    );

    // Reopen Mac A -> startup sync pushes UnackedDeltaTerm -> Mac B converges!
    let mac_a2 =
        Application::open(icloud_test_options(data_a.clone(), shared_sync_dir.clone())).await?;
    timeout(Duration::from_secs(5), async {
        loop {
            let snap = mac_a2.call("snapshot", json!({})).await?;
            if snap["icloud_sync"]["status"] == "synced" {
                return Ok::<(), anyhow::Error>(());
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await??;
    sync_icloud_and_wait(&mac_b).await?;

    let dict_b = mac_b.call("get_dictionary", json!({})).await?;
    assert!(
        dict_b
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["term"] == "UnackedDeltaTerm"),
        "UnackedDeltaTerm must survive sidecar save failure and converge to Mac B"
    );

    mac_a2.close().await?;
    mac_b.close().await?;
    Ok(())
}

#[tokio::test]
async fn icloud_sync_p1_4_stage3_sidecar_save_failure_retains_worker_deltas() -> Result<()> {
    let root = tempfile::tempdir()?;
    let shared_sync_dir = root.path().join("icloud-sync");
    let data_a = root.path().join("mac-a");
    let data_b = root.path().join("mac-b");

    let mac_a =
        Application::open(icloud_test_options(data_a.clone(), shared_sync_dir.clone())).await?;
    let mac_b =
        Application::open(icloud_test_options(data_b.clone(), shared_sync_dir.clone())).await?;

    enable_icloud_sync_and_wait(&mac_a).await?;
    enable_icloud_sync_and_wait(&mac_b).await?;

    // Break sidecar persistence before adding a dictionary term, so both
    // edit-time persistence AND Stage 3 persistence fail.
    let sidecar_path = data_a.join("icloud-sync-state.json");
    std::fs::remove_file(&sidecar_path)?;
    std::fs::create_dir(&sidecar_path)?;

    mac_a
        .call(
            "add_dict_entry",
            json!({"term": "Stage3RetainedTerm", "aliases": ["s3ret"]}),
        )
        .await?;

    // Run a manual sync while sidecar save fails in Stage 3 -> must fail without
    // losing or prematurely acknowledging worker deltas.
    let mut events_a = mac_a.subscribe();
    mac_a
        .call("sync_icloud_now", json!({"reason": "manual"}))
        .await?;
    let terminal = wait_for_icloud_sync_terminal(&mut events_a).await?;
    assert_eq!(
        terminal["status"], "error",
        "Stage 3 sidecar save failure must fail the sync run, got: {terminal}"
    );

    // Recover disk and run manual sync again -> retained worker deltas must persist and sync!
    std::fs::remove_dir(&sidecar_path)?;
    sync_icloud_and_wait(&mac_a).await?;
    sync_icloud_and_wait(&mac_b).await?;

    let dict_b = mac_b.call("get_dictionary", json!({})).await?;
    assert!(
        dict_b
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["term"] == "Stage3RetainedTerm"),
        "retained Stage 3 deltas must sync to Mac B after sidecar recovery, got: {dict_b}"
    );

    mac_a.close().await?;
    mac_b.close().await?;
    Ok(())
}

#[tokio::test]
async fn icloud_sync_p1_6_stage1_first_enable_quick_exclude_unexclude_preserves_barrier()
-> Result<()> {
    let root = tempfile::tempdir()?;
    let shared_sync_dir = root.path().join("icloud-sync");
    let data_a = root.path().join("mac-a");
    let data_b = root.path().join("mac-b");

    // Mac A seeds an older memory for com.example.stage1secret and syncs it to iCloud.
    std::fs::create_dir_all(&data_a)?;
    std::fs::write(
        data_a.join("semantic-memory.json"),
        serde_json::to_vec_pretty(&seeded_app_semantic_memory_json(
            "com.example.stage1secret",
            "Stage1 Secret",
            "OLD_STAGE1_SECRET_NOTE",
        ))?,
    )?;

    let mac_a =
        Application::open(icloud_test_options(data_a.clone(), shared_sync_dir.clone())).await?;
    enable_icloud_sync_and_wait(&mac_a).await?;
    sleep(Duration::from_millis(10)).await;

    // Configure Mac B with a Stage 1 hook that pauses right inside the very first scan.
    let entered = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let release = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let entered_hook = entered.clone();
    let release_hook = release.clone();
    let armed = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let armed_hook = armed.clone();

    let mut opts_b = icloud_test_options(data_b.clone(), shared_sync_dir.clone());
    opts_b.set_icloud_stage1_hook_for_test(move || {
        if armed_hook.swap(false, std::sync::atomic::Ordering::AcqRel) {
            entered_hook.store(true, std::sync::atomic::Ordering::Release);
            while !release_hook.load(std::sync::atomic::Ordering::Acquire) {
                std::thread::sleep(Duration::from_millis(5));
            }
        }
    });
    let mac_b = Application::open(opts_b).await?;
    let mut events_b = mac_b.subscribe();

    // Trigger first-ever sync enable; wait until Stage 1 scan is paused in-flight.
    mac_b
        .call(
            "set_config",
            json!({"key": "icloud_sync.enabled", "value": true}),
        )
        .await?;
    timeout(Duration::from_secs(5), async {
        while !entered.load(std::sync::atomic::Ordering::Acquire) {
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await?;

    // Quickly exclude and immediately unexclude com.example.stage1secret during Stage 1!
    mac_b
        .call(
            "set_config",
            json!({
                "key": "dictionary_learning.excluded_bundle_ids",
                "value": ["com.example.stage1secret"]
            }),
        )
        .await?;
    mac_b
        .call(
            "set_config",
            json!({
                "key": "dictionary_learning.excluded_bundle_ids",
                "value": []
            }),
        )
        .await?;

    // Release Stage 1 and wait for bootstrap sync to complete.
    release.store(true, std::sync::atomic::Ordering::Release);
    let terminal = wait_for_icloud_sync_terminal(&mut events_b).await?;
    assert_eq!(terminal["status"], "synced");

    let sm_b = mac_b.call("get_semantic_memory", json!({})).await?;
    let sm_b_str = sm_b.to_string();
    assert!(
        !sm_b_str.contains("OLD_STAGE1_SECRET_NOTE"),
        "Stage 1 quick exclude+unexclude barrier must block older remote memory, got: {sm_b_str}"
    );

    mac_a.close().await?;
    mac_b.close().await?;
    Ok(())
}

#[tokio::test]
async fn icloud_sync_p1_new3_uncapped_effective_excluded_and_screen_frame_guard() -> Result<()> {
    let fixture = Fixture::new().await?;
    let root = tempfile::tempdir()?;
    let shared_sync_dir = root.path().join("icloud-sync");
    let data_a = root.path().join("mac-a");
    let data_b = root.path().join("mac-b");

    let mut opts_a = fixture.options(&data_a)?;
    opts_a.icloud_sync_dir = Some(shared_sync_dir.clone());
    let mac_a = Application::open(opts_a).await?;
    let mac_b =
        Application::open(icloud_test_options(data_b.clone(), shared_sync_dir.clone())).await?;

    let list_a: Vec<String> = (0..150).map(|i| format!("com.example.app{i:03}")).collect();
    let list_b: Vec<String> = (150..300)
        .map(|i| format!("com.example.app{i:03}"))
        .collect();

    mac_a
        .call(
            "set_config",
            json!({"key": "dictionary_learning.excluded_bundle_ids", "value": list_a}),
        )
        .await?;
    mac_b
        .call(
            "set_config",
            json!({"key": "dictionary_learning.excluded_bundle_ids", "value": list_b}),
        )
        .await?;

    enable_icloud_sync_and_wait(&mac_a).await?;
    enable_icloud_sync_and_wait(&mac_b).await?;
    let mut events_a = mac_a.subscribe();
    sync_icloud_and_wait(&mac_a).await?;

    // Verify effective_excluded_changed was emitted with all 300 entries.
    let mut saw_effective_event = false;
    while let Ok(ev) = events_a.try_recv() {
        if ev["method"] == "effective_excluded_changed"
            && ev["params"]["bundle_ids"]
                .as_array()
                .is_some_and(|arr| arr.len() == 300)
        {
            saw_effective_event = true;
        }
    }
    assert!(
        saw_effective_event,
        "Stage 2 merge must emit effective_excluded_changed with full uncapped 300-app union"
    );

    // Snapshot must expose all 300 effective excluded bundle IDs even though config caps at 256.
    let snap = mac_a.call("snapshot", json!({})).await?;
    let config_excluded = snap["config"]["dictionary_learning"]["excluded_bundle_ids"]
        .as_array()
        .unwrap();
    let effective_excluded = snap["effective_excluded_bundle_ids"].as_array().unwrap();
    assert_eq!(config_excluded.len(), 256);
    assert_eq!(effective_excluded.len(), 300);
    assert!(
        effective_excluded
            .iter()
            .any(|v| v.as_str() == Some("com.example.app280")),
        "overflow app #280 must be present in snapshot effective_excluded_bundle_ids"
    );

    // Even during a recording started in an allowed app, append_screen_frame carrying
    // overflow-excluded app #280 must be rejected!
    mac_a
        .call(
            "set_config",
            json!({"key": "screen_context_enabled", "value": true}),
        )
        .await?;
    let started = mac_a
        .call(
            "start",
            json!({
                "source": {"kind": "stream"},
                "screen_context": true,
                "cursor_context": {"app_bundle_id": "com.apple.Notes", "app_name": "Notes"}
            }),
        )
        .await?;
    let generation = started["generation"].as_u64().unwrap();
    let tiny_jpeg = STANDARD.encode([0xff_u8, 0xd8, 0xff, 0xdb, 1, 2, 3, 0xff, 0xd9]);
    let rejected = mac_a
        .call(
            "append_screen_frame",
            json!({
                "generation": generation,
                "jpeg_base64": tiny_jpeg,
                "bundle_id": "com.example.app280"
            }),
        )
        .await?;
    assert_eq!(
        rejected["accepted"], false,
        "append_screen_frame from overflow-excluded app #280 must be rejected"
    );

    mac_a.call("cancel", json!({})).await?;
    mac_a.close().await?;
    mac_b.close().await?;
    Ok(())
}

#[tokio::test]
async fn icloud_sync_p1_overflow_exclusion_revokes_active_session_and_purges_pending_signals()
-> Result<()> {
    let fixture = Fixture::new().await?;
    let root = tempfile::tempdir()?;
    let shared_sync_dir = root.path().join("icloud-sync");
    let data_a = root.path().join("mac-a");
    let data_b = root.path().join("mac-b");

    let mut opts_a = fixture.options(&data_a)?;
    opts_a.icloud_sync_dir = Some(shared_sync_dir.clone());
    let mac_a = Application::open(opts_a).await?;
    let mac_b =
        Application::open(icloud_test_options(data_b.clone(), shared_sync_dir.clone())).await?;

    // Mac A already has 256 excluded apps (000..255), filling the config cap exactly.
    let list_a: Vec<String> = (0..256).map(|i| format!("com.example.app{i:03}")).collect();
    mac_a
        .call(
            "set_config",
            json!({"key": "dictionary_learning.excluded_bundle_ids", "value": list_a}),
        )
        .await?;
    mac_a
        .call(
            "set_config",
            json!({"key": "screen_context_enabled", "value": true}),
        )
        .await?;
    mac_a
        .call(
            "set_config",
            json!({"key": "semantic_memory.enabled", "value": true}),
        )
        .await?;
    enable_icloud_sync_and_wait(&mac_a).await?;

    // Mac A finishes one dictation in com.example.zoverflow (not yet excluded), queuing a pending signal.
    let mut events_a = mac_a.subscribe();
    let first = mac_a
        .call(
            "start",
            json!({
                "source": {"kind": "stream"},
                "cursor_context": {
                    "app_bundle_id": "com.example.zoverflow",
                    "app_name": "ZOverflow",
                    "window_title": "Doc"
                }
            }),
        )
        .await?;
    finish_stream(&mac_a, &first["generation"]).await?;
    let _ = event(&mut events_a, "final_result").await?;
    idle(&mac_a).await?;
    assert!(
        mac_a.call("get_semantic_memory", json!({})).await?["pending_count"]
            .as_u64()
            .unwrap_or(0)
            >= 1,
        "precondition: Mac A should have a queued pending semantic-memory signal for com.example.zoverflow"
    );

    // Mac B excludes com.example.zoverflow (which sorts after app000..app255, so it overflows 256!)
    mac_b
        .call(
            "set_config",
            json!({
                "key": "dictionary_learning.excluded_bundle_ids",
                "value": ["com.example.zoverflow"]
            }),
        )
        .await?;
    enable_icloud_sync_and_wait(&mac_b).await?;

    // Mac A starts an active dictation in com.example.zoverflow, then syncs Stage 2 overflow exclusion!
    let active = mac_a
        .call(
            "start",
            json!({
                "source": {"kind": "stream"},
                "screen_context": true,
                "cursor_context": {
                    "app_bundle_id": "com.example.zoverflow",
                    "app_name": "ZOverflow",
                    "window_title": "Secret"
                }
            }),
        )
        .await?;
    let active_gen = active["generation"].as_u64().unwrap();

    sync_icloud_and_wait(&mac_a).await?;

    // Overflow exclusion must have revoked the active session AND purged queued pending signals!
    let tiny_jpeg = STANDARD.encode([0xff_u8, 0xd8, 0xff, 0xdb, 1, 2, 3, 0xff, 0xd9]);
    let frame_resp = mac_a
        .call(
            "append_screen_frame",
            json!({"generation": active_gen, "jpeg_base64": tiny_jpeg}),
        )
        .await?;
    assert_eq!(
        frame_resp["accepted"], false,
        "Stage 2 overflow exclusion must revoke active session screen context even when config_revision did not change"
    );
    assert_eq!(
        mac_a.call("get_semantic_memory", json!({})).await?["pending_count"],
        0,
        "Stage 2 overflow exclusion must purge queued pending semantic-memory signals for the overflow app"
    );

    mac_a.call("cancel", json!({})).await?;
    mac_a.close().await?;
    mac_b.close().await?;
    Ok(())
}

#[tokio::test]
async fn icloud_sync_p1_6_pre_bootstrap_barrier_survives_disable_and_restart() -> Result<()> {
    let root = tempfile::tempdir()?;
    let shared_sync_dir = root.path().join("icloud-sync");
    let data_a = root.path().join("mac-a");
    let data_b = root.path().join("mac-b");

    // Mac A publishes an older memory for com.example.restartsecret.
    std::fs::create_dir_all(&data_a)?;
    std::fs::write(
        data_a.join("semantic-memory.json"),
        serde_json::to_vec_pretty(&seeded_app_semantic_memory_json(
            "com.example.restartsecret",
            "Restart Secret",
            "OLD_RESTART_SECRET_MEMORY",
        ))?,
    )?;
    let mac_a =
        Application::open(icloud_test_options(data_a.clone(), shared_sync_dir.clone())).await?;
    enable_icloud_sync_and_wait(&mac_a).await?;
    sleep(Duration::from_millis(10)).await;

    // Mac B pauses during its first-ever Stage 1 scan, excludes + unexcludes, disables sync, and restarts!
    let entered = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let release = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let entered_hook = entered.clone();
    let release_hook = release.clone();
    let armed = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let armed_hook = armed.clone();

    let mut opts_b = icloud_test_options(data_b.clone(), shared_sync_dir.clone());
    opts_b.set_icloud_stage1_hook_for_test(move || {
        if armed_hook.swap(false, std::sync::atomic::Ordering::AcqRel) {
            entered_hook.store(true, std::sync::atomic::Ordering::Release);
            while !release_hook.load(std::sync::atomic::Ordering::Acquire) {
                std::thread::sleep(Duration::from_millis(5));
            }
        }
    });
    let mac_b = Application::open(opts_b).await?;
    mac_b
        .call(
            "set_config",
            json!({"key": "icloud_sync.enabled", "value": true}),
        )
        .await?;
    timeout(Duration::from_secs(5), async {
        while !entered.load(std::sync::atomic::Ordering::Acquire) {
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await?;

    mac_b
        .call(
            "set_config",
            json!({
                "key": "dictionary_learning.excluded_bundle_ids",
                "value": ["com.example.restartsecret"]
            }),
        )
        .await?;
    mac_b
        .call(
            "set_config",
            json!({
                "key": "dictionary_learning.excluded_bundle_ids",
                "value": []
            }),
        )
        .await?;
    mac_b
        .call(
            "set_config",
            json!({"key": "icloud_sync.enabled", "value": false}),
        )
        .await?;
    release.store(true, std::sync::atomic::Ordering::Release);
    mac_b.close().await?;

    // Restart Mac B and re-enable sync -> persisted pre-bootstrap barrier MUST still block Mac A's old memory!
    let mac_b2 =
        Application::open(icloud_test_options(data_b.clone(), shared_sync_dir.clone())).await?;
    enable_icloud_sync_and_wait(&mac_b2).await?;

    let sm_b = mac_b2.call("get_semantic_memory", json!({})).await?;
    let sm_b_str = sm_b.to_string();
    assert!(
        !sm_b_str.contains("OLD_RESTART_SECRET_MEMORY"),
        "pre-bootstrap exclusion barrier must survive disable + restart, got: {sm_b_str}"
    );

    mac_a.close().await?;
    mac_b2.close().await?;
    Ok(())
}
