// SPDX-License-Identifier: GPL-3.0-only
//! Frontend-compatible history backed by streamed core recordings.
use crate::persistence::atomic_write_limited;
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    fs,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, mpsc},
    time::Duration,
};
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;
use vocal_more_core::recording::{Recording, RecordingStore};

#[cfg(target_os = "macos")]
mod flac;

const HISTORY_LIMIT: usize = 30;
const MAX_INDEX_BYTES: u64 = 32 * 1024 * 1024;

#[derive(Clone, Default, Serialize, Deserialize)]
struct Index {
    schema_version: u32,
    recordings: Vec<Value>,
    #[serde(default)]
    deleted: HashSet<String>,
    #[serde(skip)]
    storage: StorageSummary,
}

#[derive(Clone, Default)]
struct StorageSummary {
    stored: u64,
    original: u64,
    compressed: usize,
}

impl Index {
    fn refresh_storage(&mut self) {
        self.storage = StorageSummary::default();
        for row in &self.recordings {
            let stored = row["stored_bytes"].as_u64().unwrap_or_default();
            self.storage.stored += stored;
            self.storage.original += row["original_bytes"].as_u64().unwrap_or(stored).max(stored);
            self.storage.compressed += usize::from(row["storage_format"] == "flac");
        }
    }

    fn trim(&mut self, pinned: &HashSet<String>) {
        while self.recordings.len() > HISTORY_LIMIT {
            let oldest = self.recordings.iter().position(|r| {
                r["status"] != "pending" && r["id"].as_str().is_some_and(|id| !pinned.contains(id))
            });
            let Some(oldest) = oldest else { break };
            if let Some(id) = self.recordings.remove(oldest)["id"].as_str() {
                self.deleted.insert(id.into());
            }
        }
        self.refresh_storage();
    }
}

#[derive(Clone, Debug)]
pub(crate) struct SaveFailure {
    pub generation: Option<u64>,
    pub recording_id: Option<String>,
    pub message: String,
}

type WriteResult = std::result::Result<(), String>;
type Receipt = mpsc::Receiver<WriteResult>;

enum Publication {
    Write {
        store: RecordingStore,
        index: Arc<Index>,
        pending: Option<PendingWrite>,
        recording: Option<(Option<u64>, String)>,
        remove_source: Option<PathBuf>,
        reply: mpsc::Sender<WriteResult>,
    },
    Flush(mpsc::Sender<WriteResult>),
}

struct Publisher {
    sender: Mutex<Option<mpsc::Sender<Publication>>>,
    worker: tokio::sync::Mutex<PublisherWorker>,
    errors: Arc<Mutex<Vec<String>>>,
    failures: broadcast::Sender<SaveFailure>,
    pending: PendingWrites,
}

type PendingWrites = Arc<Mutex<HashMap<String, usize>>>;

struct PendingWrite {
    id: String,
    pending: PendingWrites,
}

impl Drop for PendingWrite {
    fn drop(&mut self) {
        let mut pending = self.pending.lock().unwrap();
        if let Some(count) = pending.get_mut(&self.id) {
            *count -= 1;
            if *count == 0 {
                pending.remove(&self.id);
            }
        }
    }
}

struct PublisherWorker {
    thread: Option<std::thread::JoinHandle<()>>,
    join: Option<tokio::task::JoinHandle<WriteResult>>,
}

impl Publisher {
    fn new(state: Arc<Mutex<Arc<Index>>>) -> Result<Self> {
        let (sender, receiver) = mpsc::channel();
        let errors = Arc::new(Mutex::new(Vec::new()));
        let (failures, _) = broadcast::channel(128);
        let worker_errors = errors.clone();
        let worker_failures = failures.clone();
        let runtime = tokio::runtime::Handle::current();
        let worker = std::thread::Builder::new()
            .name("vocal-more-history".into())
            .spawn(move || {
                let mut cleaned = HashSet::new();
                let mut obsolete_sources = HashSet::new();
                for publication in receiver {
                    match publication {
                        Publication::Write {
                            store,
                            index,
                            pending,
                            recording,
                            remove_source,
                            reply,
                        } => {
                            obsolete_sources.extend(remove_source);
                            let result = (|| -> Result<()> {
                                let _timing =
                                    vocal_more_core::diagnostics::Timing::new("history_index");
                                atomic_write_limited(
                                    &store.directory().join("history.json"),
                                    &serde_json::to_vec(index.as_ref())?,
                                    MAX_INDEX_BYTES,
                                )?;
                                cleaned.retain(|id| index.deleted.contains(id));
                                for id in &index.deleted {
                                    if !safe_basename(id) || cleaned.contains(id) {
                                        continue;
                                    }
                                    if let Ok(uuid) = id.parse() {
                                        runtime.block_on(store.wait_for_commit(uuid));
                                    }
                                    for suffix in [".wav", ".flac", ".json"] {
                                        remove_if_present(
                                            &store.directory().join(format!("{id}{suffix}")),
                                        )?;
                                    }
                                    cleaned.insert(id.clone());
                                    let mut state = state.lock().unwrap();
                                    Arc::make_mut(&mut state).deleted.remove(id);
                                }
                                let mut cleanup_error = None;
                                obsolete_sources.retain(|source| {
                                    if let Err(error) = remove_if_present(source) {
                                        cleanup_error.get_or_insert(error);
                                        true
                                    } else {
                                        false
                                    }
                                });
                                if let Some(error) = cleanup_error {
                                    return Err(error);
                                }
                                Ok(())
                            })()
                            .map_err(|error| format!("{error:#}"));
                            if let Err(message) = &result {
                                let (generation, recording_id) = recording
                                    .map_or((None, None), |(generation, id)| {
                                        (generation, Some(id))
                                    });
                                worker_errors.lock().unwrap().push(message.clone());
                                let _ = worker_failures.send(SaveFailure {
                                    generation,
                                    recording_id,
                                    message: message.clone(),
                                });
                            }
                            drop(pending);
                            drop(store);
                            let _ = reply.send(result);
                        }
                        Publication::Flush(reply) => {
                            let errors = worker_errors.lock().unwrap();
                            let _ = reply.send(if errors.is_empty() {
                                Ok(())
                            } else {
                                Err(errors.join("; "))
                            });
                        }
                    }
                }
            })?;
        Ok(Self {
            sender: Mutex::new(Some(sender)),
            worker: tokio::sync::Mutex::new(PublisherWorker {
                thread: Some(worker),
                join: None,
            }),
            errors,
            failures,
            pending: Arc::default(),
        })
    }

    fn send(&self, publication: Publication) -> Result<()> {
        self.sender
            .lock()
            .unwrap()
            .as_ref()
            .context("history publisher is closed")?
            .send(publication)
            .map_err(|_| anyhow::anyhow!("history publisher stopped"))
    }
}

fn remove_if_present(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        result => Ok(result?),
    }
}

fn wait_for_write(receipt: Receipt) -> Result<()> {
    receipt
        .recv()
        .context("history publisher stopped")?
        .map_err(anyhow::Error::msg)
}

#[derive(Clone)]
pub struct History {
    store: RecordingStore,
    state: Arc<Mutex<Arc<Index>>>,
    archive: Arc<tokio::sync::Mutex<()>>,
    pinned: Arc<Mutex<HashSet<String>>>,
    publisher: Arc<Publisher>,
}

impl History {
    pub async fn open_directory(dir: impl AsRef<Path>) -> Result<Self> {
        let (store, (index, dirty), recovered) = RecordingStore::open_indexed(dir, |dir| {
            let (index, dirty) = Self::load_index(dir)?;
            let accounted = Self::accounted(&index);
            Ok(((index, dirty), accounted))
        })
        .await?;
        Self::open_recovered(store, index, dirty, recovered).await
    }

    pub async fn open(store: RecordingStore) -> Result<Self> {
        let (index, dirty) = Self::load_index(store.directory())?;
        let recovered = store.list_unindexed(&Self::accounted(&index)).await?;
        Self::open_recovered(store, index, dirty, recovered).await
    }

    fn accounted(index: &Index) -> HashSet<String> {
        index
            .deleted
            .iter()
            .cloned()
            .chain(
                index
                    .recordings
                    .iter()
                    .filter(|r| r["status"] != "pending")
                    .filter_map(|r| r["id"].as_str().map(str::to_owned)),
            )
            .collect()
    }

    fn load_index(dir: &Path) -> Result<(Index, bool)> {
        let path = dir.join("history.json");
        let mut index = match fs::symlink_metadata(&path) {
            Ok(meta) => {
                ensure!(
                    meta.is_file() && meta.len() <= MAX_INDEX_BYTES,
                    "invalid history index file"
                );
                let index: Index = serde_json::from_slice(&fs::read(path)?)
                    .context("invalid Rust history index")?;
                ensure!(index.schema_version == 1, "unsupported history schema");
                index
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok((
                    Index {
                        schema_version: 1,
                        ..Default::default()
                    },
                    true,
                ));
            }
            Err(error) => return Err(error.into()),
        };
        let mut dirty = !index.deleted.is_empty();
        index.recordings.retain_mut(|row| {
            let file = row["filename"].as_str().unwrap_or("");
            if !row["id"]
                .as_str()
                .is_some_and(|id| !index.deleted.contains(id))
                || !safe_basename(file)
                || !(file.ends_with(".wav") || file.ends_with(".flac"))
            {
                dirty = true;
                return false;
            }
            let Ok(meta) = fs::symlink_metadata(dir.join(file)) else {
                dirty = true;
                return false;
            };
            if !meta.is_file() || meta.len() == 0 {
                dirty = true;
                return false;
            }
            let format = if file.ends_with(".flac") {
                "flac"
            } else {
                "wav"
            };
            let stored = meta.len();
            let original = if format == "flac" {
                row["original_bytes"].as_u64().unwrap_or(stored).max(stored)
            } else {
                stored
            };
            for (key, value) in [
                ("stored_bytes", json!(stored)),
                ("original_bytes", json!(original)),
                ("storage_format", json!(format)),
            ] {
                if row[key] != value {
                    row[key] = value;
                    dirty = true;
                }
            }
            true
        });
        Ok((index, dirty))
    }

    async fn open_recovered(
        store: RecordingStore,
        mut index: Index,
        mut dirty: bool,
        recovered: Vec<Recording>,
    ) -> Result<Self> {
        for id in index.deleted.drain().filter(|id| safe_basename(id)) {
            for suffix in [".wav", ".flac", ".json"] {
                remove_if_present(&store.directory().join(format!("{id}{suffix}")))?;
            }
        }
        // Clean up duplicate audio left if a previous run crashed mid-archival
        // between renaming the FLAC and unlinking the superseded WAV (or vice versa).
        for row in &index.recordings {
            let (Some(id), Some(filename)) = (row["id"].as_str(), row["filename"].as_str()) else {
                continue;
            };
            if !safe_basename(id) {
                continue;
            }
            if filename.ends_with(".flac") {
                let _ = remove_if_present(&store.directory().join(format!("{id}.wav")));
            } else if filename.ends_with(".wav") {
                let _ = remove_if_present(&store.directory().join(format!("{id}.flac")));
            }
        }
        for record in recovered {
            let id = record.id.to_string();
            if index.recordings.iter().any(|row| row["id"] == id) {
                continue;
            }
            let Some(size) = Self::recording_path(&store, &record.filename)
                .and_then(|p| fs::metadata(p).ok())
                .filter(|m| m.is_file() && m.len() > 44)
                .map(|m| m.len())
            else {
                continue;
            };
            if record.pcm_bytes == 0 {
                continue;
            }
            if Self::push_registration(&mut index, &record, "realtime_long", "auto", None) {
                let row = index
                    .recordings
                    .iter_mut()
                    .find(|row| row["id"] == id)
                    .unwrap();
                row["status"] = json!("failed");
                row["error"] = json!("Previous processing was interrupted");
                row["stored_bytes"] = json!(size);
                row["original_bytes"] = json!(size);
                dirty = true;
            }
        }
        for row in &mut index.recordings {
            if row["status"] == "pending" {
                row["status"] = json!("failed");
                row["error"] = json!("Previous processing was interrupted");
                dirty = true;
            }
        }
        if index.recordings.len() > HISTORY_LIMIT {
            dirty = true;
        }
        index.trim(&HashSet::new());
        let index = Arc::new(index);
        let state = Arc::new(Mutex::new(index.clone()));
        let history = Self {
            publisher: Arc::new(Publisher::new(state.clone())?),
            store,
            state,
            archive: Arc::new(tokio::sync::Mutex::new(())),
            pinned: Arc::new(Mutex::new(HashSet::new())),
        };
        if dirty {
            let receipt = history.publish(index, None, None)?;
            tokio::task::spawn_blocking(move || wait_for_write(receipt)).await??;
        }
        Ok(history)
    }

    pub fn store(&self) -> &RecordingStore {
        &self.store
    }
    pub fn list(&self) -> Vec<Value> {
        let mut items = self.state.lock().unwrap().recordings.clone();
        let pending = self.publisher.pending.lock().unwrap();
        for item in &mut items {
            if item["id"]
                .as_str()
                .is_some_and(|id| pending.contains_key(id))
            {
                item["save_pending"] = json!(true);
            }
        }
        items.reverse();
        items
    }

    pub fn get(&self, id: &str) -> Option<Value> {
        self.state
            .lock()
            .unwrap()
            .recordings
            .iter()
            .find(|row| row["id"] == id)
            .cloned()
    }

    pub fn pin(&self, id: &str) {
        self.pinned.lock().unwrap().insert(id.into());
    }
    pub fn unpin(&self, id: &str) {
        self.pinned.lock().unwrap().remove(id);
    }

    fn path_for(&self, filename: &str) -> Option<PathBuf> {
        Self::recording_path(&self.store, filename)
    }

    fn recording_path(store: &RecordingStore, filename: &str) -> Option<PathBuf> {
        if !safe_basename(filename) || !(filename.ends_with(".wav") || filename.ends_with(".flac"))
        {
            return None;
        }
        let path = store.directory().join(filename);
        if fs::symlink_metadata(&path).is_ok_and(|m| m.file_type().is_symlink()) {
            return None;
        }
        Some(path)
    }
    pub fn path(&self, id: &str) -> Option<PathBuf> {
        let item = self.get(id)?;
        self.path_for(item["filename"].as_str()?)
            .filter(|p| p.is_file())
    }
    // Mutations enqueue their snapshot while holding the index lock, then replace
    // the in-memory index. The worker owns every on-disk index replacement.
    fn publish(
        &self,
        index: Arc<Index>,
        recording: Option<(Option<u64>, String)>,
        remove_source: Option<PathBuf>,
    ) -> Result<Receipt> {
        let (reply, receipt) = mpsc::channel();
        let pending = recording.as_ref().map(|(_, id)| {
            *self
                .publisher
                .pending
                .lock()
                .unwrap()
                .entry(id.clone())
                .or_default() += 1;
            PendingWrite {
                id: id.clone(),
                pending: self.publisher.pending.clone(),
            }
        });
        self.publisher.send(Publication::Write {
            store: self.store.clone(),
            index,
            pending,
            recording,
            remove_source,
            reply,
        })?;
        Ok(receipt)
    }

    pub(crate) fn subscribe_failures(&self) -> broadcast::Receiver<SaveFailure> {
        self.publisher.failures.subscribe()
    }

    pub async fn flush(&self) -> Result<()> {
        let (reply, receipt) = mpsc::channel();
        self.publisher.send(Publication::Flush(reply))?;
        tokio::task::spawn_blocking(move || wait_for_write(receipt)).await?
    }

    pub async fn close(&self) -> Result<()> {
        let mut worker = self.publisher.worker.lock().await;
        if let Some(thread) = worker.thread.take() {
            self.publisher.sender.lock().unwrap().take();
            worker.join = Some(tokio::task::spawn_blocking(move || {
                thread
                    .join()
                    .map_err(|_| "history publisher panicked".into())
            }));
        }
        if let Some(join) = &mut worker.join {
            let failure = match join.await {
                Ok(result) => result.err(),
                Err(error) => Some(error.to_string()),
            };
            if let Some(failure) = failure {
                self.publisher.errors.lock().unwrap().push(failure);
            }
            worker.join = None;
        }
        let errors = self.publisher.errors.lock().unwrap();
        ensure!(
            errors.is_empty(),
            "history save failed: {}",
            errors.join("; ")
        );
        Ok(())
    }

    pub fn register(&self, record: &Recording, mode: &str, language: &str) -> Result<()> {
        if let Some(receipt) = self.queue_registration(record, mode, language, None, None)? {
            wait_for_write(receipt)?;
        }
        Ok(())
    }

    pub fn register_completed(
        &self,
        record: &Recording,
        mode: &str,
        language: &str,
        transcript: &str,
        billing: Value,
    ) -> Result<()> {
        if let Some(receipt) =
            self.queue_registration(record, mode, language, Some((transcript, billing)), None)?
        {
            wait_for_write(receipt)?;
        }
        Ok(())
    }

    pub(crate) fn queue_registration(
        &self,
        record: &Recording,
        mode: &str,
        language: &str,
        result: Option<(&str, Value)>,
        generation: Option<u64>,
    ) -> Result<Option<Receipt>> {
        let mut index = self.state.lock().unwrap();
        if !self
            .path_for(&record.filename)
            .is_some_and(|path| path.is_file())
        {
            return Ok(None);
        }
        let Some(next) = Self::registration(
            &index,
            &self.pinned.lock().unwrap(),
            record,
            mode,
            language,
            result,
        ) else {
            return Ok(None);
        };
        let next = Arc::new(next);
        let receipt = self.publish(
            next.clone(),
            Some((generation, record.id.to_string())),
            None,
        )?;
        *index = next;
        Ok(Some(receipt))
    }

    fn registration(
        index: &Index,
        pinned: &HashSet<String>,
        record: &Recording,
        mode: &str,
        language: &str,
        result: Option<(&str, Value)>,
    ) -> Option<Index> {
        let mut next = index.clone();
        Self::push_registration(&mut next, record, mode, language, result).then(|| {
            next.trim(pinned);
            next
        })
    }

    fn push_registration(
        index: &mut Index,
        record: &Recording,
        mode: &str,
        language: &str,
        result: Option<(&str, Value)>,
    ) -> bool {
        let id = record.id.to_string();
        let timestamp = chrono::DateTime::from_timestamp_millis(record.created_unix_ms as i64)
            .unwrap_or_default()
            .with_timezone(&chrono::Local)
            .format("%Y-%m-%dT%H:%M:%S")
            .to_string();
        if index.deleted.contains(&id) {
            return false;
        }
        let record_size = record.pcm_bytes + 44;
        if let Some(item) = index.recordings.iter_mut().find(|item| item["id"] == id) {
            item["duration_seconds"] = json!((record.pcm_bytes as f64 / 3200.0).round() / 10.0);
            item["original_bytes"] = json!(record_size);
            if item["storage_format"] == "wav" {
                item["stored_bytes"] = json!(record_size);
            }
        } else {
            index.recordings.push(json!({"id":id,"filename":format!("{id}.wav"),"timestamp":timestamp,"duration_seconds":(record.pcm_bytes as f64/3200.0).round()/10.0,
                "mode":mode,"asr_model":record.model,"language":language,"status":"pending","transcript":null,"error":null,"billing":null,"storage_format":"wav","original_bytes":record_size,"stored_bytes":record_size}));
        }
        if let Some((transcript, billing)) = result {
            let item = index
                .recordings
                .iter_mut()
                .find(|item| item["id"] == id)
                .unwrap();
            item["status"] = json!("success");
            item["transcript"] = json!(transcript);
            item["billing"] = billing;
            item["error"] = Value::Null;
        }
        true
    }

    pub fn update(
        &self,
        id: &str,
        status: &str,
        transcript: Option<&str>,
        error: Option<&str>,
        billing: Option<Value>,
    ) -> Result<bool> {
        let Some(receipt) = self.queue_update((None, id), status, transcript, error, billing)?
        else {
            return Ok(false);
        };
        wait_for_write(receipt)?;
        Ok(true)
    }

    pub(crate) fn queue_update(
        &self,
        recording: (Option<u64>, &str),
        status: &str,
        transcript: Option<&str>,
        error: Option<&str>,
        billing: Option<Value>,
    ) -> Result<Option<Receipt>> {
        let (generation, id) = recording;
        ensure!(
            matches!(status, "pending" | "success" | "failed"),
            "invalid history status"
        );
        let mut index = self.state.lock().unwrap();
        let mut next = index.as_ref().clone();
        let Some(item) = next.recordings.iter_mut().find(|r| r["id"] == id) else {
            return Ok(None);
        };
        item["status"] = json!(status);
        if let Some(text) = transcript {
            item["transcript"] = json!(text);
        }
        if status == "success" || error.is_some() {
            item["error"] = json!(error);
        }
        if let Some(billing) = billing {
            item["billing"] = billing;
        }
        let next = Arc::new(next);
        let receipt = self.publish(next.clone(), Some((generation, id.into())), None)?;
        *index = next;
        Ok(Some(receipt))
    }

    pub fn delete(&self, id: &str) -> Result<bool> {
        let Some((receipt, removed, pos)) = self.queue_delete(id)? else {
            return Ok(false);
        };
        if let Err(error) = wait_for_write(receipt) {
            self.rollback_delete(id, removed, pos);
            return Err(error);
        }
        Ok(true)
    }

    pub async fn delete_async(&self, id: &str) -> Result<bool> {
        let Some((receipt, removed, pos)) = self.queue_delete(id)? else {
            return Ok(false);
        };
        if let Err(error) = tokio::task::spawn_blocking(move || wait_for_write(receipt)).await? {
            self.rollback_delete(id, removed, pos);
            return Err(error);
        }
        Ok(true)
    }

    fn rollback_delete(&self, id: &str, removed: Value, pos: usize) {
        let mut index = self.state.lock().unwrap();
        let next = Arc::make_mut(&mut index);
        if next.deleted.remove(id) && !next.recordings.iter().any(|r| r["id"] == id) {
            let insert_at = pos.min(next.recordings.len());
            next.recordings.insert(insert_at, removed);
            next.refresh_storage();
        }
    }

    pub(crate) fn queue_delete(&self, id: &str) -> Result<Option<(Receipt, Value, usize)>> {
        ensure!(safe_basename(id), "invalid recording ID");
        let mut index = self.state.lock().unwrap();
        let Some(pos) = index.recordings.iter().position(|r| r["id"] == id) else {
            return Ok(None);
        };
        let mut next = index.as_ref().clone();
        let removed = next.recordings.remove(pos);
        next.deleted.insert(id.into());
        next.refresh_storage();
        let next = Arc::new(next);
        let receipt = self.publish(next.clone(), Some((None, id.into())), None)?;
        *index = next;
        Ok(Some((receipt, removed, pos)))
    }

    pub fn storage_summary(&self) -> Value {
        let index = self.state.lock().unwrap();
        let storage = &index.storage;
        json!({"recording_count":index.recordings.len(),"compressed_count":storage.compressed,
            "original_bytes":storage.original,"stored_bytes":storage.stored,
            "bytes_saved":storage.original.saturating_sub(storage.stored)})
    }

    /// Owned decode scope: callers keep this alive while playback/retry uses its
    /// path. Closing an operation drops only its temporary decode, not history.
    pub async fn wav(&self, id: &str, cancel: &CancellationToken) -> Result<WaveLease> {
        let path = self.path(id).context("recording file not found")?;
        if path.extension().is_some_and(|s| s == "wav") {
            return Ok(WaveLease {
                path,
                _temporary: None,
            });
        }
        let temp = tempfile::tempdir_in(self.store.directory())?;
        let output = temp.path().join("decoded.wav");
        convert(&path, &output, false, cancel).await?;
        Ok(WaveLease {
            path: output,
            _temporary: Some(temp),
        })
    }

    pub async fn compact(
        &self,
        keep_recent: usize,
        max_files: usize,
        cancel: &CancellationToken,
    ) -> Result<Value> {
        let _lane = tokio::select! { _ = cancel.cancelled() => anyhow::bail!("history compaction cancelled"), lane = self.archive.lock() => lane };
        let candidates = self
            .list()
            .into_iter()
            .skip(keep_recent)
            .filter(|r| {
                matches!(r["status"].as_str(), Some("success" | "failed"))
                    && r["storage_format"] == "wav"
            })
            .take(max_files)
            .collect::<Vec<_>>();
        let mut result =
            json!({"compressed_count":0,"bytes_saved":0,"error_count":0,"skipped_count":0});
        for candidate in candidates {
            if cancel.is_cancelled() {
                break;
            }
            match self.compact_one(&candidate, cancel).await {
                Ok(Some(saved)) => {
                    result["compressed_count"] =
                        json!(result["compressed_count"].as_u64().unwrap() + 1);
                    result["bytes_saved"] = json!(result["bytes_saved"].as_u64().unwrap() + saved);
                }
                Ok(None) => {
                    result["skipped_count"] = json!(result["skipped_count"].as_u64().unwrap() + 1)
                }
                Err(_) => {
                    result["error_count"] = json!(result["error_count"].as_u64().unwrap() + 1)
                }
            }
        }
        result["storage"] = self.storage_summary();
        Ok(result)
    }
    async fn compact_one(
        &self,
        candidate: &Value,
        cancel: &CancellationToken,
    ) -> Result<Option<u64>> {
        let id = candidate["id"].as_str().context("recording ID missing")?;
        if self.pinned.lock().unwrap().contains(id) {
            return Ok(None);
        }
        let source = self.path(id).context("recording file not found")?;
        if source.extension().is_none_or(|s| s != "wav") {
            return Ok(None);
        }
        let temporary = tempfile::tempdir_in(self.store.directory())?;
        let encoded = temporary.path().join("encoded.flac");
        convert(&source, &encoded, true, cancel).await?;
        self.install_archive(candidate, source, encoded, cancel)
            .await
    }

    async fn install_archive(
        &self,
        candidate: &Value,
        source: PathBuf,
        encoded: PathBuf,
        cancel: &CancellationToken,
    ) -> Result<Option<u64>> {
        let id = candidate["id"].as_str().context("recording ID missing")?;
        let original_size = fs::metadata(&source)?.len();
        let encoded_size = fs::metadata(&encoded)?.len();
        if encoded_size >= original_size {
            return Ok(None);
        }
        let hash_source = source.clone();
        let hash_encoded = encoded.clone();
        let hash_cancel = cancel.clone();
        tokio::task::spawn_blocking(move || {
            verify_archive(&hash_source, &hash_encoded, &hash_cancel)
        })
        .await??;
        ensure!(!cancel.is_cancelled(), "history compaction cancelled");
        let receipt = {
            let mut index = self.state.lock().unwrap();
            let mut next = index.as_ref().clone();
            let Some(current) = next.recordings.iter_mut().find(|r| r["id"] == id) else {
                return Ok(None);
            };
            if current["filename"] != candidate["filename"]
                || self.pinned.lock().unwrap().contains(id)
                || !source.exists()
            {
                return Ok(None);
            }
            let filename = format!("{id}.flac");
            let destination = self.store.directory().join(&filename);
            fs::rename(&encoded, &destination)?;
            current["filename"] = json!(filename);
            current["storage_format"] = json!("flac");
            current["original_bytes"] = json!(original_size);
            current["stored_bytes"] = json!(encoded_size);
            next.refresh_storage();
            let next = Arc::new(next);
            let receipt = match self.publish(next.clone(), Some((None, id.into())), Some(source)) {
                Ok(receipt) => receipt,
                Err(error) => {
                    let _ = fs::remove_file(&destination);
                    return Err(error);
                }
            };
            *index = next;
            receipt
        };
        tokio::task::spawn_blocking(move || wait_for_write(receipt)).await??;
        Ok(Some(original_size - encoded_size))
    }

    pub fn import_legacy(&self, source: &Path) -> Result<usize> {
        let source = fs::canonicalize(source)?;
        ensure!(
            source != self.store.directory(),
            "legacy import requires a separate directory"
        );
        let index_path = source.join("recordings.json");
        if !index_path.exists() {
            return Ok(0);
        }
        ensure!(
            fs::metadata(&index_path)?.len() <= MAX_INDEX_BYTES,
            "legacy history index exceeds size limit"
        );
        let records: Vec<Value> = serde_json::from_slice(&fs::read(index_path)?)
            .context("invalid legacy history index")?;
        let mut index = self.state.lock().unwrap();
        let mut next = index.as_ref().clone();
        let mut imported = 0;
        for mut record in records
            .into_iter()
            .rev()
            .take(HISTORY_LIMIT)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
        {
            let (Some(id), Some(filename)) = (record["id"].as_str(), record["filename"].as_str())
            else {
                continue;
            };
            if !safe_basename(id)
                || !safe_basename(filename)
                || next.recordings.iter().any(|row| row["id"] == id)
                || next.deleted.contains(id)
            {
                continue;
            }
            let source_file = source.join(filename);
            if fs::symlink_metadata(&source_file).is_ok_and(|m| m.file_type().is_symlink()) {
                continue;
            }
            let Some(destination) = self.path_for(filename) else {
                continue;
            };
            if !fs::metadata(&source_file).is_ok_and(|meta| meta.is_file() && meta.len() > 0)
                || destination.exists()
            {
                continue;
            }
            let stored_size = fs::copy(&source_file, &destination)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(&destination, fs::Permissions::from_mode(0o600))?;
            }
            let flac = filename.ends_with(".flac");
            record["storage_format"] = json!(if flac { "flac" } else { "wav" });
            for key in ["transcript", "error", "billing"] {
                if record.get(key).is_none() {
                    record[key] = Value::Null;
                }
            }
            let original = if flac {
                record["original_bytes"]
                    .as_u64()
                    .unwrap_or(stored_size)
                    .max(stored_size)
            } else {
                stored_size
            };
            record["original_bytes"] = json!(original);
            record["stored_bytes"] = json!(stored_size);
            if record["status"] == "pending" {
                record["status"] = json!("failed");
                record["error"] = json!("Imported incomplete processing; retry transcription");
            }
            next.recordings.push(record);
            imported += 1;
        }
        if imported > 0 {
            next.trim(&self.pinned.lock().unwrap());
            let next = Arc::new(next);
            let receipt = self.publish(next.clone(), None, None)?;
            *index = next;
            drop(index);
            wait_for_write(receipt)?;
        }
        Ok(imported)
    }
}

fn safe_basename(value: &str) -> bool {
    !value.is_empty()
        && value.trim() == value
        && !value.contains(['/', '\\', '\0'])
        && !matches!(value, "." | "..")
}
pub struct WaveLease {
    pub path: PathBuf,
    _temporary: Option<tempfile::TempDir>,
}

async fn convert(
    source: &Path,
    destination: &Path,
    encode: bool,
    cancel: &CancellationToken,
) -> Result<()> {
    ensure!(
        cfg!(target_os = "macos"),
        "lossless archival requires the macOS audio converter"
    );
    let mut command = tokio::process::Command::new("/usr/bin/afconvert");
    command
        .arg(source)
        .arg(destination)
        .args(if encode {
            ["-f", "flac", "-d", "flac"]
        } else {
            ["-f", "WAVE", "-d", "LEI16@16000"]
        })
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true);
    let mut child = command
        .spawn()
        .context("cannot start lossless audio converter")?;
    tokio::select! {
        _ = cancel.cancelled() => { child.kill().await?; let _ = child.wait().await; anyhow::bail!("audio conversion cancelled"); },
        result = tokio::time::timeout(Duration::from_secs(120),child.wait()) => {
            let status = match result { Ok(status) => status?, Err(_) => { child.kill().await?; let _ = child.wait().await; anyhow::bail!("audio conversion timed out"); } };
            ensure!(status.success() && destination.exists(),"lossless audio conversion failed"); Ok(())
        }
    }
}

#[cfg(not(target_os = "macos"))]
fn verify_archive(_: &Path, _: &Path, _: &CancellationToken) -> Result<()> {
    anyhow::bail!("lossless archival requires the macOS audio converter")
}

#[cfg(target_os = "macos")]
fn verify_archive(source: &Path, encoded: &Path, cancel: &CancellationToken) -> Result<()> {
    use sha2::{Digest, Sha256};
    use std::io::Read;

    let reader = hound::WavReader::open(source)?;
    let spec = reader.spec();
    let duration = reader.duration();
    ensure!(
        spec.sample_format == hound::SampleFormat::Int
            && spec.bits_per_sample == 16
            && spec.sample_rate == 16_000
            && spec.channels == 1,
        "unsupported PCM verification format"
    );
    let mut remaining = reader.len() as u64 * 2;
    let mut source = reader.into_inner();
    let mut digest = Sha256::new();
    let mut buffer = [0u8; 65536];
    // Hound has located the data chunk and validated PCM16. Hash its exact
    // little-endian bytes without decoding/re-encoding every sample.
    while remaining > 0 {
        ensure!(!cancel.is_cancelled(), "history verification cancelled");
        let count = remaining.min(buffer.len() as u64) as usize;
        source.read_exact(&mut buffer[..count])?;
        digest.update(&buffer[..count]);
        remaining -= count as u64;
    }
    flac::verify(encoded, duration, &digest.finalize(), cancel)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn ordered_publication_never_resurrects_a_deleted_pending_record() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let history = History::open(RecordingStore::open(dir.path()).await?).await?;
        let mut writer = history.store().create(1, "test").await?;
        writer.append(&[1, 0, 2, 0]).await?;
        let record = writer.finish("completed", "raw".into(), None).await?;
        let id = record.id.to_string();
        history.queue_registration(
            &record,
            "realtime_long",
            "auto",
            Some(("raw", Value::Null)),
            Some(1),
        )?;
        assert!(history.path(&id).is_some());
        history.queue_update((Some(1), &id), "pending", None, None, None)?;
        assert_eq!(history.get(&id).unwrap()["status"], "pending");
        history.queue_delete(&id)?;
        assert!(history.get(&id).is_none());
        assert!(
            history
                .queue_update((Some(1), &id), "success", Some("late"), None, None)?
                .is_none()
        );
        history.close().await?;
        history.close().await?;
        assert!(!dir.path().join(&record.filename).exists());
        drop(history);
        let history = History::open(RecordingStore::open(dir.path()).await?).await?;
        assert!(history.list().is_empty());
        Ok(())
    }
}

#[cfg(all(test, target_os = "macos"))]
#[tokio::test]
async fn intact_streaminfo_cannot_publish_a_truncated_archive() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let history = History::open_directory(dir.path()).await?;
    let pcm = (0..96000)
        .flat_map(|i| ((i % 40) as i16 * 10).to_le_bytes())
        .collect::<Vec<_>>();
    let mut writer = history.store().create(1, "test").await?;
    writer.append(&pcm).await?;
    let recording = writer.finish("completed", String::new(), None).await?;
    history.register_completed(&recording, "realtime_long", "auto", "done", Value::Null)?;
    let id = recording.id.to_string();
    let candidate = history.get(&id).unwrap();
    let source = history.path(&id).unwrap();
    let original_wav = fs::read(&source)?;
    let encoded = dir.path().join("test.flac");
    let cancel = CancellationToken::new();
    convert(&source, &encoded, true, &cancel).await?;
    let mut bytes = fs::read(&encoded)?;
    assert_eq!(&bytes[..4], b"fLaC");
    assert_eq!(bytes[4] & 0x7f, 0, "first metadata block is STREAMINFO");
    assert!(bytes.len() > 84 && bytes.len() < original_wav.len());
    // Some encoders omit the MD5. Populate it with the digest of this PCM
    // fixture so the truncated case retains a valid, nonzero header digest.
    bytes[26..42].copy_from_slice(&[
        0x0b, 0xb5, 0x79, 0x2b, 0x96, 0xe6, 0x43, 0x82, 0xcc, 0x9b, 0x67, 0x7d, 0x8b, 0xda, 0xa7,
        0x50,
    ]);
    fs::write(&encoded, &bytes)?;
    verify_archive(&source, &encoded, &cancel)?;
    fs::write(&encoded, &bytes[..bytes.len() / 2])?;
    assert_eq!(&fs::read(&encoded)?[..42], &bytes[..42]);
    assert!(
        history
            .install_archive(&candidate, source.clone(), encoded.clone(), &cancel)
            .await
            .is_err()
    );
    assert_eq!(history.path(&id).unwrap(), source);
    assert_eq!(fs::read(&source)?, original_wav);
    assert!(!dir.path().join(format!("{id}.flac")).exists());

    bytes[26..42].fill(0);
    fs::write(&encoded, &bytes)?;
    assert!(
        history
            .install_archive(&candidate, source.clone(), encoded, &cancel)
            .await?
            .is_some()
    );
    assert!(!source.exists());
    assert_eq!(history.storage_summary()["compressed_count"], 1);
    Ok(())
}
