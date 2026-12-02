// SPDX-License-Identifier: GPL-3.0-only
//! Frontend-compatible history backed by streamed core recordings.
use crate::persistence::{self, prepare_atomic_write_limited};
use anyhow::{Context, Result, ensure};
use fs2::FileExt;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    fs,
    path::{Path, PathBuf},
    sync::{
        Arc, Condvar, Mutex, OnceLock,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::{Duration, SystemTime},
};
use tokio::sync::{broadcast, oneshot};
use tokio_util::sync::CancellationToken;
use vocal_more_core::{
    recording::{Recording, RecordingRecovery, RecordingStore},
    runtime::ARCHIVE_RECOVERY_FAILURE,
};

#[cfg(target_os = "macos")]
pub(crate) mod flac;

const HISTORY_LIMIT: usize = 30;
const MAX_INDEX_BYTES: u64 = 32 * 1024 * 1024;
const PUBLISH_ITEMS: usize = 64;
const PUBLISH_BYTES: usize = 4 * 1024 * 1024;

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct CommitJournal {
    pub recording_id: String,
    pub generation: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit_id: Option<uuid::Uuid>,
    pub status: String,
    pub raw_text: String,
    pub final_text: String,
    pub billing: Value,
    pub mode: String,
    pub language: String,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct JournalVersion {
    generation: u64,
    id: Option<uuid::Uuid>,
}

impl CommitJournal {
    fn version(&self) -> JournalVersion {
        JournalVersion {
            generation: self.generation,
            id: self.commit_id,
        }
    }

    fn valid(&self, id: &str) -> bool {
        self.recording_id == id
            && safe_basename(id)
            && matches!(self.status.as_str(), "success" | "partial")
            && (!self.final_text.trim().is_empty() || !self.raw_text.trim().is_empty())
    }

    fn already_indexed(&self, row: &Value) -> bool {
        match self.commit_id {
            Some(id) => row["commit_id"] == json!(id),
            None => row["commit_generation"].as_u64() == Some(self.generation),
        }
    }

    fn apply(&self, row: &mut Value) {
        row.as_object_mut().unwrap().remove("segment_recovery");
        row["status"] = json!(self.status);
        if self.status == "partial" {
            row["audio_discontinuity"] = json!(true);
        }
        row["commit_generation"] = json!(self.generation);
        row["commit_id"] = json!(self.commit_id);
        let delivered = if self.final_text.trim().is_empty() {
            &self.raw_text
        } else {
            &self.final_text
        };
        set_transcript(row, delivered, &self.raw_text);
        row["billing"] = self.billing.clone();
        row["mode"] = json!(self.mode);
        row["language"] = json!(self.language);
        row["error"] = Value::Null;
    }
}

pub(crate) fn delivered_transcript(row: &Value) -> &str {
    row["final_text"]
        .as_str()
        .filter(|text| !text.trim().is_empty())
        .or_else(|| row["transcript"].as_str())
        .unwrap_or_default()
}

fn set_incomplete_recording(
    row: &mut Value,
    record: &Recording,
    recovery: &RecordingRecovery,
) -> Result<()> {
    recovery.validate()?;
    ensure!(
        recovery.pcm_bytes == record.pcm_bytes,
        "segmented recovery audio length mismatch"
    );
    let mut committed = String::new();
    for segment in &recovery.committed {
        crate::provider::append_segment_text(&mut committed, &segment.text)?;
    }
    row["status"] = json!("failed");
    row["error"] = json!(record.error);
    row["transcript"] = json!(committed);
    row["segment_recovery"] = serde_json::to_value(recovery)?;
    Ok(())
}

fn set_transcript(row: &mut Value, delivered: &str, raw: &str) {
    row["transcript"] = json!(delivered);
    row["final_text"] = json!(delivered);
    row["raw_text"] = json!(raw);
}

// Only changed rows are copied. Both views and queued edits share immutable
// row bodies, including potentially large transcripts and billing payloads.
mod rows {
    use super::*;
    pub(super) fn serialize<S: serde::Serializer>(
        rows: &[Arc<Value>],
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        serializer.collect_seq(rows.iter().map(Arc::as_ref))
    }
    pub(super) fn deserialize<'de, D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Vec<Arc<Value>>, D::Error> {
        Vec::<Value>::deserialize(deserializer).map(|rows| rows.into_iter().map(Arc::new).collect())
    }
}

#[derive(Clone, Default, Serialize, Deserialize)]
struct Index {
    schema_version: u32,
    #[serde(with = "rows")]
    recordings: Vec<Arc<Value>>,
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
    #[serde(skip)]
    startup_redundant: Vec<PathBuf>,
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
            self.storage.stored = self.storage.stored.saturating_add(stored);
            self.storage.original = self
                .storage
                .original
                .saturating_add(row["original_bytes"].as_u64().unwrap_or(stored).max(stored));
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

type WriteResult = std::result::Result<(), PublishFailure>;
type FlushResult = std::result::Result<(), String>;

#[derive(Clone, Debug)]
pub(crate) enum PublishFailure {
    PreInstall(String),
    DurabilityUncertain(String),
    CleanupPending(String),
}

impl std::fmt::Display for PublishFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (state, reason) = match self {
            Self::PreInstall(reason) => ("pre_install_failure", reason),
            Self::DurabilityUncertain(reason) => ("durability_uncertain", reason),
            Self::CleanupPending(reason) => ("tombstone_persisted_cleanup_pending", reason),
        };
        write!(f, "{state}: {reason}")
    }
}

impl std::error::Error for PublishFailure {}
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
    row: Mutex<Arc<Value>>,
    position: usize,
    sequence: u64,
    failed: AtomicBool,
}

enum IndexEdit {
    Persist,
    Import(Vec<Arc<Value>>),
    Row {
        row: Option<Arc<Value>>,
        registration: Option<Arc<PendingRegistration>>,
        delete: Option<Arc<PendingDelete>>,
    },
}

struct Write {
    store: RecordingStore,
    edit: IndexEdit,
    recording: Option<(Option<u64>, String)>,
    remove_source: Option<PathBuf>,
    journal: Option<JournalVersion>,
    replies: Vec<(Option<PendingWrite>, PublishReply)>,
    bytes: usize,
}

impl Write {
    fn item_count(&self) -> usize {
        match &self.edit {
            IndexEdit::Import(rows) => rows.len().max(self.replies.len()),
            _ => self.replies.len(),
        }
    }

    fn coalescible(&self) -> bool {
        matches!(
            self.edit,
            IndexEdit::Row {
                row: Some(_),
                registration: None,
                delete: None
            }
        ) && self.remove_source.is_none()
            && self.journal.is_none()
    }
}

enum Publication {
    Write(Box<Write>),
    Flush(oneshot::Sender<FlushResult>),
    Barrier(PublishReply),
}

#[derive(Default)]
struct QueueState {
    items: VecDeque<Publication>,
    count: usize,
    bytes: usize,
    closed: bool,
}

#[derive(Default)]
struct PublicationQueue {
    state: Mutex<QueueState>,
    ready: Condvar,
}

impl PublicationQueue {
    fn send(&self, publication: Publication) -> Result<()> {
        let mut state = self.state.lock().unwrap();
        ensure!(!state.closed, "history publisher is closed");
        let count = match &publication {
            Publication::Write(write) => write.item_count(),
            _ => 1,
        };
        ensure!(
            state.count.saturating_add(count) <= PUBLISH_ITEMS,
            "history publisher is full"
        );
        if let Publication::Write(write) = &publication {
            let queued_bytes = state.bytes;
            if let Some(Publication::Write(previous)) = state.items.back_mut()
                && write.coalescible()
                && previous.coalescible()
                && previous.recording == write.recording
            {
                let bytes = queued_bytes
                    .saturating_sub(previous.bytes)
                    .saturating_add(write.bytes);
                ensure!(
                    bytes <= PUBLISH_BYTES,
                    "history publisher byte budget exceeded"
                );
                let Publication::Write(mut write) = publication else {
                    unreachable!()
                };
                let mut replies = std::mem::take(&mut previous.replies);
                replies.append(&mut write.replies);
                write.replies = replies;
                *previous = write;
                state.count += 1;
                state.bytes = bytes;
                return Ok(());
            }
            let bytes = state.bytes.saturating_add(write.bytes);
            ensure!(
                bytes <= PUBLISH_BYTES,
                "history publisher byte budget exceeded"
            );
            state.bytes = bytes;
        }
        state.count += count;
        state.items.push_back(publication);
        self.ready.notify_one();
        Ok(())
    }

    fn receive(&self) -> Option<Publication> {
        let mut state = self.state.lock().unwrap();
        loop {
            if let Some(publication) = state.items.pop_front() {
                if let Publication::Write(write) = &publication {
                    state.count -= write.item_count();
                    state.bytes -= write.bytes;
                } else {
                    state.count -= 1;
                }
                return Some(publication);
            }
            if state.closed {
                return None;
            }
            state = self.ready.wait(state).unwrap();
        }
    }

    fn close(&self) {
        self.state.lock().unwrap().closed = true;
        self.ready.notify_one();
    }
}

#[derive(Default)]
struct ErrorSummary {
    count: usize,
    samples: Vec<String>,
}

impl ErrorSummary {
    fn push(&mut self, message: &str) {
        self.count = self.count.saturating_add(1);
        if self.samples.len() < 8 {
            self.samples.push(message.chars().take(256).collect());
        }
    }

    fn result(&self) -> FlushResult {
        if self.count == 0 {
            Ok(())
        } else {
            Err(format!(
                "{} history save failure(s): {}",
                self.count,
                self.samples.join("; ")
            ))
        }
    }
}

struct Publisher {
    queue: Arc<PublicationQueue>,
    worker: tokio::sync::Mutex<PublisherWorker>,
    errors: Arc<Mutex<ErrorSummary>>,
    failures: broadcast::Sender<SaveFailure>,
    pending: PendingWrites,
    before_write: Arc<OnceLock<HistoryHook>>,
}

impl Drop for Publisher {
    fn drop(&mut self) {
        self.queue.close();
    }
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
    join: Option<tokio::task::JoinHandle<FlushResult>>,
}

impl Publisher {
    fn new(state: Arc<Mutex<Arc<Index>>>, pinned: Arc<Mutex<HashSet<String>>>) -> Result<Self> {
        let queue = Arc::new(PublicationQueue::default());
        let incoming = queue.clone();
        let errors = Arc::new(Mutex::new(ErrorSummary::default()));
        let (failures, _) = broadcast::channel(128);
        let worker_errors = errors.clone();
        let worker_failures = failures.clone();
        let before_write = Arc::new(OnceLock::<HistoryHook>::new());
        let worker_hook = before_write.clone();
        let runtime = tokio::runtime::Handle::current();
        let mut index = state.lock().unwrap().as_ref().clone();
        let worker = std::thread::Builder::new()
            .name("vocal-more-history".into())
            .spawn(move || {
                // Close admission and release pending callbacks even if a hook
                // or the publisher panics.
                let _exit = QueueExit(&incoming);
                let mut obsolete_sources = HashSet::new();
                while let Some(publication) = incoming.receive() {
                    match publication {
                        Publication::Write(write) => {
                            let Write {
                                store,
                                edit,
                                recording,
                                remove_source,
                                journal,
                                replies,
                                ..
                            } = *write;
                            let mut replies = replies;
                            let on_durable = || {
                                if journal.is_some() {
                                    for (pending, reply) in std::mem::take(&mut replies) {
                                        drop(pending);
                                        reply(Ok(()));
                                    }
                                }
                            };
                            let result = publish_edit(
                                &store,
                                &mut index,
                                &state,
                                &pinned,
                                &runtime,
                                &mut obsolete_sources,
                                worker_hook.get(),
                                edit,
                                recording.as_ref(),
                                remove_source,
                                journal,
                                on_durable,
                            );
                            if let Err(error) = &result {
                                let message = error.to_string();
                                let (generation, recording_id) = recording
                                    .map_or((None, None), |(generation, id)| {
                                        (generation, Some(id))
                                    });
                                worker_errors.lock().unwrap().push(&message);
                                let _ = worker_failures.send(SaveFailure {
                                    generation,
                                    recording_id,
                                    message,
                                });
                            }
                            drop(store);
                            for (pending, reply) in replies {
                                drop(pending);
                                reply(result.clone());
                            }
                        }
                        Publication::Flush(reply) => {
                            let _ = reply.send(worker_errors.lock().unwrap().result());
                        }
                        Publication::Barrier(reply) => reply(Ok(())),
                    }
                }
            })?;
        Ok(Self {
            queue,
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
        self.queue.send(publication)
    }
}

struct QueueExit<'a>(&'a PublicationQueue);
impl Drop for QueueExit<'_> {
    fn drop(&mut self) {
        self.0.close();
        let queued = std::mem::take(&mut self.0.state.lock().unwrap().items);
        drop(queued);
    }
}

#[allow(clippy::too_many_arguments)]
fn publish_edit(
    store: &RecordingStore,
    index: &mut Index,
    state: &Mutex<Arc<Index>>,
    pinned: &Mutex<HashSet<String>>,
    runtime: &tokio::runtime::Handle,
    obsolete_sources: &mut HashSet<PathBuf>,
    hook: Option<&HistoryHook>,
    edit: IndexEdit,
    recording: Option<&(Option<u64>, String)>,
    remove_source: Option<PathBuf>,
    journal: Option<JournalVersion>,
    on_durable: impl FnOnce(),
) -> WriteResult {
    let mut deletion = None;
    match edit {
        IndexEdit::Persist => {}
        IndexEdit::Import(rows) => {
            for row in rows {
                if let Some(id) = row["id"].as_str()
                    && !index.deleted.contains(id)
                    && !index.recordings.iter().any(|row| row["id"] == id)
                {
                    index.recordings.push(row);
                }
            }
            let mut live = state.lock().unwrap();
            let evicted = index.trim(&pinned.lock().unwrap());
            let live = Arc::make_mut(&mut live);
            for id in evicted {
                live.recordings.retain(|row| row["id"] != id);
                live.pending_deletes.remove(&id);
                live.deleted.insert(id);
            }
            live.refresh_storage();
        }
        IndexEdit::Row {
            row,
            registration,
            delete,
        } => {
            let id = &recording.expect("row edits have a recording ID").1;
            if let Some(delete) = delete {
                if !index.recordings.iter().any(|row| row["id"] == *id) {
                    // Retention or failed registration may have removed this
                    // row while the explicit deletion sat in the queue.
                    let mut live = state.lock().unwrap();
                    let live = Arc::make_mut(&mut live);
                    live.pending_deletes.remove(id);
                    if !index.deleted.contains(id) {
                        live.deleted.remove(id);
                    }
                    live.resolve_registrations();
                    return Ok(());
                }
                index.recordings.retain(|row| row["id"] != *id);
                index.deleted.insert(id.clone());
                index.pending_deletes.insert(id.clone(), delete.clone());
                deletion = Some((id, delete));
            } else if !index.deleted.contains(id)
                && let Some(row) = row
            {
                if let Some(registration) = registration.filter(|r| r.verdict.get().is_none()) {
                    let valid = History::recording_path_candidate(store, &registration.filename)
                        .and_then(|path| fs::symlink_metadata(path).ok())
                        .is_some_and(|metadata| metadata.is_file());
                    if !valid {
                        let _ = registration.verdict.set(RegistrationVerdict::Rejected);
                        Arc::make_mut(&mut state.lock().unwrap()).resolve_registrations();
                        return Err(PublishFailure::PreInstall(
                            "recording file is missing or unsafe".into(),
                        ));
                    }
                    upsert(index, id, row);
                    let mut live = state.lock().unwrap();
                    let evicted = index.trim(&pinned.lock().unwrap());
                    let _ = registration
                        .verdict
                        .set(RegistrationVerdict::Validated(evicted));
                    Arc::make_mut(&mut live).resolve_registrations();
                } else if index.recordings.iter().any(|old| old["id"] == *id) {
                    upsert(index, id, row);
                } else if journal.is_some() {
                    return Err(PublishFailure::PreInstall(
                        "recording was removed before publication".into(),
                    ));
                } else {
                    return Ok(());
                }
            } else if journal.is_some() {
                return Err(PublishFailure::PreInstall(
                    "recording was deleted before publication".into(),
                ));
            }
        }
    }
    if let Some(hook) = hook {
        hook();
    }
    let _timing = vocal_more_core::diagnostics::Timing::new("history_index");
    let publish = || -> Result<persistence::Durability> {
        prepare_atomic_write_limited(
            &store.directory().join("history.json"),
            &serde_json::to_vec(index)?,
            MAX_INDEX_BYTES,
        )?
        .commit_with_sync_hook(None)
    };
    let durability = match publish() {
        Ok(durability) => durability,
        Err(error) => {
            if let Some((_, delete)) = deletion {
                delete.failed.store(true, Ordering::Relaxed);
                index.restore_failed_deletes();
                let mut live = state.lock().unwrap();
                let live = Arc::make_mut(&mut live);
                live.restore_failed_deletes();
                live.resolve_registrations();
            }
            // The WAV remains installed. Retry the current FLAC index on a
            // later mutation, or let startup reconcile it against the WAV.
            obsolete_sources.extend(remove_source);
            return Err(PublishFailure::PreInstall(format!("{error:#}")));
        }
    };
    if let Some((id, _)) = deletion {
        index.pending_deletes.remove(id);
        Arc::make_mut(&mut state.lock().unwrap())
            .pending_deletes
            .remove(id);
    }
    obsolete_sources.extend(remove_source);
    durability
        .require_sync()
        .map_err(|error| PublishFailure::DurabilityUncertain(format!("{error:#}")))?;
    // A receipt for dictation reports index durability independently of
    // maintenance. Cleanup failures still go to the shutdown/error summary.
    if journal.is_some() && matches!(recording, Some((Some(_), _))) {
        vocal_more_core::diagnostics::record(
            vocal_more_core::diagnostics::Stage::ResultDurable,
            Duration::ZERO,
        );
    }
    on_durable();
    if let (Some(version), Some((_, id))) = (journal, recording) {
        // A retry may have installed a newer journal while this edit was
        // waiting for the index. Compare and unlink under journal admission.
        let _admission = state.lock().unwrap();
        let path = journal_path(store.directory(), id);
        if read_commit(&path, id).is_ok_and(|commit| commit.version() == version)
            && let Err(error) = remove_if_present(&path)
        {
            eprintln!("Saved recording {id}; commit journal cleanup pending: {error}");
        }
    }
    let mut cleanup_error = None;
    let mut cleaned = Vec::new();
    for id in &index.deleted {
        if let Ok(uuid) = id.parse() {
            runtime.block_on(store.wait_for_commit(uuid));
        }
        match clean_recording(store.directory(), id) {
            Ok(()) => cleaned.push(id.clone()),
            Err(error) => {
                cleanup_error.get_or_insert(error);
            }
        }
    }
    if !cleaned.is_empty() {
        let mut live = state.lock().unwrap();
        for id in cleaned {
            Arc::make_mut(&mut live).deleted.remove(&id);
        }
    }
    obsolete_sources.retain(|source| {
        if !index.recordings.iter().any(|row| {
            row["filename"].as_str().is_some_and(|file| {
                file.ends_with(".flac")
                    && store.directory().join(file).with_extension("wav") == *source
            })
        }) {
            return false;
        }
        if let Err(error) = remove_if_present(source) {
            cleanup_error.get_or_insert(error);
            true
        } else {
            false
        }
    });
    // A confirmed tombstone in the current index survives any interrupted
    // cleanup. Only carry outstanding deletes into the next replacement.
    {
        let live = state.lock().unwrap();
        index.deleted.retain(|id| live.deleted.contains(id));
    }
    if let Some(error) = cleanup_error {
        return Err(PublishFailure::CleanupPending(format!("{error:#}")));
    }
    Ok(())
}

fn upsert(index: &mut Index, id: &str, row: Arc<Value>) {
    if let Some(current) = index.recordings.iter_mut().find(|old| old["id"] == id) {
        *current = row;
    } else {
        index.recordings.push(row);
    }
}

fn journal_path(dir: &Path, id: &str) -> PathBuf {
    dir.join(format!("{id}.commit.json"))
}

fn read_commit(path: &Path, id: &str) -> Result<CommitJournal> {
    let meta = fs::symlink_metadata(path)?;
    ensure!(
        meta.is_file() && meta.len() <= persistence::MAX_DOCUMENT_BYTES,
        "invalid commit journal file"
    );
    let journal: CommitJournal = serde_json::from_slice(&fs::read(path)?)?;
    ensure!(journal.valid(id), "invalid recording commit");
    Ok(journal)
}

fn clean_recording(dir: &Path, id: &str) -> Result<()> {
    if safe_basename(id) {
        // Leave recovery metadata until the audio has been removed.
        for suffix in [".wav", ".flac", ".json", ".commit.json"] {
            remove_if_present(&dir.join(format!("{id}{suffix}")))?;
        }
        persistence::sync_directory(dir)?;
    }
    Ok(())
}

fn row_budget(value: &Value) -> usize {
    let overhead = std::mem::size_of::<Value>() * 2;
    overhead.saturating_add(match value {
        Value::String(text) => text.capacity(),
        Value::Array(items) => items
            .iter()
            .fold(0usize, |bytes, item| bytes.saturating_add(row_budget(item))),
        Value::Object(fields) => fields.iter().fold(0usize, |bytes, (key, item)| {
            bytes
                .saturating_add(key.capacity())
                .saturating_add(row_budget(item))
        }),
        _ => 0,
    })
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
        .map_err(Into::into)
}

const SKIP_FILE: &str = ".flac-skip.json";
const PREVIEW_PREFIX: &str = "preview-";
static PREVIEW_DIRECTORIES: Mutex<()> = Mutex::new(());

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
struct WavFingerprint {
    bytes: u64,
    modified: SystemTime,
}

impl WavFingerprint {
    fn read(path: &Path) -> Result<Self> {
        let metadata = fs::metadata(path)?;
        Ok(Self {
            bytes: metadata.len(),
            modified: metadata.modified()?,
        })
    }
}

pub(crate) struct PreviewDirectory {
    dir: tempfile::TempDir,
    _lock: fs::File,
}

impl PreviewDirectory {
    pub(crate) fn open(root: &Path) -> Result<Self> {
        let _guard = PREVIEW_DIRECTORIES.lock().unwrap();
        fs::create_dir_all(root)?;
        ensure!(
            fs::symlink_metadata(root)?.is_dir(),
            "invalid preview directory"
        );
        let dir = tempfile::Builder::new()
            .prefix(PREVIEW_PREFIX)
            .tempdir_in(root)?;
        let lock = fs::File::create_new(dir.path().join(".lease"))?;
        lock.try_lock_exclusive()?;
        Ok(Self { dir, _lock: lock })
    }

    pub(crate) fn path(&self) -> &Path {
        self.dir.path()
    }

    pub(crate) fn cleanup_legacy_microphone_previews(data_dir: &Path) -> Result<()> {
        // Older versions created a tempfile directory directly in data_dir.
        // The nested Rust store marker distinguishes those previews from
        // unrelated temporary and migration directories.
        for entry in fs::read_dir(data_dir)? {
            let entry = entry?;
            if !entry.file_type()?.is_dir()
                || !entry.file_name().to_string_lossy().starts_with(".tmp")
            {
                continue;
            }
            let store = entry.path().join("recordings");
            let marker = store.join(".vocal-more-rust-store.json");
            if !fs::symlink_metadata(&store).is_ok_and(|meta| meta.is_dir())
                || !fs::symlink_metadata(&marker)
                    .is_ok_and(|meta| meta.is_file() && meta.len() <= 1024)
            {
                continue;
            }
            let owned = fs::read(marker)
                .ok()
                .and_then(|data| serde_json::from_slice::<Value>(&data).ok())
                .is_some_and(|value| {
                    value["owner"] == "vocal-more-rust" && value["schema_version"] == 1
                });
            if owned
                && let Ok(lock) = fs::OpenOptions::new()
                    .write(true)
                    .open(store.join(".vocal-more-rust.lock"))
                && lock.try_lock_exclusive().is_ok()
            {
                fs::remove_dir_all(entry.path())?;
            }
        }
        Ok(())
    }

    pub(crate) fn cleanup(root: &Path) -> Result<()> {
        let _guard = PREVIEW_DIRECTORIES.lock().unwrap();
        match fs::symlink_metadata(root) {
            Ok(meta) => ensure!(meta.is_dir(), "invalid preview directory"),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error.into()),
        }
        for entry in fs::read_dir(root)? {
            let entry = entry?;
            let kind = entry.file_type()?;
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if kind.is_dir() && name.starts_with(PREVIEW_PREFIX) {
                let path = entry.path();
                let marker = path.join(".lease");
                let _lock = match fs::symlink_metadata(&marker) {
                    Ok(meta) if meta.is_file() => {
                        let file = fs::OpenOptions::new().write(true).open(marker)?;
                        if file.try_lock_exclusive().is_err() {
                            continue;
                        }
                        Some(file)
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
                    _ => continue,
                };
                fs::remove_dir_all(path)?;
            } else if kind.is_file() && name.starts_with(PREVIEW_PREFIX) && name.ends_with(".wav") {
                fs::remove_file(entry.path())?;
            }
        }
        Ok(())
    }
}

#[derive(Clone)]
pub struct History {
    store: RecordingStore,
    state: Arc<Mutex<Arc<Index>>>,
    archive: Arc<tokio::sync::Mutex<()>>,
    pinned: Arc<Mutex<HashSet<String>>>,
    wav_skips: Arc<Mutex<HashMap<String, WavFingerprint>>>,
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
            let row = Arc::make_mut(row);
            let file = row["filename"].as_str().unwrap_or("").to_owned();
            if row["id"]
                .as_str()
                .is_none_or(|id| index.deleted.contains(id))
                || (!file.is_empty()
                    && (!safe_basename(&file)
                        || !(file.ends_with(".wav") || file.ends_with(".flac"))))
            {
                dirty = true;
                return false;
            }
            let delivered = delivered_transcript(row);
            if !delivered.is_empty()
                && (row["transcript"] != delivered
                    || row
                        .get("final_text")
                        .is_some_and(|final_text| final_text != delivered))
            {
                let delivered = delivered_transcript(row).to_owned();
                let raw = row["raw_text"]
                    .as_str()
                    .or_else(|| row["transcript"].as_str())
                    .unwrap_or_default()
                    .to_owned();
                set_transcript(row, &delivered, &raw);
                dirty = true;
            }
            if file.is_empty() {
                return matches!(row["status"].as_str(), Some("success" | "partial"))
                    && !delivered_transcript(row).trim().is_empty();
            }
            let audio = dir.join(&file);
            let wav = audio.with_extension("wav");
            let flac = audio.with_extension("flac");
            let regular = |path: &Path| {
                fs::symlink_metadata(path)
                    .ok()
                    .filter(|meta| meta.is_file())
            };
            let wav_meta = regular(&wav);
            let flac_meta = regular(&flac);
            let mut file = file;
            let paired = wav_meta.is_some() && flac_meta.is_some();
            if paired
                && let Some((keep, obsolete)) = verify_audio_pair(&wav, &flac)
                && (keep != audio || obsolete.is_some())
                && fs::File::open(keep)
                    .and_then(|file| file.sync_all())
                    .is_ok()
                && persistence::sync_directory(dir).is_ok()
            {
                file = keep.file_name().unwrap().to_string_lossy().into_owned();
                row["filename"] = json!(file);
                // Reconfirm the index before unlinking either file.
                dirty = true;
                index
                    .startup_redundant
                    .extend(obsolete.map(Path::to_path_buf));
            }
            // An index can still name a failed or missing archive after an
            // interruption. Preserve its text when the WAV survives.
            if !paired
                && file.ends_with(".flac")
                && flac_meta.as_ref().is_none_or(|meta| meta.len() == 0)
                && wav_meta.is_some()
                && wav_digest(&wav, &CancellationToken::new()).is_ok()
            {
                file = wav.file_name().unwrap().to_string_lossy().into_owned();
                row["filename"] = json!(file);
                dirty = true;
            }
            let meta = if file.ends_with(".flac") {
                flac_meta
            } else {
                wav_meta
            };
            let Some(meta) = meta.filter(|meta| paired || meta.len() > 0) else {
                dirty = true;
                return false;
            };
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
        PreviewDirectory::cleanup(&store.directory().join(".previews"))?;
        let skip_path = store.directory().join(SKIP_FILE);
        let wav_skips = fs::symlink_metadata(&skip_path)
            .ok()
            .filter(|meta| meta.is_file() && meta.len() <= 16 * 1024)
            .and_then(|_| fs::read(skip_path).ok())
            .and_then(|data| serde_json::from_slice(&data).ok())
            .unwrap_or_default();
        let mut journal_ids = Vec::new();
        for record in recovered {
            let id = record.id.to_string();
            if index.deleted.contains(&id) {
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
            let recovery = if record.status == "failed"
                && record
                    .error
                    .as_deref()
                    .is_some_and(|error| error.starts_with(ARCHIVE_RECOVERY_FAILURE))
            {
                match store.recording_recovery(record.id).await {
                    Ok(recovery) => recovery,
                    Err(error) => {
                        eprintln!("Could not read segmented recovery for recording {id}: {error}");
                        None
                    }
                }
            } else {
                None
            };
            let completed = record.status == "completed" && !record.transcript.trim().is_empty();
            if !index.recordings.iter().any(|row| row["id"] == id) {
                Self::push_registration(&mut index, &record, "realtime_long", "auto", None);
            }
            if let Some(row) = index.recordings.iter_mut().find(|row| row["id"] == id)
                && !matches!(row["status"].as_str(), Some("success" | "partial"))
            {
                let row = Arc::make_mut(row);
                if record.audio_discontinuity {
                    row["audio_discontinuity"] = json!(true);
                }
                if completed {
                    row["status"] = json!(if record.audio_discontinuity {
                        "partial"
                    } else {
                        "success"
                    });
                    set_transcript(row, &record.transcript, &record.transcript);
                    row["error"] = Value::Null;
                } else if let Some(recovery) = recovery
                    .as_ref()
                    .filter(|plan| plan.pcm_bytes == record.pcm_bytes)
                {
                    set_incomplete_recording(row, &record, recovery)?;
                } else {
                    row["status"] = json!("failed");
                    row["error"] = json!("Previous processing was interrupted");
                }
                row["stored_bytes"] = json!(size);
                row["original_bytes"] = json!(size);
                dirty = true;
            }
        }
        for entry in fs::read_dir(store.directory())? {
            let entry = entry?;
            let filename = entry.file_name();
            let Some(id) = filename
                .to_str()
                .and_then(|name| name.strip_suffix(".commit.json"))
            else {
                continue;
            };
            if index.deleted.contains(id) || !safe_basename(id) {
                continue;
            }
            let journal = match read_commit(&entry.path(), id) {
                Ok(journal) => journal,
                Err(_) => {
                    eprintln!("Ignored invalid commit journal for recording {id}");
                    continue;
                }
            };
            if let Some(row) = index.recordings.iter_mut().find(|row| row["id"] == id) {
                if !journal.already_indexed(row) {
                    journal.apply(Arc::make_mut(row));
                    dirty = true;
                }
            } else if id.parse::<uuid::Uuid>().is_ok() {
                let mut row = json!({
                    "id":id,"filename":null,"timestamp":"","duration_seconds":0,
                    "storage_format":"wav","stored_bytes":0,"original_bytes":0
                });
                journal.apply(&mut row);
                index.recordings.push(Arc::new(row));
                dirty = true;
            }
            journal_ids.push(id.to_owned());
        }
        for row in &mut index.recordings {
            if row["status"] == "pending" {
                let row = Arc::make_mut(row);
                row["status"] = json!("failed");
                row["error"] = json!("Previous processing was interrupted");
                dirty = true;
            }
        }
        let redundant = std::mem::take(&mut index.startup_redundant);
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
            wav_skips: Arc::new(Mutex::new(wav_skips)),
            pinned,
            #[cfg(test)]
            before_archive_rename: None,
        };
        if dirty {
            let receipt = history.publish_edit(IndexEdit::Persist, None, None)?;
            let result = tokio::task::spawn_blocking(move || wait_for_write(receipt)).await?;
            if let Err(error) = result
                && !matches!(
                    error.downcast_ref::<PublishFailure>(),
                    Some(PublishFailure::CleanupPending(_))
                )
            {
                return Err(error);
            }
        }
        for source in redundant {
            let still_indexed = source
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| {
                    history
                        .state
                        .lock()
                        .unwrap()
                        .recordings
                        .iter()
                        .any(|row| row["filename"] == name)
                });
            if !still_indexed {
                let _ = remove_if_present(&source);
            }
        }
        for id in journal_ids {
            let _ = remove_if_present(&journal_path(history.store.directory(), &id));
        }
        Ok(history)
    }

    pub fn store(&self) -> &RecordingStore {
        &self.store
    }
    pub fn list(&self) -> Vec<Value> {
        let index = self.state.lock().unwrap().clone();
        let mut items: Vec<_> = index
            .recordings
            .iter()
            .map(|row| row.as_ref().clone())
            .collect();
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
            .map(|row| row.as_ref().clone())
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
    // Admit only the changed row while the actor holds the index lock.
    fn publish(
        &self,
        index: &Index,
        recording: (Option<u64>, String),
        remove_source: Option<PathBuf>,
    ) -> Result<Receipt> {
        let edit = Self::row_edit(index, &recording.1);
        self.publish_edit(edit, Some(recording), remove_source)
    }

    fn publish_edit(
        &self,
        edit: IndexEdit,
        recording: Option<(Option<u64>, String)>,
        remove_source: Option<PathBuf>,
    ) -> Result<Receipt> {
        let (reply, receipt) = mpsc::channel();
        self.publish_with_reply(
            edit,
            recording,
            remove_source,
            None,
            Box::new(move |result| {
                let _ = reply.send(result);
            }),
        )?;
        Ok(receipt)
    }

    fn row_edit(index: &Index, id: &str) -> IndexEdit {
        IndexEdit::Row {
            row: index.recordings.iter().find(|row| row["id"] == id).cloned(),
            registration: index
                .registrations
                .get(id)
                .filter(|r| r.verdict.get().is_none())
                .cloned(),
            delete: None,
        }
    }

    fn publish_with_reply(
        &self,
        edit: IndexEdit,
        recording: Option<(Option<u64>, String)>,
        remove_source: Option<PathBuf>,
        journal: Option<JournalVersion>,
        reply: PublishReply,
    ) -> Result<()> {
        let bytes = match &edit {
            IndexEdit::Persist => 0,
            IndexEdit::Import(rows) => rows
                .iter()
                .fold(0usize, |bytes, row| bytes.saturating_add(row_budget(row))),
            IndexEdit::Row { row, delete, .. } => row.as_ref().map_or_else(
                || {
                    delete
                        .as_ref()
                        .map_or(0, |delete| row_budget(&delete.row.lock().unwrap()))
                },
                |row| row_budget(row),
            ),
        };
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
        self.publisher.send(Publication::Write(Box::new(Write {
            store: self.store.clone(),
            edit,
            recording,
            remove_source,
            journal,
            replies: vec![(pending, reply)],
            bytes,
        })))
    }

    pub(crate) fn write_journal(&self, journal: &CommitJournal) -> Result<()> {
        ensure!(
            journal.valid(&journal.recording_id),
            "invalid recording commit"
        );
        let id = &journal.recording_id;
        let index = self.state.lock().unwrap();
        ensure!(
            !index.pending_deletes.contains_key(id) && !index.deleted.contains(id),
            "recording deletion is pending"
        );
        ensure!(
            index.recordings.iter().any(|row| row["id"] == *id)
                || (id.parse::<uuid::Uuid>().is_ok()
                    && fs::symlink_metadata(self.store.directory().join(format!("{id}.wav")))
                        .is_ok_and(|meta| meta.is_file())),
            "recording no longer exists"
        );
        // Hold admission through the journal rename. A delete admitted later
        // owns cleanup of this journal even if publication cannot be queued.
        persistence::write_commit_journal(
            &journal_path(self.store.directory(), &journal.recording_id),
            journal,
        )
    }

    pub(crate) fn queue_result(
        &self,
        record: Option<&Recording>,
        journal: &CommitJournal,
        journal_written: bool,
        reply: PublishReply,
    ) -> Result<()> {
        let id = &journal.recording_id;
        let generation = record.map(|_| journal.generation);
        let mut index = self.state.lock().unwrap();
        let mut next = index.as_ref().clone();
        next.resolve_registrations();
        if let Some(record) = record {
            ensure!(
                Self::push_registration(&mut next, record, &journal.mode, &journal.language, None),
                "recording was deleted before publication"
            );
            Self::mark_registration(&mut next, id);
        }
        if let Some(row) = next.recordings.iter_mut().find(|row| row["id"] == *id) {
            journal.apply(Arc::make_mut(row));
            self.publish_with_reply(
                Self::row_edit(&next, id),
                Some((generation, id.clone())),
                None,
                journal_written.then(|| journal.version()),
                reply,
            )?;
        } else if let Some(delete) = next.pending_deletes.get(id) {
            let mut row = delete.row.lock().unwrap();
            let mut updated = row.as_ref().clone();
            journal.apply(&mut updated);
            let updated = Arc::new(updated);
            self.publish_with_reply(
                IndexEdit::Row {
                    row: Some(updated.clone()),
                    registration: None,
                    delete: None,
                },
                Some((generation, id.clone())),
                None,
                journal_written.then(|| journal.version()),
                reply,
            )?;
            *row = updated;
        } else {
            anyhow::bail!("recording was removed before publication");
        }
        next.refresh_storage();
        *index = Arc::new(next);
        Ok(())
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

    pub(crate) fn queue_flush(&self) -> Result<oneshot::Receiver<FlushResult>> {
        let (reply, receipt) = oneshot::channel();
        self.publisher.send(Publication::Flush(reply))?;
        Ok(receipt)
    }

    pub async fn close(&self) -> Result<()> {
        let mut worker = self.publisher.worker.lock().await;
        if let Some(thread) = worker.thread.take() {
            self.publisher.queue.close();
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
                self.publisher.errors.lock().unwrap().push(&failure);
            }
            worker.join = None;
        }
        PreviewDirectory::cleanup(&self.store.directory().join(".previews"))?;
        self.publisher
            .errors
            .lock()
            .unwrap()
            .result()
            .map_err(anyhow::Error::msg)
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
        self.queue_registration_with(record, mode, language, result, generation, |_| Ok(()))
    }

    pub(crate) fn queue_failed_recovery(
        &self,
        record: &Recording,
        mode: &str,
        language: &str,
        recovery: &RecordingRecovery,
        generation: u64,
    ) -> Result<Option<Receipt>> {
        self.queue_registration_with(record, mode, language, None, Some(generation), |row| {
            set_incomplete_recording(row, record, recovery)
        })
    }

    fn queue_registration_with(
        &self,
        record: &Recording,
        mode: &str,
        language: &str,
        result: Option<(&str, Value)>,
        generation: Option<u64>,
        decorate: impl FnOnce(&mut Value) -> Result<()>,
    ) -> Result<Option<Receipt>> {
        let mut index = self.state.lock().unwrap();
        let mut next = index.as_ref().clone();
        next.resolve_registrations();
        if !Self::push_registration(&mut next, record, mode, language, result) {
            return Ok(None);
        }
        let id = record.id.to_string();
        let row = next
            .recordings
            .iter_mut()
            .find(|row| row["id"] == id)
            .unwrap();
        decorate(Arc::make_mut(row))?;
        next.refresh_storage();
        Self::mark_registration(&mut next, &id);
        let receipt = self.publish(&next, (generation, id), None)?;
        *index = Arc::new(next);
        Ok(Some(receipt))
    }

    fn mark_registration(index: &mut Index, id: &str) {
        // Re-registering archived audio retains its current FLAC path.
        if let Some(filename) = index
            .recordings
            .iter()
            .find(|row| row["id"] == id)
            .and_then(|row| row["filename"].as_str())
        {
            index.registrations.entry(id.into()).or_insert_with(|| {
                Arc::new(PendingRegistration {
                    filename: filename.to_owned(),
                    verdict: OnceLock::new(),
                })
            });
        }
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
        let record_size = record.pcm_bytes.saturating_add(44);
        if let Some(item) = index.recordings.iter_mut().find(|item| item["id"] == id) {
            let item = Arc::make_mut(item);
            item["duration_seconds"] = json!((record.pcm_bytes as f64 / 3200.0).round() / 10.0);
            item["original_bytes"] = json!(record_size);
            if record.audio_discontinuity {
                item["audio_discontinuity"] = json!(true);
            }
            if item["storage_format"] == "wav" {
                item["stored_bytes"] = json!(record_size);
            }
        } else {
            let mut row = json!({"id":id,"filename":format!("{id}.wav"),"timestamp":timestamp,"duration_seconds":(record.pcm_bytes as f64/3200.0).round()/10.0,
                "mode":mode,"asr_model":record.model,"language":language,"status":"pending","transcript":null,"error":null,"billing":null,"storage_format":"wav","original_bytes":record_size,"stored_bytes":record_size});
            if record.audio_discontinuity {
                row["audio_discontinuity"] = json!(true);
            }
            index.recordings.push(Arc::new(row));
        }
        if let Some((transcript, billing)) = result {
            let item = index
                .recordings
                .iter_mut()
                .find(|item| item["id"] == id)
                .unwrap();
            let item = Arc::make_mut(item);
            item["status"] = json!(if record.audio_discontinuity {
                "partial"
            } else {
                "success"
            });
            set_transcript(item, transcript, transcript);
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
            matches!(status, "pending" | "success" | "partial" | "failed"),
            "invalid history status"
        );
        let mut index = self.state.lock().unwrap();
        let apply = |item: &mut Value| {
            let has_result = matches!(status, "success" | "partial");
            item["status"] = json!(status);
            if status == "partial" {
                item["audio_discontinuity"] = json!(true);
            }
            if let Some(text) = transcript {
                if has_result {
                    set_transcript(item, text, text);
                } else {
                    item["transcript"] = json!(text);
                }
            }
            if has_result || error.is_some() {
                item["error"] = json!(error);
            }
            if let Some(billing) = billing {
                item["billing"] = billing;
            }
        };
        if let Some(position) = index.recordings.iter().position(|row| row["id"] == id) {
            let mut next = index.as_ref().clone();
            apply(Arc::make_mut(&mut next.recordings[position]));
            let receipt = self.publish(&next, (generation, id.into()), None)?;
            *index = Arc::new(next);
            return Ok(Some(receipt));
        }
        let Some(delete) = index.pending_deletes.get(id) else {
            return Ok(None);
        };
        // Keep the update hidden unless deletion rolls back. The ordered
        // snapshot publishes the updated row if the preceding delete fails.
        let mut row = delete.row.lock().unwrap();
        let mut updated = row.as_ref().clone();
        apply(&mut updated);
        let updated = Arc::new(updated);
        let (reply, receipt) = mpsc::channel();
        self.publish_with_reply(
            IndexEdit::Row {
                row: Some(updated.clone()),
                registration: None,
                delete: None,
            },
            Some((generation, id.into())),
            None,
            None,
            Box::new(move |result| {
                let _ = reply.send(result);
            }),
        )?;
        *row = updated;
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
        next.delete_sequence = next.delete_sequence.saturating_add(1);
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
            IndexEdit::Row {
                row: None,
                registration: None,
                delete: Some(edit),
            },
            Some((None, id.into())),
            None,
            None,
            Box::new(move |result| {
                reply(result.map(|()| true).map_err(Into::into));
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
        let temp = PreviewDirectory::open(&self.store.directory().join(".previews"))?;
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
                matches!(r["status"].as_str(), Some("success" | "partial" | "failed"))
                    && r["storage_format"] == "wav"
            })
            .collect::<Vec<_>>();
        let mut result =
            json!({"compressed_count":0,"bytes_saved":0,"error_count":0,"skipped_count":0});
        let mut attempted = 0;
        for candidate in candidates {
            if cancel.is_cancelled() || attempted == max_files {
                break;
            }
            if self.has_wav_skip(&candidate) {
                result["skipped_count"] = json!(result["skipped_count"].as_u64().unwrap() + 1);
                continue;
            }
            attempted += 1;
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
    fn has_wav_skip(&self, candidate: &Value) -> bool {
        let Some(id) = candidate["id"].as_str() else {
            return false;
        };
        let fingerprint = self.wav_skips.lock().unwrap().get(id).cloned();
        fingerprint.is_some_and(|fingerprint| {
            self.path(id)
                .and_then(|path| WavFingerprint::read(&path).ok())
                == Some(fingerprint)
        })
    }

    fn remember_wav_skip(&self, id: &str, fingerprint: WavFingerprint) {
        let current = self.state.lock().unwrap().clone();
        let mut skips = self.wav_skips.lock().unwrap();
        skips.retain(|id, _| current.recordings.iter().any(|row| row["id"] == *id));
        skips.insert(id.to_owned(), fingerprint);
        let path = self.store.directory().join(SKIP_FILE);
        let write = |bytes: &[u8]| -> Result<()> {
            prepare_atomic_write_limited(&path, bytes, 16 * 1024)?
                .commit_with_sync_hook(None)?
                .warn_if_uncertain();
            Ok(())
        };
        if let Err(error) = serde_json::to_vec(&*skips)
            .map_err(Into::into)
            .and_then(|bytes| write(&bytes))
        {
            eprintln!("Could not persist history compression skip: {error}");
        }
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
        let fingerprint = WavFingerprint::read(&source)?;
        if !valid_archive_wav(&source, fingerprint.bytes)? {
            self.remember_wav_skip(id, fingerprint);
            return Ok(None);
        }
        let temporary = tempfile::tempdir_in(self.store.directory())?;
        let encoded = temporary.path().join("encoded.flac");
        convert(&source, &encoded, true, cancel).await?;
        #[cfg(target_os = "macos")]
        if let Err(error) = flac::declared_frames(&encoded)
            && (error.is::<UnverifiedAudioFormat>() || invalid_audio(&error))
        {
            self.remember_wav_skip(id, fingerprint);
            return Ok(None);
        }
        if fs::metadata(&encoded)?.len() >= fingerprint.bytes {
            self.remember_wav_skip(id, fingerprint);
            return Ok(None);
        }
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
        fs::File::open(&encoded)?.sync_all()?;
        #[cfg(test)]
        if let Some(hook) = &self.before_archive_rename {
            hook();
        }
        fs::rename(&encoded, &destination)?;
        persistence::sync_directory(self.store.directory())?;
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
            let current = Arc::make_mut(current);
            current["filename"] = json!(filename);
            current["storage_format"] = json!("flac");
            current["original_bytes"] = json!(original_size);
            current["stored_bytes"] = json!(encoded_size);
            next.refresh_storage();
            let next = Arc::new(next);
            let receipt = self.publish(&next, (None, id.into()), Some(source))?;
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
        let mut imported = Vec::new();
        let mut copied = Vec::new();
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
            let record = Arc::new(record);
            next.recordings.push(record.clone());
            imported.push(record);
            copied.push(destination);
        }
        let count = imported.len();
        if count > 0 {
            next.resolve_registrations();
            next.refresh_storage();
            let receipt = match self.publish_edit(IndexEdit::Import(imported), None, None) {
                Ok(receipt) => receipt,
                Err(error) => {
                    drop(index);
                    for path in copied {
                        let _ = remove_if_present(&path);
                    }
                    return Err(error);
                }
            };
            *index = Arc::new(next);
            drop(index);
            wait_for_write(receipt)?;
        }
        Ok(count)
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
    _temporary: Option<PreviewDirectory>,
}

fn valid_archive_wav(path: &Path, bytes: u64) -> Result<bool> {
    use std::io::{ErrorKind, Seek};
    let reader = match hound::WavReader::open(path) {
        Ok(reader) => reader,
        Err(hound::Error::IoError(error))
            if !matches!(
                error.kind(),
                ErrorKind::InvalidData | ErrorKind::UnexpectedEof
            ) =>
        {
            return Err(error.into());
        }
        Err(_) => return Ok(false),
    };
    let spec = reader.spec();
    let frames = u64::from(reader.duration());
    let start = reader.into_inner().stream_position()?;
    Ok(frames > 0
        && spec.sample_rate == 16_000
        && spec.channels == 1
        && spec.bits_per_sample == 16
        && spec.sample_format == hound::SampleFormat::Int
        && start.saturating_add(frames * 2) <= bytes)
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

// Matching PCM proves it is safe to retire the WAV. A complete FLAC
// decode can provide playable audio when the WAV is damaged, but without
// matching PCM keep the damaged source available for recovery.
#[cfg(target_os = "macos")]
fn verify_audio_pair<'a>(wav: &'a Path, flac: &'a Path) -> Option<(&'a Path, Option<&'a Path>)> {
    let cancel = CancellationToken::new();
    match (
        wav_digest(wav, &cancel),
        flac::declared_digest(flac, &cancel),
    ) {
        (Ok((frames, wav_hash)), Ok((flac_frames, flac_hash)))
            if u64::from(frames) == flac_frames && wav_hash == flac_hash =>
        {
            Some((flac, Some(wav)))
        }
        (Ok(_), Err(error)) => Some((wav, invalid_audio(&error).then_some(flac))),
        (Err(error), Ok(_)) if invalid_audio(&error) => Some((flac, None)),
        _ => None,
    }
}

#[cfg(target_os = "macos")]
fn invalid_audio(error: &anyhow::Error) -> bool {
    use std::io::ErrorKind::{InvalidData, UnexpectedEof};
    if error.is::<UnverifiedAudioFormat>()
        || error.is::<flac::CodecStatus>()
        || matches!(
            error.downcast_ref::<hound::Error>(),
            Some(hound::Error::Unsupported)
        )
    {
        return false;
    }
    if let Some(error) = error.downcast_ref::<std::io::Error>() {
        return matches!(error.kind(), InvalidData | UnexpectedEof);
    }
    if let Some(hound::Error::IoError(error)) = error.downcast_ref::<hound::Error>() {
        return matches!(error.kind(), InvalidData | UnexpectedEof);
    }
    true
}

#[derive(Debug)]
struct UnverifiedAudioFormat;

impl std::fmt::Display for UnverifiedAudioFormat {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("unsupported audio verification format")
    }
}

impl std::error::Error for UnverifiedAudioFormat {}

#[cfg(not(target_os = "macos"))]
fn verify_audio_pair<'a>(_: &'a Path, _: &'a Path) -> Option<(&'a Path, Option<&'a Path>)> {
    None
}

#[cfg(not(target_os = "macos"))]
fn verify_archive(_: &Path, _: &Path, _: &CancellationToken) -> Result<()> {
    anyhow::bail!("lossless archival requires the macOS audio converter")
}

#[cfg(target_os = "macos")]
fn verify_archive(source: &Path, encoded: &Path, cancel: &CancellationToken) -> Result<()> {
    let (duration, digest) = wav_digest(source, cancel)?;
    flac::verify(encoded, duration, &digest, cancel)
}

fn wav_digest(source: &Path, cancel: &CancellationToken) -> Result<(u32, [u8; 32])> {
    use sha2::{Digest, Sha256};
    use std::io::Read;

    let reader = hound::WavReader::open(source)?;
    let spec = reader.spec();
    let duration = reader.duration();
    ensure!(duration > 0, "WAV has no declared audio frames");
    if spec.sample_format != hound::SampleFormat::Int
        || spec.bits_per_sample != 16
        || spec.sample_rate != 16_000
        || spec.channels != 1
    {
        return Err(UnverifiedAudioFormat.into());
    }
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
    Ok((duration, digest.finalize().into()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn invalid_wav_skip_survives_restart_and_is_invalidated_by_file_change() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let history = History::open_directory(dir.path()).await?;
        let mut writer = history.store().create(1, "test").await?;
        writer.append(&[3, 0].repeat(3200)).await?;
        let recording = writer.finish("completed", String::new(), None).await?;
        history.register_completed(&recording, "realtime_long", "auto", "done", Value::Null)?;
        let id = recording.id.to_string();
        let source = history.path(&id).unwrap();
        let valid = fs::read(&source)?;
        let mut invalid = valid.clone();
        invalid[0] = 0;
        fs::write(&source, &invalid)?;
        let cancel = CancellationToken::new();
        let compact = history.compact(0, 1, &cancel).await?;
        assert_eq!(compact["skipped_count"], 1);
        assert_eq!(compact["error_count"], 0);
        assert!(dir.path().join(SKIP_FILE).exists());
        history.close().await?;
        drop(history);
        let history = History::open_directory(dir.path()).await?;
        assert!(history.has_wav_skip(&history.get(&id).unwrap()));
        let mut changed = valid;
        changed.extend_from_slice(&[0, 0]);
        fs::write(&source, changed)?;
        assert!(!history.has_wav_skip(&history.get(&id).unwrap()));
        Ok(())
    }

    #[tokio::test]
    async fn startup_and_close_remove_orphan_previews_but_keep_active_leases() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path().join(".previews");
        fs::create_dir(&root)?;
        let flat = root.join("preview-lost.wav");
        let orphan = root.join("preview-crashed");
        fs::write(&flat, b"preview")?;
        fs::create_dir(&orphan)?;
        fs::write(orphan.join("decoded.wav"), b"preview")?;
        let active = PreviewDirectory::open(&root)?;
        let active_wav = active.path().join("decoded.wav");
        fs::write(&active_wav, b"active")?;
        // Create the actual recording store first. It owns its own path.
        let store = RecordingStore::open(dir.path().join("recordings")).await?;
        let legacy = dir.path().join(".tmp-old-microphone-preview");
        drop(RecordingStore::open(legacy.join("recordings")).await?);
        let other = dir.path().join(".tmp-unrelated");
        fs::create_dir(&other)?;
        PreviewDirectory::cleanup_legacy_microphone_previews(dir.path())?;
        assert!(!legacy.exists() && other.exists());
        PreviewDirectory::cleanup(&root)?;
        assert!(!flat.exists() && !orphan.exists() && active_wav.exists());
        let history = History::open(store).await?;
        let own = history.store().directory().join(".previews");
        fs::create_dir(&own)?;
        let abandoned = own.join("preview-abandoned.wav");
        fs::write(&abandoned, [])?;
        history.close().await?;
        assert!(!abandoned.exists());
        assert!(active_wav.exists());
        Ok(())
    }

    #[tokio::test]
    async fn commit_journal_restores_final_and_raw_text_across_two_opens() -> Result<()> {
        for (status, sidecar_status) in [("success", "completed"), ("partial", "failed")] {
            assert_commit_journal_recovery(status, sidecar_status).await?;
        }
        Ok(())
    }

    async fn assert_commit_journal_recovery(status: &str, sidecar_status: &str) -> Result<()> {
        let dir = tempfile::tempdir()?;
        let history = History::open_directory(dir.path()).await?;
        let mut writer = history.store().create(42, "fixture").await?;
        writer.append(&[1, 0, 2, 0]).await?;
        let record = writer
            .finish(sidecar_status, "provider sidecar".into(), None)
            .await?;
        let journal = CommitJournal {
            recording_id: record.id.to_string(),
            generation: 42,
            commit_id: None,
            status: status.into(),
            raw_text: "raw transcript".into(),
            final_text: "Final transcript.".into(),
            billing: json!({"total_cost_cny":0.25}),
            mode: "walkie_talkie".into(),
            language: "en".into(),
        };
        history.register(&record, "unknown", "auto")?;
        history.write_journal(&journal)?;
        history.close().await?;
        drop(history);
        let mut previous = None;
        for _ in 0..2 {
            let history = History::open_directory(dir.path()).await?;
            let rows = history.list();
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0]["status"], status);
            assert_eq!(rows[0]["transcript"], journal.final_text);
            assert_eq!(rows[0]["raw_text"], journal.raw_text);
            assert_eq!(rows[0]["final_text"], journal.final_text);
            assert_eq!(rows[0]["billing"], journal.billing);
            assert_eq!(rows[0]["language"], "en");
            assert_eq!(fs::metadata(dir.path().join(&record.filename))?.len(), 48);
            assert!(!journal_path(dir.path(), &journal.recording_id).exists());
            if let Some(previous) = previous {
                assert_eq!(rows, previous);
            }
            previous = Some(rows);
            history.close().await?;
        }
        Ok(())
    }

    #[tokio::test]
    async fn archive_barrier_preserves_wav_until_synced_flac_index_is_installed() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut history = History::open_directory(dir.path()).await?;
        let mut writer = history.store().create(1, "fixture").await?;
        writer.append(&[1, 0, 2, 0]).await?;
        let record = writer.finish("completed", "raw".into(), None).await?;
        history.register_completed(&record, "realtime_long", "auto", "raw", Value::Null)?;
        let id = record.id.to_string();
        let source = history.path(&id).unwrap();
        let destination = source.with_extension("flac");
        let encoded = dir.path().join("verified.flac");
        // This unit test enters the barrier after the independent PCM verifier.
        fs::write(&encoded, b"verified fixture")?;
        let candidate = history.get(&id).unwrap();
        let (file_synced, file_ready) = oneshot::channel();
        let (index_ready, index_waiting) = oneshot::channel();
        let (rename, wait_rename) = mpsc::channel();
        let (publish, wait_publish) = mpsc::channel();
        let gate = |entered: oneshot::Sender<()>, wait: mpsc::Receiver<()>| -> HistoryHook {
            let channels = Mutex::new(Some((entered, wait)));
            Arc::new(move || {
                if let Some((entered, wait)) = channels.lock().unwrap().take() {
                    let _ = entered.send(());
                    wait.recv_timeout(Duration::from_secs(5)).unwrap();
                }
            })
        };
        history.before_archive_rename = Some(gate(file_synced, wait_rename));
        history.set_write_hook_for_test(Some(gate(index_ready, wait_publish)));
        let archive = history.clone();
        let original = source.clone();
        let temporary = encoded.clone();
        let installation = tokio::task::spawn_blocking(move || -> Result<()> {
            let receipt = archive
                .publish_archive(
                    &candidate,
                    original,
                    temporary,
                    (48, 16),
                    &CancellationToken::new(),
                )?
                .context("archive not installed")?;
            wait_for_write(receipt)
        });
        file_ready.await?;
        assert!(source.exists() && encoded.exists() && !destination.exists());
        rename.send(())?;
        index_waiting.await?;
        assert!(source.exists() && destination.exists() && !encoded.exists());
        let disk: Value = serde_json::from_slice(&fs::read(dir.path().join("history.json"))?)?;
        assert_eq!(disk["recordings"][0]["storage_format"], "wav");
        publish.send(())?;
        installation.await??;
        assert!(!source.exists() && destination.exists());
        let disk: Value = serde_json::from_slice(&fs::read(dir.path().join("history.json"))?)?;
        assert_eq!(disk["recordings"][0]["storage_format"], "flac");
        history.close().await
    }

    #[tokio::test]
    async fn corrupt_dual_file_archive_falls_back_to_wav_with_indexed_text() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let history = History::open_directory(dir.path()).await?;
        let mut writer = history.store().create(1, "fixture").await?;
        writer.append(&[1, 0, 2, 0]).await?;
        let record = writer.finish("completed", "raw".into(), None).await?;
        history.register_completed(
            &record,
            "realtime_long",
            "auto",
            "indexed text",
            Value::Null,
        )?;
        history.close().await?;
        drop(history);
        let id = record.id.to_string();
        let wav = fs::canonicalize(dir.path())?.join(&record.filename);
        let flac = dir.path().join(format!("{id}.flac"));
        let mut streaminfo = vec![0; 42];
        streaminfo[..8].copy_from_slice(b"fLaC\x80\x00\x00\x22");
        fs::write(&flac, streaminfo)?;
        let path = dir.path().join("history.json");
        let mut persisted: Value = serde_json::from_slice(&fs::read(&path)?)?;
        persisted["recordings"][0]["filename"] = json!(format!("{id}.flac"));
        fs::write(path, serde_json::to_vec(&persisted)?)?;
        for _ in 0..2 {
            let history = History::open_directory(dir.path()).await?;
            assert_eq!(history.path(&id), Some(wav.clone()));
            assert_eq!(history.get(&id).unwrap()["transcript"], "indexed text");
            assert!(!flac.exists());
            history.close().await?;
        }
        Ok(())
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn wav_index_never_discards_valid_flac_with_truncated_or_different_wav() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let history = History::open_directory(dir.path()).await?;
        let pcm: Vec<_> = (0..16_000)
            .flat_map(|i| ((i % 40) as i16 * 10).to_le_bytes())
            .collect();
        let mut writer = history.store().create(1, "fixture").await?;
        writer.append(&pcm).await?;
        let record = writer
            .finish("completed", "audio transcript".into(), None)
            .await?;
        history.register_completed(
            &record,
            "realtime_long",
            "auto",
            "audio transcript",
            Value::Null,
        )?;
        let id = record.id.to_string();
        let wav = history.path(&id).unwrap();
        let flac = wav.with_extension("flac");
        history.close().await?;
        drop(history);
        convert(&wav, &flac, true, &CancellationToken::new()).await?;
        let mut different_wav = fs::read(&wav)?;
        different_wav[44] ^= 1;
        fs::write(&wav, &different_wav)?;
        let history = History::open_directory(dir.path()).await?;
        assert_eq!(history.path(&id), Some(wav.clone()));
        assert!(flac.is_file() && wav.is_file());
        history.close().await?;
        drop(history);

        fs::write(&wav, &different_wav[..58])?;
        for _ in 0..2 {
            let history = History::open_directory(dir.path()).await?;
            assert_eq!(history.path(&id), Some(flac.clone()));
            assert!(flac.is_file() && wav.is_file());
            assert_eq!(history.get(&id).unwrap()["transcript"], "audio transcript");
            history.close().await?;
        }
        Ok(())
    }

    #[tokio::test]
    async fn retry_journal_replays_for_a_migrated_recording_id() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let history = History::open_directory(dir.path()).await?;
        history.close().await?;
        drop(history);
        let id = "2026-11-30T09-00-00";
        let filename = format!("{id}.wav");
        fs::write(
            dir.path().join(&filename),
            crate::wave::wav_bytes(&[1, 0, 2, 0])?,
        )?;
        fs::write(
            dir.path().join("history.json"),
            serde_json::to_vec(&json!({
                "schema_version":1, "recordings":[{"id":id,"filename":filename,
                    "status":"success","transcript":"old",
                    "stored_bytes":48,"original_bytes":48,"storage_format":"wav"}]
            }))?,
        )?;
        let history = History::open_directory(dir.path()).await?;
        let journal = CommitJournal {
            recording_id: id.into(),
            generation: 0,
            commit_id: Some(uuid::Uuid::new_v4()),
            status: "success".into(),
            raw_text: "updated".into(),
            final_text: "Updated.".into(),
            billing: Value::Null,
            mode: "realtime_long".into(),
            language: "auto".into(),
        };
        history.write_journal(&journal)?;
        history.close().await?;
        drop(history);
        let history = History::open_directory(dir.path()).await?;
        assert_eq!(history.list().len(), 1);
        assert_eq!(history.get(id).unwrap()["final_text"], "Updated.");
        assert_eq!(history.get(id).unwrap()["transcript"], "Updated.");
        history.close().await
    }

    #[tokio::test]
    async fn older_publication_cannot_remove_newer_retry_journal_of_same_generation() -> Result<()>
    {
        let dir = tempfile::tempdir()?;
        let history = History::open_directory(dir.path()).await?;
        let mut writer = history.store().create(1, "fixture").await?;
        writer.append(&[1, 0, 2, 0]).await?;
        let record = writer.finish("completed", "old raw".into(), None).await?;
        let id = record.id.to_string();
        let mut journal = CommitJournal {
            recording_id: id.clone(),
            generation: 1,
            commit_id: Some(uuid::Uuid::new_v4()),
            status: "success".into(),
            raw_text: "old raw".into(),
            final_text: "Old delivered.".into(),
            billing: Value::Null,
            mode: "realtime_long".into(),
            language: "auto".into(),
        };
        history.register(&record, &journal.mode, &journal.language)?;
        let entered = Arc::new(tokio::sync::Notify::new());
        let (release, gate) = mpsc::channel();
        let gate = Mutex::new(Some(gate));
        let waiting = entered.clone();
        history.set_write_hook_for_test(Some(Arc::new(move || {
            if let Some(gate) = gate.lock().unwrap().take() {
                waiting.notify_one();
                gate.recv_timeout(Duration::from_secs(5)).unwrap();
            }
        })));
        history.write_journal(&journal)?;
        history.queue_result(Some(&record), &journal, true, Box::new(|_| {}))?;
        tokio::time::timeout(Duration::from_secs(2), entered.notified()).await?;
        journal.commit_id = Some(uuid::Uuid::new_v4());
        journal.final_text = "New retry.".into();
        journal.raw_text = journal.final_text.clone();
        history.write_journal(&journal)?;
        release.send(())?;
        history.close().await?;
        drop(history);
        assert_eq!(
            read_commit(&journal_path(dir.path(), &id), &id)?.commit_id,
            journal.commit_id
        );
        let history = History::open_directory(dir.path()).await?;
        assert_eq!(history.get(&id).unwrap()["transcript"], "New retry.");
        assert_eq!(history.get(&id).unwrap()["final_text"], "New retry.");
        history.close().await
    }

    #[tokio::test]
    async fn fully_cleaned_delete_rejects_late_commit_journal_across_restart() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let history = History::open_directory(dir.path()).await?;
        let mut writer = history.store().create(3, "fixture").await?;
        writer.append(&[1, 0, 2, 0]).await?;
        let record = writer.finish("completed", "raw".into(), None).await?;
        history.register_completed(&record, "realtime_long", "auto", "original", Value::Null)?;
        let id = record.id.to_string();
        let journal = CommitJournal {
            recording_id: id.clone(),
            generation: 3,
            commit_id: Some(uuid::Uuid::new_v4()),
            status: "success".into(),
            raw_text: "late".into(),
            final_text: "Late.".into(),
            billing: Value::Null,
            mode: "realtime_long".into(),
            language: "auto".into(),
        };
        assert!(history.delete_async(&id).await?);
        let index = history.state.lock().unwrap().clone();
        assert!(!index.deleted.contains(&id) && !index.pending_deletes.contains_key(&id));
        assert!(
            history
                .write_journal(&journal)
                .unwrap_err()
                .to_string()
                .contains("no longer exists")
        );
        let receipt = history.publish_edit(IndexEdit::Persist, None, None)?;
        tokio::task::spawn_blocking(move || wait_for_write(receipt)).await??;
        history.close().await?;
        drop(history);
        assert!(!journal_path(dir.path(), &id).exists());
        let history = History::open_directory(dir.path()).await?;
        assert!(history.get(&id).is_none());
        history.close().await
    }

    #[tokio::test]
    async fn publisher_bounds_queued_bytes_and_count_and_coalesces_receipts() -> Result<()> {
        let queue = PublicationQueue::default();
        let dir = tempfile::tempdir()?;
        let store = RecordingStore::open(dir.path()).await?;
        let make_edit = |n, bytes| {
            Publication::Write(Box::new(Write {
                store: store.clone(),
                recording: Some((None, "same-record".into())),
                edit: IndexEdit::Row {
                    row: Some(Arc::new(json!(n))),
                    registration: None,
                    delete: None,
                },
                remove_source: None,
                journal: None,
                replies: vec![(None, Box::new(|_| {}))],
                bytes,
            }))
        };
        assert!(queue.send(make_edit(0, PUBLISH_BYTES + 1)).is_err());
        for n in 0..PUBLISH_ITEMS {
            queue.send(make_edit(n, PUBLISH_BYTES))?;
        }
        assert!(queue.send(make_edit(64, 0)).is_err());
        assert_eq!(queue.state.lock().unwrap().items.len(), 1);
        let Some(Publication::Write(write)) = queue.receive() else {
            panic!("missing edit");
        };
        assert_eq!(write.replies.len(), PUBLISH_ITEMS);
        let IndexEdit::Row { row: Some(row), .. } = write.edit else {
            panic!("missing row");
        };
        assert_eq!(*row, PUBLISH_ITEMS - 1);
        assert_eq!(queue.state.lock().unwrap().bytes, 0);
        Ok(())
    }

    #[tokio::test]
    async fn installed_tombstone_cleanup_failure_never_restores_deleted_audio() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let history = History::open_directory(dir.path()).await?;
        let mut writer = history.store().create(1, "fixture").await?;
        writer.append(&[1, 0, 2, 0]).await?;
        let record = writer.finish("completed", "raw".into(), None).await?;
        history.register_completed(&record, "realtime_long", "auto", "indexed", Value::Null)?;
        let id = record.id.to_string();
        let sidecar = dir.path().join(format!("{id}.json"));
        fs::remove_file(&sidecar)?;
        fs::create_dir(&sidecar)?;
        let error = history.delete_async(&id).await.unwrap_err();
        assert!(matches!(
            error.downcast_ref::<PublishFailure>(),
            Some(PublishFailure::CleanupPending(_))
        ));
        assert!(!dir.path().join(&record.filename).exists());
        assert!(history.get(&id).is_none());
        let disk: Value = serde_json::from_slice(&fs::read(dir.path().join("history.json"))?)?;
        assert_eq!(disk["deleted"], json!([id]));
        assert!(history.close().await.is_err());
        drop(history);
        fs::remove_dir(&sidecar)?;
        let history = History::open_directory(dir.path()).await?;
        assert!(history.get(&id).is_none());
        history.close().await
    }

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
