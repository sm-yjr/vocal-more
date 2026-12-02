// SPDX-License-Identifier: GPL-3.0-only
#![cfg(unix)]

use anyhow::{Context, Result, ensure};
use fs2::FileExt;
use std::{
    fs::{self, File, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant},
};
use vocal_more_core::{
    AUDIO_QUEUE_BLOCKS, BLOCK_FRAMES,
    audio::{Dsp, HelperTimeouts, NativeAudio, Source},
    recording::RecordingStore,
    runtime::{Host, Phase, StartRequest, Status, wait_terminal},
};

const HELPER: &str = env!("CARGO_BIN_EXE_vocal-more-audio-helper");
const WAIT: Duration = Duration::from_secs(3);
const PREFIX: usize = 4 * BLOCK_FRAMES;
const WITH_TAIL: usize = PREFIX + 123;
const BUFFERED_PAUSE_FRAMES: usize = (4 + AUDIO_QUEUE_BLOCKS + 8) * BLOCK_FRAMES;

struct Fixture {
    temp: tempfile::TempDir,
    library: PathBuf,
}

impl Fixture {
    fn new() -> Result<Self> {
        Self::with_flags(&[])
    }

    fn with_flags(flags: &[&str]) -> Result<Self> {
        let temp = tempfile::tempdir()?;
        let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
        let library = temp.path().join("wave4_fixture.dylib");
        let output = Command::new("cc")
            .arg(if cfg!(target_os = "macos") {
                "-dynamiclib"
            } else {
                "-shared"
            })
            .args(["-fPIC", "-pthread", "-O1", "-I"])
            .arg(manifest.join("../../../native/audio/include"))
            .arg(format!("-DFIXTURE_DIR=\"{}\"", temp.path().display()))
            .args(flags)
            .arg(manifest.join("tests/wave4_audio_helper_fixture.c"))
            .arg("-o")
            .arg(&library)
            .output()?;
        ensure!(
            output.status.success(),
            "C fixture compile failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(Self { temp, library })
    }

    fn path(&self, name: &str) -> PathBuf {
        self.temp.path().join(name)
    }

    fn mode(&self, mode: u8) -> Result<()> {
        fs::write(self.path("mode"), [mode])?;
        Ok(())
    }

    fn audio(&self) -> Result<NativeAudio> {
        self.audio_with(fixture_timeouts())
    }

    fn audio_with(&self, timeouts: HelperTimeouts) -> Result<NativeAudio> {
        NativeAudio::load_helper_with_timeouts(
            PathBuf::from(HELPER),
            self.library.clone(),
            timeouts,
        )
    }

    fn graph_lock(&self) -> Result<File> {
        Ok(OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(self.path("live-graph"))?)
    }

    fn assert_free(&self) -> Result<()> {
        let lock = self.graph_lock()?;
        FileExt::try_lock_exclusive(&lock)
            .context("a reaped helper still holds the live-graph lock")?;
        FileExt::unlock(&lock)?;
        Ok(())
    }

    fn assert_held(&self) -> Result<()> {
        let lock = self.graph_lock()?;
        let contention = FileExt::try_lock_exclusive(&lock).expect_err("expected a live graph");
        assert_eq!(contention.kind(), std::io::ErrorKind::WouldBlock);
        Ok(())
    }
}

fn fixture_timeouts() -> HelperTimeouts {
    let ci = std::env::var_os("CI").is_some();
    HelperTimeouts {
        handshake: WAIT,
        prepare: Duration::from_millis(if ci { 150 } else { 80 }),
        startup: Duration::from_millis(if ci { 500 } else { 100 }),
        drain: Duration::from_millis(if ci { 500 } else { 80 }),
        finish: Duration::from_millis(if ci { 300 } else { 80 }),
        destroy: Duration::from_millis(if ci { 150 } else { 80 }),
        query: Duration::from_millis(if ci { 250 } else { 80 }),
        shutdown: Duration::from_millis(if ci { 300 } else { 150 }),
    }
}

fn request(gain: f32) -> StartRequest {
    StartRequest {
        source: Source::Native {
            dsp: Dsp {
                gain,
                ..Dsp::default()
            },
        },
        asr: None,
    }
}

async fn until(predicate: impl Fn() -> bool) -> Result<()> {
    tokio::time::timeout(WAIT, async {
        while !predicate() {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .context("helper gate condition timed out")
}

fn pid(audio: &NativeAudio) -> u32 {
    audio.diagnostics()["helper_pid"]
        .as_u64()
        .expect("live helper PID") as u32
}

fn assert_pid_gone(pid: u32) {
    unsafe extern "C" {
        fn kill(pid: i32, signal: i32) -> i32;
    }
    // SAFETY: signal 0 checks whether the already observed local PID exists.
    let result = unsafe { kill(pid as i32, 0) };
    assert_eq!(result, -1, "helper {pid} is still alive or a zombie");
    assert_eq!(std::io::Error::last_os_error().raw_os_error(), Some(3)); // ESRCH
}

fn verify_wav(store: &RecordingStore, status: &Status, frames: usize, marker: u32) -> Result<()> {
    let recording = status.recording.as_ref().context("failed to seal WAV")?;
    assert_eq!(recording.pcm_bytes, (frames * 2) as u64);
    assert_eq!(status.pcm_bytes, (frames * 2) as u64);
    let mut wav = hound::WavReader::open(store.directory().join(&recording.filename))?;
    assert_eq!(wav.spec().sample_rate, 16_000);
    assert_eq!(wav.spec().channels, 1);
    assert_eq!(wav.spec().bits_per_sample, 16);
    let samples = wav
        .samples::<i16>()
        .collect::<std::result::Result<Vec<_>, _>>()?;
    assert_eq!(samples.len(), frames);
    for (seq, block) in samples.chunks(BLOCK_FRAMES).enumerate() {
        assert_eq!(
            block[0] as u16 as u32 | ((block[1] as u16 as u32) << 16),
            marker,
            "stale helper PCM"
        );
        assert_eq!(
            block[2], seq as i16,
            "missing, duplicated, or reordered PCM"
        );
        for (i, &sample) in block.iter().enumerate().skip(3) {
            assert_eq!(sample, (seq * 1000 + i) as i16);
        }
    }
    Ok(())
}

#[tokio::test]
async fn wave4_five_site_500_hang_gate() -> Result<()> {
    let fixture = Fixture::new()?;
    let native = fixture.audio()?;
    // Establish a healthy generation before the fault matrix.
    native.list_devices()?;
    let store = RecordingStore::open(fixture.path("recordings")).await?;
    let mut host = Host::new(store.clone(), Some(native.clone()), None);
    let mut latencies = Vec::with_capacity(500);
    let sites = [
        (b'P', "prepare", 0),
        (b'S', "start/resume", 0),
        (b'A', "pause/begin_drain", PREFIX),
        (b'J', "join/finish_drain", WITH_TAIL),
        (b'D', "destroy", WITH_TAIL),
    ];
    let mut expected_hangs = String::new();
    let mut fault_wavs = 0;

    for (mode, name, partial) in sites {
        for iteration in 0..100 {
            let old = native.diagnostics()["helper_generation"].as_u64().unwrap();
            let old_pid = pid(&native);
            fixture.mode(mode)?;
            if mode == b'P' {
                assert!(native.prepare_idle(&request(2.0).source)?);
            } else {
                let session = host.start(request(1.0)).await?.generation;
                if matches!(mode, b'A' | b'J') {
                    until(|| host.status().pcm_bytes == (PREFIX * 2) as u64).await?;
                    fixture.assert_held()?;
                    host.finish(session)?;
                }
                let status = wait_terminal(&host, WAIT).await?;
                assert_eq!(status.phase, Phase::Failed, "{name} iteration {iteration}");
                assert!(
                    status.error.as_deref().unwrap().contains(name),
                    "{:?}",
                    status.error
                );
                if partial > 0 {
                    verify_wav(&store, &status, partial, old_pid)?;
                    let range = &native.diagnostics()["helper_last_fault_pcm"];
                    assert_eq!(range["generation"], old);
                    assert_eq!(range["last_seq"], if partial == PREFIX { 3 } else { 4 });
                    assert_eq!(range["start_sample"], 0);
                    assert_eq!(range["end_sample"], partial);
                    fault_wavs += 1;
                } else {
                    assert_eq!(status.pcm_bytes, 0);
                }
            }
            until(|| native.diagnostics()["helper_restart_count"] == latencies.len() + 1).await?;
            let fault = native.diagnostics();
            assert_eq!(fault["helper_generation"], old);
            assert_eq!(fault["helper_pid"], serde_json::Value::Null);
            assert!(
                fault["helper_last_recovery_reason"]
                    .as_str()
                    .unwrap()
                    .contains(name),
                "{fault}"
            );
            assert!(!native.busy());
            assert!(!native.quarantined());
            assert_pid_gone(old_pid);
            fixture.assert_free()?;
            expected_hangs.push_str(&format!("{} {old_pid}\n", char::from(mode)));
            assert_eq!(fs::read_to_string(fixture.path("hangs"))?, expected_hangs);

            fixture.mode(b'H')?;
            let session = host.start(request(1.0)).await?.generation;
            until(|| host.status().pcm_bytes == (PREFIX * 2) as u64).await?;
            let recovered = native.diagnostics();
            assert_eq!(recovered["helper_generation"], old + 1);
            assert_eq!(recovered["helper_stale_frames_dropped"], 0);
            let new_pid = pid(&native);
            let latency = recovered["helper_last_recovery_to_first_pcm_ms"]
                .as_f64()
                .context("missing recovery-to-first-PCM timing")?;
            latencies.push(latency);
            fixture.assert_held()?;
            host.finish(session)?;
            let status = wait_terminal(&host, WAIT).await?;
            assert_eq!(status.phase, Phase::Completed, "{:?}", status.error);
            verify_wav(&store, &status, WITH_TAIL, new_pid)?;
            assert_eq!(native.diagnostics()["warm_prepared"], true);
        }
    }

    assert_eq!(latencies.len(), 500);
    assert_eq!(fault_wavs, 300);
    assert!(
        !fixture.path("overlap").exists(),
        "fixture observed two live native graphs"
    );
    latencies.sort_by(f64::total_cmp);
    let percentile = |p: usize| latencies[(latencies.len() * p).div_ceil(100) - 1];
    eprintln!(
        "Wave 4 gate: 500 hangs (prepare=100 start=100 pause=100 join=100 destroy=100), main-app restarts=0 dual live graphs=0 stale PCM=0 partial WAVs={fault_wavs}; recovery ms p50={:.3} p95={:.3} p99={:.3}",
        percentile(50),
        percentile(95),
        percentile(99)
    );
    assert!(percentile(99) <= 3_000.0);
    host.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn last_owner_drop_reaps_a_warm_graph() -> Result<()> {
    let fixture = Fixture::new()?;
    let audio = fixture.audio()?;
    assert!(audio.prepare_idle(&request(1.0).source)?);
    until(|| audio.diagnostics()["warm_prepared"] == true).await?;
    let child_pid = pid(&audio);
    fixture.assert_held()?;
    let other = audio.clone();
    drop(audio);
    assert_eq!(pid(&other), child_pid);
    fixture.assert_held()?;
    drop(other);
    assert_pid_gone(child_pid);
    fixture.assert_free()?;
    assert_eq!(
        fs::read_to_string(fixture.path("destroyed"))?,
        format!("D {child_pid}\n")
    );
    Ok(())
}

#[tokio::test]
async fn control_reader_wakes_a_blocked_native_read_for_dsp_stop_and_cancel() -> Result<()> {
    let fixture = Fixture::new()?;
    fixture.mode(b'W')?;
    let audio = fixture.audio()?;
    let store = RecordingStore::open(fixture.path("recordings")).await?;
    let mut host = Host::new(store.clone(), Some(audio.clone()), None);
    let first = host.start(request(1.0)).await?.generation;
    until(|| fixture.path("reading").exists()).await?;
    audio.preview_dsp(Dsp {
        gain: 2.0,
        ..Dsp::default()
    })?;
    until(|| fixture.path("dsp").exists()).await?;
    host.finish(first)?;
    let completed = wait_terminal(&host, WAIT).await?;
    assert_eq!(completed.phase, Phase::Completed, "{:?}", completed.error);
    verify_wav(&store, &completed, WITH_TAIL, pid(&audio))?;
    assert_eq!(audio.diagnostics()["warm_prepared"], false);
    fs::remove_file(fixture.path("reading"))?;
    let second = host.start(request(1.0)).await?.generation;
    until(|| fixture.path("reading").exists()).await?;
    host.cancel(second)?;
    assert_eq!(wait_terminal(&host, WAIT).await?.phase, Phase::Cancelled);
    until(|| !audio.busy()).await?;
    assert_eq!(
        fs::read_to_string(fixture.path("wakes"))?.lines().count(),
        3
    );
    assert_eq!(audio.diagnostics()["helper_restart_count"], 0);
    host.shutdown().await?;
    fixture.assert_free()?;
    Ok(())
}

#[tokio::test]
async fn query_hang_and_unexpected_process_exit_self_heal() -> Result<()> {
    let fixture = Fixture::new()?;
    let audio = fixture.audio()?;
    audio.list_devices()?;
    let prev = pid(&audio);
    fixture.mode(b'L')?;
    assert!(
        audio
            .list_devices()
            .unwrap_err()
            .to_string()
            .contains("list_devices")
    );
    assert_pid_gone(prev);
    fixture.mode(b'H')?;
    assert_eq!(audio.list_devices()?[0]["name"], "Wave 4 fixture");
    assert_eq!(audio.microphone_authorization()?, 3);
    assert_eq!(
        audio.transliterate("中文").as_deref(),
        Some("fixture transliteration")
    );
    let prev = pid(&audio);
    fixture.mode(b'E')?;
    let store = RecordingStore::open(fixture.path("recordings")).await?;
    let mut host = Host::new(store.clone(), Some(audio.clone()), None);
    host.start(request(1.0)).await?;
    assert_eq!(wait_terminal(&host, WAIT).await?.phase, Phase::Failed);
    assert_pid_gone(prev);
    assert_eq!(audio.diagnostics()["helper_restart_count"], 2);
    assert!(!audio.quarantined());
    fixture.assert_free()?;
    fixture.mode(b'H')?;
    let session = host.start(request(1.0)).await?.generation;
    until(|| host.status().pcm_bytes == (PREFIX * 2) as u64).await?;
    host.finish(session)?;
    let status = wait_terminal(&host, WAIT).await?;
    assert_eq!(status.phase, Phase::Completed);
    verify_wav(&store, &status, WITH_TAIL, pid(&audio))?;
    host.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn stdin_eof_exits_even_during_a_wedged_prepare() -> Result<()> {
    let fixture = Fixture::new()?;
    fixture.mode(b'V')?;
    let mut child = Command::new(HELPER)
        .arg("--library")
        .arg(&fixture.library)
        .args(["--generation", "1"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    let mut input = child.stdin.take().unwrap();
    let payload = serde_json::json!({"Prepare": [Dsp::default(), null]});
    let mut frame = vec![1];
    for field in [1u64, 0, 1] {
        frame.extend(field.to_le_bytes());
    }
    serde_json::to_writer(&mut frame, &payload)?;
    input.write_all(&(frame.len() as u32).to_le_bytes())?;
    input.write_all(&frame)?;
    until(|| fixture.path("hangs").exists()).await?;
    fixture.assert_held()?;
    drop(input);
    let deadline = std::time::Instant::now() + WAIT;
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if std::time::Instant::now() >= deadline {
            let _ = child.kill();
            child.wait()?;
            anyhow::bail!("helper remained alive after parent stdin EOF");
        }
        tokio::time::sleep(Duration::from_millis(2)).await;
    };
    assert!(status.success(), "{status}");
    assert_eq!(
        fs::read_to_string(fixture.path("hangs"))?,
        format!("V {}\n", child.id())
    );
    assert_pid_gone(child.id());
    fixture.assert_free()?;
    Ok(())
}

#[test]
#[cfg(target_os = "macos")]
fn real_dylib_device_round_trip_without_starting_capture() -> Result<()> {
    let library = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../../.build/native/libvocal_more_audio.dylib");
    if !library.is_file() {
        eprintln!("real audio helper round-trip skipped: .build/native library unavailable");
        return Ok(());
    }
    let audio = NativeAudio::load_helper(PathBuf::from(HELPER), library)?;
    assert_eq!(audio.diagnostics()["helper_pid"], serde_json::Value::Null);
    let devices = audio.list_devices()?;
    let child_pid = pid(&audio);
    assert_eq!(audio.diagnostics()["abi_version"], 2);
    let authorization = audio.microphone_authorization()?;
    assert!(devices.is_array(), "{devices}");
    assert!((0..=3).contains(&authorization));
    assert!(!audio.busy());
    eprintln!(
        "real dylib: ABI 2, authorization {authorization}, {} devices enumerated",
        devices.as_array().unwrap().len()
    );
    audio.shutdown();
    assert_pid_gone(child_pid);
    Ok(())
}

fn until_synchronous(predicate: impl Fn() -> bool) -> Result<()> {
    let deadline = Instant::now() + WAIT;
    while !predicate() {
        ensure!(Instant::now() < deadline, "fixture barrier timed out");
        std::thread::sleep(Duration::from_millis(1));
    }
    Ok(())
}

async fn verify_buffered_pause_cancellation(quit: bool) -> Result<()> {
    let fixture = Fixture::new()?;
    fixture.mode(b'B')?;
    let audio = fixture.audio()?;
    let store = RecordingStore::open(fixture.path("recordings")).await?;
    let mut host = Host::new(store.clone(), Some(audio.clone()), None);
    let session = host.start(request(1.0)).await?.generation;
    until(|| host.status().pcm_bytes == (PREFIX * 2) as u64).await?;
    let child_pid = pid(&audio);

    // Freeze Core's current-thread runtime, but let the native owner and IPC
    // threads fill the Core FIFO and place the remaining complete blocks in IPC.
    fs::write(fixture.path("release-burst"), [])?;
    let expected_hang = format!("B {child_pid}\n");
    until_synchronous(|| {
        fs::read_to_string(fixture.path("hangs")).is_ok_and(|text| text == expected_hang)
    })?;
    assert_eq!(fs::read_to_string(fixture.path("hangs"))?, expected_hang);
    host.finish(session)?;
    until_synchronous(|| audio.diagnostics()["helper_restart_count"] == 1)?;
    assert_pid_gone(child_pid);
    let relayed = audio.diagnostics()["helper_received_pcm"]["end_sample"]
        .as_u64()
        .unwrap();
    assert!(relayed >= ((4 + AUDIO_QUEUE_BLOCKS) * BLOCK_FRAMES) as u64);
    assert!(
        relayed < BUFFERED_PAUSE_FRAMES as u64,
        "expected PCM still buffered in IPC"
    );

    let status = if quit {
        let status = host.subscribe().context("missing active status")?;
        tokio::time::timeout(WAIT, host.shutdown()).await??;
        status.borrow().clone()
    } else {
        host.cancel(session)?;
        wait_terminal(&host, WAIT).await?
    };
    assert_eq!(status.phase, Phase::Cancelled, "{:?}", status.error);
    assert!(status.transcript.is_empty());
    verify_wav(&store, &status, BUFFERED_PAUSE_FRAMES, child_pid)?;
    let diagnostics = audio.diagnostics();
    assert_eq!(
        diagnostics["helper_last_fault_pcm"]["end_sample"],
        BUFFERED_PAUSE_FRAMES
    );
    assert_eq!(diagnostics["helper_handoff_error"], serde_json::Value::Null);
    fixture.assert_free()?;
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn cancel_during_pause_recovery_seals_every_ipc_buffered_sample() -> Result<()> {
    verify_buffered_pause_cancellation(false).await
}

#[tokio::test(flavor = "current_thread")]
async fn quit_during_pause_recovery_seals_every_ipc_buffered_sample() -> Result<()> {
    verify_buffered_pause_cancellation(true).await
}

#[tokio::test]
async fn first_handshake_hang_does_not_fail_load_and_next_capture_recovers() -> Result<()> {
    let fixture = Fixture::new()?;
    fixture.mode(b'I')?;
    let audio = fixture.audio_with(HelperTimeouts {
        handshake: Duration::from_millis(500),
        ..fixture_timeouts()
    })?;
    assert_eq!(audio.diagnostics()["helper_generation"], 0);
    assert_eq!(audio.diagnostics()["helper_pid"], serde_json::Value::Null);
    assert!(!fixture.path("hangs").exists());
    assert_eq!(audio.microphone_authorization()?, 3);

    let store = RecordingStore::open(fixture.path("recordings")).await?;
    let mut host = Host::new(store.clone(), Some(audio.clone()), None);
    host.start(request(1.0)).await?;
    until(|| fixture.path("hangs").exists()).await?;
    let failed_pid = pid(&audio);
    let failed = wait_terminal(&host, WAIT).await?;
    assert_eq!(failed.phase, Phase::Failed);
    assert!(
        failed
            .error
            .as_deref()
            .unwrap()
            .contains("startup handshake")
    );
    assert_pid_gone(failed_pid);
    assert!(!audio.busy());
    assert!(!audio.quarantined());

    fixture.mode(b'H')?;
    let session = host.start(request(1.0)).await?.generation;
    until(|| host.status().pcm_bytes == (PREFIX * 2) as u64).await?;
    host.finish(session)?;
    let recovered = wait_terminal(&host, WAIT).await?;
    assert_eq!(recovered.phase, Phase::Completed);
    assert_eq!(audio.diagnostics()["helper_generation"], 2);
    verify_wav(&store, &recovered, WITH_TAIL, pid(&audio))?;
    host.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn permission_lookup_never_waits_behind_wedged_enumeration() -> Result<()> {
    for (flags, expected) in [(&[][..], Some(3)), (&["-DWITHOUT_AUTH"][..], None)] {
        let fixture = Fixture::with_flags(flags)?;
        fixture.mode(b'L')?;
        let audio = fixture.audio_with(HelperTimeouts {
            query: Duration::from_millis(700),
            ..fixture_timeouts()
        })?;
        let query_audio = audio.clone();
        let enumeration = tokio::task::spawn_blocking(move || query_audio.list_devices());
        until(|| fixture.path("hangs").exists()).await?;
        let wedged_pid = pid(&audio);

        let start = Instant::now();
        let result = audio.microphone_authorization();
        let elapsed = start.elapsed();
        eprintln!(
            "TCC status with wedged enumeration (symbol available={}): {elapsed:?}",
            expected.is_some()
        );
        assert!(
            elapsed < Duration::from_millis(50),
            "permission lookup blocked: {elapsed:?}"
        );
        assert!(
            !enumeration.is_finished(),
            "enumeration must still be wedged"
        );
        assert_eq!(result.ok(), expected);

        let error = enumeration.await?.unwrap_err();
        assert!(error.to_string().contains("list_devices"));
        assert_pid_gone(wedged_pid);
        fixture.mode(b'H')?;
        assert_eq!(audio.list_devices()?[0]["name"], "Wave 4 fixture");
        assert_eq!(audio.diagnostics()["helper_generation"], 2);
    }
    Ok(())
}
