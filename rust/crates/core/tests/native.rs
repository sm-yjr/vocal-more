// SPDX-License-Identifier: GPL-3.0-only
#![cfg(unix)]
use anyhow::{Context, Result, ensure};
use std::{path::Path, process::Command, time::Duration};
use tokio::time::{sleep, timeout};
use vocal_more_core::{
    audio::{Dsp, NativeAudio, Source},
    recording::RecordingStore,
    runtime::{Host, Phase, StartRequest, wait_terminal},
};

struct Gate(libloading::Library);
impl Gate {
    fn count(&self, name: &str) -> i32 {
        unsafe {
            self.0
                .get::<unsafe extern "C" fn() -> i32>(name.as_bytes())
                .unwrap()()
        }
    }
    fn switch_route(&self) {
        unsafe {
            self.0
                .get::<unsafe extern "C" fn()>(b"vm_test_switch_route\0")
                .unwrap()()
        }
    }
    fn notify(&self, name: &str) {
        unsafe {
            self.0
                .get::<unsafe extern "C" fn()>(name.as_bytes())
                .unwrap()()
        }
    }
    fn release(&self) {
        // SAFETY: test-only zero-argument functions from our compiled fixture.
        unsafe {
            self.0
                .get::<unsafe extern "C" fn()>(b"vm_test_release\0")
                .unwrap()()
        }
    }
    fn entered(&self) -> bool {
        unsafe {
            self.0
                .get::<unsafe extern "C" fn() -> i32>(b"vm_test_entered\0")
                .unwrap()()
                != 0
        }
    }
}
impl Drop for Gate {
    fn drop(&mut self) {
        self.release();
    }
}

fn fixture(dir: &Path) -> Result<(NativeAudio, Gate)> {
    fixture_mode(dir, false)
}
fn fixture_mode(dir: &Path, warm: bool) -> Result<(NativeAudio, Gate)> {
    fixture_with_flags(dir, if warm { &["-DVM_TEST_WARM"] } else { &[] })
}

fn milestone_fixture(dir: &Path) -> Result<(NativeAudio, Gate)> {
    fixture_with_flags(dir, &["-DVM_TEST_WARM", "-DVM_TEST_MILESTONE3"])
}

fn route_change_fixture(dir: &Path) -> Result<(NativeAudio, Gate)> {
    fixture_with_flags(dir, &["-DVM_TEST_WARM", "-DVM_TEST_ROUTE_CHANGE"])
}

fn fixture_with_flags(dir: &Path, flags: &[&str]) -> Result<(NativeAudio, Gate)> {
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
    let path = dir.join("fixture.dylib");
    let output = Command::new("cc")
        .arg(if cfg!(target_os = "macos") {
            "-dynamiclib"
        } else {
            "-shared"
        })
        .args(["-fPIC", "-pthread", "-O1", "-I"])
        .arg(manifest.join("../../../native/audio/include"))
        .args(flags)
        .arg(manifest.join("tests/native_fixture.c"))
        .arg("-o")
        .arg(&path)
        .output()?;
    ensure!(
        output.status.success(),
        "C fixture compile failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let native = NativeAudio::load(&path)?;
    // SAFETY: the library was compiled immediately above from the test fixture.
    let gate = Gate(unsafe { libloading::Library::new(path)? });
    Ok((native, gate))
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn repro_wave2_native_pause_drops_tail_when_pcm_ring_full() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let source = temp.path().join("pause_probe.mm");
    let binary = temp.path().join("pause_probe");
    let native = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../native/audio");
    // As in native/audio/tests/AudioPipelineProbe.mm, include the real audio
    // implementation so the probe can feed the worker without an input tap.
    std::fs::write(
        &source,
        r#"
#include "VocalMoreAudio.mm"
#include <cassert>
#include <cstdio>

int main() {
    @autoreleasepool {
        constexpr uint32_t slots = 32;
        constexpr uint32_t frames_per_block = 640;
        constexpr uint32_t tail_frames = 321;
        constexpr uint32_t expected_frames = slots * frames_per_block + tail_frames;
        const auto sample_at = [](uint32_t index) {
            return static_cast<int32_t>(index) - 10400;
        };
        const auto source_at = [&](uint32_t index) {
            // Fractional offset keeps the scaled input clear of integer
            // boundaries, so quantization reliably truncates to sample_at.
            const int32_t sample = sample_at(index);
            return (sample + (sample < 0 ? -0.25F : 0.25F)) / 32767.0F;
        };
        vm_audio_stream stream(16000, frames_per_block, slots, false, 1, false, 0, false);
        stream.raw_queue = std::make_unique<RawQueue>(slots, frames_per_block);
        AVAudioFormat *format = [[AVAudioFormat alloc] initStandardFormatWithSampleRate:16000 channels:1];
        stream.converter_input = [[AVAudioPCMBuffer alloc] initWithPCMFormat:format frameCapacity:frames_per_block];
        assert(stream.converter_input.floatChannelData != nullptr);
        stream.source_sample_rate.store(16000);

        std::vector<float> prefix(frames_per_block);
        std::vector<float> raw_read(frames_per_block);
        for (uint32_t block = 0; block < slots; ++block) {
            for (uint32_t i = 0; i < frames_per_block; ++i) {
                prefix[i] = source_at(block * frames_per_block + i);
            }
            assert(stream.raw_queue->push(prefix.data(), frames_per_block));
            uint32_t frames = 0;
            assert(stream.raw_queue->pop(raw_read.data(), frames_per_block, frames) ==
                RawQueue::ReadState::Data);
            assert(frames == frames_per_block);
            consume_converted(&stream, raw_read.data(), frames);
        }
        assert(vm_audio_dropped_blocks(&stream) == 0);
        std::vector<float> tail(tail_frames);
        for (uint32_t i = 0; i < tail_frames; ++i) {
            tail[i] = source_at(slots * frames_per_block + i);
        }
        assert(stream.raw_queue->push(tail.data(), tail_frames));
        stream.started.store(true);

        auto start_worker = dispatch_semaphore_create(0);
        stream.worker = std::thread([&] {
            dispatch_semaphore_wait(start_worker, DISPATCH_TIME_FOREVER);
            worker_main(&stream, frames_per_block);
        });
        char error[256] = {};
        assert(vm_audio_begin_drain(&stream, 1) == 0);
        dispatch_semaphore_signal(start_worker);
        // Leave the ring full while the converter attempts to publish the tail.
        std::this_thread::sleep_for(std::chrono::milliseconds(20));
        int16_t destination[frames_per_block] = {};
        uint32_t total_frames = 0;
        bool ended = false;
        while (!ended) {
            uint32_t frames = 0;
            float rms = 0;
            const auto state = vm_audio_read(&stream, destination, frames_per_block,
                &frames, &rms, 50, error, sizeof(error));
            if (state == VM_AUDIO_READ_END) {
                ended = true;
                continue;
            }
            if (state == VM_AUDIO_READ_TIMEOUT) {
                continue;
            }
            assert(state == VM_AUDIO_READ_DATA);
            assert(frames == (total_frames < slots * frames_per_block ? frames_per_block : tail_frames));
            assert(total_frames + frames <= expected_frames);
            for (uint32_t i = 0; i < frames; ++i) {
                assert(destination[i] == sample_at(total_frames + i));
            }
            total_frames += frames;
        }
        uint32_t flags = 0;
        assert(vm_audio_finish_drain(&stream, 1, &flags) == 0);
        assert(flags == VM_AUDIO_CLEANUP_ALL);
        assert(total_frames == expected_frames);
        vm_audio_frame_stats_t stats{};
        assert(vm_audio_frame_stats(&stream, &stats) == 0);
        assert(stats.accepted_frames == expected_frames);
        assert(stats.drained_frames == expected_frames);
        assert(stats.discarded_frames == 0 && stats.rejected_tap_frames == 0);
        assert(vm_audio_runtime_fault_count(&stream) == 0);
        assert(vm_audio_dropped_blocks(&stream) == 0);
        std::printf("%u frames, 0 dropped blocks\n", total_frames);
        return 0;
    }
}
"#,
    )?;
    let output = Command::new("xcrun")
        .args([
            "--sdk",
            "macosx",
            "clang++",
            "-std=c++20",
            "-fobjc-arc",
            "-fblocks",
            "-Wall",
            "-Wextra",
            "-Werror",
            "-I",
        ])
        .arg(native.join("src"))
        .arg("-I")
        .arg(native.join("include"))
        .arg(source)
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
            "-o",
        ])
        .arg(&binary)
        .output()?;
    ensure!(
        output.status.success(),
        "native pause probe compile failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let output = timeout(
        Duration::from_secs(10),
        tokio::process::Command::new(binary)
            .kill_on_drop(true)
            .output(),
    )
    .await??;
    ensure!(
        output.status.success(),
        "native pause probe did not drain to EOF: {} {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    let expected_frames = 32 * vocal_more_core::BLOCK_FRAMES + 321;
    assert_eq!(
        String::from_utf8(output.stdout)?.trim(),
        format!("{expected_frames} frames, 0 dropped blocks"),
        "two-phase drain must preserve the partial PCM tail behind a full ring"
    );
    Ok(())
}

#[tokio::test]
async fn native_terminal_releases_lease_and_forwards_the_odd_tail() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let (native, _) = fixture_mode(temp.path(), true)?;
    let store = RecordingStore::open(temp.path().join("store")).await?;
    let mut host = Host::new(store.clone(), Some(native.clone()), None);
    let generation = host.start(request(1.0)).await?.generation;
    until(&host, |h| h.status().pcm_bytes > 0).await?;
    host.finish(generation)?;
    let completed = wait_terminal(&host, Duration::from_secs(2)).await?;
    assert_eq!(completed.phase, Phase::Completed);
    assert!(!completed.native_busy);
    host.start(request(10.0)).await?;

    let record = completed.recording.context("completed recording missing")?;
    let mut wav = hound::WavReader::open(store.directory().join(&record.filename))?;
    let samples: Vec<i16> = wav.samples().collect::<std::result::Result<_, _>>()?;
    assert_eq!(samples.len() % vocal_more_core::BLOCK_FRAMES, 321);
    assert!(
        samples[samples.len() - 321..]
            .iter()
            .copied()
            .eq(1000..1321)
    );

    let failed = wait_terminal(&host, Duration::from_secs(2)).await?;
    assert_eq!(failed.phase, Phase::Failed);
    assert!(!failed.native_busy);
    host.start(request(1.0)).await?;
    host.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn native_read_failure_survives_clean_handle_teardown() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let (native, gate) = fixture_mode(temp.path(), true)?;
    let mut host = Host::new(
        RecordingStore::open(temp.path().join("store")).await?,
        Some(native.clone()),
        None,
    );
    host.start(request(10.0)).await?;
    let status = wait_terminal(&host, Duration::from_secs(2)).await?;
    assert_eq!(status.phase, Phase::Failed);
    assert!(status.error.unwrap().contains("native audio read failed"));
    assert_eq!(gate.count("vm_test_destroys"), 1);
    assert_eq!(gate.count("vm_test_checked_aborts"), 1);
    assert!(!native.quarantined());
    let diagnostics = native.diagnostics();
    assert_eq!(diagnostics["phase"], "failed");
    assert_eq!(diagnostics["last_session"]["phase"], "failed");
    assert_eq!(diagnostics["frame_stats"]["drained_frames"], 640);
    host.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn cancellation_quarantines_a_failed_checked_engine_stop() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let (native, gate) = fixture_mode(temp.path(), true)?;
    let mut host = Host::new(
        RecordingStore::open(temp.path().join("store")).await?,
        Some(native.clone()),
        None,
    );
    let generation = host.start(request(13.0)).await?.generation;
    until(&host, |h| h.status().pcm_bytes > 0).await?;
    host.cancel(generation)?;
    assert_eq!(
        wait_terminal(&host, Duration::from_secs(2)).await?.phase,
        Phase::Cancelled
    );
    until(&host, |h| {
        h.status().native_quarantined || !h.status().native_busy
    })
    .await?;
    assert!(native.quarantined() && native.busy());
    assert_eq!(gate.count("vm_test_checked_aborts"), 1);
    assert_eq!(gate.count("vm_test_destroys"), 0);
    assert_eq!(native.diagnostics()["phase"], "failed");
    assert!(
        host.start(request(1.0))
            .await
            .unwrap_err()
            .to_string()
            .contains("restart host")
    );
    assert_eq!(gate.count("vm_test_creates"), 1);
    host.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn legacy_warm_symbols_without_drain_pair_cold_start_each_capture() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let (native, gate) =
        fixture_with_flags(temp.path(), &["-DVM_TEST_WARM", "-DVM_TEST_LEGACY_WARM"])?;
    let mut host = Host::new(
        RecordingStore::open(temp.path().join("store")).await?,
        Some(native.clone()),
        None,
    );
    assert!(!native.prepare_idle(&request(1.0).source)?);
    for attempt in 1..=2 {
        let generation = host.start(request(1.0)).await?.generation;
        until(&host, |h| h.status().pcm_bytes > 0).await?;
        assert_eq!(native.diagnostics()["warm_reused"], false);
        host.finish(generation)?;
        assert_eq!(
            wait_terminal(&host, Duration::from_secs(2)).await?.phase,
            Phase::Completed
        );
        assert_eq!(native.diagnostics()["warm_prepared"], false);
        assert_eq!(gate.count("vm_test_creates"), attempt);
        assert_eq!(gate.count("vm_test_destroys"), attempt);
    }
    host.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn legacy_stop_quarantines_on_fault_evidence_despite_zero_status() -> Result<()> {
    for (gain, cancel, flags) in [
        (15.0, false, &["-DVM_TEST_NO_FAULT_CODE"][..]),
        (18.0, true, &[][..]),
    ] {
        let temp = tempfile::tempdir()?;
        let (native, gate) = fixture_with_flags(temp.path(), flags)?;
        let mut host = Host::new(
            RecordingStore::open(temp.path().join("store")).await?,
            Some(native.clone()),
            None,
        );
        let generation = host.start(request(gain)).await?.generation;
        until(&host, |h| h.status().pcm_bytes > 0).await?;
        if cancel {
            host.cancel(generation)?;
        } else {
            host.finish(generation)?;
        }
        let status = wait_terminal(&host, Duration::from_secs(2)).await?;
        if cancel {
            assert_eq!(status.phase, Phase::Cancelled);
        } else {
            assert_eq!(status.phase, Phase::Failed);
            assert!(
                status
                    .error
                    .unwrap()
                    .contains("status 0, runtime faults 0 -> 1")
            );
        }
        until(&host, |h| {
            h.status().native_quarantined || !h.status().native_busy
        })
        .await?;
        assert!(native.quarantined() && native.busy());
        assert_eq!(native.diagnostics()["phase"], "failed");
        assert_eq!(gate.count("vm_test_legacy_stops"), 1);
        assert_eq!(gate.count("vm_test_destroys"), 0);
        assert!(host.start(request(1.0)).await.is_err());
        host.shutdown().await?;
    }
    Ok(())
}

#[tokio::test]
async fn checked_abort_rejected_without_flags_issues_a_safety_stop() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let (native, gate) = fixture_mode(temp.path(), true)?;
    let mut host = Host::new(
        RecordingStore::open(temp.path().join("store")).await?,
        Some(native.clone()),
        None,
    );
    let generation = host.start(request(16.0)).await?.generation;
    until(&host, |h| h.status().pcm_bytes > 0).await?;
    host.cancel(generation)?;
    assert_eq!(
        wait_terminal(&host, Duration::from_secs(2)).await?.phase,
        Phase::Cancelled
    );
    until(&host, |h| {
        h.status().native_quarantined || !h.status().native_busy
    })
    .await?;
    assert!(native.quarantined() && native.busy());
    assert_eq!(gate.count("vm_test_checked_aborts"), 1);
    assert_eq!(gate.count("vm_test_legacy_stops"), 1);
    assert_eq!(gate.count("vm_test_destroys"), 0);
    host.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn dsp_change_during_drain_reports_cold_cleanup_failure() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let (native, gate) = milestone_fixture(temp.path())?;
    let mut host = Host::new(
        RecordingStore::open(temp.path().join("store")).await?,
        Some(native.clone()),
        None,
    );
    let generation = host.start(request(17.0)).await?.generation;
    until(&host, |h| h.status().pcm_bytes > 0).await?;
    host.finish(generation)?;
    until(&host, |_| gate.entered()).await?;
    native.preview_dsp(Dsp::default())?;
    gate.release();
    let status = wait_terminal(&host, Duration::from_secs(2)).await?;
    assert_eq!(status.phase, Phase::Failed);
    assert!(status.error.unwrap().contains("cleanup flags 0x07"));
    assert!(status.native_quarantined && status.native_busy);
    assert_eq!(gate.count("vm_test_dsp_updates"), 1);
    assert_eq!(gate.count("vm_test_warm_finishes"), 1);
    assert_eq!(gate.count("vm_test_checked_aborts"), 1);
    assert_eq!(gate.count("vm_test_destroys"), 0);
    assert_eq!(native.diagnostics()["phase"], "failed");
    assert_eq!(native.diagnostics()["warm_prepared"], false);
    host.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn repeated_drain_read_timeouts_leave_failed_native_diagnostics_after_clean_abort()
-> Result<()> {
    let temp = tempfile::tempdir()?;
    let (native, gate) = fixture_mode(temp.path(), true)?;
    let mut host = Host::new(
        RecordingStore::open(temp.path().join("store")).await?,
        Some(native.clone()),
        None,
    );
    let generation = host.start(request(14.0)).await?.generation;
    until(&host, |h| h.status().pcm_bytes > 0).await?;
    host.finish(generation)?;
    let status = wait_terminal(&host, Duration::from_secs(2)).await?;
    assert_eq!(status.phase, Phase::Failed);
    assert!(status.error.unwrap().contains("drain deadline"));
    until(&host, |h| !h.status().native_busy).await?;
    assert!(gate.count("vm_test_drain_timeouts") >= 2);
    assert_eq!(gate.count("vm_test_checked_aborts"), 1);
    assert_eq!(gate.count("vm_test_destroys"), 1);
    assert!(!native.quarantined());
    assert_eq!(native.diagnostics()["phase"], "failed");
    assert_eq!(native.diagnostics()["last_session"]["phase"], "failed");
    assert_eq!(native.diagnostics()["warm_prepared"], false);
    host.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn warm_format_mismatch_rebuilds_once_and_delivers_pcm() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let (native, gate) = route_change_fixture(temp.path())?;
    let source = request(19.0);
    assert!(native.prepare_idle(&source.source)?);
    let store = RecordingStore::open(temp.path().join("store")).await?;
    let mut host = Host::new(store.clone(), Some(native.clone()), None);
    until(&host, |_| native.diagnostics()["warm_prepared"] == true).await?;
    let generation = host.start(source).await?.generation;
    until(&host, |h| h.status().archived_pcm_bytes > 0).await?;
    host.finish(generation)?;
    let done = wait_terminal(&host, Duration::from_secs(2)).await?;
    assert_eq!(done.phase, Phase::Completed, "{done:?}");
    assert!(!done.audio_discontinuity);
    assert_eq!(gate.count("vm_test_creates"), 2);
    assert_eq!(gate.count("vm_test_destroys"), 1);
    let record = done.recording.context("sealed WAV")?;
    let samples = hound::WavReader::open(store.directory().join(&record.filename))?
        .into_samples::<i16>()
        .collect::<std::result::Result<Vec<_>, _>>()?;
    assert!(!samples.is_empty() && samples.iter().all(|&sample| sample == 42));
    host.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn failed_warm_resume_preserves_admitted_pcm_and_does_not_retry() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let (native, gate) = route_change_fixture(temp.path())?;
    let source = request(25.0);
    assert!(native.prepare_idle(&source.source)?);
    let store = RecordingStore::open(temp.path().join("store")).await?;
    let mut host = Host::new(store.clone(), Some(native.clone()), None);
    until(&host, |_| native.diagnostics()["warm_prepared"] == true).await?;
    host.start(source).await?;
    let done = wait_terminal(&host, Duration::from_secs(2)).await?;
    assert_eq!(done.phase, Phase::Failed, "{done:?}");
    assert!(done.audio_discontinuity);
    assert!(
        done.error
            .unwrap()
            .contains("start failed after admitting PCM")
    );
    assert_eq!(gate.count("vm_test_creates"), 1);
    assert_eq!(gate.count("vm_test_destroys"), 1);
    let record = done.recording.context("sealed WAV")?;
    let samples = hound::WavReader::open(store.directory().join(&record.filename))?
        .into_samples::<i16>()
        .collect::<std::result::Result<Vec<_>, _>>()?;
    assert!(samples.into_iter().eq(1000..1640));
    host.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn configuration_change_before_pcm_has_only_one_cold_retry() -> Result<()> {
    for gain in [21.0, 22.0] {
        let temp = tempfile::tempdir()?;
        let (native, gate) = route_change_fixture(temp.path())?;
        let mut host = Host::new(
            RecordingStore::open(temp.path().join("store")).await?,
            Some(native),
            None,
        );
        let generation = host.start(request(gain)).await?.generation;
        if gain == 21.0 {
            until(&host, |h| h.status().pcm_bytes > 0).await?;
            host.finish(generation)?;
        }
        let done = wait_terminal(&host, Duration::from_secs(2)).await?;
        assert_eq!(gate.count("vm_test_creates"), 2);
        assert!(!done.audio_discontinuity);
        if gain == 21.0 {
            assert_eq!(done.phase, Phase::Completed, "{done:?}");
        } else {
            assert_eq!(done.phase, Phase::Failed);
            assert!(
                done.error
                    .unwrap()
                    .contains("route changed during cold rebuild")
            );
        }
        host.shutdown().await?;
    }
    Ok(())
}

#[tokio::test]
async fn mid_session_configuration_change_preserves_tail_and_discards_graph() -> Result<()> {
    use vocal_more_core::BLOCK_FRAMES;

    let temp = tempfile::tempdir()?;
    let (native, gate) = route_change_fixture(temp.path())?;
    let store = RecordingStore::open(temp.path().join("store")).await?;
    let mut host = Host::new(store.clone(), Some(native.clone()), None);
    host.start(request(20.0)).await?;
    until(&host, |h| gate.entered() && h.status().pcm_bytes > 0).await?;
    gate.release();
    let done = wait_terminal(&host, Duration::from_secs(2)).await?;
    assert_eq!(done.phase, Phase::Completed, "{done:?}");
    assert!(done.audio_discontinuity);
    assert_eq!(done.sealed_pcm_bytes, ((2 * BLOCK_FRAMES + 321) * 2) as u64);
    assert_eq!(gate.count("vm_test_warm_finishes"), 0);
    assert_eq!(gate.count("vm_test_destroys"), 1);
    let record = done.recording.context("sealed WAV")?;
    let samples = hound::WavReader::open(store.directory().join(&record.filename))?
        .into_samples::<i16>()
        .collect::<std::result::Result<Vec<_>, _>>()?;
    let expected = std::iter::repeat_n(42, BLOCK_FRAMES)
        .chain(1000..1640)
        .chain(2000..2321);
    assert!(samples.into_iter().eq(expected));
    host.start(request(20.0)).await?;
    assert_eq!(
        wait_terminal(&host, Duration::from_secs(2)).await?.phase,
        Phase::Completed
    );
    assert_eq!(gate.count("vm_test_creates"), 2);
    host.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn discontinuity_is_visible_while_native_cleanup_is_stalled() -> Result<()> {
    use vocal_more_core::BLOCK_FRAMES;

    let temp = tempfile::tempdir()?;
    let (native, gate) = route_change_fixture(temp.path())?;
    let mut host = Host::new(
        RecordingStore::open(temp.path().join("store")).await?,
        Some(native),
        None,
    );
    let generation = host.start(request(27.0)).await?.generation;
    let result = async {
        until(&host, |h| gate.entered() && h.status().audio_discontinuity).await?;
        host.finish(generation)?;
        wait_terminal(&host, Duration::from_secs(2)).await
    }
    .await;
    gate.release();
    let done = result?;
    assert_eq!(done.phase, Phase::Failed);
    assert!(done.error.unwrap().contains("drain deadline"));
    assert!(done.audio_discontinuity && done.native_busy);
    assert_eq!(done.sealed_pcm_bytes, ((2 * BLOCK_FRAMES + 321) * 2) as u64);
    until(&host, |h| !h.status().native_busy).await?;
    host.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn route_wake_overtaking_the_first_read_preserves_queued_native_pcm() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let (native, gate) = route_change_fixture(temp.path())?;
    let mut host = Host::new(
        RecordingStore::open(temp.path().join("store")).await?,
        Some(native),
        None,
    );
    host.start(request(24.0)).await?;
    let done = wait_terminal(&host, Duration::from_secs(2)).await?;
    assert_eq!(done.phase, Phase::Completed, "{done:?}");
    assert!(done.audio_discontinuity);
    assert_eq!(
        done.sealed_pcm_bytes,
        (2 * (vocal_more_core::BLOCK_FRAMES + 321)) as u64
    );
    assert_eq!(gate.count("vm_test_creates"), 1);
    assert_eq!(gate.count("vm_test_destroys"), 1);
    host.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn reading_a_stale_native_backlog_does_not_refresh_liveness() -> Result<()> {
    use vocal_more_core::BLOCK_BYTES;

    let temp = tempfile::tempdir()?;
    let (native, gate) = route_change_fixture(temp.path())?;
    let mut host = Host::new(
        RecordingStore::open(temp.path().join("store")).await?,
        Some(native),
        None,
    );
    host.start(request(26.0)).await?;
    let done = wait_terminal(&host, Duration::from_secs(4)).await?;
    assert_eq!(done.phase, Phase::Failed);
    assert!(done.error.unwrap().contains("no PCM for 3 seconds"));
    assert!(gate.count("vm_test_reads") > 2);
    assert!(done.sealed_pcm_bytes > 0 && done.sealed_pcm_bytes < (128 * BLOCK_BYTES) as u64);
    host.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn stalled_consumer_cannot_extend_an_admitted_stop() -> Result<()> {
    stalled_consumer(false).await
}

#[tokio::test]
async fn stale_queued_pcm_cannot_hide_a_stalled_producer() -> Result<()> {
    stalled_consumer(true).await
}

async fn stalled_consumer(test_liveness: bool) -> Result<()> {
    let temp = tempfile::tempdir()?;
    let (native, gate) = route_change_fixture(temp.path())?;
    let mut host = Host::new(
        RecordingStore::open(temp.path().join("store")).await?,
        Some(native),
        None,
    );
    let generation = host.start(request(23.0)).await?.generation;
    until(&host, |h| h.status().archived_pcm_bytes > 0).await?;
    // Block this current-thread consumer while the native owner fills its FIFO
    // and stalls in the next read. The burst can only start after the first PCM.
    gate.notify("vm_test_trigger_burst");
    let burst_deadline = std::time::Instant::now() + Duration::from_secs(2);
    while !gate.entered() && std::time::Instant::now() < burst_deadline {
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(gate.entered());
    if !test_liveness {
        host.finish(generation)?;
    }
    std::thread::sleep(Duration::from_millis(if test_liveness {
        3100
    } else {
        600
    }));
    let result = wait_terminal(&host, Duration::from_millis(350)).await;
    gate.release();
    let done = result?;
    assert_eq!(done.phase, Phase::Failed);
    let reason = if test_liveness {
        "no PCM"
    } else {
        "drain deadline"
    };
    assert!(done.error.unwrap().contains(reason));
    assert_eq!(
        done.sealed_pcm_bytes,
        (24 * vocal_more_core::BLOCK_BYTES) as u64
    );
    until(&host, |h| !h.status().native_busy).await?;
    host.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn partial_drain_cleanup_discards_the_graph_even_with_success_status() -> Result<()> {
    for gain in [11.0, 12.0] {
        let temp = tempfile::tempdir()?;
        let (native, gate) = milestone_fixture(temp.path())?;
        let mut host = Host::new(
            RecordingStore::open(temp.path().join("store")).await?,
            Some(native.clone()),
            None,
        );
        for attempt in 1..=2 {
            let generation = host.start(request(gain)).await?.generation;
            until(&host, |h| h.status().pcm_bytes > 0).await?;
            assert_eq!(native.diagnostics()["warm_reused"], false);
            host.finish(generation)?;
            let status = wait_terminal(&host, Duration::from_secs(2)).await?;
            assert_eq!(status.phase, Phase::Failed);
            assert!(status.error.unwrap().contains("cleanup flags 0x07"));
            assert_eq!(native.diagnostics()["phase"], "failed");
            assert_eq!(native.diagnostics()["warm_prepared"], false);
            assert_eq!(gate.count("vm_test_creates"), attempt);
            assert_eq!(gate.count("vm_test_destroys"), attempt);
            assert!(!status.native_busy && !status.native_quarantined);
        }
        host.shutdown().await?;
    }
    Ok(())
}

#[tokio::test]
async fn prepared_graph_is_silent_and_reuse_resets_audio_and_invalidates_changed_routes()
-> Result<()> {
    let temp = tempfile::tempdir()?;
    let (native, gate) = fixture_mode(temp.path(), true)?;
    let store = RecordingStore::open(temp.path().join("store")).await?;
    let mut host = Host::new(store.clone(), Some(native.clone()), None);
    assert!(native.prepare_idle(&request(8.0).source)?);
    until(&host, |_| native.diagnostics()["warm_prepared"] == true).await?;
    assert_eq!(gate.count("vm_test_prepares"), 1);
    assert_eq!(gate.count("vm_test_starts"), 0);
    assert_eq!(
        gate.count("vm_test_reads"),
        0,
        "idle preparation captured audio"
    );
    for index in 0..2 {
        let started = std::time::Instant::now();
        let generation = host.start(request(8.0)).await?.generation;
        until(&host, |h| h.status().pcm_bytes >= 6400).await?;
        assert!(host.status().startup_timing_ms.first_pcm_ms.unwrap() < 150.0);
        println!(
            "prepared session {index}: first PCM {:?} ms, 5 blocks {:?}",
            host.status().startup_timing_ms.first_pcm_ms,
            started.elapsed()
        );
        host.finish(generation)?;
        let status = wait_terminal(&host, Duration::from_secs(2)).await?;
        assert_eq!(status.phase, Phase::Completed, "{status:?}");
        until(&host, |h| !h.status().native_busy).await?;
        assert_eq!(native.diagnostics()["last_session"]["warm_reused"], true);
        assert_eq!(native.diagnostics()["warm_prepared"], true);
        let record = status
            .recording
            .expect("sealed recording available at terminal state");
        let mut wav = hound::WavReader::open(store.directory().join(&record.filename))?;
        // Each new session starts at block 42, followed by 43, 44... . No tail
        // from the previous paused graph may leak into the next recording.
        let samples: Vec<i16> = wav
            .samples::<i16>()
            .collect::<std::result::Result<_, _>>()?;
        assert!(
            samples
                .chunks(640)
                .enumerate()
                .all(|(n, b)| b.iter().all(|s| *s == 42 + n as i16))
        );
        let reads = gate.count("vm_test_reads");
        sleep(Duration::from_millis(40)).await;
        assert_eq!(
            gate.count("vm_test_reads"),
            reads,
            "paused graph kept capturing"
        );
    }
    assert_eq!(gate.count("vm_test_creates"), 1);
    assert_eq!(gate.count("vm_test_destroys"), 0);
    assert!(gate.count("vm_test_enumerations") >= 3);
    gate.switch_route();
    let generation = host.start(request(8.0)).await?.generation;
    until(&host, |h| h.status().pcm_bytes > 0).await?;
    assert_eq!(gate.count("vm_test_creates"), 2);
    assert_eq!(gate.count("vm_test_destroys"), 1);
    assert_eq!(native.diagnostics()["warm_reused"], false);
    host.finish(generation)?;
    wait_terminal(&host, Duration::from_secs(2)).await?;
    until(&host, |h| !h.status().native_busy).await?;
    let generation = host.start(request(1.0)).await?.generation;
    until(&host, |h| h.status().pcm_bytes > 0).await?;
    assert_eq!(
        gate.count("vm_test_creates"),
        3,
        "config change reused stale DSP"
    );
    host.cancel(generation)?;
    wait_terminal(&host, Duration::from_secs(2)).await?;
    host.shutdown().await?;
    drop(host);
    drop(native);
    timeout(Duration::from_secs(2), async {
        while gate.count("vm_test_destroys") != 3 {
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await?;
    Ok(())
}

#[tokio::test]
async fn cancelled_capture_during_prepare_never_starts_late_and_shutdown_releases_graph()
-> Result<()> {
    let temp = tempfile::tempdir()?;
    let (native, gate) = fixture_mode(temp.path(), true)?;
    let mut host = Host::new(
        RecordingStore::open(temp.path().join("store")).await?,
        Some(native.clone()),
        None,
    );
    assert!(native.prepare_idle(&request(7.0).source)?);
    until(&host, |_| gate.entered()).await?;
    let generation = host.start(request(7.0)).await?.generation;
    until(&host, |h| h.status().native_busy).await?;
    let started = std::time::Instant::now();
    host.cancel(generation)?;
    assert_eq!(
        wait_terminal(&host, Duration::from_secs(2)).await?.phase,
        Phase::Cancelled
    );
    assert!(started.elapsed() < Duration::from_millis(500));
    assert!(host.start(request(1.0)).await.is_err());
    gate.release();
    until(&host, |h| !h.status().native_busy).await?;
    assert_eq!(gate.count("vm_test_starts"), 0);
    assert_eq!(gate.count("vm_test_reads"), 0);
    host.shutdown().await?;
    drop(host);
    drop(native);
    timeout(Duration::from_secs(2), async {
        while gate.count("vm_test_destroys") != 1 {
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await?;
    Ok(())
}

#[tokio::test]
async fn warm_pause_stall_and_failure_preserve_cleanup_quarantine() -> Result<()> {
    for gain in [3.0, 6.0] {
        let temp = tempfile::tempdir()?;
        let (native, gate) = fixture_mode(temp.path(), true)?;
        let mut host = Host::new(
            RecordingStore::open(temp.path().join("store")).await?,
            Some(native.clone()),
            None,
        );
        let generation = host.start(request(gain)).await?.generation;
        until(&host, |h| h.status().pcm_bytes > 0).await?;
        host.finish(generation)?;
        assert_eq!(
            wait_terminal(&host, Duration::from_secs(2)).await?.phase,
            Phase::Failed
        );
        assert!(host.status().native_busy);
        assert!(host.start(request(1.0)).await.is_err());
        assert_eq!(gate.count("vm_test_destroys"), 0);
        if gain == 3.0 {
            gate.release();
            until(&host, |h| !h.status().native_busy).await?;
            assert_eq!(gate.count("vm_test_destroys"), 1);
            assert_eq!(native.diagnostics()["warm_prepared"], false);
        } else {
            assert!(host.status().native_quarantined);
        }
        host.shutdown().await?;
    }
    Ok(())
}
fn request(gain: f32) -> StartRequest {
    StartRequest {
        source: Source::Native {
            dsp: Dsp {
                gain,
                ..Default::default()
            },
        },
        asr: None,
    }
}
async fn until(host: &Host, predicate: impl Fn(&Host) -> bool) -> Result<()> {
    timeout(Duration::from_secs(2), async {
        while !predicate(host) {
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await?;
    Ok(())
}

#[tokio::test]
async fn microphone_captures_before_slow_asr_ready_and_keeps_the_first_blocks() -> Result<()> {
    use vocal_more_core::runtime::{ExternalAsr, NetworkInput};
    let temp = tempfile::tempdir()?;
    let (native, _gate) = fixture(temp.path())?;
    let mut host = Host::new(
        RecordingStore::open(temp.path().join("store")).await?,
        Some(native),
        None,
    );
    let (sent, received) = tokio::sync::oneshot::channel();
    let asr = ExternalAsr {
        model: "slow-fixture".into(),
        audio_limit_bytes: None,
        run: Box::new(move |mut input, cancel, reporter| {
            Box::pin(async move {
                tokio::select! {
                    _ = cancel.cancelled() => anyhow::bail!("cancelled"),
                    _ = sleep(Duration::from_millis(600)) => {},
                }
                reporter.ready();
                let mut bytes = 0;
                while let Some(value) = input.recv().await {
                    match value {
                        NetworkInput::Pcm(pcm) => {
                            assert!(
                                pcm.as_chunks::<2>()
                                    .0
                                    .iter()
                                    .all(|p| i16::from_le_bytes(*p) == 42)
                            );
                            bytes += pcm.len();
                        }
                        NetworkInput::Image(_) => anyhow::bail!("unexpected screen frame"),
                        NetworkInput::Context(_) => {}
                        NetworkInput::Finish => break,
                    }
                }
                let _ = sent.send(bytes);
                Ok("fixture".into())
            })
        }),
    };
    let started = std::time::Instant::now();
    let generation = host
        .start_external(request(1.0).source, asr)
        .await?
        .generation;
    until(&host, |h| h.status().pcm_bytes > 0).await?;
    let first_pcm = started.elapsed();
    println!("600 ms handshake fixture: first PCM = {first_pcm:?}");
    assert!(
        first_pcm < Duration::from_millis(300),
        "microphone waited for ASR: {first_pcm:?}"
    );
    assert!(!host.status().asr_ready);
    until(&host, |h| h.status().pcm_bytes >= 6400).await?;
    // Finish while the connection is still starting. Its bounded queue must
    // retain all early audio and deliver Finish after the final PCM block.
    host.finish(generation)?;
    let status = wait_terminal(&host, Duration::from_secs(2)).await?;
    assert_eq!(status.phase, Phase::Completed, "{status:?}");
    assert_eq!(received.await? as u64, status.pcm_bytes);
    host.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn configured_device_and_larger_native_blocks_reach_bounded_core() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let (native, _gate) = fixture(temp.path())?;
    assert_eq!(native.list_devices()?[0]["name"], "fixture mic");
    assert_eq!(native.microphone_authorization()?, 3);
    let mut host = Host::new(
        RecordingStore::open(temp.path().join("store")).await?,
        Some(native.clone()),
        None,
    );
    let status = host
        .start(StartRequest {
            source: Source::ConfiguredNative {
                dsp: Dsp {
                    gain: 1.0,
                    ..Default::default()
                },
                device: vocal_more_core::audio::DeviceOptions {
                    input_device: Some("fixture mic".into()),
                    capture_channels: 3,
                    block_frames: 1280,
                    ..Default::default()
                },
            },
            asr: None,
        })
        .await?;
    until(&host, |h| h.status().pcm_bytes >= 5120).await?;
    assert_eq!(host.status().audio_rms, 42.0 / 32768.0);
    host.finish(status.generation)?;
    let status = wait_terminal(&host, Duration::from_secs(2)).await?;
    assert_eq!(status.phase, Phase::Completed, "{status:?}");
    assert!(status.pcm_bytes >= 5120);
    until(&host, |h| !h.status().native_busy).await?;
    let measured = native.diagnostics();
    assert_eq!(measured["phase"], "inactive");
    assert_eq!(measured["last_session"]["source_sample_rate_hz"], 48000.0);
    assert_eq!(measured["last_session"]["agc_enabled_observed"], false);
    assert_eq!(measured["last_session"]["gain_control_verified"], true);
    assert_eq!(
        measured["last_session"]["startup_timing_ms"]["first_pcm"],
        2.0
    );
    Ok(())
}

#[tokio::test]
async fn route_epoch_skips_enumeration_and_detects_channel_changes() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let (native, gate) = milestone_fixture(temp.path())?;
    let mut host = Host::new(
        RecordingStore::open(temp.path().join("store")).await?,
        Some(native.clone()),
        None,
    );
    assert!(native.prepare_idle(&request(1.0).source)?);
    until(&host, |_| native.diagnostics()["warm_prepared"] == true).await?;

    for (change, expected_creates) in [
        (None, 1),
        (Some("vm_test_switch_channels"), 2),
        (Some("vm_test_switch_route"), 3),
        (Some("vm_test_break_listener"), 4),
        (None, 4),
    ] {
        if let Some(change) = change {
            gate.notify(change);
        }
        let generation = host.start(request(1.0)).await?.generation;
        until(&host, |h| h.status().pcm_bytes > 0).await?;
        assert_eq!(gate.count("vm_test_creates"), expected_creates);
        if expected_creates < 4 {
            assert_eq!(gate.count("vm_test_enumerations"), 0);
        } else {
            assert!(gate.count("vm_test_enumerations") > 0);
        }
        host.finish(generation)?;
        assert_eq!(
            wait_terminal(&host, Duration::from_secs(2)).await?.phase,
            Phase::Completed
        );
        until(&host, |h| !h.status().native_busy).await?;
    }
    host.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn preview_stop_and_cancel_wake_the_blocked_native_read() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let (native, gate) = milestone_fixture(temp.path())?;
    let mut host = Host::new(
        RecordingStore::open(temp.path().join("store")).await?,
        Some(native.clone()),
        None,
    );
    let generation = host.start(request(9.0)).await?.generation;
    until(&host, |_| gate.count("vm_test_reads") >= 2).await?;
    native.preview_dsp(Dsp::default())?;
    until(&host, |_| {
        gate.count("vm_test_dsp_updates") == 1 && gate.count("vm_test_reads") >= 3
    })
    .await?;
    assert_eq!(gate.count("vm_test_wake_returns"), 1);
    host.finish(generation)?;
    assert_eq!(
        wait_terminal(&host, Duration::from_millis(500))
            .await?
            .phase,
        Phase::Completed
    );
    assert_eq!(gate.count("vm_test_wake_returns"), 2);
    until(&host, |h| !h.status().native_busy).await?;
    assert_eq!(native.diagnostics()["warm_prepared"], false);

    let reads = gate.count("vm_test_reads");
    let generation = host.start(request(9.0)).await?.generation;
    until(&host, |_| gate.count("vm_test_reads") >= reads + 2).await?;
    host.cancel(generation)?;
    assert_eq!(
        wait_terminal(&host, Duration::from_millis(500))
            .await?
            .phase,
        Phase::Cancelled
    );
    until(&host, |h| !h.status().native_busy).await?;
    assert_eq!(gate.count("vm_test_wake_returns"), 3);
    assert_eq!(native.diagnostics()["phase"], "inactive");
    host.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn rms_uses_native_measurement_only_for_complete_reads() -> Result<()> {
    use vocal_more_core::{BLOCK_BYTES, BLOCK_FRAMES, SAMPLE_RATE, audio::DeviceOptions};

    let temp = tempfile::tempdir()?;
    let (native, _) = milestone_fixture(temp.path())?;
    let mut host = Host::new(
        RecordingStore::open(temp.path().join("store")).await?,
        Some(native),
        None,
    );
    assert_eq!(DeviceOptions::default().block_frames as usize, BLOCK_FRAMES);
    let generation = host.start(request(1.0)).await?.generation;
    until(&host, |h| h.status().observed_pcm_bytes > 0).await?;
    let first = host.status();
    assert_eq!(first.phase, Phase::Recording);
    assert!(first.startup_timing_ms.first_pcm_ms.is_some());
    assert!((first.audio_rms - 0.01).abs() < 1e-8);
    host.finish(generation)?;
    let sealed = wait_terminal(&host, Duration::from_secs(2)).await?;
    assert_eq!(sealed.observed_pcm_bytes, sealed.archived_pcm_bytes);
    assert_eq!(sealed.observed_pcm_bytes, sealed.sealed_pcm_bytes);
    until(&host, |h| !h.status().native_busy).await?;

    let generation = host
        .start(StartRequest {
            source: Source::ConfiguredNative {
                dsp: Dsp::default(),
                device: DeviceOptions {
                    input_device: Some("fixture mic".into()),
                    capture_channels: 3,
                    block_frames: 1280,
                    ..Default::default()
                },
            },
            asr: None,
        })
        .await?
        .generation;
    until(&host, |h| {
        let status = h.status();
        status.observed_pcm_bytes >= (BLOCK_BYTES * 2) as u64
            && status.audio_rms == 0.125
            && status.last_speech_at.is_some()
    })
    .await?;
    host.finish(generation)?;
    wait_terminal(&host, Duration::from_secs(2)).await?;
    until(&host, |h| !h.status().native_busy).await?;

    let path = temp.path().join("levels.wav");
    let mut wav = hound::WavWriter::create(
        &path,
        hound::WavSpec {
            channels: 1,
            sample_rate: SAMPLE_RATE,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        },
    )?;
    for _ in 0..BLOCK_FRAMES {
        wav.write_sample(-8192i16)?;
    }
    wav.finalize()?;
    host.start(StartRequest {
        source: Source::Wav { path, paced: false },
        asr: None,
    })
    .await?;
    assert_eq!(
        wait_terminal(&host, Duration::from_secs(2))
            .await?
            .audio_rms,
        0.25
    );
    host.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn cancelled_start_is_quarantined_until_owner_destroys_handle() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let (native, gate) = fixture(temp.path())?;
    let mut host = Host::new(
        RecordingStore::open(temp.path().join("store")).await?,
        Some(native),
        None,
    );
    let generation = host.start(request(2.0)).await?.generation;
    until(&host, |_| gate.entered()).await?;
    host.cancel(generation)?;
    assert_eq!(
        wait_terminal(&host, Duration::from_secs(2)).await?.phase,
        Phase::Cancelled
    );
    assert!(host.status().native_busy);
    assert!(host.start(request(4.0)).await.is_err());
    gate.release();
    until(&host, |h| !h.status().native_busy).await?;
    let generation = host.start(request(4.0)).await?.generation;
    until(&host, |h| h.status().pcm_bytes > 0).await?;
    host.finish(generation)?;
    assert_eq!(
        wait_terminal(&host, Duration::from_secs(2)).await?.phase,
        Phase::Completed
    );
    host.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn slow_stop_and_missing_pcm_have_deadlines_and_keep_host_responsive() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let (native, gate) = fixture(temp.path())?;
    let mut host = Host::new(
        RecordingStore::open(temp.path().join("store")).await?,
        Some(native),
        None,
    );
    let generation = host.start(request(3.0)).await?.generation;
    until(&host, |h| h.status().pcm_bytes > 0).await?;
    host.finish(generation)?;
    let status = wait_terminal(&host, Duration::from_secs(2)).await?;
    assert_eq!(status.phase, Phase::Failed);
    assert!(status.native_busy);
    assert!(status.error.unwrap().contains("drain deadline"));
    gate.release();
    until(&host, |h| !h.status().native_busy).await?;
    host.start(request(5.0)).await?;
    let status = wait_terminal(&host, Duration::from_secs(5)).await?;
    assert_eq!(status.phase, Phase::Failed);
    assert!(status.error.unwrap().contains("no PCM"));
    host.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn failed_cleanup_blocks_new_capture_without_destroying_an_unproven_handle() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let (native, _gate) = fixture(temp.path())?;
    let mut host = Host::new(
        RecordingStore::open(temp.path().join("store")).await?,
        Some(native),
        None,
    );
    let generation = host.start(request(6.0)).await?.generation;
    until(&host, |h| h.status().pcm_bytes > 0).await?;
    host.finish(generation)?;
    let status = wait_terminal(&host, Duration::from_secs(2)).await?;
    assert_eq!(status.phase, Phase::Failed);
    assert!(status.native_busy && status.native_quarantined);
    assert!(
        host.start(request(4.0))
            .await
            .unwrap_err()
            .to_string()
            .contains("restart host")
    );
    let generation = host.start(StartRequest::default()).await?.generation;
    host.finish(generation)?;
    assert_eq!(
        wait_terminal(&host, Duration::from_secs(2)).await?.phase,
        Phase::Completed
    );
    host.shutdown().await?;
    Ok(())
}

#[test]
fn transliteration_uses_ascii_stack_and_overflow_paths() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let (native, gate) = fixture(temp.path())?;
    assert_eq!(
        native.transliterate("GitHub 123").as_deref(),
        Some("GitHub 123")
    );
    assert_eq!(gate.count("vm_test_transliterations"), 0);
    assert_eq!(native.transliterate("中").as_deref(), Some("zho"));
    assert_eq!(gate.count("vm_test_transliterations"), 1);
    assert_eq!(
        native.transliterate(&"中".repeat(200)),
        Some("zho".repeat(200))
    );
    assert_eq!(gate.count("vm_test_transliterations"), 3);
    Ok(())
}
