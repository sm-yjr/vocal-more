// SPDX-License-Identifier: GPL-3.0-only
#![allow(clippy::result_large_err)] // Tungstenite supplies the handshake error type.
use anyhow::{Context, Result};
use base64::{Engine, engine::general_purpose::STANDARD};
use bytes::Bytes;
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use std::time::Duration;
use tokio::{net::TcpListener, time::timeout};
use tokio_tungstenite::{
    accept_hdr_async,
    tungstenite::{
        Message,
        handshake::server::{Request, Response},
    },
};
use vocal_more_core::{
    AUDIO_QUEUE_BLOCKS, BLOCK_BYTES,
    audio::Source,
    protocol::RealtimeConfig,
    recording::RecordingStore,
    runtime::{ExternalAsr, Host, Phase, StartRequest, Status, wait_terminal},
};

// Session responsiveness and durable filesystem commits have separate budgets.
// Windows CI can spend seconds in sync_all, even for a tiny WAV. Keep each
// test's original session deadline and bound persistence like Host::shutdown.
const PERSISTENCE_TIMEOUT: Duration = Duration::from_secs(5);

async fn wait_committed(host: &Host, session_deadline: Duration) -> Result<Status> {
    let mut status = host.subscribe().context("session status")?;
    timeout(session_deadline, async {
        loop {
            let phase = status.borrow_and_update().phase.clone();
            if phase == Phase::Committing || phase.terminal() {
                return Ok::<_, anyhow::Error>(());
            }
            status.changed().await.context("session status closed")?;
        }
    })
    .await
    .with_context(|| format!("session did not enter commit: {:?}", host.status()))??;
    wait_terminal(host, PERSISTENCE_TIMEOUT)
        .await
        .with_context(|| format!("recording did not durably commit: {:?}", host.status()))
}

async fn wait_archived_pcm(host: &Host, expected_bytes: u64) -> Result<()> {
    let mut status = host.subscribe().context("session status")?;
    timeout(PERSISTENCE_TIMEOUT, async {
        loop {
            let current = status.borrow_and_update().clone();
            anyhow::ensure!(
                !current.phase.terminal(),
                "session ended before PCM archival: {current:?}"
            );
            if current.archived_pcm_bytes == expected_bytes {
                return Ok::<_, anyhow::Error>(());
            }
            status.changed().await.context("session status closed")?;
        }
    })
    .await
    .with_context(|| format!("PCM archival did not complete: {:?}", host.status()))?
}

fn asr(endpoint: String) -> RealtimeConfig {
    RealtimeConfig {
        endpoint,
        model: "qwen3.5-omni-plus-realtime".into(),
        instructions: "只输出听写文字".into(),
    }
}

fn write_wav(path: &std::path::Path, samples: &[i16], sample_rate: u32) -> Result<()> {
    let mut writer = hound::WavWriter::create(
        path,
        hound::WavSpec {
            channels: 1,
            sample_rate,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        },
    )?;
    for sample in samples {
        writer.write_sample(*sample)?;
    }
    writer.finalize()?;
    Ok(())
}

#[tokio::test]
async fn real_websocket_preserves_audio_tail_and_commits_only_final_text() -> Result<()> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let endpoint = format!("ws://{}/realtime", listener.local_addr()?);
    let (sealed, wait_for_seal) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await?;
        let mut socket = accept_hdr_async(stream, |request: &Request, response: Response| {
            assert!(!request.headers().contains_key("Authorization"));
            assert_eq!(
                request.uri().query(),
                Some("model=qwen3.5-omni-plus-realtime")
            );
            Ok(response)
        })
        .await?;
        let update: Value =
            serde_json::from_str(socket.next().await.context("missing update")??.to_text()?)?;
        assert_eq!(update["session"]["modalities"], json!(["text"]));
        assert_eq!(
            update["session"]["audio"]["input"]["format"]["sample_rate"],
            16000
        );
        socket
            .send(Message::Text(
                json!({"type":"session.updated"}).to_string().into(),
            ))
            .await?;
        let mut audio = Vec::new();
        let mut sizes = Vec::new();
        let mut committed = false;
        while let Some(message) = socket.next().await {
            let message = message?;
            if !message.is_text() {
                continue;
            }
            let event: Value = serde_json::from_str(message.to_text()?)?;
            match event["type"].as_str().context("event type")? {
                "input_audio_buffer.append" => {
                    assert!(!committed);
                    let chunk = STANDARD.decode(event["audio"].as_str().context("audio")?)?;
                    sizes.push(chunk.len());
                    audio.extend(chunk);
                }
                "input_audio_buffer.commit" => {
                    assert!(!committed);
                    committed = true;
                }
                "response.create" => {
                    assert!(committed);
                    wait_for_seal.await?;
                    for value in [
                        json!({"type":"response.text.delta","delta":"partial"}),
                        json!({"type":"response.text.done","text":"中文 final ✓"}),
                        json!({"type":"response.done","response":{"status":"completed"}}),
                    ] {
                        socket.send(Message::Text(value.to_string().into())).await?;
                    }
                    break;
                }
                other => anyhow::bail!("unexpected client event: {other}"),
            }
        }
        // The host must close a consumed session instead of retaining context.
        let close = timeout(Duration::from_secs(2), socket.next()).await?;
        assert!(matches!(close, Some(Ok(Message::Close(_)))));
        Ok::<_, anyhow::Error>((audio, sizes))
    });
    let temp = tempfile::tempdir()?;
    let samples: Vec<i16> = (0..5001).map(|n| (n * 31) as i16).collect();
    let input = temp.path().join("input.wav");
    write_wav(&input, &samples, 16000)?;
    let mut host = Host::new(
        RecordingStore::open(temp.path().join("recordings")).await?,
        None,
        Some("secret-must-not-reach-loopback".into()),
    );
    host.start(StartRequest {
        source: Source::Wav {
            path: input,
            paced: false,
        },
        asr: Some(asr(endpoint)),
    })
    .await?;
    let mut status = host.subscribe().context("session status")?;
    {
        let sealing = timeout(
            Duration::from_secs(5),
            status.wait_for(|s| s.sealed_pcm_bytes == 10002),
        )
        .await??;
        assert_eq!(sealing.phase, Phase::Finishing);
        assert!(sealing.transcript.is_empty());
    }
    sealed.send(()).unwrap();
    let state = wait_terminal(&host, Duration::from_secs(5)).await?;
    assert_eq!(state.phase, Phase::Completed, "{state:?}");
    assert_eq!(state.transcript, "中文 final ✓");
    assert_eq!(state.pcm_bytes, 10002);
    assert_eq!(state.observed_pcm_bytes, 10002);
    assert_eq!(state.archived_pcm_bytes, 10002);
    assert_eq!(state.sealed_pcm_bytes, 10002);
    let (audio, sizes) = server.await??;
    assert_eq!(sizes, [3200, 3200, 3200, 402]);
    assert_eq!(
        audio,
        samples
            .iter()
            .flat_map(|s| s.to_le_bytes())
            .collect::<Vec<_>>()
    );
    host.flush_commits().await?;
    let record = host.store().list().await?.remove(0);
    assert_eq!(record.transcript, state.transcript);
    assert_eq!(
        hound::WavReader::open(host.store().directory().join(record.filename))?
            .into_samples::<i16>()
            .collect::<Result<Vec<_>, _>>()?,
        samples
    );
    host.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn bounded_admission_cancel_retains_every_accepted_block_and_rejects_old_generation()
-> Result<()> {
    let temp = tempfile::tempdir()?;
    let mut host = Host::new(RecordingStore::open(temp.path()).await?, None, None);
    let first = host.start(StartRequest::default()).await?.generation;
    // This current-thread test admits without yielding, deterministically filling the queue.
    for _ in 0..AUDIO_QUEUE_BLOCKS {
        host.append(first, Bytes::from(vec![7; BLOCK_BYTES]))?;
    }
    assert!(host.append(first, Bytes::from_static(&[0, 0])).is_err());
    assert!(host.finish(first).is_err());
    host.cancel(first)?;
    let state = wait_terminal(&host, Duration::from_secs(3)).await?;
    assert_eq!(state.phase, Phase::Cancelled);
    assert_eq!(state.pcm_bytes, (AUDIO_QUEUE_BLOCKS * BLOCK_BYTES) as u64);
    assert_eq!(state.input_queue_high_watermark, AUDIO_QUEUE_BLOCKS);
    assert!(state.transcript.is_empty());
    let second = host.start(StartRequest::default()).await?.generation;
    assert!(host.append(first, Bytes::from_static(&[0, 0])).is_err());
    assert!(host.cancel(first).is_err());
    host.append(second, Bytes::from_static(&[2, 0]))?;
    host.finish(second)?;
    assert_eq!(
        wait_terminal(&host, Duration::from_secs(3)).await?.phase,
        Phase::Completed
    );
    host.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn cancel_interrupts_blocked_handshake_and_shutdown_finishes_files() -> Result<()> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let endpoint = format!("ws://{}/realtime", listener.local_addr()?);
    let temp = tempfile::tempdir()?;
    let store_dir = temp.path().join("store");
    let mut host = Host::new(RecordingStore::open(&store_dir).await?, None, None);
    let generation = host
        .start(StartRequest {
            source: Source::Stream,
            asr: Some(asr(endpoint)),
        })
        .await?
        .generation;
    let (_blocked_stream, _) = timeout(Duration::from_secs(2), listener.accept()).await??;
    host.append(generation, Bytes::from(vec![3; BLOCK_BYTES]))?;
    // Finish the first-file initialization before timing handshake cancellation.
    wait_archived_pcm(&host, BLOCK_BYTES as u64).await?;
    host.cancel(generation)?;
    let state = wait_committed(&host, Duration::from_secs(1)).await?;
    assert_eq!(state.phase, Phase::Cancelled);
    assert_eq!(state.pcm_bytes, BLOCK_BYTES as u64);
    let generation = host.start(StartRequest::default()).await?.generation;
    host.append(generation, Bytes::from_static(&[4, 0]))?;
    host.shutdown().await?;
    drop(host);
    let records = RecordingStore::open(&store_dir).await?.list().await?;
    assert_eq!(records.len(), 2);
    assert!(
        records
            .iter()
            .all(|r| r.status == "cancelled" && r.transcript.is_empty())
    );
    Ok(())
}

#[tokio::test]
async fn provider_error_keeps_recording_but_never_publishes_partial_text() -> Result<()> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let endpoint = format!("ws://{}/realtime", listener.local_addr()?);
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await?;
        let mut socket = tokio_tungstenite::accept_async(stream).await?;
        socket.next().await.context("session update")??;
        socket.send(Message::Text(json!({"type":"error","error":{"code":"quota_exceeded","message":"sensitive-provider-message"}}).to_string().into())).await?;
        Ok::<_, anyhow::Error>(())
    });
    let temp = tempfile::tempdir()?;
    let mut host = Host::new(RecordingStore::open(temp.path()).await?, None, None);
    let generation = host
        .start(StartRequest {
            source: Source::Stream,
            asr: Some(asr(endpoint)),
        })
        .await?
        .generation;
    host.append(generation, Bytes::from(vec![1; BLOCK_BYTES]))?;
    let state = wait_terminal(&host, Duration::from_secs(3)).await?;
    assert_eq!(state.phase, Phase::Failed);
    assert_eq!(
        state.error.as_deref(),
        Some("provider error: quota_exceeded")
    );
    assert!(state.transcript.is_empty());
    assert_eq!(state.pcm_bytes, BLOCK_BYTES as u64);
    server.await??;
    host.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn repeated_sessions_and_unsupported_wav_fail_without_poisoning_host() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let bad = temp.path().join("bad.wav");
    write_wav(&bad, &[1, 2], 48000)?;
    let mut host = Host::new(
        RecordingStore::open(temp.path().join("store")).await?,
        None,
        None,
    );
    host.start(StartRequest {
        source: Source::Wav {
            path: bad,
            paced: false,
        },
        asr: None,
    })
    .await?;
    assert_eq!(
        wait_committed(&host, Duration::from_secs(2)).await?.phase,
        Phase::Failed
    );
    for _ in 0..50 {
        let generation = host.start(StartRequest::default()).await?.generation;
        host.append(generation, Bytes::from_static(&[3, 0, 4, 0]))?;
        wait_archived_pcm(&host, 4).await?;
        host.finish(generation)?;
        let state = wait_committed(&host, Duration::from_secs(2)).await?;
        assert_eq!(state.phase, Phase::Completed);
        assert_eq!(state.pcm_bytes, 4);
    }
    host.flush_commits().await?;
    assert_eq!(host.store().list().await?.len(), 51);
    host.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn screen_frame_backpressure_keeps_archiving_until_the_user_finishes() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let mut host = Host::new(RecordingStore::open(temp.path()).await?, None, None);
    let asr = ExternalAsr {
        model: "stalled-fixture".into(),
        audio_limit_bytes: None,
        run: Box::new(|input, cancel, _reporter| {
            Box::pin(async move {
                // Hold the receiver open without consuming it, like an ASR
                // handshake or socket send that is still inside its deadline.
                cancel.cancelled().await;
                drop(input);
                anyhow::bail!("fixture cancelled")
            })
        }),
    };
    let generation = host.start_external(Source::Stream, asr).await?.generation;
    let mut status = host.subscribe().context("session status")?;
    for _ in 0..AUDIO_QUEUE_BLOCKS {
        host.append(generation, Bytes::from(vec![7; BLOCK_BYTES]))?;
    }
    timeout(Duration::from_secs(2), async {
        loop {
            if status.borrow_and_update().asr_queue_high_watermark == AUDIO_QUEUE_BLOCKS {
                break;
            }
            status.changed().await?;
        }
        Ok::<_, anyhow::Error>(())
    })
    .await??;

    // Both are queued in this current-thread turn. The visual branch has
    // priority, so an awaited image send would stop all subsequent PCM reads.
    host.append_image(generation, Bytes::from_static(&[0xff, 0xd8, 0xff, 1]))?;
    for _ in 0..4 {
        host.append(generation, Bytes::from(vec![9; BLOCK_BYTES]))?;
    }
    let expected_bytes = ((AUDIO_QUEUE_BLOCKS + 4) * BLOCK_BYTES) as u64;
    timeout(Duration::from_secs(2), async {
        loop {
            if status.borrow_and_update().observed_pcm_bytes == expected_bytes {
                break;
            }
            status.changed().await?;
        }
        Ok::<_, anyhow::Error>(())
    })
    .await??;
    assert_eq!(host.status().phase, Phase::Recording);
    assert!(host.status().error.is_some());

    host.finish(generation)?;
    let state = wait_committed(&host, Duration::from_secs(2)).await?;
    assert_eq!(state.phase, Phase::Failed);
    assert!(state.error.as_deref().unwrap().contains("ASR queue full"));
    assert_eq!(state.pcm_bytes, expected_bytes);
    host.flush_commits().await?;
    let record = host.store().list().await?.remove(0);
    let samples = hound::WavReader::open(host.store().directory().join(record.filename))?
        .into_samples::<i16>()
        .collect::<Result<Vec<_>, _>>()?;
    assert_eq!(samples.len() as u64 * 2, expected_bytes);
    assert!(
        samples[..AUDIO_QUEUE_BLOCKS * BLOCK_BYTES / 2]
            .iter()
            .all(|sample| *sample == i16::from_le_bytes([7, 7]))
    );
    assert!(
        samples[AUDIO_QUEUE_BLOCKS * BLOCK_BYTES / 2..]
            .iter()
            .all(|sample| *sample == i16::from_le_bytes([9, 9]))
    );
    host.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn closed_external_receiver_seals_exact_pcm_before_aborting_the_runner() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let mut host = Host::new(RecordingStore::open(temp.path()).await?, None, None);
    let (closed, wait_closed) = tokio::sync::oneshot::channel();
    let (runner_lifetime, mut runner_dropped) = tokio::sync::oneshot::channel::<()>();
    let asr = ExternalAsr {
        model: "closed-receiver-fixture".into(),
        audio_limit_bytes: None,
        run: Box::new(move |input, cancel, _| {
            Box::pin(async move {
                let _runner_lifetime = runner_lifetime;
                drop(input);
                let _ = closed.send(cancel);
                std::future::pending::<Result<String>>().await
            })
        }),
    };
    let started = host.start_external(Source::Stream, asr).await?;
    let cancel = timeout(Duration::from_secs(1), wait_closed).await??;
    let expected: Vec<_> = (0..2349i16)
        .flat_map(|sample| sample.wrapping_mul(197).to_le_bytes())
        .collect();
    for block in expected.chunks(BLOCK_BYTES) {
        host.append(started.generation, Bytes::copy_from_slice(block))?;
    }
    timeout(Duration::from_secs(1), cancel.cancelled()).await?;
    wait_archived_pcm(&host, expected.len() as u64).await?;
    let mut status = host.subscribe().context("session status")?;
    host.finish(started.generation)?;
    let sealed = timeout(
        PERSISTENCE_TIMEOUT,
        status.wait_for(|s| s.sealed_pcm_bytes == expected.len() as u64),
    )
    .await??
    .clone();
    assert_eq!(sealed.phase, Phase::Finishing);
    assert!(matches!(
        runner_dropped.try_recv(),
        Err(tokio::sync::oneshot::error::TryRecvError::Empty)
    ));
    let path = temp
        .path()
        .join(format!("{}.wav", started.recording_id.unwrap()));
    let actual = hound::WavReader::open(path)?
        .into_samples::<i16>()
        .map(|sample| sample.map(i16::to_le_bytes))
        .collect::<std::result::Result<Vec<_>, _>>()?
        .into_iter()
        .flatten()
        .collect::<Vec<_>>();
    let fnv1a = |bytes: &[u8]| {
        bytes.iter().fold(0xcbf29ce484222325u64, |hash, &byte| {
            (hash ^ u64::from(byte)).wrapping_mul(0x100000001b3)
        })
    };
    assert_eq!(fnv1a(&actual), fnv1a(&expected));
    assert_eq!(actual, expected);

    let done = wait_terminal(&host, Duration::from_secs(1)).await?;
    assert_eq!(done.phase, Phase::Failed);
    assert!(done.error.unwrap().contains("ASR channel closed"));
    assert_eq!(done.sealed_pcm_bytes, expected.len() as u64);
    assert!(
        timeout(Duration::from_secs(1), runner_dropped)
            .await?
            .is_err()
    );
    host.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn external_finish_with_a_full_queue_seals_before_the_provider_deadline() -> Result<()> {
    stalled_external_finish(false).await
}

#[tokio::test]
async fn external_pcm_backpressure_does_not_prevent_wav_replay_from_sealing() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let sample_count = AUDIO_QUEUE_BLOCKS * BLOCK_BYTES + 123;
    let samples = (0..sample_count)
        .map(|i| (i as i16).wrapping_mul(137))
        .collect::<Vec<_>>();
    let replay = temp.path().join("source.wav");
    write_wav(&replay, &samples, 16_000)?;
    let store = RecordingStore::open(temp.path().join("recordings")).await?;
    let mut host = Host::new(store.clone(), None, None);
    let (runner_lifetime, mut runner_dropped) = tokio::sync::oneshot::channel::<()>();
    let asr = ExternalAsr {
        model: "blocked-replay-fixture".into(),
        audio_limit_bytes: None,
        run: Box::new(move |input, _, _| {
            Box::pin(async move {
                let _keep_alive = (input, runner_lifetime);
                std::future::pending::<Result<String>>().await
            })
        }),
    };
    host.start_external(
        Source::Wav {
            path: replay,
            paced: false,
        },
        asr,
    )
    .await?;
    let mut status = host.subscribe().context("session status")?;
    let expected_bytes = (2 * sample_count) as u64;
    let sealed = timeout(
        PERSISTENCE_TIMEOUT,
        status.wait_for(|s| s.sealed_pcm_bytes == expected_bytes),
    )
    .await??
    .clone();
    assert_eq!(sealed.phase, Phase::Finishing);
    assert_eq!(sealed.asr_queue_high_watermark, AUDIO_QUEUE_BLOCKS);
    assert!(matches!(
        runner_dropped.try_recv(),
        Err(tokio::sync::oneshot::error::TryRecvError::Empty)
    ));
    let done = wait_terminal(&host, Duration::from_secs(2)).await?;
    assert_eq!(done.phase, Phase::Failed);
    assert!(done.error.unwrap().contains("ASR replay PCM send deadline"));
    let record = done.recording.context("sealed replay")?;
    let actual = hound::WavReader::open(store.directory().join(&record.filename))?
        .into_samples::<i16>()
        .collect::<std::result::Result<Vec<_>, _>>()?;
    assert_eq!(actual, samples);
    assert!(
        timeout(Duration::from_secs(1), runner_dropped)
            .await?
            .is_err()
    );
    host.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn external_runner_that_accepts_finish_but_hangs_is_aborted() -> Result<()> {
    stalled_external_finish(true).await
}

async fn stalled_external_finish(consume_finish: bool) -> Result<()> {
    use vocal_more_core::runtime::NetworkInput;
    let temp = tempfile::tempdir()?;
    let mut host = Host::new(RecordingStore::open(temp.path()).await?, None, None);
    let (runner_lifetime, mut runner_dropped) = tokio::sync::oneshot::channel::<()>();
    let (received_finish, wait_finish) = tokio::sync::oneshot::channel();
    let asr = ExternalAsr {
        model: "blocked-finish-fixture".into(),
        audio_limit_bytes: None,
        run: Box::new(move |mut input, _, _| {
            Box::pin(async move {
                if consume_finish {
                    while let Some(event) = input.recv().await {
                        if matches!(event, NetworkInput::Finish) {
                            let _ = received_finish.send(());
                            break;
                        }
                    }
                }
                let _keep_alive = (input, runner_lifetime);
                std::future::pending::<Result<String>>().await
            })
        }),
    };
    let generation = host.start_external(Source::Stream, asr).await?.generation;
    for _ in 0..AUDIO_QUEUE_BLOCKS {
        host.append(generation, Bytes::from(vec![3; BLOCK_BYTES]))?;
    }
    let expected = (AUDIO_QUEUE_BLOCKS * BLOCK_BYTES) as u64;
    wait_archived_pcm(&host, expected).await?;
    let mut status = host.subscribe().context("session status")?;
    host.finish(generation)?;
    let sealed = timeout(
        PERSISTENCE_TIMEOUT,
        status.wait_for(|s| s.sealed_pcm_bytes == expected),
    )
    .await??
    .clone();
    assert_eq!(sealed.phase, Phase::Finishing);
    assert!(matches!(
        runner_dropped.try_recv(),
        Err(tokio::sync::oneshot::error::TryRecvError::Empty)
    ));
    if consume_finish {
        timeout(Duration::from_millis(500), wait_finish).await??;
    }
    let done = wait_terminal(&host, Duration::from_secs(2)).await?;
    assert_eq!(done.phase, Phase::Failed);
    assert!(done.error.unwrap().contains("ASR finish deadline"));
    assert!(
        timeout(Duration::from_secs(1), runner_dropped)
            .await?
            .is_err()
    );
    host.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn provider_minimum_and_audio_limit_use_exact_observed_pcm() -> Result<()> {
    use vocal_more_core::runtime::NetworkInput;

    let temp = tempfile::tempdir()?;
    let mut host = Host::new(RecordingStore::open(temp.path()).await?, None, None);
    for bytes in [3198, 3200, 3202] {
        let (received, provider_audio) = tokio::sync::oneshot::channel();
        let asr = ExternalAsr {
            model: "duration-fixture".into(),
            audio_limit_bytes: Some(3200),
            run: Box::new(move |mut input, _, _| {
                Box::pin(async move {
                    let mut pcm = Vec::new();
                    while let Some(event) = input.recv().await {
                        match event {
                            NetworkInput::Pcm(block) => pcm.extend_from_slice(&block),
                            NetworkInput::Finish => {
                                let _ = received.send(pcm);
                                return Ok("exact duration".into());
                            }
                            _ => {}
                        }
                    }
                    anyhow::bail!("input closed")
                })
            }),
        };
        let generation = host.start_external(Source::Stream, asr).await?.generation;
        // Keep the final sample as its own block so the over-limit case
        // crosses the provider's exact boundary by only one PCM16 frame.
        let first_bytes = bytes.min(3200);
        for block in vec![7; first_bytes].chunks(BLOCK_BYTES) {
            host.append(generation, Bytes::copy_from_slice(block))?;
        }
        if bytes > 3200 {
            host.append(generation, Bytes::from_static(&[8, 0]))?;
        }
        host.finish(generation)?;
        let state = wait_committed(&host, Duration::from_secs(2)).await?;
        assert_eq!(state.observed_pcm_bytes, bytes as u64);
        assert_eq!(state.sealed_pcm_bytes, bytes as u64);
        match bytes {
            3198 => {
                assert_eq!(state.phase, Phase::Failed);
                assert!(state.error.unwrap().contains("at least 100 ms"));
                assert!(provider_audio.await.is_err());
            }
            3200 => {
                assert_eq!(state.phase, Phase::Completed);
                assert_eq!(provider_audio.await?, vec![7; bytes]);
            }
            3202 => {
                assert_eq!(state.phase, Phase::Failed);
                assert!(
                    state
                        .error
                        .unwrap()
                        .contains("cloud model audio context limit")
                );
                assert!(provider_audio.await.is_err());
            }
            _ => unreachable!(),
        }
    }
    host.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn max_size_screen_and_context_flood_only_overwrites_side_slots() -> Result<()> {
    use vocal_more_core::runtime::{MAX_SCREEN_JPEG_BYTES, NetworkInput};
    let temp = tempfile::tempdir()?;
    let mut host = Host::new(RecordingStore::open(temp.path()).await?, None, None);
    let (drain, start) = tokio::sync::oneshot::channel();
    let asr = ExternalAsr {
        model: "isolated-mailboxes".into(),
        audio_limit_bytes: None,
        run: Box::new(move |mut input, _, reporter| {
            Box::pin(async move {
                start.await?;
                let mut updates = reporter.updates();
                let image = updates.take_image().context("missing latest image")?;
                let jpeg =
                    base64::engine::general_purpose::STANDARD.decode(image.base64().as_bytes())?;
                assert_eq!(jpeg[MAX_SCREEN_JPEG_BYTES - 1], 255);
                assert_eq!(updates.take_context().unwrap()["sequence"], 255);
                assert!(updates.take_image().is_none());
                assert!(updates.take_context().is_none());
                let mut blocks = 0;
                loop {
                    match input.recv().await {
                        Some(NetworkInput::Pcm(pcm)) => {
                            assert_eq!(pcm.as_ref(), &[7; BLOCK_BYTES]);
                            blocks += 1;
                        }
                        Some(NetworkInput::Finish) => break,
                        _ => anyhow::bail!("PCM FIFO contained a non-audio update"),
                    }
                }
                assert_eq!(blocks, 140);
                Ok("all PCM received".into())
            })
        }),
    };
    let generation = host.start_external(Source::Stream, asr).await?.generation;
    let mut jpeg = vec![0; MAX_SCREEN_JPEG_BYTES];
    jpeg[..3].copy_from_slice(&[0xff, 0xd8, 0xff]);
    for sequence in 0_u8..=255 {
        jpeg[MAX_SCREEN_JPEG_BYTES - 1] = sequence;
        host.append_image(generation, Bytes::copy_from_slice(&jpeg))?;
        host.update_context(generation, serde_json::json!({"sequence":sequence}))?;
        if sequence < 140 {
            host.append(generation, Bytes::from_static(&[7; BLOCK_BYTES]))?;
        }
    }
    wait_archived_pcm(&host, (140 * BLOCK_BYTES) as u64).await?;
    assert_eq!(host.status().asr_queue_high_watermark, 140);
    host.finish(generation)?;
    drain.send(()).unwrap();
    let status = wait_terminal(&host, Duration::from_secs(3)).await?;
    assert_eq!(status.phase, Phase::Completed, "{:?}", status.error);
    assert_eq!(status.transcript, "all PCM received");
    assert_eq!(status.pcm_bytes, (140 * BLOCK_BYTES) as u64);
    host.shutdown().await?;
    Ok(())
}
