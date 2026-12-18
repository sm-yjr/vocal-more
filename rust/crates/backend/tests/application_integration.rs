#![allow(clippy::result_large_err)] // Tungstenite supplies the handshake error type.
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
                        else if matches!(payload["model"].as_str(), Some("qwen3.5-plus" | "qwen3.8-flash" | "qwen3.8-max" | "qwen4-max")) {"润色后的Rust文本".into()}else{"文件里的rust文本".into()};
                    let usage = if is_semantic_memory {
                        json!({"input_tokens":1200,"output_tokens":200})
                    } else {
                        json!({"input_tokens":40,"output_tokens":8})
                    };
                    let body=if compatible {json!({"choices":[{"message":{"content":text},"finish_reason":"stop"}],"usage":usage})}
                        else {json!({"output":{"choices":[{"message":{"content":[{"text":text}]},"finish_reason":"stop"}]},"usage":usage})}.to_string();
                    let response=format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",body.len());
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
            requests[1]["input"]["messages"][1]["content"][0]["text"].is_string(),
            "unpolished fallback needs the secondary polish stage"
        );
        assert_eq!(requests[2]["model"], "qwen3.5-omni-plus");
    }
    app.call("shutdown", json!({})).await?;
    Ok(())
}

#[tokio::test]
async fn successful_inline_fallback_skips_secondary_polish() -> Result<()> {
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
    assert!(result["billing"]["polish"].is_null());
    assert_eq!(fixture.requests.lock().unwrap().len(), 1);
    assert_eq!(
        fixture.requests.lock().unwrap()[0]["model"],
        "qwen3.5-omni-plus"
    );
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
    assert_eq!(
        models.as_array().unwrap().len(),
        CONTRACT["asr_models"].as_array().unwrap().len()
            + CONTRACT["llm_models"].as_array().unwrap().len()
    );
    assert!(
        models
            .as_array()
            .unwrap()
            .iter()
            .all(|model| model["status"] == "ok")
    );
    assert_eq!(
        models
            .as_array()
            .unwrap()
            .iter()
            .filter(|model| model["family"] == "asr")
            .count(),
        CONTRACT["asr_models"].as_array().unwrap().len()
    );
    assert_eq!(
        models
            .as_array()
            .unwrap()
            .iter()
            .filter(|model| model["family"] == "llm")
            .count(),
        CONTRACT["llm_models"].as_array().unwrap().len()
    );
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
        assert!(polish["input"]["messages"][1]["content"][0]["text"].is_string());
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
    assert_eq!(result["text"], "润色后的 Rust 文本");
    assert!(result["billing"].is_object());
    let paste = saw_paste.context("partial route-change transcript should still auto-paste")?;
    assert_eq!(paste["text"], "润色后的 Rust 文本");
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
            "fixture_session_emits_ordered_content_free_trace",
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

    // Turn 1: default qwen-audio-3.1-asr-flash-message with default minimal polish runs single-pass (no HTTP LLM call).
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
    assert_eq!(first["text"], "原始的 rust 文本");
    assert!(
        fixture.requests.lock().unwrap().is_empty(),
        "default minimal mode on qwen-audio-3.1-asr-flash-message must skip second-stage HTTP LLM"
    );
    let session_1 = fixture.sessions.lock().unwrap()[0].clone();
    assert_eq!(
        session_1["payload"]["model"],
        "qwen-audio-3.1-asr-flash-message"
    );
    assert_eq!(
        session_1["payload"]["parameters"]["disfluency_removal_enabled"],
        true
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

    // Turn 2: switch to balanced polish; hybrid_asr cascades to qwen3.8-flash and carries turn 1 in recent history.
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
    assert_eq!(second["text"], "润色后的 Rust 文本");
    let requests = fixture.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0]["model"], "qwen3.8-flash");
    let session_2 = fixture.sessions.lock().unwrap()[1].clone();
    let turns = session_2["payload"]["input"]["context"].as_array().unwrap();
    assert!(
        turns.iter().any(|t| {
            t["content"][0]["text"]
                .as_str()
                .is_some_and(|s| s.contains("原始的 rust 文本"))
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
        ws_turn_3.contains("原始的 rust 文本"),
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
    let requests = fixture.requests.lock().unwrap().clone();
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
async fn default_omni_supports_screen_context_and_non_screen_model_is_not_hijacked() -> Result<()> {
    let fixture = Fixture::new().await?;
    let temp = tempfile::tempdir()?;
    let app = fixture.app(temp.path()).await?;
    let mut events = app.subscribe();

    let cfg = app.call("get_config", json!({})).await?;
    assert_eq!(cfg["asr"]["model"], "qwen3.8-omni-flash-realtime");
    assert_eq!(cfg["screen_context_enabled"], true);

    let jpeg = STANDARD.encode([0xff, 0xd8, 0xff, 0xdb, 1, 2, 3, 0xff, 0xd9]);

    // 1. Default Omni starts cleanly without screen_context.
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
        fixture.sessions.lock().unwrap()[0]["session"]
            .get("video")
            .is_none()
    );

    // 2. Default Omni starts cleanly with screen_context and accepts screen frames.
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
        fixture.sessions.lock().unwrap()[1]["session"]["video"]["input"]["representation_compact"],
        "normal"
    );

    // 3. Switching to qwen-audio-3.1-asr-flash-message respects the user's chosen model
    // even when screen_context=true is passed (never hijacked back to Omni).
    app.call(
        "set_asr_model",
        json!({"model": "qwen-audio-3.1-asr-flash-message"}),
    )
    .await?;
    let started_asr = app
        .call(
            "start",
            json!({"source": {"kind": "stream"}, "screen_context": true}),
        )
        .await?;
    assert!(
        app.call(
            "append_screen_frame",
            json!({"generation": started_asr["generation"], "jpeg_base64": jpeg}),
        )
        .await
        .is_err()
    );
    finish_stream(&app, &started_asr["generation"]).await?;
    let _ = event(&mut events, "final_result").await?;
    idle(&app).await?;

    let session_asr = fixture.sessions.lock().unwrap()[2].clone();
    assert_eq!(session_asr["header"]["action"], "run-task");
    assert_eq!(
        session_asr["payload"]["model"],
        "qwen-audio-3.1-asr-flash-message"
    );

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

    // Default config has semantic_memory.enabled == true, dictionary_learning.enabled == false:
    // paste_requested must have observe_correction == false (zero pre-paste AX overhead).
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
    assert_eq!(paste["observe_correction"], false);
    idle(&app).await?;

    // Enabling dictionary_learning turns observe_correction on.
    app.call(
        "set_config",
        json!({"key": "dictionary_learning.enabled", "value": true}),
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
    assert_eq!(paste2["observe_correction"], true);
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
                    "before_cursor": "ghp_SecretTokenValue1234567890 生成的 rust ",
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
        !diag.to_string().contains("生成的 rust"),
        "diagnostics must never expose raw cursor text: {diag}"
    );

    finish_stream(&app, &started["generation"]).await?;
    let final_res = event(&mut events, "final_result").await?;
    let paste = event(&mut events, "paste_requested").await?;
    assert_eq!(final_res["text"], "生成的 rust 文本");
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
