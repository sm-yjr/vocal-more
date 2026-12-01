// SPDX-License-Identifier: GPL-3.0-only
#![allow(clippy::result_large_err)] // Tungstenite supplies the handshake error type.
use anyhow::{Context, Result, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
    time::{sleep, timeout},
};
use tokio_tungstenite::{
    WebSocketStream, accept_hdr_async,
    tungstenite::{
        Message,
        handshake::server::{Request, Response},
    },
};
use vocal_more_backend::{
    catalog::CONTRACT,
    config::Config,
    provider::{Endpoints, Provider},
};
use vocal_more_core::{
    audio::Source,
    recording::RecordingStore,
    runtime::{Host, Phase, wait_terminal},
};

fn provider(config: Config, endpoint: &str) -> Provider {
    Provider::new(
        config,
        vec![],
        "",
        Endpoints::loopback("http://127.0.0.1:1", endpoint).unwrap(),
        Some("must-never-be-sent"),
    )
}

#[test]
fn session_parameters_match_installed_python_sdk_for_every_conversation_model() {
    let cases: Vec<Value> =
        serde_json::from_str(include_str!("fixtures/realtime-session.json")).unwrap();
    for case in cases {
        let provider = provider(Config::from_persisted(&case["config"]), "ws://127.0.0.1:1");
        assert_eq!(
            provider.session_update()["session"],
            case["session"],
            "{} polish={}",
            provider.model(),
            provider.config.get("enable_polish")
        );
    }
}

async fn send(socket: &mut WebSocketStream<TcpStream>, value: Value) -> Result<()> {
    socket.send(Message::Text(value.to_string().into())).await?;
    Ok(())
}
async fn next(socket: &mut WebSocketStream<TcpStream>) -> Result<Message> {
    loop {
        let message = socket
            .next()
            .await
            .ok_or_else(|| anyhow::anyhow!("fixture client closed"))??;
        if matches!(message, Message::Ping(_) | Message::Pong(_)) {
            socket.flush().await?;
            continue;
        }
        return Ok(message);
    }
}
async fn serve(
    listener: TcpListener,
    recognition: bool,
    wants_response: bool,
    broken: bool,
) -> Result<Vec<u8>> {
    let (stream, _) = listener.accept().await?;
    let auth = Arc::new(AtomicBool::new(false));
    let observed = auth.clone();
    let mut socket = accept_hdr_async(stream, move |request: &Request, response: Response| {
        observed.store(
            request.headers().contains_key("Authorization"),
            Ordering::Relaxed,
        );
        Ok(response)
    })
    .await?;
    ensure!(
        !auth.load(Ordering::Relaxed),
        "fixture received a credential"
    );
    let first: Value = serde_json::from_str(next(&mut socket).await?.to_text()?)?;
    let task = first["header"]["task_id"].clone();
    if recognition {
        ensure!(first["header"]["action"] == "run-task" && first["payload"]["task"] == "asr");
        ensure!(first["payload"]["parameters"]["sample_rate"] == 16000);
        send(
            &mut socket,
            json!({"header":{"event":"task-started","task_id":task},"payload":{}}),
        )
        .await?;
    } else {
        ensure!(first["type"] == "session.update");
        send(&mut socket, json!({"type":"session.updated"})).await?;
    }
    let mut pcm = Vec::new();
    loop {
        match next(&mut socket).await? {
            Message::Binary(block) => pcm.extend_from_slice(&block),
            Message::Text(raw) => {
                let event: Value = serde_json::from_str(&raw)?;
                if event["type"] == "input_audio_buffer.append" {
                    pcm.extend(STANDARD.decode(event["audio"].as_str().unwrap())?);
                } else if event["type"] == "input_audio_buffer.commit" {
                    send(&mut socket,json!({"type":"conversation.item.input_audio_transcription.completed","item_id":"input_1","transcript":"原始听写"})).await?;
                    if wants_response {
                        continue;
                    } else {
                        break;
                    }
                } else if event["type"] == "response.create" {
                    send(&mut socket, json!({"type":"response.created"})).await?;
                    send(
                        &mut socket,
                        json!({"type":"response.text.delta","delta":"完成"}),
                    )
                    .await?;
                    send(
                        &mut socket,
                        json!({"type":"response.text.done","text":"完成文本"}),
                    )
                    .await?;
                    send(&mut socket,json!({"type":"response.output_item.done","item":{"status":"completed","content":[{"type":"text","text":"完成文本"}]}})).await?;
                    send(&mut socket,json!({"type":"response.done","response":{"status":"completed","usage":{"input_tokens":10,"output_tokens":2}}})).await?;
                    break;
                } else if event["header"]["action"] == "finish-task" {
                    ensure!(event["header"]["task_id"] == task);
                    let final_event = json!({"header":{"event":"result-generated","task_id":task},"payload":{"output":{"sentence":{"sentence_id":1,"sentence_end":true,"text":"原始听写"}},"usage":{"duration":1}}});
                    send(&mut socket, final_event.clone()).await?;
                    send(&mut socket, final_event).await?; // duplicate delivery must not duplicate the final result
                    send(
                        &mut socket,
                        json!({"header":{"event":"task-finished","task_id":task},"payload":{}}),
                    )
                    .await?;
                    break;
                }
            }
            other => anyhow::bail!("unexpected client message: {other:?}"),
        }
        if broken && !pcm.is_empty() {
            let err = if recognition {
                json!({"header":{"event":"task-failed","task_id":task,"error_code":"fixture_disconnected","error_message":"must-not-echo-sensitive-provider-detail"},"payload":{}})
            } else {
                json!({"type":"error","error":{"code":"fixture_disconnected","message":"must-not-echo-sensitive-provider-detail"}})
            };
            send(&mut socket, err).await?;
            return Ok(pcm);
        }
    }
    Ok(pcm)
}

#[tokio::test]
async fn all_realtime_models_exchange_real_pcm_and_complete_under_existing_polish_modes()
-> Result<()> {
    timeout(Duration::from_secs(20), async {
        for model in CONTRACT["all_asr_models"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|m| m["transport"] == "realtime_ws")
        {
            for enable in [false, true] {
                let listener = TcpListener::bind("127.0.0.1:0").await?;
                let endpoint = format!("ws://{}", listener.local_addr()?);
                let mut config = Config::default();
                config.apply_update("asr.model", &model["id"])?;
                config.apply_update("enable_polish", &json!(enable))?;
                let provider = provider(config, &endpoint);
                let recognition = model["protocol"] == "audio_recognition";
                let response = provider.wants_response();
                let server = tokio::spawn(serve(listener, recognition, response, false));
                let dir = tempfile::tempdir()?;
                let mut host = Host::new(RecordingStore::open(dir.path()).await?, None, None);
                let generation = host
                    .start_external(Source::Stream, provider.external()?)
                    .await?
                    .generation;
                while !host.status().asr_ready {
                    sleep(Duration::from_millis(2)).await;
                }
                let pcm = (0..3840).map(|n| (n % 251) as u8).collect::<Vec<_>>();
                for block in pcm.chunks(1280) {
                    host.append(generation, block.to_vec().into())?;
                }
                host.finish(generation)?;
                let status = wait_terminal(&host, Duration::from_secs(3)).await?;
                assert_eq!(
                    status.phase,
                    Phase::Completed,
                    "{} polish={enable}: {:?}",
                    model["id"],
                    status.error
                );
                assert_eq!(
                    status.transcript,
                    if response && !recognition {
                        "完成文本"
                    } else {
                        "原始听写"
                    }
                );
                assert_eq!(status.raw_transcript, "原始听写");
                let received = server.await??;
                assert_eq!(&received[..pcm.len()], pcm);
                if recognition {
                    assert_eq!(received.len(), 4480);
                    assert!(received[pcm.len()..].iter().all(|b| *b == 0));
                } else {
                    assert_eq!(received.len(), pcm.len());
                }
                host.flush_commits().await?;
                let records = host.store().list().await?;
                assert_eq!(records[0].pcm_bytes, pcm.len() as u64);
                host.shutdown().await?;
            }
        }
        Ok::<_, anyhow::Error>(())
    })
    .await?
}

#[tokio::test]
async fn degraded_transport_retains_subsequent_audio_until_user_finishes() -> Result<()> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let endpoint = format!("ws://{}", listener.local_addr()?);
    let server = tokio::spawn(serve(listener, true, false, true));
    let dir = tempfile::tempdir()?;
    let mut host = Host::new(RecordingStore::open(dir.path()).await?, None, None);
    let generation = host
        .start_external(
            Source::Stream,
            provider(Config::default(), &endpoint).external()?,
        )
        .await?
        .generation;
    for _ in 0..3 {
        host.append(generation, vec![1; 1280].into())?;
    }
    server.await??;
    timeout(Duration::from_secs(2), async {
        while host.status().error.is_none() {
            sleep(Duration::from_millis(2)).await;
        }
    })
    .await?;
    assert_eq!(host.status().phase, Phase::Recording);
    for _ in 0..7 {
        host.append(generation, vec![2; 1280].into())?;
    }
    host.finish(generation)?;
    let status = wait_terminal(&host, Duration::from_secs(3)).await?;
    assert_eq!(status.phase, Phase::Failed);
    assert_eq!(status.pcm_bytes, 12800);
    assert!(!status.error.unwrap().contains("sensitive-provider-detail"));
    host.flush_commits().await?;
    assert_eq!(host.store().list().await?[0].pcm_bytes, 12800);
    host.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn qwen38_screen_context_sends_jpeg_after_audio_and_uses_semantic_response() -> Result<()> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let endpoint = format!("ws://{}", listener.local_addr()?);
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await?;
        let mut socket =
            accept_hdr_async(stream, |_: &Request, response: Response| Ok(response)).await?;
        let update: Value = serde_json::from_str(next(&mut socket).await?.to_text()?)?;
        ensure!(update["type"] == "session.update");
        ensure!(update["session"]["video"]["input"]["representation_compact"] == "normal");
        ensure!(
            update["session"]["instructions"]
                .as_str()
                .is_some_and(|text| text.contains("实时语音听写引擎"))
        );
        send(&mut socket, json!({"type":"session.updated"})).await?;
        let mut audio_seen = false;
        let mut observed_image = Vec::new();
        loop {
            let event: Value = serde_json::from_str(next(&mut socket).await?.to_text()?)?;
            match event["type"].as_str().unwrap_or("") {
                "input_audio_buffer.append" => audio_seen = true,
                "input_image_buffer.append" => {
                    ensure!(audio_seen, "image arrived before the first audio append");
                    observed_image = STANDARD.decode(event["image"].as_str().unwrap())?;
                }
                "input_audio_buffer.commit" => {
                    send(&mut socket, json!({"type":"conversation.item.input_audio_transcription.completed","item_id":"input_1","transcript":"旁路文本"})).await?;
                }
                "response.create" => {
                    send(&mut socket, json!({"type":"response.done","response":{"status":"completed","output":[{"content":[{"type":"text","text":"结合屏幕后的语义听写"}]}],"usage":{"input_tokens":20,"output_tokens":8}}})).await?;
                    break;
                }
                _ => {}
            }
        }
        Ok::<_, anyhow::Error>(observed_image)
    });

    let mut config = Config::default();
    config.apply_update("asr.model", &json!("qwen3.8-omni-flash-realtime"))?;
    config.apply_update("enable_polish", &json!(false))?;
    let mut provider = provider(config, &endpoint);
    provider.enable_screen_context()?;
    let dir = tempfile::tempdir()?;
    let mut host = Host::new(RecordingStore::open(dir.path()).await?, None, None);
    let generation = host
        .start_external(Source::Stream, provider.external()?)
        .await?
        .generation;
    let jpeg = vec![0xff, 0xd8, 0xff, 0xdb, 1, 2, 3, 0xff, 0xd9];
    // Queueing the screen first exercises the provider's audio-before-image guard.
    host.append_image(
        generation,
        vocal_more_core::runtime::ScreenImage::from_base64(&STANDARD.encode(&jpeg))?,
    )?;
    for _ in 0..3 {
        host.append(generation, vec![1; 1280].into())?;
    }
    host.finish(generation)?;
    let status = wait_terminal(&host, Duration::from_secs(3)).await?;
    assert_eq!(status.phase, Phase::Completed, "{:?}", status.error);
    assert_eq!(status.transcript, "结合屏幕后的语义听写");
    assert_eq!(status.raw_transcript, "旁路文本");
    assert_eq!(server.await??, jpeg);
    host.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn qwen38_rolls_over_before_the_context_limit_and_merges_results() -> Result<()> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let endpoint = format!("ws://{}", listener.local_addr()?);
    let (segment_ready, first_segment_ready) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(async move {
        let mut segment_ready = Some(segment_ready);
        // The first admission fails after the provider has read session.update.
        // Retrying must reuse the segment's buffered PCM and context.
        let (stream, _) = listener.accept().await?;
        let mut rejected = tokio_tungstenite::accept_async(stream).await?;
        let update: Value = serde_json::from_str(next(&mut rejected).await?.to_text()?)?;
        ensure!(update["type"] == "session.update");
        send(
            &mut rejected,
            json!({"type":"error","error":{"code":"FixtureAdmissionFailure"}}),
        )
        .await?;
        drop(rejected);
        let mut received = Vec::new();
        for index in 1..=2 {
            let (stream, _) = listener.accept().await?;
            let mut socket =
                accept_hdr_async(stream, |_: &Request, response: Response| Ok(response)).await?;
            let update: Value = serde_json::from_str(next(&mut socket).await?.to_text()?)?;
            ensure!(update["type"] == "session.update");
            if index == 2 {
                ensure!(
                    update["session"]["instructions"]
                        .as_str()
                        .is_some_and(|value| value.contains("RolloverContextMarker")),
                    "new session lost the cursor context"
                );
            }
            send(&mut socket, json!({"type":"session.updated"})).await?;
            if let Some(ready) = segment_ready.take() {
                ready.send(()).unwrap();
            }
            let mut pcm = Vec::new();
            loop {
                let event: Value = serde_json::from_str(next(&mut socket).await?.to_text()?)?;
                match event["type"].as_str().unwrap_or("") {
                    "input_audio_buffer.append" => {
                        pcm.extend(STANDARD.decode(event["audio"].as_str().unwrap())?);
                    }
                    "input_audio_buffer.commit" => {
                        let transcript = ["请检查接口", "检查接口后保存"][index - 1];
                        send(&mut socket, json!({"type":"conversation.item.input_audio_transcription.completed","item_id":format!("input_{index}"),"transcript":transcript})).await?;
                    }
                    "response.create" => {
                        let caption = ["请测试接口", "测试接口后的行为"][index - 1];
                        send(&mut socket, json!({"type":"response.output_item.done","item":{"status":"completed","content":[{"type":"text","text":caption}]}})).await?;
                        send(&mut socket, json!({"type":"response.done","response":{"status":"completed","output":[{"content":[{"type":"text","text":caption}]}],"usage":{"input_tokens":10 * index,"output_tokens":index}}})).await?;
                        break;
                    }
                    _ => {}
                }
            }
            received.push(pcm);
        }
        Ok::<_, anyhow::Error>(received)
    });

    let mut config = Config::default();
    config.apply_update("asr.model", &json!("qwen3.8-omni-flash-realtime"))?;
    config.apply_update("enable_polish", &json!(false))?;
    let endpoints =
        Endpoints::loopback("http://127.0.0.1:1", &endpoint)?.with_fixture_rollover_bytes(6_400)?;
    let provider = Provider::new(config, vec![], "", endpoints, Some("fixture-key"));
    let dir = tempfile::tempdir()?;
    let mut host = Host::new(RecordingStore::open(dir.path()).await?, None, None);
    let generation = host
        .start_external(Source::Stream, provider.external()?)
        .await?
        .generation;
    host.update_context(generation, json!({"before_cursor":"RolloverContextMarker"}))?;
    host.append(generation, vec![1; 1280].into())?;
    timeout(Duration::from_secs(3), first_segment_ready).await??;
    for value in 2..=8 {
        loop {
            match host.append(generation, vec![value; 1280].into()) {
                Ok(()) => break,
                Err(error) if error.to_string().contains("input queue full") => {
                    sleep(Duration::from_millis(1)).await;
                }
                Err(error) => return Err(error),
            }
        }
    }
    host.finish(generation)?;
    let status = wait_terminal(&host, Duration::from_secs(3)).await?;
    assert_eq!(status.phase, Phase::Completed, "{:?}", status.error);
    assert_eq!(status.transcript, "请测试接口\n测试接口后的行为");
    assert_eq!(status.raw_transcript, "请检查接口\n检查接口后保存");
    assert_eq!(status.usage["input_tokens"], 30);
    assert_eq!(status.usage["output_tokens"], 3);
    let received = server.await??;
    assert_eq!(received[0].len(), 6_400);
    assert_eq!(received[1].len(), 3_840);
    host.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn failed_second_rollover_recovers_only_uncommitted_pcm_and_preserves_repeats() -> Result<()>
{
    rollover_after_segment_one(Some("503")).await
}

#[tokio::test]
async fn permanent_rollover_error_does_not_retry_or_retranscribe_committed_audio() -> Result<()> {
    rollover_after_segment_one(Some("InvalidApiKey")).await
}

#[tokio::test]
async fn external_runner_sends_latest_screen_on_short_segment_finish() -> Result<()> {
    rollover_after_segment_one(None).await
}

async fn rollover_after_segment_one(error_code: Option<&'static str>) -> Result<()> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let endpoint = format!("ws://{}", listener.local_addr()?);
    let http = TcpListener::bind("127.0.0.1:0").await?;
    let http_endpoint = format!("http://{}", http.local_addr()?);
    let jpeg = vec![0xff, 0xd8, 0xff, 0xe0, 0x01];
    let (second_started, second_ready) = tokio::sync::oneshot::channel();
    let expected_jpeg = jpeg.clone();
    let server = tokio::spawn(async move {
        let mut sockets = Vec::new();
        for index in 0..2 {
            let (stream, _) = listener.accept().await?;
            let mut socket = tokio_tungstenite::accept_async(stream).await?;
            let event: Value = serde_json::from_str(next(&mut socket).await?.to_text()?)?;
            ensure!(event["type"] == "session.update");
            send(&mut socket, json!({"type":"session.updated"})).await?;
            sockets.push(socket);
            if index == 1 {
                second_started.send(()).unwrap();
                break;
            }
        }
        let mut first = sockets.remove(0);
        let mut second = sockets.remove(0);
        let first = async {
            while let Ok(message) = next(&mut first).await {
                let event: Value = serde_json::from_str(message.to_text()?)?;
                if event["type"] == "response.create" {
                    send(
                        &mut first,
                        json!({"type":"response.done","response":{"status":"completed",
                        "output":[{"id":"s1","content":[{"text":"  哈哈 好的好的 no no"}]}]}}),
                    )
                    .await?;
                    return Ok::<_, anyhow::Error>(());
                }
            }
            anyhow::bail!("segment one never committed")
        };
        let second = async {
            let mut pcm_seen = false;
            let mut image_seen = false;
            loop {
                let event: Value = serde_json::from_str(next(&mut second).await?.to_text()?)?;
                match event["type"].as_str().unwrap_or("") {
                    "input_audio_buffer.append" => {
                        assert_eq!(
                            STANDARD.decode(event["audio"].as_str().unwrap())?,
                            vec![0x77; 1280]
                        );
                        pcm_seen = true;
                    }
                    "input_image_buffer.append" => {
                        assert!(pcm_seen);
                        assert_eq!(
                            STANDARD.decode(event["image"].as_str().unwrap())?,
                            expected_jpeg
                        );
                        image_seen = true;
                    }
                    "input_audio_buffer.commit" => {
                        if let Some(code) = error_code {
                            send(&mut second, json!({"type":"error","error":{"code":code}}))
                                .await?;
                            return Ok::<_, anyhow::Error>(());
                        }
                        assert!(
                            pcm_seen && image_seen,
                            "short Finish omitted pending screen frame"
                        );
                    }
                    "response.create" => {
                        send(&mut second, json!({"type":"response.done","response":{"status":"completed","text":"哈哈"}})).await?;
                        return Ok::<_, anyhow::Error>(());
                    }
                    _ => {}
                }
            }
        };
        tokio::try_join!(first, second)?;
        Ok::<_, anyhow::Error>(())
    });

    let fallback = (error_code == Some("503")).then(|| tokio::spawn(async move {
        let (stream, _) = http.accept().await?;
        let mut stream = BufReader::new(stream);
        let mut content_length = None;
        loop {
            let mut line = String::new();
            ensure!(stream.read_line(&mut line).await? > 0, "truncated HTTP header");
            if line == "\r\n" {
                break;
            }
            if let Some(length) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                content_length = Some(length.trim().parse::<usize>()?);
            }
        }
        let mut body = vec![0; content_length.context("missing HTTP length")?];
        stream.read_exact(&mut body).await?;
        let payload: Value = serde_json::from_slice(&body)?;
        let wav = payload["messages"].as_array().and_then(|messages| messages.last())
            .and_then(|message| message["content"][0]["input_audio"]["data"].as_str())
            .or_else(|| payload["input"]["messages"].as_array().and_then(|messages| messages.last())
                .and_then(|message| message["content"][0]["input_audio"]["data"].as_str()
                    .or_else(|| message["content"][0]["audio"].as_str())))
            .context("missing fallback audio")?;
        let pcm = STANDARD.decode(wav.split_once(',').context("invalid data URL")?.1)?;
        assert_eq!(&pcm[44..], &[0x77; 1280], "fallback touched committed segment audio");
        let (mime, body) = if payload["stream"] == true {
            ("text/event-stream", format!("data: {}\n\ndata: [DONE]\n\n",
                json!({"choices":[{"delta":{"content":"no no 哈哈"}}]})))
        } else {
            ("application/json", json!({"output":{"choices":[{"message":{"content":[{"text":"no no 哈哈"}]}}]}}).to_string())
        };
        stream.get_mut().write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: {mime}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes()).await?;
        Ok::<_, anyhow::Error>(())
    }));

    let mut config = Config::default();
    config.apply_update("asr.model", &json!("qwen3.8-omni-flash-realtime"))?;
    config.apply_update("enable_polish", &json!(false))?;
    let mut provider = Provider::new(
        config,
        vec![],
        "",
        Endpoints::loopback(&http_endpoint, &endpoint)?.with_fixture_rollover_bytes(3840)?,
        None,
    );
    provider.enable_screen_context()?;
    let dir = tempfile::tempdir()?;
    let mut host = Host::new(RecordingStore::open(dir.path()).await?, None, None);
    let generation = host
        .start_external(Source::Stream, provider.external()?)
        .await?
        .generation;
    for _ in 0..3 {
        host.append(generation, vec![0x11; 1280].into())?;
    }
    host.append(generation, vec![0x77; 1280].into())?;
    timeout(Duration::from_secs(2), second_ready).await??;
    if error_code.is_none() {
        host.append_image(generation, bytes::Bytes::from(jpeg))?;
    }
    host.finish(generation)?;
    let result = wait_terminal(&host, Duration::from_secs(3)).await?;
    match error_code {
        None => {
            assert_eq!(result.phase, Phase::Completed, "{:?}", result.error);
            assert_eq!(result.transcript, "  哈哈 好的好的 no no\n哈哈");
        }
        Some("503") => {
            assert_eq!(result.phase, Phase::Completed, "{:?}", result.error);
            assert_eq!(result.transcript, "  哈哈 好的好的 no no\nno no 哈哈");
        }
        Some(_) => {
            assert_eq!(result.phase, Phase::Failed);
            assert!(
                result
                    .error
                    .as_deref()
                    .unwrap()
                    .starts_with("Segmented ASR failed")
            );
        }
    }
    server.await??;
    if let Some(fallback) = fallback {
        timeout(Duration::from_secs(2), fallback).await???;
    }
    host.shutdown().await?;
    Ok(())
}

#[test]
fn omni_realtime_contract_uses_the_supported_asr_submodel_and_preserves_legacy_fast() {
    for collection in ["all_asr_models", "asr_models"] {
        for id in [
            "qwen3.8-omni-flash-realtime",
            "qwen3.5-omni-plus-realtime",
            "qwen3.5-omni-flash-realtime",
        ] {
            let model = CONTRACT[collection]
                .as_array()
                .unwrap()
                .iter()
                .find(|model| model["id"] == id)
                .unwrap_or_else(|| panic!("{id} missing from {collection}"));
            assert_eq!(
                model["input_audio_transcription_model"],
                "qwen3-asr-flash-realtime"
            );
            assert!(model["handles_inline_polish"].as_bool().unwrap());
        }
    }

    let legacy_fast = CONTRACT["all_asr_models"]
        .as_array()
        .unwrap()
        .iter()
        .find(|model| model["id"] == "qwen3-asr-flash-realtime-2026-02-10")
        .unwrap();
    assert_eq!(legacy_fast["display_name"], "Legacy Fast");
    assert!(
        legacy_fast["supports_transcription_params"]
            .as_bool()
            .unwrap()
    );
    assert!(legacy_fast["input_audio_transcription_model"].is_null());
}

#[test]
fn qwen_audio_3_1_message_builds_super_hotwords_vad_tuning_and_dual_track_routing() -> Result<()> {
    let mut config = Config::default();
    assert_eq!(
        config.get("asr.model").as_str(),
        Some("qwen-audio-3.1-asr-flash-message")
    );
    config.apply_update("audio.gain_mode", &json!("manual"))?;
    config.apply_update("audio.gain", &json!(8.0))?;
    config.apply_update("audio.highpass_freq", &json!(220))?;

    let mut provider = Provider::new(
        config.clone(),
        vec![vocal_more_backend::dictionary::Entry {
            term: "阿里云百炼".into(),
            aliases: vec!["阿里云白练".into()],
        }],
        "开发工具",
        Endpoints::loopback("http://127.0.0.1:1", "ws://127.0.0.1:1")?,
        None,
    );
    provider.set_cursor_context(Some(vocal_more_backend::context::CursorContext {
        app_name: "Cursor".into(),
        app_bundle_id: "com.todesktop.cursor".into(),
        window_title: "provider.rs — vocal-more".into(),
        before_cursor: "检查 `ButterworthHighpass4` 滤波效果".into(),
        after_cursor: String::new(),
        selected_text: "SpeechAnalyzer".into(),
    }));
    provider.set_recent_turns(vec!["上一句提到 Qwen3.8 Omni".into()]);

    // Default minimal dictation runs single-pass with native disfluency removal.
    assert!(!provider.needs_second_stage_polish());
    let start = provider.recognition_start("task-1");
    let params = &start["payload"]["parameters"];
    assert_eq!(params["disfluency_removal_enabled"], true);
    assert_eq!(params["intermediate_result_enabled"], true);
    assert_eq!(params["vad_model"], "near_meeting_16k");
    assert_eq!(params["speech_noise_threshold"], -0.25);
    assert_eq!(params["vocabulary"]["阿里云百炼"], 50);
    assert_eq!(params["vocabulary"]["SpeechAnalyzer"], 50);
    assert_eq!(params["vocabulary"]["ButterworthHighpass4"], 50);
    let turns = start["payload"]["input"]["context"].as_array().unwrap();
    assert_eq!(turns.len(), 3);

    // Enabling advanced polish (e.g. prompt mode or translation) cascades to LLM
    // and turns off native disfluency removal to keep raw ASR input faithful.
    std::sync::Arc::make_mut(&mut provider.config)
        .apply_update("llm.polish_mode", &json!("prompt"))?;
    assert!(provider.needs_second_stage_polish());
    let prompt_start = provider.recognition_start("task-2");
    assert_eq!(
        prompt_start["payload"]["parameters"]["disfluency_removal_enabled"],
        false
    );

    // continue-task payload carries refreshed multi-turn context.
    let cont = provider.recognition_continue_context("task-2").unwrap();
    assert_eq!(cont["header"]["action"], "continue-task");
    assert_eq!(
        cont["payload"]["input"]["context"]
            .as_array()
            .unwrap()
            .len(),
        3
    );
    Ok(())
}

#[tokio::test]
async fn qwen_audio_3_1_message_streams_continue_task_context_and_parses_token_usage() -> Result<()>
{
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let endpoint = format!("ws://{}", listener.local_addr()?);
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await?;
        let mut socket =
            accept_hdr_async(stream, |_: &Request, response: Response| Ok(response)).await?;
        let first: Value = serde_json::from_str(next(&mut socket).await?.to_text()?)?;
        let task = first["header"]["task_id"].clone();
        ensure!(first["payload"]["model"] == "qwen-audio-3.1-asr-flash-message");
        send(
            &mut socket,
            json!({"header":{"event":"task-started","task_id":task},"payload":{}}),
        )
        .await?;
        let mut saw_continue = false;
        loop {
            match next(&mut socket).await? {
                Message::Binary(_) => {}
                Message::Text(raw) => {
                    let event: Value = serde_json::from_str(&raw)?;
                    if event["header"]["action"] == "continue-task" {
                        saw_continue = !event["payload"]["input"]["context"]
                            .as_array()
                            .unwrap_or(&vec![])
                            .is_empty();
                    } else if event["header"]["action"] == "finish-task" {
                        send(
                            &mut socket,
                            json!({
                                "header": {"event": "result-generated", "task_id": task},
                                "payload": {
                                    "output": {
                                        "sentence": {
                                            "sentence_id": 1,
                                            "sentence_end": true,
                                            "text": "请检查 SpeechAnalyzer。"
                                        }
                                    },
                                    "usage": {"duration": 2, "input_tokens": 84, "output_tokens": 6, "total_tokens": 90}
                                }
                            }),
                        )
                        .await?;
                        send(
                            &mut socket,
                            json!({
                                "header": {"event": "task-finished", "task_id": task},
                                "payload": {
                                    "output": {},
                                    "usage": {"duration": 2, "input_tokens": 84, "output_tokens": 6, "total_tokens": 90}
                                }
                            }),
                        )
                        .await?;
                        break;
                    }
                }
                other => anyhow::bail!("unexpected message: {other:?}"),
            }
        }
        Ok::<_, anyhow::Error>(saw_continue)
    });

    let config = Config::default();
    let provider = provider(config, &endpoint);
    let dir = tempfile::tempdir()?;
    let mut host = Host::new(RecordingStore::open(dir.path()).await?, None, None);
    let generation = host
        .start_external(Source::Stream, provider.external()?)
        .await?
        .generation;
    while !host.status().asr_ready {
        sleep(Duration::from_millis(2)).await;
    }
    host.update_context(
        generation,
        json!({
            "app_name": "Xcode",
            "app_bundle_id": "com.apple.dt.Xcode",
            "window_title": "Audio.swift",
            "before_cursor": "let analyzer = SpeechAnalyzer()",
            "after_cursor": "",
            "selected_text": "SpeechAnalyzer"
        }),
    )?;
    for _ in 0..3 {
        host.append(generation, vec![1u8; 1280].into())?;
    }
    host.finish(generation)?;
    let status = wait_terminal(&host, Duration::from_secs(3)).await?;
    assert_eq!(status.phase, Phase::Completed, "{:?}", status.error);
    assert_eq!(status.transcript, "请检查 SpeechAnalyzer。");
    assert_eq!(status.usage["input_tokens"], 84);
    assert_eq!(status.usage["output_tokens"], 6);
    assert!(server.await??, "server must observe continue-task context");
    host.shutdown().await?;
    Ok(())
}
