#[path = "../fixtures/wave3_paste.rs"]
mod wave3_paste;

// SPDX-License-Identifier: GPL-3.0-only
use anyhow::Result;
use serde_json::json;
use std::fs;
#[cfg(target_os = "macos")]
use tokio_util::sync::CancellationToken;
use vocal_more_backend::{history::History, wave::wav_bytes};
use vocal_more_core::recording::RecordingStore;

async fn record(history: &History, generation: u64, pcm: &[u8]) -> Result<String> {
    let mut writer = history
        .store()
        .create(generation, "qwen3.5-omni-plus-realtime")
        .await?;
    writer.append(pcm).await?;
    let record = writer.finish("completed", "raw".into(), None).await?;
    history.register(&record, "realtime_long", "en")?;
    let id = record.id.to_string();
    history.update(&id, "success", Some("整理结果"), None, None)?;
    Ok(id)
}

#[tokio::test]
async fn history_retention_restart_delete_and_late_retry_do_not_resurrect_audio() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let history = History::open(RecordingStore::open(dir.path()).await?).await?;
    let mut ids = Vec::new();
    for generation in 0..32 {
        ids.push(record(&history, generation, &[1, 0, 2, 0]).await?);
    }
    assert_eq!(history.list().len(), 30);
    assert!(history.get(&ids[0]).is_none());
    assert!(!dir.path().join(format!("{}.wav", ids[0])).exists());
    assert_eq!(history.list()[0]["id"], ids[31]);
    let deleted = &ids[5];
    history.delete(deleted)?;
    assert!(!history.update(deleted, "success", Some("late retry"), None, None)?);
    assert!(history.path("../outside").is_none());
    drop(history);
    let history = History::open(RecordingStore::open(dir.path()).await?).await?;
    assert_eq!(history.list().len(), 29);
    assert!(history.get(deleted).is_none());
    assert_eq!(history.storage_summary()["recording_count"], 29);
    Ok(())
}

#[tokio::test]
async fn repro_wave3_recovery_ignores_completed_sidecar_and_post_claim_paste_loses_prefix()
-> Result<()> {
    let dir = tempfile::tempdir()?;
    let store = RecordingStore::open(dir.path()).await?;
    let mut writer = store.create(1, "qwen3.5-omni-plus-realtime").await?;
    writer.append(&[1, 0, 2, 0]).await?;
    let transcript = "Recovered dictation transcript";
    let completed = writer.finish("completed", transcript.into(), None).await?;
    let persisted = store.get(completed.id).await?;
    assert_eq!(persisted.status, "completed");
    assert_eq!(persisted.transcript, transcript);
    drop(store);
    assert!(!dir.path().join("history.json").exists());

    let history = History::open_directory(dir.path()).await?;
    let id = completed.id.to_string();
    let row = history.get(&id).expect("missing recovered history row");
    assert!(history.path(&id).is_some());
    history.close().await?;
    assert_eq!(
        (&row["status"], &row["transcript"]),
        (&json!("success"), &json!(transcript)),
        "recovery discarded the completed sidecar status or transcript"
    );
    wave3_paste::assert_prefix_delivered_once().await
}

#[tokio::test]
async fn interrupted_core_commit_is_recovered_as_retryable_without_publishing_raw_text()
-> Result<()> {
    let dir = tempfile::tempdir()?;
    let store = RecordingStore::open(dir.path()).await?;
    let mut writer = store.create(1, "test").await?;
    writer.append(&[1, 0, 2, 0]).await?;
    writer.seal_audio().await?;
    let id = writer.id().to_string();
    drop(writer);
    drop(store);
    let history = History::open(RecordingStore::open(dir.path()).await?).await?;
    let item = history.get(&id).unwrap();
    assert_eq!(item["status"], "failed");
    assert!(item["transcript"].is_null());
    assert!(history.path(&id).is_some());
    Ok(())
}

#[tokio::test]
async fn legacy_import_copies_valid_entries_without_changing_originals() -> Result<()> {
    let original = tempfile::tempdir()?;
    let dir = tempfile::tempdir()?;
    let wav = wav_bytes(&[1, 0, 2, 0, 3, 0])?;
    fs::write(original.path().join("2026-09-10T10-00-00.wav"), &wav)?;
    let index = json!([
        {"id":"2026-09-10T10-00-00","filename":"2026-09-10T10-00-00.wav","status":"success","transcript":"原有记录","timestamp":"2026-09-10T10:00:00","language":"zh","duration_seconds":0.1},
        {"id":"escape","filename":"../outside.wav","status":"success"}
    ]).to_string();
    fs::write(original.path().join("recordings.json"), &index)?;
    let history = History::open(RecordingStore::open(dir.path()).await?).await?;
    assert_eq!(history.import_legacy(original.path())?, 1);
    assert_eq!(history.import_legacy(original.path())?, 0);
    let items = history.list();
    assert_eq!(items[0]["transcript"], "原有记录");
    assert_eq!(
        fs::read(history.path(items[0]["id"].as_str().unwrap()).unwrap())?,
        wav
    );
    history.delete("2026-09-10T10-00-00")?;
    assert_eq!(
        fs::read(original.path().join("2026-09-10T10-00-00.wav"))?,
        wav
    );
    assert_eq!(
        fs::read_to_string(original.path().join("recordings.json"))?,
        index
    );
    Ok(())
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn real_system_flac_round_trip_preserves_pcm_and_history_after_restart() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let history = History::open(RecordingStore::open(dir.path()).await?).await?;
    let pcm = (0..96000)
        .flat_map(|i| ((i % 40) as i16 * 10).to_le_bytes())
        .collect::<Vec<_>>();
    let id = record(&history, 1, &pcm).await?;
    let result = history.compact(0, 1, &CancellationToken::new()).await?;
    assert_eq!(result["compressed_count"], 1, "{result}");
    assert!(result["bytes_saved"].as_u64().unwrap() > 0);
    assert!(!dir.path().join(format!("{id}.wav")).exists());
    assert!(
        history
            .path(&id)
            .unwrap()
            .extension()
            .is_some_and(|s| s == "flac")
    );
    let mut streamed =
        vocal_more_backend::wave::WaveChunks::with_duration(&history.path(&id).unwrap(), 1)?;
    let mut streamed_pcm = Vec::new();
    while let Some(chunk) = streamed.next_chunk()? {
        streamed_pcm.extend(chunk);
    }
    assert_eq!(streamed_pcm, pcm);
    let lease = history.wav(&id, &CancellationToken::new()).await?;
    let decoded_path = lease.path.clone();
    let mut wav = hound::WavReader::open(&lease.path)?;
    let decoded = wav
        .samples::<i16>()
        .collect::<Result<Vec<_>, _>>()?
        .iter()
        .flat_map(|s| s.to_le_bytes())
        .collect::<Vec<_>>();
    assert_eq!(decoded, pcm);
    drop(wav);
    drop(lease);
    assert!(!decoded_path.exists());
    drop(history);
    let history = History::open(RecordingStore::open(dir.path()).await?).await?;
    assert_eq!(history.list().len(), 1);
    assert_eq!(history.get(&id).unwrap()["transcript"], "整理结果");
    assert_eq!(history.storage_summary()["compressed_count"], 1);
    history.delete(&id)?;
    assert!(history.list().is_empty());
    Ok(())
}

#[tokio::test]
async fn abandoned_index_write_is_removed_and_never_replayed_as_success() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let history = History::open(RecordingStore::open(dir.path()).await?).await?;
    let mut writer = history.store().create(1, "test").await?;
    writer.append(&[1, 0, 2, 0]).await?;
    writer.seal_audio().await?;
    let id = writer.id().to_string();
    drop(writer);
    let abandoned = dir.path().join(".history-prepared-stale.tmp");
    fs::write(&abandoned, b"an incomplete index")?;
    history.close().await?;
    drop(history);
    let reopened = History::open_directory(dir.path()).await?;
    let row = reopened.get(&id).unwrap();
    assert_eq!(row["status"], "failed");
    assert!(row["transcript"].is_null());
    assert!(!abandoned.exists());
    Ok(())
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn short_recording_survives_system_codec_rejection() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let history = History::open(RecordingStore::open(dir.path()).await?).await?;
    let pcm = [0_u8, 16].repeat(3200);
    let id = record(&history, 1, &pcm).await?;
    // Some macOS versions emit only an invalid FLAC header for short input.
    // Accept a future codec fix too, but never accept a truncated archive.
    history.compact(0, 1, &CancellationToken::new()).await?;
    let lease = history.wav(&id, &CancellationToken::new()).await?;
    let decoded = hound::WavReader::open(&lease.path)?
        .samples::<i16>()
        .collect::<Result<Vec<_>, _>>()?
        .into_iter()
        .flat_map(i16::to_le_bytes)
        .collect::<Vec<_>>();
    assert_eq!(decoded, pcm);
    Ok(())
}

#[tokio::test]
async fn startup_skips_indexed_sidecars_and_recovers_all_unindexed_wavs() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let history = History::open_directory(dir.path()).await?;
    let indexed = record(&history, 1, &[1, 0, 2, 0]).await?;
    history.close().await?;
    let store = history.store().clone();
    drop(history);
    let index_path = dir.path().join("history.json");
    // Whitespace that would disappear if a clean startup rewrote the index.
    let mut unchanged_index = fs::read(&index_path)?;
    unchanged_index.push(b'\n');
    fs::write(&index_path, &unchanged_index)?;
    fs::write(
        dir.path().join(format!("{indexed}.json")),
        b"unreadable sidecar",
    )?;
    drop(store);

    let history = History::open_directory(dir.path()).await?;
    assert_eq!(fs::read(&index_path)?, unchanged_index);
    assert_eq!(history.storage_summary()["stored_bytes"], 48);
    let mut indexed_pending = history.store().create(2, "test").await?;
    indexed_pending.append(&[3, 0, 4, 0]).await?;
    let pending = indexed_pending
        .finish("completed", String::new(), None)
        .await?;
    history.register(&pending, "realtime_long", "auto")?;
    let pending_sidecar = dir.path().join(format!("{}.json", pending.id));
    let mut sidecar: serde_json::Value = serde_json::from_slice(&fs::read(&pending_sidecar)?)?;
    sidecar["status"] = json!("recording");
    sidecar["pcm_bytes"] = json!(0);
    sidecar["filename"] = json!(format!("{}.wav.part", pending.id));
    fs::write(pending_sidecar, serde_json::to_vec(&sidecar)?)?;

    let mut sealed_ids = Vec::new();
    for generation in 2..5 {
        let mut writer = history.store().create(generation, "test").await?;
        writer.append(&[3, 0, 4, 0]).await?;
        writer.seal_audio().await?;
        sealed_ids.push(writer.id());
    }
    fs::remove_file(dir.path().join(format!("{}.json", sealed_ids[0])))?;

    let partial = uuid::Uuid::new_v4();
    let mut incomplete = wav_bytes(&[])?;
    incomplete.extend_from_slice(&[5, 0, 6, 0, 7]); // Crash left the old header and an odd byte.
    fs::write(dir.path().join(format!("{partial}.wav.part")), incomplete)?;
    let empty = dir
        .path()
        .join(format!("{}.wav.part", uuid::Uuid::new_v4()));
    fs::write(&empty, [])?;
    let empty_flac = dir.path().join(format!("{}.flac", uuid::Uuid::new_v4()));
    fs::write(&empty_flac, [])?;
    let quarantine = dir.path().join(".recovery-quarantine");
    fs::create_dir(&quarantine)?;
    let expired = quarantine.join("expired.wav.part");
    let recent = quarantine.join("recent.wav.part");
    fs::File::create(&expired)?
        .set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(31 * 86_400))?;
    fs::write(&recent, b"recent")?;
    let stale = dir.path().join(".tmp-crashed-compaction");
    fs::create_dir(&stale)?;
    fs::write(stale.join("encoded.flac"), b"incomplete")?;
    history.close().await?;
    drop(history);

    let history = History::open_directory(dir.path()).await?;
    assert_eq!(history.storage_summary()["stored_bytes"], 288);
    assert_eq!(history.storage_summary()["recording_count"], 6);
    for id in sealed_ids.into_iter().chain([pending.id, partial]) {
        assert_eq!(history.get(&id.to_string()).unwrap()["status"], "failed");
        assert_eq!(history.store().get(id).await?.status, "interrupted");
    }
    assert_eq!(history.get(&indexed).unwrap()["status"], "success");
    assert!(!stale.exists());
    assert!(!empty.exists());
    assert!(!empty_flac.exists());
    assert!(!expired.exists());
    assert!(recent.exists());
    Ok(())
}
