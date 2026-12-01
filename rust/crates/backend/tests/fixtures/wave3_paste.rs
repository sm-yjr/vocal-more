use anyhow::{Context, Result};
use base64::{Engine, engine::general_purpose::STANDARD};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use std::time::Duration;
use tokio::{net::TcpListener, sync::broadcast, time::timeout};
use tokio_tungstenite::{accept_async, tungstenite::Message};
use vocal_more_backend::{
    application::{Application, Options},
    provider::Endpoints,
};

async fn event(events: &mut broadcast::Receiver<Value>, method: &str) -> Result<Value> {
    timeout(Duration::from_secs(5), async {
        loop {
            let event = events.recv().await?;
            if event["method"] == method {
                return Ok(event["params"].clone());
            }
            assert_ne!(
                event["method"], "paste_requested",
                "unexpected paste: {event}"
            );
        }
    })
    .await?
}

pub async fn assert_prefix_delivered_once() -> Result<()> {
    let socket = TcpListener::bind("127.0.0.1:0").await?;
    let websocket = format!("ws://{}", socket.local_addr()?);
    let fixture = tokio::spawn(async move {
        let (stream, _) = socket.accept().await?;
        let mut ws = accept_async(stream).await?;
        let first = ws.next().await.context("missing session")??;
        let start: Value = serde_json::from_str(first.to_text()?)?;
        let task = &start["header"]["task_id"];
        let update = |event| json!({"header":{"event":event,"task_id":task}});
        let sentence = |id, text| {
            let mut value = update("result-generated");
            value["payload"] =
                json!({"output":{"sentence":{"sentence_end":true,"sentence_id":id,"text":text}}});
            value
        };
        ws.send(Message::Text(update("task-started").to_string().into()))
            .await?;
        let mut sent_prefix = false;
        while let Some(message) = ws.next().await {
            let message = message?;
            if message.is_binary() && !sent_prefix {
                sent_prefix = true;
                ws.send(Message::Text(
                    sentence(1, "Complete prefix.").to_string().into(),
                ))
                .await?;
            } else if message.is_text()
                && serde_json::from_str::<Value>(message.to_text()?)?["header"]["action"]
                    == "finish-task"
            {
                ws.send(Message::Text(
                    sentence(2, "Final suffix.").to_string().into(),
                ))
                .await?;
                ws.send(Message::Text(update("task-finished").to_string().into()))
                    .await?;
                break;
            }
        }
        anyhow::Ok(())
    });

    let dir = tempfile::tempdir()?;
    let mut options = Options::new(dir.path().into());
    options.endpoints = Endpoints::loopback("http://127.0.0.1:1", &websocket)?;
    options.allow_test_sources = true;
    options.environment_key = Some("fixture-key".into());
    let app = Application::open(options).await?;
    app.call("set_mode", json!({"mode":"realtime_long"}))
        .await?;
    for (key, value) in [
        ("auto_paste", true),
        ("streaming_paste", true),
        ("enable_polish", false),
    ] {
        app.call("set_config", json!({"key":key,"value":value}))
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
    for _ in 0..5 {
        app.call(
            "append",
            json!({"generation":started["generation"],"pcm_base64":STANDARD.encode([7; 1280])}),
        )
        .await?;
    }
    assert_eq!(
        event(&mut events, "partial_result").await?["text"],
        "Complete prefix."
    );
    assert_eq!(
        app.call("snapshot", json!({})).await?["pending_pastes"],
        json!([])
    );
    app.call("finish", json!({})).await?;
    let final_result = event(&mut events, "final_result").await?;
    let paste = event(&mut events, "paste_requested").await?;
    let snapshot = app.call("snapshot", json!({})).await?;
    assert_eq!(snapshot["pending_pastes"], json!([paste]));
    let text = paste["text"].as_str().context("paste text missing")?;
    assert_eq!(text.matches("Complete prefix.").count(), 1);
    assert_eq!(text.matches("Final suffix.").count(), 1);
    assert_eq!(text, final_result["text"]);
    assert_eq!(paste["streaming"], false);
    assert_eq!(paste["paste_seq"], 1);
    let claim = app
        .call("claim_paste", json!({"token":paste["token"]}))
        .await?;
    assert_ne!(claim["cancelled"], true);
    assert_eq!(
        app.call("claim_paste", json!({"token":paste["token"]}))
            .await?["cancelled"],
        true
    );
    assert_eq!(
        event(&mut events, "result_durable").await?,
        json!({
            "recording_id":started["recording_id"],"generation":started["generation"],"durable":true,"error":null
        })
    );
    app.close().await?;
    fixture.await??;
    Ok(())
}
