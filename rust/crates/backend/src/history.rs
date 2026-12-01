// SPDX-License-Identifier: GPL-3.0-only
//! Frontend-compatible history backed by streamed core recordings.
use crate::persistence::prepare_atomic_write_limited;
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    fs,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::Duration,
};
use tokio::sync::{broadcast, oneshot};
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
    #[serde(skip)]
    pending_deletes: HashMap<String, Arc<PendingDelete>>,
    #[serde(skip)]
    delete_sequence: u64,
    #[serde(skip)]
    registrations: HashMap<String, Arc<PendingRegistration>>,
}

#[derive(Clone, Default)]
struct StorageSummary {
    stored: u64,
    original: u64,
    compressed: usize,
}

impl Index {
    fn restore_failed_deletes(&mut self) {
        let mut restored = Vec::new();
        self.pending_deletes.retain(|id, edit| {
            if edit.failed.load(Ordering::Relaxed) {
                self.deleted.remove(id);
                restored.push(edit.clone());
                false
            } else {
                true
            }
        });
        if !restored.is_empty() {
            restored.sort_by_key(|edit| edit.sequence);
            for edit in restored {
                let position = edit.position.min(self.recordings.len());
                self.recordings
                    .insert(position, edit.row.lock().unwrap().clone());
            }
            self.refresh_storage();
        }
    }

    fn resolve_registrations(&mut self) {
        let mut rejected = Vec::new();
        let mut evicted = Vec::new();
        self.registrations
            .retain(|id, registration| match registration.verdict.get() {
                None => true,
                Some(RegistrationVerdict::Rejected) => {
                    rejected.push((id.clone(), registration.clone()));
                    self.pending_deletes.contains_key(id)
                }
                Some(RegistrationVerdict::Validated(removed)) => {
                    evicted.extend(removed.iter().cloned());
                    false
                }
            });
        if !rejected.is_empty() || !evicted.is_empty() {
            self.recordings.retain(|row| {
                !rejected.iter().any(|(id, registration)| {
                    row["id"] == *id && row["filename"] == registration.filename
                }) && !row["id"]
                    .as_str()
                    .is_some_and(|id| evicted.iter().any(|removed| removed == id))
            });
            for id in evicted {
                // An explicit delete queued behind this registration cannot
                // restore a row already evicted by the ordered publisher.
                self.pending_deletes.remove(&id);
                self.deleted.insert(id);
            }
            self.refresh_storage();
        }
    }

    fn refresh_storage(&mut self) {
        self.storage = StorageSummary::default();
        for row in &self.recordings {
            let stored = row["stored_bytes"].as_u64().unwrap_or_default();
            self.storage.stored += stored;
            self.storage.original += row["original_bytes"].as_u64().unwrap_or(stored).max(stored);
            self.storage.compressed += usize::from(row["storage_format"] == "flac");
        }
    }

    fn trim(&mut self, pinned: &HashSet<String>) -> Vec<String> {
        let validated = |id: &str| !self.registrations.contains_key(id);
        let mut retained = self
            .recordings
            .iter()
            .filter(|row| row["id"].as_str().is_some_and(validated))
            .count();
        let mut evicted = Vec::new();
        while retained > HISTORY_LIMIT {
            let oldest = self.recordings.iter().position(|row| {
                row["status"] != "pending"
                    && row["id"]
                        .as_str()
                        .is_some_and(|id| validated(id) && !pinned.contains(id))
            });
            let Some(oldest) = oldest else { break };
            let id = self.recordings.remove(oldest)["id"]
                .as_str()
                .unwrap()
                .to_owned();
            self.deleted.insert(id.clone());
            evicted.push(id);
            retained -= 1;
        }
        self.refresh_storage();
        evicted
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
type PublishReply = Box<dyn FnOnce(WriteResult) + Send>;
type HistoryHook = Arc<dyn Fn() + Send + Sync>;

struct PendingRegistration {
    filename: String,
    verdict: OnceLock<RegistrationVerdict>,
}

enum RegistrationVerdict {
    Rejected,
    Validated(Vec<String>),
}

struct PendingDelete {
    row: Mutex<Value>,
    position: usize,
    sequence: u64,
    failed: AtomicBool,
}

enum Publication {
    Write {
        store: RecordingStore,
        index: Arc<Index>,
        pending: Option<PendingWrite>,
        recording: Option<(Option<u64>, String)>,
        remove_source: Option<PathBuf>,
        delete: Option<Arc<PendingDelete>>,
        reply: PublishReply,
    },
    Flush(oneshot::Sender<WriteResult>),
    Barrier(PublishReply),
}

struct Publisher {
    sender: Mutex<Option<mpsc::Sender<Publication>>>,
    worker: tokio::sync::Mutex<PublisherWorker>,
    errors: Arc<Mutex<Vec<String>>>,
    failures: broadcast::Sender<SaveFailure>,
    pending: PendingWrites,
    before_write: Arc<OnceLock<HistoryHook>>,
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
    fn new(state: Arc<Mutex<Arc<Index>>>, pinned: Arc<Mutex<HashSet<String>>>) -> Result<Self> {
        let (sender, receiver) = mpsc::channel();
        let errors = Arc::new(Mutex::new(Vec::new()));
        let (failures, _) = broadcast::channel(128);
        let worker_errors = errors.clone();
        let worker_failures = failures.clone();
        let before_write = Arc::new(OnceLock::<HistoryHook>::new());
        let worker_hook = before_write.clone();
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
                            mut index,
                            pending,
                            recording,
                            remove_source,
                            delete,
                            reply,
                        } => {
                            // A later snapshot may have captured an optimistic
                            // deletion while its own publication was stalled.
                            if index
                                .pending_deletes
                                .values()
                                .any(|edit| edit.failed.load(Ordering::Relaxed))
                            {
                                Arc::make_mut(&mut index).restore_failed_deletes();
                            }
                            let registration = recording.as_ref().and_then(|(_, id)| {
                                index
                                    .registrations
                                    .get(id)
                                    .map(|registration| (id, registration.clone()))
                            });
                            // Snapshots queued while validation was in flight carry
                            // the same verdict, including the exact retention evictions.
                            if index.registrations.values().any(|registration| {
                                match registration.verdict.get() {
                                    None => false,
                                    Some(RegistrationVerdict::Validated(removed)) => {
                                        !removed.is_empty()
                                    }
                                    Some(RegistrationVerdict::Rejected) => true,
                                }
                            }) {
                                Arc::make_mut(&mut index).resolve_registrations();
                            }
                            let mut invalid_registration = false;
                            if let Some((id, registration)) = registration {
                                if registration.verdict.get().is_none() {
                                    let valid = History::recording_path_candidate(
                                        &store,
                                        &registration.filename,
                                    )
                                    .and_then(|path| fs::symlink_metadata(path).ok())
                                    .is_some_and(|metadata| metadata.is_file());
                                    // Keep validation I/O outside the lock. Commit retention
                                    // against this FIFO snapshot and replay the same IDs into live
                                    // and later queued snapshots.
                                    let mut live = state.lock().unwrap();
                                    let verdict = if valid {
                                        let evicted = if index.recordings.len() > HISTORY_LIMIT {
                                            let current = Arc::make_mut(&mut index);
                                            current.resolve_registrations();
                                            current.registrations.remove(id);
                                            current.trim(&pinned.lock().unwrap())
                                        } else {
                                            Vec::new()
                                        };
                                        RegistrationVerdict::Validated(evicted)
                                    } else {
                                        RegistrationVerdict::Rejected
                                    };
                                    let apply_to_live = match &verdict {
                                        RegistrationVerdict::Validated(evicted) => {
                                            !evicted.is_empty()
                                        }
                                        RegistrationVerdict::Rejected => true,
                                    };
                                    assert!(registration.verdict.set(verdict).is_ok());
                                    if apply_to_live {
                                        Arc::make_mut(&mut live).resolve_registrations();
                                    }
                                }
                                invalid_registration = matches!(
                                    registration.verdict.get(),
                                    Some(RegistrationVerdict::Rejected)
                                );
                            }
                            let mut published = false;
                            let result = (|| -> Result<()> {
                                ensure!(
                                    !invalid_registration,
                                    "recording file is missing or unsafe"
                                );
                                if let Some(hook) = worker_hook.get() {
                                    hook();
                                }
                                let _timing =
                                    vocal_more_core::diagnostics::Timing::new("history_index");
                                let durability = prepare_atomic_write_limited(
                                    &store.directory().join("history.json"),
                                    &serde_json::to_vec(index.as_ref())?,
                                    MAX_INDEX_BYTES,
                                )?
                                .commit_with_sync_hook(None)?;
                                published = true;
                                obsolete_sources.extend(remove_source);
                                // The old WAV is the recovery copy until the
                                // replacement index is confirmed durable.
                                durability.require_sync()?;
                                if let Some((Some(_), id)) = &recording
                                    && index
                                        .recordings
                                        .iter()
                                        .any(|row| row["id"] == *id && row["status"] == "success")
                                {
                                    vocal_more_core::diagnostics::record(
                                        vocal_more_core::diagnostics::Stage::ResultDurable,
                                        Duration::ZERO,
                                    );
                                }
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
                            if let Some(edit) = delete {
                                let mut live = state.lock().unwrap();
                                let live = Arc::make_mut(&mut live);
                                if published {
                                    if let Some((_, id)) = &recording {
                                        live.pending_deletes.remove(id);
                                    }
                                } else {
                                    edit.failed.store(true, Ordering::Relaxed);
                                    live.restore_failed_deletes();
                                }
                                live.resolve_registrations();
                            }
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
                            reply(result);
                        }
                        Publication::Flush(reply) => {
                            let errors = worker_errors.lock().unwrap();
                            let _ = reply.send(if errors.is_empty() {
                                Ok(())
                            } else {
                                Err(errors.join("; "))
                            });
                        }
                        Publication::Barrier(reply) => reply(Ok(())),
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
            before_write,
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
    #[cfg(test)]
    before_archive_rename: Option<HistoryHook>,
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
            if row["id"]
                .as_str()
                .is_none_or(|id| index.deleted.contains(id))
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
        let pinned = Arc::new(Mutex::new(HashSet::new()));
        let history = Self {
            publisher: Arc::new(Publisher::new(state.clone(), pinned.clone())?),
            store,
            state,
            archive: Arc::new(tokio::sync::Mutex::new(())),
            pinned,
            #[cfg(test)]
            before_archive_rename: None,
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
        let index = self.state.lock().unwrap().clone();
        let mut items = index.recordings.clone();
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
        let path = Self::recording_path_candidate(store, filename)?;
        if fs::symlink_metadata(&path).is_ok_and(|m| m.file_type().is_symlink()) {
            return None;
        }
        Some(path)
    }

    fn recording_path_candidate(store: &RecordingStore, filename: &str) -> Option<PathBuf> {
        if !safe_basename(filename) || !(filename.ends_with(".wav") || filename.ends_with(".flac"))
        {
            return None;
        }
        Some(store.directory().join(filename))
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
        self.publish_with_reply(
            index,
            recording,
            remove_source,
            None,
            Box::new(move |result| {
                let _ = reply.send(result);
            }),
        )?;
        Ok(receipt)
    }

    fn publish_with_reply(
        &self,
        index: Arc<Index>,
        recording: Option<(Option<u64>, String)>,
        remove_source: Option<PathBuf>,
        delete: Option<Arc<PendingDelete>>,
        reply: PublishReply,
    ) -> Result<()> {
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
            delete,
            reply,
        })
    }

    pub(crate) fn set_write_hook_for_test(&self, hook: Option<HistoryHook>) {
        if let Some(hook) = hook {
            assert!(self.publisher.before_write.set(hook).is_ok());
        }
    }
    pub(crate) fn subscribe_failures(&self) -> broadcast::Receiver<SaveFailure> {
        self.publisher.failures.subscribe()
    }

    pub async fn flush(&self) -> Result<()> {
        self.queue_flush()?.await?.map_err(anyhow::Error::msg)
    }

    pub(crate) fn queue_flush(&self) -> Result<oneshot::Receiver<WriteResult>> {
        let (reply, receipt) = oneshot::channel();
        self.publisher.send(Publication::Flush(reply))?;
        Ok(receipt)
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
        if !self
            .path_for(&record.filename)
            .is_some_and(|path| path.is_file())
        {
            return Ok(());
        }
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
        if !self
            .path_for(&record.filename)
            .is_some_and(|path| path.is_file())
        {
            return Ok(());
        }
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
        let mut next = index.as_ref().clone();
        next.resolve_registrations();
        if !Self::push_registration(&mut next, record, mode, language, result) {
            return Ok(None);
        }
        next.refresh_storage();
        let id = record.id.to_string();
        // Re-registering an archived recording updates its metadata while
        // leaving the current FLAC path in place.
        if let Some(filename) = next
            .recordings
            .iter()
            .find(|row| row["id"] == id)
            .and_then(|row| row["filename"].as_str())
        {
            next.registrations.entry(id.clone()).or_insert_with(|| {
                Arc::new(PendingRegistration {
                    filename: filename.to_owned(),
                    verdict: OnceLock::new(),
                })
            });
        }
        let next = Arc::new(next);
        let receipt = self.publish(next.clone(), Some((generation, id)), None)?;
        *index = next;
        Ok(Some(receipt))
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
        if index.deleted.contains(&id) || index.pending_deletes.contains_key(&id) {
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
        let apply = |item: &mut Value| {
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
        };
        if let Some(position) = index.recordings.iter().position(|row| row["id"] == id) {
            let mut next = index.as_ref().clone();
            apply(&mut next.recordings[position]);
            let next = Arc::new(next);
            let receipt = self.publish(next.clone(), Some((generation, id.into())), None)?;
            *index = next;
            return Ok(Some(receipt));
        }
        let Some(delete) = index.pending_deletes.get(id) else {
            return Ok(None);
        };
        // Keep the update hidden unless deletion rolls back. The ordered
        // snapshot publishes the updated row if the preceding delete fails.
        let mut row = delete.row.lock().unwrap();
        let receipt = self.publish(index.clone(), Some((generation, id.into())), None)?;
        apply(&mut row);
        Ok(Some(receipt))
    }

    pub fn delete(&self, id: &str) -> Result<bool> {
        let (done, receipt) = mpsc::channel();
        self.delete_deferred(id, move |result| {
            let _ = done.send(result);
        })?;
        receipt.recv().context("history publisher stopped")?
    }

    pub async fn delete_async(&self, id: &str) -> Result<bool> {
        let (done, receipt) = oneshot::channel();
        self.delete_deferred(id, move |result| {
            let _ = done.send(result);
        })?;
        receipt.await.context("history publisher stopped")?
    }

    pub(crate) fn delete_deferred(
        &self,
        id: &str,
        reply: impl FnOnce(Result<bool>) + Send + 'static,
    ) -> Result<()> {
        ensure!(safe_basename(id), "invalid recording ID");
        let mut index = self.state.lock().unwrap();
        let Some(pos) = index.recordings.iter().position(|r| r["id"] == id) else {
            return self
                .publisher
                .send(Publication::Barrier(Box::new(move |_| reply(Ok(false)))));
        };
        let mut next = index.as_ref().clone();
        next.delete_sequence += 1;
        let edit = Arc::new(PendingDelete {
            row: Mutex::new(next.recordings.remove(pos)),
            position: pos,
            sequence: next.delete_sequence,
            failed: AtomicBool::new(false),
        });
        next.deleted.insert(id.into());
        next.pending_deletes.insert(id.into(), edit.clone());
        next.refresh_storage();
        let next = Arc::new(next);
        self.publish_with_reply(
            next.clone(),
            Some((None, id.into())),
            None,
            Some(edit),
            Box::new(move |result| {
                reply(result.map(|()| true).map_err(anyhow::Error::msg));
            }),
        )?;
        *index = next;
        Ok(())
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
        let original_size = fs::metadata(&source)?.len();
        let encoded_size = fs::metadata(&encoded)?.len();
        if encoded_size >= original_size {
            return Ok(None);
        }
        let history = self.clone();
        let candidate = candidate.clone();
        let cancel = cancel.clone();
        let receipt = tokio::task::spawn_blocking(move || {
            verify_archive(&source, &encoded, &cancel)?;
            history.publish_archive(
                &candidate,
                source,
                encoded,
                (original_size, encoded_size),
                &cancel,
            )
        })
        .await??;
        let Some(receipt) = receipt else {
            return Ok(None);
        };
        tokio::task::spawn_blocking(move || wait_for_write(receipt)).await??;
        Ok(Some(original_size - encoded_size))
    }

    fn publish_archive(
        &self,
        candidate: &Value,
        source: PathBuf,
        encoded: PathBuf,
        (original_size, encoded_size): (u64, u64),
        cancel: &CancellationToken,
    ) -> Result<Option<Receipt>> {
        let id = candidate["id"].as_str().context("recording ID missing")?;
        ensure!(!cancel.is_cancelled(), "history compaction cancelled");
        if !source.exists() {
            return Ok(None);
        }
        let filename = format!("{id}.flac");
        let destination = self.store.directory().join(&filename);
        #[cfg(test)]
        if let Some(hook) = &self.before_archive_rename {
            hook();
        }
        fs::rename(&encoded, &destination)?;
        // A delete, pin, or update can run during the rename. Publish only
        // against the current index; an unreferenced archive is ours to remove.
        let receipt = (|| {
            let mut index = self.state.lock().unwrap();
            let pinned = self.pinned.lock().unwrap();
            let mut next = index.as_ref().clone();
            let Some(current) = next.recordings.iter_mut().find(|r| r["id"] == id) else {
                return Ok(None);
            };
            if current["filename"] != candidate["filename"]
                || pinned.contains(id)
                || cancel.is_cancelled()
            {
                return Ok(None);
            }
            current["filename"] = json!(filename);
            current["storage_format"] = json!("flac");
            current["original_bytes"] = json!(original_size);
            current["stored_bytes"] = json!(encoded_size);
            next.refresh_storage();
            let next = Arc::new(next);
            let receipt = self.publish(next.clone(), Some((None, id.into())), Some(source))?;
            *index = next;
            Ok(Some(receipt))
        })();
        if !matches!(receipt, Ok(Some(_))) {
            let _ = remove_if_present(&destination);
        }
        receipt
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
            next.resolve_registrations();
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

pub(crate) fn safe_basename(value: &str) -> bool {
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
    async fn later_publication_cannot_persist_a_rejected_deletion() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let history = History::open_directory(dir.path()).await?;
        let mut ids = Vec::new();
        for generation in 1..=2 {
            let mut writer = history.store().create(generation, "fixture").await?;
            writer.append(&[1, 0]).await?;
            let record = writer.finish("completed", "fixture".into(), None).await?;
            history.register_completed(&record, "realtime_long", "auto", "fixture", Value::Null)?;
            ids.push(record.id.to_string());
        }
        let entered = Arc::new(tokio::sync::Notify::new());
        let started = entered.clone();
        let (release, gate) = mpsc::channel();
        let gate = Mutex::new(gate);
        history.set_write_hook_for_test(Some(Arc::new(move || {
            started.notify_one();
            let _ = gate.lock().unwrap().recv_timeout(Duration::from_secs(3));
        })));
        let (reply, first) = oneshot::channel();
        history.delete_deferred(&ids[0], move |result| {
            let _ = reply.send(result);
        })?;
        tokio::time::timeout(Duration::from_secs(2), entered.notified()).await?;
        let (reply, second) = oneshot::channel();
        history.delete_deferred(&ids[1], move |result| {
            let _ = reply.send(result);
        })?;
        let path = dir.path().join("history.json");
        fs::remove_file(&path)?;
        fs::create_dir(&path)?;
        release.send(())?;
        tokio::time::timeout(Duration::from_secs(2), entered.notified()).await?;
        assert!(first.await?.is_err());
        fs::remove_dir(&path)?;
        release.send(())?;
        assert!(second.await??);
        let live = history.list();
        assert_eq!(live.len(), 1);
        assert_eq!(live[0]["id"], ids[0]);
        assert!(history.close().await.is_err());
        drop(history);
        let reopened = History::open_directory(dir.path()).await?;
        assert_eq!(reopened.list(), live);
        reopened.close().await
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn invalid_registration_at_capacity_never_evicts_history() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let history = History::open_directory(dir.path()).await?;
        let mut recordings = Vec::new();
        for generation in 1..=HISTORY_LIMIT as u64 + 1 {
            let mut writer = history.store().create(generation, "fixture").await?;
            writer.append(&[1, 0, 2, 0]).await?;
            recordings.push(writer.finish("completed", String::new(), None).await?);
        }
        let (candidate, original) = recordings.split_last().unwrap();
        for record in original {
            history.register_completed(record, "realtime_long", "auto", "original", Value::Null)?;
        }
        let oldest = &original[0];
        let updated = &original[1];
        let original_audio = original
            .iter()
            .map(|record| fs::read(dir.path().join(&record.filename)))
            .collect::<std::io::Result<Vec<_>>>()?;
        let entered = Arc::new(tokio::sync::Notify::new());
        let (release, gate) = mpsc::channel();
        let gate = Mutex::new(Some(gate));
        let started = entered.clone();
        history.set_write_hook_for_test(Some(Arc::new(move || {
            if let Some(gate) = gate.lock().unwrap().take() {
                started.notify_one();
                gate.recv_timeout(Duration::from_secs(5)).unwrap();
            }
        })));
        history.queue_update(
            (None, &updated.id.to_string()),
            "success",
            Some("checkpoint"),
            None,
            None,
        )?;
        tokio::time::timeout(Duration::from_secs(3), entered.notified()).await?;
        let rejected = history
            .queue_registration(
                candidate,
                "realtime_long",
                "auto",
                Some(("invalid", Value::Null)),
                Some(31),
            )?
            .context("registration was not queued")?;
        assert_eq!(history.list().len(), HISTORY_LIMIT + 1);
        assert!(
            history.get(&oldest.id.to_string()).is_some(),
            "provisional registration evicted the oldest row"
        );
        let swapped = dir.path().join(&candidate.filename);
        fs::remove_file(&swapped)?;
        std::os::unix::fs::symlink(dir.path().join(&oldest.filename), &swapped)?;
        let update = history
            .queue_update(
                (None, &updated.id.to_string()),
                "success",
                Some("valid transcript"),
                None,
                None,
            )?
            .context("valid update was not queued")?;
        release.send(())?;
        tokio::task::spawn_blocking(move || -> Result<()> {
            assert!(wait_for_write(rejected).is_err());
            wait_for_write(update)
        })
        .await??;
        assert!(history.get(&candidate.id.to_string()).is_none());
        assert_eq!(history.list().len(), HISTORY_LIMIT);
        assert!(history.close().await.is_err());
        drop(history);

        let reopened = History::open_directory(dir.path()).await?;
        assert!(reopened.get(&candidate.id.to_string()).is_none());
        assert_eq!(reopened.list().len(), HISTORY_LIMIT);
        for (record, audio) in original.iter().zip(original_audio) {
            let row = reopened
                .get(&record.id.to_string())
                .context("valid row was evicted")?;
            assert_eq!(row["status"], "success");
            assert_eq!(
                row["transcript"],
                if record.id == updated.id {
                    "valid transcript"
                } else {
                    "original"
                }
            );
            assert_eq!(
                fs::read(
                    reopened
                        .path(&record.id.to_string())
                        .context("original WAV missing")?
                )?,
                audio
            );
        }
        reopened.close().await
    }

    #[tokio::test]
    async fn failed_delete_retains_final_update_live_and_on_reopen() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let history = History::open_directory(dir.path()).await?;
        let mut writer = history.store().create(1, "fixture").await?;
        writer.append(&[1, 0, 2, 0]).await?;
        let record = writer.finish("completed", String::new(), None).await?;
        let id = record.id.to_string();
        history.register(&record, "realtime_long", "auto")?;
        assert_eq!(history.get(&id).unwrap()["status"], "pending");

        let entered = Arc::new(tokio::sync::Notify::new());
        let (release, gate) = mpsc::channel();
        let gate = Mutex::new(gate);
        let started = entered.clone();
        history.set_write_hook_for_test(Some(Arc::new(move || {
            started.notify_one();
            gate.lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(5))
                .unwrap();
        })));

        let (reply, deletion) = oneshot::channel();
        history.delete_deferred(&id, move |result| {
            let _ = reply.send(result);
        })?;
        tokio::time::timeout(Duration::from_secs(3), entered.notified()).await?;
        assert!(history.get(&id).is_none());
        let update = history
            .queue_update(
                (Some(1), &id),
                "success",
                Some("completed fixture transcript"),
                None,
                Some(json!([7])),
            )?
            .context("final transcript update was dropped")?;

        // Force only the deletion's rename to fail. The publisher pauses the
        // next snapshot at the same boundary, after restoring the live row.
        let path = dir.path().join("history.json");
        let saved_index = dir.path().join("history.before-delete");
        fs::rename(&path, &saved_index)?;
        fs::create_dir(&path)?;
        release.send(())?;
        tokio::time::timeout(Duration::from_secs(3), entered.notified()).await?;
        assert!(deletion.await?.is_err());
        let live = history
            .get(&id)
            .context("rollback did not restore the row")?;
        assert_eq!(live["status"], "success");
        assert_eq!(live["transcript"], "completed fixture transcript");
        assert_eq!(live["billing"], json!([7]));
        fs::remove_dir(&path)?;
        fs::rename(saved_index, &path)?;
        release.send(())?;
        tokio::task::spawn_blocking(move || wait_for_write(update)).await??;
        assert!(history.close().await.is_err());
        drop(history);

        let reopened = History::open_directory(dir.path()).await?;
        assert_eq!(reopened.get(&id), Some(live));
        assert!(reopened.path(&id).is_some());
        reopened.close().await
    }

    #[tokio::test]
    async fn compaction_rename_does_not_hold_history_state_and_rechecks_deletion() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut history = History::open_directory(dir.path()).await?;
        let mut writer = history.store().create(1, "fixture").await?;
        writer.append(&[1, 0, 2, 0]).await?;
        let record = writer.finish("completed", "fixture".into(), None).await?;
        history.register_completed(&record, "realtime_long", "auto", "fixture", Value::Null)?;
        let id = record.id.to_string();
        let source = dir.path().join(&record.filename);
        let encoded = dir.path().join("verified.flac");
        // Exercise the publication after verification independently of afconvert.
        fs::write(&encoded, [1u8])?;
        let candidate = history.get(&id).context("missing WAV fixture")?;
        let started = Arc::new(tokio::sync::Notify::new());
        let entered = started.clone();
        let (release, waiting) = mpsc::channel();
        let waiting = Mutex::new(waiting);
        history.before_archive_rename = Some(Arc::new(move || {
            entered.notify_one();
            let _ = waiting.lock().unwrap().recv_timeout(Duration::from_secs(3));
        }));
        let compacting = history.clone();
        let archive = tokio::task::spawn_blocking(move || {
            compacting.publish_archive(
                &candidate,
                source,
                encoded,
                (48, 1),
                &CancellationToken::new(),
            )
        });
        tokio::time::timeout(Duration::from_secs(2), started.notified()).await?;
        let reader = history.clone();
        let listed = tokio::time::timeout(
            Duration::from_millis(50),
            tokio::task::spawn_blocking(move || reader.list()),
        )
        .await
        .context("history.list waited for the archive rename")??;
        assert_eq!(listed[0]["id"], id);
        assert!(tokio::time::timeout(Duration::from_secs(1), history.delete_async(&id)).await??);
        release.send(())?;
        assert!(archive.await??.is_none());
        assert!(!dir.path().join(format!("{id}.flac")).exists());
        assert!(history.list().is_empty());
        history.close().await
    }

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
        history.delete_deferred(&id, |_| {})?;
        assert!(history.get(&id).is_none());
        history.queue_update((Some(1), &id), "success", Some("late"), None, None)?;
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
