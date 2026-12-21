// SPDX-License-Identifier: GPL-3.0-only

use anyhow::{Context, Result};
use bytes::Bytes;
use std::time::{Duration, Instant};
use tokio::time::timeout;
use vocal_more_core::{
    recording::RecordingStore,
    runtime::{Host, Phase, StartRequest, wait_terminal},
};

#[tokio::test]
async fn wave2_gate_first_pcm_publication_p99_under_250ms_disk_stall() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut host = Host::new(RecordingStore::open(dir.path()).await?, None, None);
    let stall = Duration::from_millis(250);
    let mut samples = [0.0; 30];
    for latency in &mut samples {
        host.delay_archive_writes_for_test(stall, Duration::ZERO);
        let start = host.start(StartRequest::default()).await?;
        let mut state = host.subscribe().context("session status")?;
        let submitted_at = Instant::now();
        host.append(start.generation, Bytes::from_static(&[0, 64, 0, 64]))?;
        let first = timeout(
            Duration::from_secs(1),
            state.wait_for(|s| s.startup_timing_ms.first_pcm_ms.is_some()),
        )
        .await??
        .clone();
        *latency = submitted_at.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(first.phase, Phase::Recording);
        assert_eq!(first.audio_rms, 0.5);
        assert!(first.startup_timing_ms.first_pcm_ms.is_some());
        assert_eq!(first.observed_pcm_bytes, 4);
        assert_eq!(first.archived_pcm_bytes, 0);
        assert_eq!(first.sealed_pcm_bytes, 0);
        let id = start.recording_id.context("recording ID")?;
        assert!(!dir.path().join(format!("{id}.wav.part")).exists());
        host.finish(start.generation)?;
        let done = wait_terminal(&host, Duration::from_secs(2)).await?;
        assert_eq!(done.phase, Phase::Completed, "{done:?}");
        assert_eq!(done.archived_pcm_bytes, 4);
        assert_eq!(done.sealed_pcm_bytes, 4);
        assert!(submitted_at.elapsed() >= stall, "archive stall did not run");
    }
    host.shutdown().await?;
    samples.sort_by(f64::total_cmp);
    let percentile = |percent: usize| samples[(samples.len() * percent).div_ceil(100) - 1];
    println!(
        "first PCM (n={}, 250 ms first-write stall): p50={:.6} ms, p95={:.6} ms, p99={:.6} ms, max={:.6} ms",
        samples.len(),
        percentile(50),
        percentile(95),
        percentile(99),
        samples[samples.len() - 1],
    );
    assert!(percentile(99) <= 10.0);
    Ok(())
}

#[cfg(target_os = "macos")]
mod macos {
    use super::*;
    use anyhow::ensure;
    use sha2::{Digest, Sha256};
    use std::{path::Path, process::Command};
    use tokio::sync::oneshot;
    use vocal_more_core::{
        BLOCK_FRAMES, SAMPLE_RATE,
        audio::{DeviceOptions, Dsp, NativeAudio, Source},
        runtime::{ExternalAsr, ExternalAsrRunner},
    };

    const RING_SLOTS: usize = 32;
    const EXTRA_BLOCKS: usize = 8;
    const TAIL_FRAMES: usize = 333;
    const DEADLINE: Duration = Duration::from_secs(2);

    fn compile_fixture(source: &Path, destination: &Path, dylib: bool) -> Result<()> {
        let native = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../native/audio");
        let mut clang = Command::new("xcrun");
        clang.args([
            "--sdk",
            "macosx",
            "clang++",
            "-std=c++20",
            "-O2",
            "-mmacosx-version-min=14.0",
            "-fobjc-arc",
            "-fblocks",
            "-Wall",
            "-Wextra",
            "-Werror",
        ]);
        if dylib {
            clang.arg("-dynamiclib");
        }
        let output = clang
            .arg("-I")
            .arg(native.join("src"))
            .arg("-I")
            .arg(native.join("include"))
            .arg("-I")
            .arg(native.join("tests"))
            .args([
                "-framework",
                "Foundation",
                "-framework",
                "AVFoundation",
                "-framework",
                "Accelerate",
                "-framework",
                "CoreAudio",
                "-framework",
                "AudioToolbox",
            ])
            .arg(source)
            .arg("-o")
            .arg(destination)
            .output()?;
        ensure!(
            output.status.success(),
            "native fixture compile failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(())
    }

    fn numbered_pcm(frames: usize) -> Vec<u8> {
        (0..frames)
            .flat_map(|index| (index as i16 - 13000).to_le_bytes())
            .collect()
    }

    fn digest(pcm: &[u8]) -> u64 {
        pcm.iter().fold(0xcbf29ce484222325, |hash, &byte| {
            (hash ^ u64::from(byte)).wrapping_mul(0x100000001b3)
        })
    }

    #[tokio::test]
    async fn wave2_gate_full_ring_odd_tail_slow_disk_hung_provider() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let dylib = dir.path().join("wave2_audio_fixture.dylib");
        let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/wave2_audio_fixture.mm");
        compile_fixture(&source, &dylib, true)?;
        for resampled in [false, true] {
            verify_archive_drain(dir.path(), &dylib, resampled).await?;
        }
        Ok(())
    }

    async fn verify_archive_drain(dir: &Path, dylib: &Path, resampled: bool) -> Result<()> {
        let (name, source_rate) = if resampled {
            ("resampled", 48000)
        } else {
            ("numbered", 16000)
        };
        let frames = (RING_SLOTS + EXTRA_BLOCKS) * BLOCK_FRAMES + TAIL_FRAMES;
        let expected = if resampled {
            let mut samples = vec![0i16; frames];
            // SAFETY: this library is our freshly built fixture. The output
            // buffer contains exactly the frames requested by the fixture ABI.
            unsafe {
                let fixture = libloading::Library::new(dylib)?;
                let reference = fixture.get::<unsafe extern "C" fn(*mut i16, u32) -> i32>(
                    b"vm_wave2_resampled_reference\0",
                )?;
                ensure!(reference(samples.as_mut_ptr(), frames as u32) == 0);
            }
            samples.into_iter().flat_map(i16::to_le_bytes).collect()
        } else {
            numbered_pcm(frames)
        };
        let native = NativeAudio::load(dylib)?;
        let mut host = Host::new(
            RecordingStore::open(dir.join(name)).await?,
            Some(native.clone()),
            None,
        );
        host.delay_archive_writes_for_test(Duration::from_millis(80), Duration::from_millis(1));
        let (closed, receiver_closed) = oneshot::channel();
        let (runner_lifetime, mut runner_dropped) = oneshot::channel::<()>();
        let run: ExternalAsrRunner = Box::new(move |pcm_rx, _, _| {
            Box::pin(async move {
                let _runner_lifetime = runner_lifetime;
                drop(pcm_rx);
                let _ = closed.send(());
                std::future::pending::<()>().await;
                unreachable!()
            })
        });
        let dsp = Dsp {
            gain: 1.0,
            highpass_enabled: false,
            soft_limiter: false,
            ..Dsp::default()
        };
        let source = if resampled {
            Source::ConfiguredNative {
                dsp,
                device: DeviceOptions {
                    input_device: Some(name.into()),
                    ..DeviceOptions::default()
                },
            }
        } else {
            Source::Native { dsp }
        };
        let started = host
            .start_external(
                source,
                ExternalAsr {
                    model: "closed-receiver-fixture".into(),
                    audio_limit_bytes: None,
                    run,
                },
            )
            .await?;
        timeout(DEADLINE, receiver_closed).await??;
        let mut status = host.subscribe().context("session status")?;
        let before_stop = timeout(
            DEADLINE,
            status.wait_for(|s| s.observed_pcm_bytes >= (EXTRA_BLOCKS * BLOCK_FRAMES * 2) as u64),
        )
        .await??
        .clone();
        assert_eq!(
            before_stop.observed_pcm_bytes,
            (EXTRA_BLOCKS * BLOCK_FRAMES * 2) as u64
        );
        assert_eq!(before_stop.phase, Phase::Recording);
        assert!(
            before_stop
                .error
                .context("expected closed ASR channel during capture")?
                .contains("ASR channel closed")
        );
        let stopped_at = Instant::now();
        host.finish(started.generation)?;

        let bytes = expected.len() as u64;
        let sealed = timeout(DEADLINE, status.wait_for(|s| s.sealed_pcm_bytes == bytes))
            .await??
            .clone();
        let seal_latency = stopped_at.elapsed();
        assert_eq!(sealed.phase, Phase::Finishing);
        assert_eq!(sealed.archived_pcm_bytes, bytes);
        assert_eq!(sealed.observed_pcm_bytes, bytes);
        assert!(!host.status().native_busy);
        assert!(sealed.archive_error.is_none());
        assert_eq!(
            runner_dropped.try_recv(),
            Err(oneshot::error::TryRecvError::Empty),
            "WAV must seal while the external ASR runner is still pending"
        );
        let wav = host.store().directory().join(format!(
            "{}.wav",
            started.recording_id.context("recording ID")?
        ));
        let reader = hound::WavReader::open(wav)?;
        assert_eq!(reader.spec().channels, 1);
        assert_eq!(reader.spec().sample_rate, SAMPLE_RATE);
        assert_eq!(reader.spec().bits_per_sample, 16);
        assert_eq!(reader.duration() as usize, frames);
        let actual = reader
            .into_samples::<i16>()
            .map(|sample| sample.map(i16::to_le_bytes))
            .collect::<std::result::Result<Vec<_>, _>>()?
            .into_iter()
            .flatten()
            .collect::<Vec<_>>();
        let actual_digest = Sha256::digest(&actual);
        assert_eq!(actual_digest, Sha256::digest(&expected));
        assert_eq!(actual, expected);

        let diagnostics = native.diagnostics();
        let session = &diagnostics["last_session"];
        assert_eq!(
            session["source_sample_rate_hz"].as_f64(),
            Some(source_rate as f64)
        );
        assert_eq!(
            session["frame_stats"]["accepted_frames"],
            frames * source_rate / SAMPLE_RATE as usize
        );
        assert_eq!(session["frame_stats"]["drained_frames"], frames);
        assert_eq!(session["frame_stats"]["discarded_frames"], 0);
        assert_eq!(session["frame_stats"]["rejected_tap_frames"], 0);
        assert_eq!(session["queue_dropped_blocks"], 0);
        assert_eq!(session["runtime_fault_count"], 0);

        let done = wait_terminal(&host, DEADLINE).await?;
        assert_eq!(done.phase, Phase::Failed);
        assert!(
            done.error
                .context("ASR error")?
                .contains("ASR channel closed")
        );
        assert!(timeout(DEADLINE, runner_dropped).await?.is_err());
        let abort_latency = stopped_at.elapsed();
        host.shutdown().await?;
        println!(
            "Core {name}: {frames} PCM16 samples, {bytes} bytes, {TAIL_FRAMES} tail, SHA-256={actual_digest:x}, discarded=0, dropped=0, sealed at {:.3} ms, runner abort observed at {:.3} ms after stop",
            seal_latency.as_secs_f64() * 1000.0,
            abort_latency.as_secs_f64() * 1000.0,
        );
        Ok(())
    }

    #[tokio::test]
    async fn wave2_gate_impulse_resampling_and_full_ring_two_phase_drain() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let probe = dir.path().join("audio_pipeline_probe");
        let source = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../../native/audio/tests/AudioPipelineProbe.mm");
        compile_fixture(&source, &probe, false)?;
        let output = timeout(
            Duration::from_secs(5),
            tokio::process::Command::new(probe)
                .kill_on_drop(true)
                .output(),
        )
        .await??;
        ensure!(
            output.status.success(),
            "native probe failed: {}\n{}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
        let metrics = String::from_utf8(output.stdout)?;
        let frames = RING_SLOTS * BLOCK_FRAMES + TAIL_FRAMES;
        let expected_digest = digest(&numbered_pcm(frames));
        assert!(metrics.contains(&format!("resampled: 31 raw callbacks, {} input frames, {frames} PCM16 samples, {TAIL_FRAMES} tail", frames * 3)));
        assert!(metrics.contains(&format!("native numbered: {frames} PCM16 samples, {TAIL_FRAMES} tail, FNV-1a-64={expected_digest:016x}")));
        print!("{metrics}");
        Ok(())
    }
}
