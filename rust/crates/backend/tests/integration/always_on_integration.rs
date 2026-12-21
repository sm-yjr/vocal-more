// SPDX-License-Identifier: GPL-3.0-only
//! End-to-end integration tests for Always-On continuous recording mode using
//! strictly synthetic PCM audio and loopback mock ASR servers (zero real mic / cloud calls).

use anyhow::{Context, Result, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use bytes::Bytes;
use futures_util::{SinkExt, StreamExt, future::BoxFuture};
use serde_json::{Value, json};
use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
    sync::mpsc,
    time::{Instant, sleep, timeout},
};
use tokio_tungstenite::{WebSocketStream, accept_async, tungstenite::Message};
use tokio_util::sync::CancellationToken;
use vocal_more_backend::{
    always_on::{CaptureFactory, CaptureStream, ChannelCaptureStream},
    application::{Application, Options},
    provider::Endpoints,
};
use vocal_more_core::audio::{CaptureEvent, Source};

fn synthetic_speech_block(freq_hz: f64, block_index: usize) -> Bytes {
    let mut out = Vec::with_capacity(vocal_more_core::BLOCK_BYTES);
    let base_sample = block_index * vocal_more_core::BLOCK_FRAMES;
    for i in 0..vocal_more_core::BLOCK_FRAMES {
        let t = (base_sample + i) as f64 / vocal_more_core::SAMPLE_RATE as f64;
        let sample = (0.25 * (2.0 * std::f64::consts::PI * freq_hz * t).sin() * 32767.0) as i16;
        out.extend_from_slice(&sample.to_le_bytes());
    }
    Bytes::from(out)
}

struct SyntheticFactory {
    opens: Arc<AtomicUsize>,
    fail_on_open: Option<usize>,
    drop_after_blocks_on_first_open: Option<usize>,
    block_interval_ms: u64,
}

impl CaptureFactory for SyntheticFactory {
    fn open(&self, _source: Source) -> BoxFuture<'static, Result<Box<dyn CaptureStream>>> {
        let open_idx = self.opens.fetch_add(1, Ordering::SeqCst);
        let fail_on = self.fail_on_open;
        let drop_after = self.drop_after_blocks_on_first_open;
        let interval = self.block_interval_ms;
        Box::pin(async move {
            if fail_on == Some(open_idx) {
                anyhow::bail!("simulated audio device disconnected");
            }
            let (tx, rx) = mpsc::channel(128);
            let stop = CancellationToken::new();
            let stop_task = stop.clone();
            tokio::spawn(async move {
                let _ = tx.send(CaptureEvent::Ready).await;
                let mut idx = 0usize;
                while !stop_task.is_cancelled() {
                    if open_idx == 0 && drop_after.is_some_and(|limit| idx >= limit) {
                        let _ = tx.send(CaptureEvent::Discontinuity).await;
                        let _ = tx.send(CaptureEvent::End).await;
                        break;
                    }
                    let bytes = synthetic_speech_block(440.0 + (open_idx as f64 * 110.0), idx);
                    if tx
                        .send(CaptureEvent::Pcm {
                            bytes,
                            rms: 0.18,
                            produced_at: Instant::now(),
                        })
                        .await
                        .is_err()
                    {
                        break;
                    }
                    idx += 1;
                    tokio::select! {
                        biased;
                        _ = stop_task.cancelled() => break,
                        _ = sleep(Duration::from_millis(interval)) => {}
                    }
                }
            });
            Ok(ChannelCaptureStream::boxed(rx, stop))
        })
    }
}

async fn send_ws(socket: &mut WebSocketStream<TcpStream>, value: Value) -> Result<()> {
    socket.send(Message::Text(value.to_string().into())).await?;
    Ok(())
}

async fn next_ws(socket: &mut WebSocketStream<TcpStream>) -> Result<Message> {
    loop {
        let message = socket
            .next()
            .await
            .context("fixture ws closed")??;
        if matches!(message, Message::Ping(_) | Message::Pong(_)) {
            socket.flush().await?;
            continue;
        }
        return Ok(message);
    }
}

async fn serve_realtime_ws(listener: TcpListener, transcript: String) -> Result<usize> {
    let (stream, _) = listener.accept().await?;
    let mut socket = accept_async(stream).await?;
    let first: Value = serde_json::from_str(next_ws(&mut socket).await?.to_text()?)?;
    let recognition = first["header"]["action"] == "run-task";
    let task_id = first["header"]["task_id"].clone();
    if recognition {
        send_ws(
            &mut socket,
            json!({"header": {"event": "task-started", "task_id": task_id}}),
        )
        .await?;
    } else {
        ensure!(first["type"] == "session.update");
        send_ws(&mut socket, json!({"type": "session.updated"})).await?;
    }
    let mut pcm_bytes = 0usize;
    loop {
        match next_ws(&mut socket).await? {
            Message::Binary(bin) if recognition => {
                pcm_bytes += bin.len();
            }
            Message::Text(raw) => {
                let event: Value = serde_json::from_str(&raw)?;
                if recognition {
                    if event["header"]["action"] == "finish-task" {
                        send_ws(
                            &mut socket,
                            json!({
                                "header": {"event": "result-generated", "task_id": task_id},
                                "payload": {
                                    "output": {"sentence": {"text": transcript, "sentence_end": true, "sentence_id": 1}},
                                    "usage": {"input_tokens": 12, "output_tokens": 4}
                                }
                            }),
                        )
                        .await?;
                        send_ws(
                            &mut socket,
                            json!({
                                "header": {"event": "task-finished", "task_id": task_id},
                                "payload": {"usage": {"input_tokens": 12, "output_tokens": 4}}
                            }),
                        )
                        .await?;
                        break;
                    }
                    continue;
                }
                match event["type"].as_str() {
                    Some("input_audio_buffer.append") => {
                        let decoded = STANDARD.decode(event["audio"].as_str().unwrap_or(""))?;
                        pcm_bytes += decoded.len();
                    }
                    Some("input_audio_buffer.commit") => {
                        send_ws(
                            &mut socket,
                            json!({
                                "type": "conversation.item.input_audio_transcription.completed",
                                "item_id": "item_1",
                                "transcript": transcript,
                            }),
                        )
                        .await?;
                    }
                    Some("response.create") => {
                        send_ws(&mut socket, json!({"type": "response.created"})).await?;
                        send_ws(
                            &mut socket,
                            json!({"type": "response.text.delta", "delta": transcript}),
                        )
                        .await?;
                        send_ws(
                            &mut socket,
                            json!({"type": "response.text.done", "text": transcript}),
                        )
                        .await?;
                        send_ws(
                            &mut socket,
                            json!({
                                "type": "response.output_item.done",
                                "item": {
                                    "status": "completed",
                                    "content": [{"type": "text", "text": transcript}]
                                }
                            }),
                        )
                        .await?;
                        send_ws(
                            &mut socket,
                            json!({
                                "type": "response.done",
                                "response": {
                                    "status": "completed",
                                    "usage": {"input_tokens": 12, "output_tokens": 4}
                                }
                            }),
                        )
                        .await?;
                        break;
                    }
                    _ => {}
                }
            }
            Message::Close(_) => break,
            _ => {}
        }
    }
    Ok(pcm_bytes)
}

async fn serve_http_transcribe(listener: TcpListener, transcript: String) -> Result<usize> {
    let mut audio_body_len = 0usize;
    // Serve Stage 1 file transcription and optional Stage 2 compatible-chat polish.
    for _ in 0..2 {
        let Ok(accepted) = timeout(Duration::from_millis(800), listener.accept()).await else {
            break;
        };
        let (stream, _) = accepted?;
        let mut reader = BufReader::new(stream);
        let mut request_line = String::new();
        reader.read_line(&mut request_line).await?;
        let mut content_length = 0usize;
        loop {
            let mut line = String::new();
            let n = reader.read_line(&mut line).await?;
            ensure!(n > 0, "unexpected EOF reading HTTP headers");
            if line == "\r\n" {
                break;
            }
            let lower = line.to_ascii_lowercase();
            if let Some(rest) = lower.strip_prefix("content-length:") {
                content_length = rest.trim().parse()?;
            }
        }
        let mut body = vec![0u8; content_length];
        reader.read_exact(&mut body).await?;
        let parsed: Value = serde_json::from_slice(&body)?;
        let compatible = request_line.contains("/compatible-mode/");
        let body_str = parsed.to_string();
        let has_audio =
            body_str.contains("data:;base64,") || body_str.contains("data:audio/wav;base64,");
        if has_audio {
            audio_body_len = body.len();
        }
        let (content_type, response_body) = if compatible {
            if parsed["stream"] == true {
                (
                    "text/event-stream",
                    format!(
                        "data: {}\r\n\r\ndata: [DONE]\r\n\r\n",
                        json!({
                            "choices": [{
                                "finish_reason": "stop",
                                "delta": {"content": transcript}
                            }],
                            "usage": {
                                "prompt_tokens": 20,
                                "completion_tokens": 6,
                                "total_tokens": 26
                            }
                        })
                    ),
                )
            } else {
                (
                    "application/json",
                    json!({
                        "choices": [{
                            "finish_reason": "stop",
                            "message": {"content": transcript}
                        }],
                        "usage": {
                            "prompt_tokens": 20,
                            "completion_tokens": 6,
                            "total_tokens": 26
                        }
                    })
                    .to_string(),
                )
            }
        } else {
            ensure!(
                has_audio,
                "expected sliced WAV audio payload in HTTP transcription request"
            );
            (
                "application/json",
                json!({
                    "output": {
                        "choices": [{
                            "finish_reason": "stop",
                            "message": {"content": [{"text": transcript}]}
                        }]
                    },
                    "usage": {"input_tokens": 20, "output_tokens": 6}
                })
                .to_string(),
            )
        };
        let http_response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            response_body.len(),
            response_body
        );
        let mut stream = reader.into_inner();
        stream.write_all(http_response.as_bytes()).await?;
        stream.flush().await?;
        if audio_body_len > 0 && compatible {
            break;
        }
    }
    Ok(audio_body_len)
}

async fn wait_event(
    events: &mut tokio::sync::broadcast::Receiver<Value>,
    method: &str,
) -> Result<Value> {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        ensure!(!remaining.is_zero(), "timed out waiting for event {method}");
        let event = timeout(remaining, events.recv()).await??;
        if event["method"] == method {
            return Ok(event["params"].clone());
        }
    }
}

async fn wait_always_on_state(app: &Application, expected: &str) -> Result<Value> {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let st = app.call("always_on_status", json!({})).await?;
        if st["state"] == expected {
            return Ok(st);
        }
        ensure!(
            Instant::now() < deadline,
            "timed out waiting for always_on state {expected}, last status: {st}"
        );
        sleep(Duration::from_millis(25)).await;
    }
}

#[tokio::test]
async fn manual_mode_remains_unaffected_when_always_on_is_disabled() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let ws_listener = TcpListener::bind("127.0.0.1:0").await?;
    let ws_addr = ws_listener.local_addr()?;
    let ws_task = tokio::spawn(serve_realtime_ws(ws_listener, "手动模式正常".into()));

    let mut options = Options::new(dir.path().to_path_buf());
    options.allow_test_sources = true;
    options.endpoints = Endpoints::loopback("http://127.0.0.1:1", &format!("ws://{ws_addr}"))?;
    let app = Application::open(options).await?;
    app.call("set_config", json!({"key": "enable_polish", "value": false}))
        .await?;
    let mut events = app.subscribe();

    // Default: Always-On is disabled and creates zero timeline files on disk.
    let status = app.call("always_on_status", json!({})).await?;
    assert_eq!(status["enabled"], false);
    assert_eq!(status["state"], "disabled");
    assert!(!dir.path().join("always_on").exists());

    // Write a short synthetic WAV and run standard manual dictation.
    let wav_path = dir.path().join("manual.wav");
    let spec = hound::WavSpec {
        channels: 1,
        sample_rate: 16_000,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };
    let mut writer = hound::WavWriter::create(&wav_path, spec)?;
    for i in 0..3200 {
        let sample = ((i as f64 * 0.1).sin() * 6000.0) as i16;
        writer.write_sample(sample)?;
    }
    writer.finalize()?;

    app.call(
        "start",
        json!({"source": {"kind": "wav", "path": wav_path, "paced": false}}),
    )
    .await?;
    let final_result = wait_event(&mut events, "final_result").await?;
    assert_eq!(final_result["text"], "手动模式正常");
    assert!(ws_task.await?? >= 3200 * 2);

    // Still zero always_on directory created in manual mode!
    assert!(!dir.path().join("always_on").exists());
    app.close().await?;
    Ok(())
}

#[tokio::test]
async fn always_on_mark_window_dictation_live_tees_audio_and_keeps_recording() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let ws_listener = TcpListener::bind("127.0.0.1:0").await?;
    let ws_addr = ws_listener.local_addr()?;
    let ws_task = tokio::spawn(serve_realtime_ws(ws_listener, "常开标记转写成功".into()));

    let opens = Arc::new(AtomicUsize::new(0));
    let factory = Arc::new(SyntheticFactory {
        opens: Arc::clone(&opens),
        fail_on_open: None,
        drop_after_blocks_on_first_open: None,
        block_interval_ms: 10,
    });

    let mut options = Options::new(dir.path().to_path_buf());
    options.allow_test_sources = true;
    options.endpoints = Endpoints::loopback("http://127.0.0.1:1", &format!("ws://{ws_addr}"))?;
    options.set_always_on_capture_factory_for_test(factory, Some(vec![10]));
    let app = Application::open(options).await?;
    app.call("set_config", json!({"key": "enable_polish", "value": false}))
        .await?;
    let mut events = app.subscribe();

    // Disable tail padding so stop completes promptly in test.
    app.call("set_config", json!({"key": "audio.tail_padding_ms", "value": 0}))
        .await?;
    app.call("set_config", json!({"key": "always_on.enabled", "value": true}))
        .await?;
    wait_always_on_state(&app, "listening").await?;
    assert_eq!(opens.load(Ordering::SeqCst), 1);

    // Let rolling pre-roll ring accumulate some synthetic frames.
    sleep(Duration::from_millis(80)).await;

    // Trigger Mark Start via standard hotkey_pressed (just like manual mode!).
    let started = app
        .call("hotkey_pressed", json!({"edge_ms": 1000, "gesture_id": 1}))
        .await?;
    assert_eq!(started["ok"], true);
    let during = app.call("always_on_status", json!({})).await?;
    assert_eq!(during["state"], "marking");
    assert_eq!(during["mark_active"], true);

    // Speak (synthetic blocks flow through live tap into Host + WS) then Mark End!
    sleep(Duration::from_millis(120)).await;
    app.call("finish", json!({})).await?;

    let final_result = wait_event(&mut events, "final_result").await?;
    assert_eq!(final_result["text"], "常开标记转写成功");
    let streamed_bytes = ws_task.await??;
    assert!(
        streamed_bytes >= 3_200,
        "expected preroll + live PCM streamed to WS, got {streamed_bytes} bytes"
    );

    // Underlying Always-On capture NEVER closed or reopened!
    wait_always_on_state(&app, "listening").await?;
    assert_eq!(
        opens.load(Ordering::SeqCst),
        1,
        "always-on capture must stay continuously open across mark dictation"
    );

    // Verify a dictation_mark span was recorded on the timeline.
    let spans = app.call("always_on_list_spans", json!({})).await?;
    let span_list = spans["spans"].as_array().unwrap();
    assert_eq!(span_list.len(), 1);
    assert_eq!(span_list[0]["kind"], "dictation_mark");
    assert_eq!(span_list[0]["transcript"], "常开标记转写成功");
    assert!(span_list[0]["end_unix_ms"].as_u64() >= span_list[0]["start_unix_ms"].as_u64());

    // Cancel during a second mark must leave Always-On listening cleanly!
    app.call("hotkey_pressed", json!({"edge_ms": 2000, "gesture_id": 2}))
        .await?;
    assert_eq!(app.call("always_on_status", json!({})).await?["state"], "marking");
    app.call("cancel", json!({})).await?;
    wait_always_on_state(&app, "listening").await?;
    assert_eq!(opens.load(Ordering::SeqCst), 1);

    app.close().await?;
    Ok(())
}

#[tokio::test]
async fn always_on_range_slicing_recovery_lifecycle_and_storage_clear() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let http_listener = TcpListener::bind("127.0.0.1:0").await?;
    let http_addr = http_listener.local_addr()?;
    let http_task = tokio::spawn(serve_http_transcribe(http_listener, "截取时间段转写结果".into()));

    let opens = Arc::new(AtomicUsize::new(0));
    let factory = Arc::new(SyntheticFactory {
        opens: Arc::clone(&opens),
        // Drop after 6 blocks on open #0, fail open #1, succeed on open #2!
        fail_on_open: Some(1),
        drop_after_blocks_on_first_open: Some(6),
        block_interval_ms: 8,
    });

    let mut options = Options::new(dir.path().to_path_buf());
    options.allow_test_sources = true;
    options.endpoints = Endpoints::loopback(&format!("http://{http_addr}"), "ws://127.0.0.1:1")?;
    options.set_always_on_capture_factory_for_test(factory, Some(vec![15, 15, 30]));
    let app = Application::open(options).await?;

    // Start Always-On; it will hit simulated device disconnect, fail once, and recover cleanly.
    app.call("always_on_start", json!({})).await?;

    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if opens.load(Ordering::SeqCst) >= 3
            && app.call("always_on_status", json!({})).await?["state"] == "listening"
        {
            break;
        }
        ensure!(Instant::now() < deadline, "device recovery did not complete");
        sleep(Duration::from_millis(20)).await;
    }

    // Let the recovered stream accumulate ~150ms+ of audio.
    sleep(Duration::from_millis(120)).await;

    // Verify lifecycle events recorded both interruption and recovery.
    let events_res = app.call("always_on_list_events", json!({"limit": 50})).await?;
    let event_kinds: Vec<&str> = events_res["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|e| e["kind"].as_str())
        .collect();
    assert!(
        event_kinds.contains(&"device_interrupted"),
        "expected device_interrupted event, got {event_kinds:?}"
    );
    assert!(
        event_kinds.contains(&"device_recovered"),
        "expected device_recovered event, got {event_kinds:?}"
    );

    // Query segments and run retroactive range transcription across recorded audio!
    let segs = app.call("always_on_list_segments", json!({})).await?;
    let seg_list = segs["segments"].as_array().unwrap();
    assert!(seg_list.len() >= 2, "expected pre-disconnect + recovered segments");
    let min_start = seg_list
        .iter()
        .filter_map(|s| s["start_unix_ms"].as_u64())
        .min()
        .unwrap();
    let max_end = seg_list
        .iter()
        .filter_map(|s| s["end_unix_ms"].as_u64())
        .max()
        .unwrap();
    assert!(max_end > min_start);

    let sliced = app
        .call(
            "always_on_transcribe_range",
            json!({"start_unix_ms": min_start, "end_unix_ms": max_end}),
        )
        .await?;
    assert_eq!(sliced["ok"], true);
    assert_eq!(sliced["text"], "截取时间段转写结果");
    assert!(sliced["covered_ms"].as_u64().unwrap() >= 100);
    assert!(http_task.await?? > 0);

    // Verify sleep/lock suspend -> wake auto-resume.
    app.call("audio_lifecycle", json!({"suspended": true})).await?;
    assert_eq!(app.call("always_on_status", json!({})).await?["state"], "suspended");
    app.call("audio_lifecycle", json!({"suspended": false})).await?;
    wait_always_on_state(&app, "listening").await?;

    // Verify explicit user pause stays paused across sleep/wake, then resumes cleanly.
    let paused = app.call("always_on_pause", json!({})).await?;
    assert_eq!(paused["state"], "paused");
    app.call("audio_lifecycle", json!({"suspended": true})).await?;
    app.call("audio_lifecycle", json!({"suspended": false})).await?;
    assert_eq!(app.call("always_on_status", json!({})).await?["state"], "paused");
    let resumed = app.call("always_on_resume", json!({})).await?;
    assert_eq!(resumed["state"], "listening");

    // Verify clear storage purges all segments and spans cleanly.
    let cleared = app.call("always_on_clear_storage", json!({})).await?;
    assert_eq!(cleared["storage"]["span_count"], 0);

    // Verify explicit stop disables Always-On cleanly.
    let stopped = app.call("always_on_stop", json!({})).await?;
    assert_eq!(stopped["enabled"], false);
    assert_eq!(stopped["state"], "disabled");

    app.close().await?;
    Ok(())
}
