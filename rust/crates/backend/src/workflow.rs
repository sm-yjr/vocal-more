// SPDX-License-Identifier: GPL-3.0-only
use crate::{
    billing, guard,
    http::{Completion, TextCallback},
    provider::{Provider, append_segment_text},
    smart_context, text,
};
use anyhow::{Result, ensure};
use serde::Serialize;
use serde_json::Value;
use std::{path::Path, sync::Arc};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use vocal_more_core::{
    recording::RecordingRecovery,
    runtime::{ARCHIVE_RECOVERY_FAILURE, FINISH_OPERATION_BUDGET, Phase, Status},
};

pub type StageCallback = Arc<dyn Fn(&str) + Send + Sync>;
#[derive(Clone, Debug, Serialize)]
pub struct Outcome {
    pub raw_text: String,
    pub final_text: String,
    pub paste_text: Option<String>,
    pub boundary_adjusted: bool,
    pub audio_discontinuity: bool,
    pub billing: Value,
    pub warnings: Vec<String>,
}
pub fn prefix_tail<'a>(full: &'a str, streamed: &str) -> Option<&'a str> {
    let prefix: Vec<_> = streamed.chars().filter(|c| !c.is_whitespace()).collect();
    if prefix.is_empty() {
        return Some(full);
    }
    let mut consumed = 0;
    for (index, ch) in full.char_indices() {
        if consumed >= prefix.len() {
            return Some(&full[index..]);
        }
        if ch.is_whitespace() {
            continue;
        }
        if ch != prefix[consumed] {
            return None;
        }
        consumed += 1;
    }
    (consumed >= prefix.len()).then_some("")
}
pub fn completion_billing(completion: &Completion, seconds: f64) -> Vec<Value> {
    if completion.parts.is_empty() {
        vec![billing::asr(&completion.model, seconds, &completion.usage)]
    } else {
        completion
            .parts
            .iter()
            .map(|p| {
                billing::asr(
                    p["model"].as_str().unwrap_or(&completion.model),
                    p["audio_seconds"].as_f64().unwrap_or(0.0),
                    &p["usage"],
                )
            })
            .collect()
    }
}
/// This predicate must cover every network branch in `finish`. Eligible calls
/// only format the already committed realtime transcript locally.
pub fn finishes_locally(provider: &Provider, status: &Status, streamed: &str) -> bool {
    let seconds = status.pcm_bytes as f64 / 32000.0;
    let needs_polish =
        provider.needs_second_stage_polish() || provider.needs_inline_refinement(seconds);
    provider.model_info()["transport"] == "realtime_ws"
        && status.phase == Phase::Completed
        && status.pcm_bytes >= 3200
        && !status.transcript.trim().is_empty()
        && !(needs_polish && (streamed.is_empty() || status.audio_discontinuity))
}

pub async fn finish(
    provider: Provider,
    status: Status,
    path: &Path,
    streamed: &str,
    cancel: &CancellationToken,
    stage: StageCallback,
    partial: Option<TextCallback>,
) -> Result<Outcome> {
    finish_until(
        provider,
        status,
        path,
        streamed,
        cancel,
        Instant::now() + FINISH_OPERATION_BUDGET,
        (stage, partial),
    )
    .await
}

pub(crate) async fn finish_until(
    provider: Provider,
    status: Status,
    path: &Path,
    streamed: &str,
    cancel: &CancellationToken,
    deadline: Instant,
    (stage, partial): (StageCallback, Option<TextCallback>),
) -> Result<Outcome> {
    let _timing = vocal_more_core::diagnostics::Timing::new("workflow");
    ensure!(!cancel.is_cancelled(), "recording cancelled");
    ensure!(
        status.pcm_bytes >= 3200 || (status.audio_discontinuity && status.pcm_bytes > 0),
        "Recording is too short"
    );
    let seconds = status.pcm_bytes as f64 / 32000.0;
    stage("transcribing");
    let mut warnings = vec![];
    let realtime = provider.model_info()["transport"] == "realtime_ws";
    let bypass_raw = status.raw_transcript.trim().to_owned();
    let realtime_completed =
        realtime && status.phase == Phase::Completed && !status.transcript.trim().is_empty();
    let prepared = provider.resolve_prepared_context();
    let (cursor_before, cursor_after, cursor_selected) = prepared
        .snapshot
        .as_ref()
        .map(|s| {
            (
                s.cursor.before_cursor.as_str(),
                s.cursor.after_cursor.as_str(),
                s.cursor.selected_text.as_str(),
            )
        })
        .unwrap_or(("", "", ""));
    let completion = if realtime_completed {
        let mut primary = status.transcript;
        let mut inline_polished = provider.model_info()["handles_inline_polish"] == true
            && provider.config.get("enable_polish") == true;
        if !bypass_raw.is_empty()
            && primary.trim() != bypass_raw
            && let Some(reason) =
                guard::detect_answer_drift(&primary, &bypass_raw, &provider.config).or_else(|| {
                    guard::detect_context_echo(
                        &primary,
                        &bypass_raw,
                        cursor_before,
                        cursor_after,
                        cursor_selected,
                    )
                })
        {
            warnings.push(reason.warning().into());
            primary = bypass_raw.clone();
            inline_polished = false;
        } else if let Some(cleaned) = guard::strip_leaked_context_framing(&primary) {
            primary = cleaned;
        }
        Completion {
            text: primary,
            model: provider.model().into(),
            usage: status.usage,
            inline_polished,
            ..Default::default()
        }
    } else {
        if let Some(error) = status
            .error
            .as_deref()
            .filter(|error| error.starts_with(ARCHIVE_RECOVERY_FAILURE))
        {
            anyhow::bail!("{error}");
        }
        let model = provider.fallback_model();
        let started = std::time::Instant::now();
        let completion = provider
            .transcribe_file_until(path, &model, cancel, partial.clone(), None, deadline)
            .await?;
        vocal_more_core::diagnostics::record(
            vocal_more_core::diagnostics::Stage::ProviderFinal,
            started.elapsed(),
        );
        completion
    };
    ensure!(!cancel.is_cancelled(), "recording cancelled");
    let raw = completion.text.trim().to_owned();
    ensure!(!raw.is_empty(), "Empty transcription");
    ensure!(
        !guard::is_short_audio_hallucination(&raw, seconds),
        "No clear speech detected"
    );
    let normalized = provider.compiled_dict.normalize(&raw);
    let mut polished_text = None;
    let mut bills = completion_billing(&completion, seconds);
    // Dual-track routing: single-pass models (inline Omni on default short
    // minimal dictation, native ASR, or hybrid_asr in default minimal dictation)
    // skip the second LLM hop. Cascade models, hybrid_asr with advanced
    // settings, and inline_generation models with advanced settings or long
    // utterances refine the transcript through a text polish LLM.
    let fallback_needs_polish =
        realtime && !realtime_completed && provider.config.get("enable_polish") == true;
    let run_second_stage = !completion.inline_polished
        && (provider.needs_second_stage_polish() || fallback_needs_polish);
    let run_inline_refine =
        completion.inline_polished && provider.needs_inline_refinement(seconds);
    if (run_second_stage || run_inline_refine)
        && (streamed.is_empty() || status.audio_discontinuity)
    {
        let polished = if Instant::now() < deadline {
            stage("polishing");
            if run_inline_refine {
                provider
                    .refine_inline_until(&normalized, cancel, partial, deadline)
                    .await
            } else {
                provider
                    .polish_normalized_until(&normalized, cancel, partial, deadline)
                    .await
            }
        } else {
            Err(anyhow::anyhow!("dictation deadline exceeded"))
        };
        match polished {
            Ok(polished) => {
                if let Some(reason) =
                    guard::detect_answer_drift(&polished.text, &raw, &provider.config).or_else(
                        || {
                            guard::detect_context_echo(
                                &polished.text,
                                &raw,
                                cursor_before,
                                cursor_after,
                                cursor_selected,
                            )
                        },
                    )
                {
                    warnings.push(reason.warning().into());
                } else {
                    polished_text = Some(polished.text);
                }
                let thinking = !run_inline_refine
                    && provider.config.get("llm.enable_thinking") == true;
                bills.push(billing::polish(&polished.model, thinking, &polished.usage));
            }
            Err(error) => {
                ensure!(!cancel.is_cancelled(), "recording cancelled");
                warnings.push(format!("Text polishing failed: {error}"));
            }
        }
    }
    let mut final_text = text::bilingual(polished_text.as_deref().unwrap_or(&normalized));
    if provider.config.get("enable_polish") == true {
        final_text = text::structured(&final_text, &provider.config);
    }
    if status.audio_discontinuity {
        warnings.push("Microphone route changed during recording; pasted recognized text.".into());
    }
    let mut boundary_adjusted = false;
    let paste_text = if provider.config.get("auto_paste") != true {
        None
    } else if streamed.is_empty() {
        let delivery =
            smart_context::adapt_delivery(&final_text, &prepared.prediction.boundary_plan);
        if delivery.adjusted && !delivery.text.trim().is_empty() {
            boundary_adjusted = true;
            Some(delivery.text)
        } else {
            Some(final_text.clone())
        }
    } else {
        match prefix_tail(&raw, streamed) {
            Some(tail) => {
                let tail = text::bilingual(&provider.compiled_dict.normalize(tail));
                (!tail.trim().is_empty()).then(|| format!(" {}", tail.trim()))
            }
            None => {
                warnings.push("Streaming paste could not be aligned with the final transcription; the remaining text was not pasted to avoid duplicates.".into());
                None
            }
        }
    };
    Ok(Outcome {
        raw_text: raw,
        final_text,
        paste_text,
        boundary_adjusted,
        audio_discontinuity: status.audio_discontinuity,
        billing: billing::merge(&bills),
        warnings,
    })
}

pub(crate) async fn retry_segments(
    provider: &Provider,
    path: &Path,
    recovery: RecordingRecovery,
    cancel: &CancellationToken,
    deadline: Instant,
) -> Result<Completion> {
    let model = "qwen3.5-omni-plus";
    let mut result = Completion {
        model: model.into(),
        ..Default::default()
    };
    let mut cursor = 0;
    let end = recovery.pcm_bytes;
    for segment in recovery
        .committed
        .into_iter()
        .map(Some)
        .chain(std::iter::once(None))
    {
        let next = segment.as_ref().map_or(end, |segment| segment.pcm.start);
        if cursor < next {
            let recovered = provider
                .transcribe_file_until(path, model, cancel, None, Some(cursor..next), deadline)
                .await?;
            ensure!(
                !recovered.text.trim().is_empty(),
                "Empty transcription for missing recording audio"
            );
            append_segment_text(&mut result.text, &recovered.text)?;
            result.parts.extend(recovered.parts);
        }
        if let Some(segment) = segment {
            append_segment_text(&mut result.text, &segment.text)?;
            cursor = segment.pcm.end;
        }
    }
    ensure!(!cancel.is_cancelled(), "Retry cancelled");
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{config::Config, provider::Endpoints};
    use serde_json::json;

    #[tokio::test]
    async fn shared_finish_deadline_bounds_fallback_and_delivers_text_when_polish_stalls()
    -> Result<()> {
        use tokio::{
            io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
            net::TcpListener,
            time::timeout,
        };

        let directory = tempfile::tempdir()?;
        let path = directory.path().join("fixture.wav");
        let cancel = CancellationToken::new();
        let text = "Captured.";
        for file_completes in [false, true] {
            // An interrupted take can have a sealed prefix below the normal
            // realtime minimum. File transcription should still try it.
            let pcm_bytes = if file_completes { 2560 } else { 64_000 };
            std::fs::write(&path, crate::wave::wav_bytes(&vec![1; pcm_bytes])?)?;
            let listener = TcpListener::bind("127.0.0.1:0").await?;
            let endpoints = Endpoints::loopback(
                &format!("http://{}", listener.local_addr()?),
                "ws://127.0.0.1:1",
            )?;
            let mut config = Config::default();
            config.apply_update("asr.model", &json!("qwen-audio-3.1-asr-flash-message"))?;
            config.apply_update("enable_polish", &json!(true))?;
            let provider = Provider::new(config, vec![], "", endpoints, None);
            let peer = tokio::spawn(async move {
                let (socket, _) = listener.accept().await?;
                let mut socket = BufReader::new(socket);
                let mut length = None;
                loop {
                    let mut line = String::new();
                    ensure!(
                        socket.read_line(&mut line).await? > 0,
                        "incomplete file-ASR headers"
                    );
                    if line == "\r\n" {
                        break;
                    }
                    if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        length = Some(value.trim().parse::<usize>()?);
                    }
                }
                let mut request = vec![0; length.unwrap()];
                socket.read_exact(&mut request).await?;
                if file_completes {
                    let body =
                        json!({"output":{"choices":[{"message":{"content":[{"text":text}]}}]}})
                            .to_string();
                    socket.get_mut().write_all(format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    ).as_bytes()).await?;
                    drop(socket);
                    let (mut polish, _) = listener.accept().await?;
                    let mut byte = [0];
                    assert_eq!(polish.read(&mut byte).await?, 1);
                    // Neither return a JSON response nor close the connection.
                    let mut body = Vec::new();
                    let _ = polish.read_to_end(&mut body).await;
                } else {
                    let mut response = [0];
                    assert_eq!(socket.read(&mut response).await?, 0);
                }
                Ok::<_, anyhow::Error>(())
            });

            let deadline = Instant::now() + std::time::Duration::from_millis(500);
            let result = timeout(
                std::time::Duration::from_secs(2),
                finish_until(
                    provider,
                    Status {
                        phase: Phase::Failed,
                        pcm_bytes: pcm_bytes as u64,
                        audio_discontinuity: file_completes,
                        ..Default::default()
                    },
                    &path,
                    "",
                    &cancel,
                    deadline,
                    (Arc::new(|_| {}), None),
                ),
            )
            .await?;
            if file_completes {
                let outcome = result?;
                assert_eq!(outcome.final_text, text);
                assert_eq!(outcome.raw_text, text);
                assert!(outcome.audio_discontinuity);
                assert_eq!(outcome.paste_text.as_deref(), Some(text));
                assert!(
                    outcome
                        .warnings
                        .iter()
                        .any(|warning| warning.starts_with("Text polishing failed"))
                );
            } else {
                assert!(
                    format!("{:#}", result.unwrap_err()).contains("timed out")
                        || Instant::now() >= deadline
                );
            }
            timeout(std::time::Duration::from_secs(2), peer).await???;
        }
        Ok(())
    }

    #[tokio::test]
    async fn omni_assistant_reply_drift_falls_back_to_bypass_transcript() -> Result<()> {
        let mut config = Config::default();
        config.apply_update("asr.model", &json!("qwen3.8-omni-flash-realtime"))?;
        let provider = Provider::new(
            config,
            vec![],
            "",
            Endpoints::loopback("http://127.0.0.1:1", "ws://127.0.0.1:1")?,
            Some("fixture-key"),
        );
        let status = Status {
            phase: Phase::Completed,
            pcm_bytes: 64_000, // 2.0s
            transcript: "好的，为您解答：这个接口返回 500 通常是后端空指针异常导致的。".into(),
            raw_transcript: "这个接口为什么返回500？".into(),
            usage: json!({"input_tokens": 100, "output_tokens": 30}),
            ..Default::default()
        };
        let outcome = finish(
            provider,
            status,
            Path::new("/nonexistent.wav"),
            "",
            &CancellationToken::new(),
            Arc::new(|_| {}),
            None,
        )
        .await?;
        assert_eq!(outcome.final_text, "这个接口为什么返回 500？");
        assert!(!outcome.warnings.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn short_silence_hallucination_is_rejected_before_paste() -> Result<()> {
        let provider = Provider::new(
            Config::default(),
            vec![],
            "",
            Endpoints::loopback("http://127.0.0.1:1", "ws://127.0.0.1:1")?,
            Some("fixture-key"),
        );
        let status = Status {
            phase: Phase::Completed,
            pcm_bytes: 16_000, // 0.5s
            transcript: "字幕由 Amara.org 社区提供".into(),
            raw_transcript: "字幕由 Amara.org 社区提供".into(),
            ..Default::default()
        };
        let err = finish(
            provider,
            status,
            Path::new("/nonexistent.wav"),
            "",
            &CancellationToken::new(),
            Arc::new(|_| {}),
            None,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("No clear speech detected"));
        Ok(())
    }

    #[tokio::test]
    async fn inline_omni_refines_advanced_and_long_audio_via_deepseek_with_local_structured_fallback()
    -> Result<()> {
        use tokio::{
            io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
            net::TcpListener,
            time::timeout,
        };

        // 1. Default short minimal dictation stays single-pass local.
        let default_cfg = Config::default();
        let default_provider = Provider::new(
            default_cfg,
            vec![],
            "",
            Endpoints::loopback("http://127.0.0.1:1", "ws://127.0.0.1:1")?,
            Some("fixture-key"),
        );
        let short_status = Status {
            phase: Phase::Completed,
            pcm_bytes: 64_000, // 2.0s
            transcript: "短句测试。".into(),
            ..Default::default()
        };
        assert!(!default_provider.needs_inline_refinement(2.0));
        assert!(finishes_locally(&default_provider, &short_status, ""));

        // 2. Long minimal audio (>= 15s) routes through inline refinement.
        let long_status = Status {
            phase: Phase::Completed,
            pcm_bytes: 16 * 32_000, // 16.0s
            transcript: "长句测试。".into(),
            ..Default::default()
        };
        assert!(default_provider.needs_inline_refinement(16.0));
        assert!(!finishes_locally(&default_provider, &long_status, ""));

        // 3. Balanced + structured triggers fast DeepSeek compatible-mode refinement.
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let endpoints = Endpoints::loopback(
            &format!("http://{}", listener.local_addr()?),
            "ws://127.0.0.1:1",
        )?;
        let mut config = Config::default();
        config.apply_update("llm.level", &json!("balanced"))?;
        config.apply_update("llm.structured", &json!(true))?;
        let provider = Provider::new(config.clone(), vec![], "", endpoints, Some("fixture-key"));
        assert!(provider.needs_inline_refinement(2.0));
        assert!(!finishes_locally(&provider, &short_status, ""));

        let peer = tokio::spawn(async move {
            let (socket, _) = listener.accept().await?;
            let mut socket = BufReader::new(socket);
            let mut first_line = String::new();
            socket.read_line(&mut first_line).await?;
            ensure!(
                first_line.starts_with("POST /compatible-mode/v1/chat/completions "),
                "unexpected path: {first_line}"
            );
            let mut length = None;
            loop {
                let mut line = String::new();
                ensure!(socket.read_line(&mut line).await? > 0, "incomplete headers");
                if line == "\r\n" {
                    break;
                }
                if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    length = Some(value.trim().parse::<usize>()?);
                }
            }
            let mut body_bytes = vec![0; length.unwrap()];
            socket.read_exact(&mut body_bytes).await?;
            let req: Value = serde_json::from_slice(&body_bytes)?;
            assert_eq!(req["model"], crate::http::INLINE_REFINE_MODEL);
            assert_eq!(req["enable_thinking"], false);
            assert_eq!(req["stream"], true);
            assert_eq!(req["messages"][1]["content"], "我有两点建议：1. 第一点 2. 第二点");
            let resp = json!({
                "choices": [{
                    "message": {"content": "我有两点建议：\n1. 第一点\n2. 第二点"},
                    "finish_reason": "stop"
                }],
                "usage": {"prompt_tokens": 1000, "completion_tokens": 20}
            })
            .to_string();
            socket
                .get_mut()
                .write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp}",
                        resp.len()
                    )
                    .as_bytes(),
                )
                .await?;
            Ok::<_, anyhow::Error>(())
        });

        let status = Status {
            phase: Phase::Completed,
            pcm_bytes: 64_000,
            transcript: "我有两点建议：1. 第一点 2. 第二点".into(),
            raw_transcript: "嗯我有两点建议第一点第一点第二点第二点".into(),
            usage: json!({"input_tokens": 100, "output_tokens": 20}),
            ..Default::default()
        };
        let outcome = finish(
            provider,
            status.clone(),
            Path::new("/nonexistent.wav"),
            "",
            &CancellationToken::new(),
            Arc::new(|_| {}),
            None,
        )
        .await?;
        timeout(std::time::Duration::from_secs(2), peer).await???;
        assert_eq!(outcome.final_text, "我有两点建议：\n1. 第一点\n2. 第二点");
        assert!(outcome.warnings.is_empty());
        assert!(outcome.billing["polish_cost_cny"].as_f64().unwrap_or(0.0) > 0.0);

        // 4. If DeepSeek endpoint fails, fall back gracefully to Omni output and still apply text::structured().
        let broken_provider = Provider::new(
            config,
            vec![],
            "",
            Endpoints::loopback("http://127.0.0.1:1", "ws://127.0.0.1:1")?,
            Some("fixture-key"),
        );
        let fallback = finish(
            broken_provider,
            status,
            Path::new("/nonexistent.wav"),
            "",
            &CancellationToken::new(),
            Arc::new(|_| {}),
            None,
        )
        .await?;
        assert_eq!(fallback.final_text, "我有两点建议：\n1. 第一点\n2. 第二点");
        assert!(
            fallback
                .warnings
                .iter()
                .any(|w| w.starts_with("Text polishing failed:"))
        );
        Ok(())
    }
}
