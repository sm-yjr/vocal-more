// SPDX-License-Identifier: GPL-3.0-only
//! A session owns one streaming WAV writer. No whole-recording PCM allocation.
use anyhow::{Context, Result, bail, ensure};
use bytes::Bytes;
use fs2::FileExt;
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::{
    fs::{self, File},
    io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt},
    sync::{OwnedSemaphorePermit, Semaphore, mpsc, watch},
    task::JoinHandle,
};
use uuid::Uuid;

const HEADER_BYTES: u64 = 44;
const MAX_PCM_BYTES: u64 = u32::MAX as u64 - 36;
const MAX_METADATA_BYTES: usize = 2 * 1024 * 1024;
const STORE_MARKER: &str = ".vocal-more-rust-store.json";
const ARCHIVE_BYTE_BUDGET: u32 = 8 * 1024 * 1024;
const PCM_BUFFER_BYTES: usize = 64 * 1024;

fn is_false(value: &bool) -> bool {
    !*value
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Recording {
    pub schema_version: u32,
    pub id: Uuid,
    pub generation: u64,
    pub created_unix_ms: u64,
    pub status: String,
    pub pcm_bytes: u64,
    pub sample_rate: u32,
    pub channels: u16,
    pub filename: String,
    pub model: String,
    pub transcript: String,
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub audio_discontinuity: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CommittedSegment {
    pub pcm: std::ops::Range<u64>,
    pub text: String,
}

/// Committed spans of a sealed, incomplete recording. Gaps in the ordered
/// spans are the only audio that still needs transcription.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RecordingRecovery {
    pub pcm_bytes: u64,
    pub committed: Vec<CommittedSegment>,
}

impl RecordingRecovery {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.pcm_bytes > 0
                && self.pcm_bytes <= MAX_PCM_BYTES
                && self.pcm_bytes.is_multiple_of(2)
                && self.committed.len() <= 4096,
            "invalid segmented recording recovery"
        );
        let mut end = 0;
        let mut text_bytes = 0;
        for segment in &self.committed {
            ensure!(
                segment.pcm.start >= end
                    && segment.pcm.start < segment.pcm.end
                    && segment.pcm.end <= self.pcm_bytes
                    && segment.pcm.start.is_multiple_of(2)
                    && segment.pcm.end.is_multiple_of(2)
                    && !segment.text.trim().is_empty(),
                "invalid committed segment"
            );
            end = segment.pcm.end;
            text_bytes += segment.text.len() + usize::from(text_bytes > 0);
            ensure!(
                text_bytes <= crate::protocol::MAX_TRANSCRIPT_BYTES,
                "segmented transcript exceeds size limit"
            );
        }
        Ok(())
    }
}

struct StoreInner {
    dir: PathBuf,
    // An OS lock is released on process death, allowing crash recovery.
    lock: std::fs::File,
    pending: Mutex<HashMap<Uuid, tokio::sync::watch::Receiver<()>>>,
}

impl Drop for StoreInner {
    fn drop(&mut self) {
        // Release ownership before close even if another handle temporarily
        // shares the open file description (for example, during fork/exec).
        let _ = FileExt::unlock(&self.lock);
    }
}

#[derive(Clone)]
pub struct RecordingStore(Arc<StoreInner>);

impl RecordingStore {
    pub async fn open(dir: impl AsRef<Path>) -> Result<Self> {
        let (store, _, _) = Self::open_indexed(dir, |_| Ok(((), HashSet::new()))).await?;
        Ok(store)
    }

    /// Load the application index under the directory lock and recover only
    /// WAVs the index has not already accounted for.
    pub async fn open_indexed<T>(
        dir: impl AsRef<Path>,
        load_index: impl FnOnce(&Path) -> Result<(T, HashSet<String>)>,
    ) -> Result<(Self, T, Vec<Recording>)> {
        let dir = dir.as_ref();
        fs::create_dir_all(dir)
            .await
            .context("create Rust recording directory")?;
        let dir = fs::canonicalize(dir).await?;
        if !dir.join(STORE_MARKER).exists() {
            let mut entries = fs::read_dir(&dir).await?;
            while let Some(entry) = entries.next_entry().await? {
                ensure!(
                    entry.file_name() == ".vocal-more-rust.lock",
                    "data directory is not empty and is not a Rust store; choose a separate directory"
                );
            }
        }
        let lock = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(dir.join(".vocal-more-rust.lock"))?;
        FileExt::try_lock_exclusive(&lock).context("another Rust host owns the data directory")?;
        if !dir.join(STORE_MARKER).exists() {
            let mut marker = File::options()
                .create_new(true)
                .write(true)
                .open(dir.join(STORE_MARKER))
                .await?;
            marker
                .write_all(b"{\"schema_version\":1,\"owner\":\"vocal-more-rust\"}\n")
                .await?;
            marker.sync_all().await?;
        } else {
            let marker: serde_json::Value =
                serde_json::from_slice(&fs::read(dir.join(STORE_MARKER)).await?)?;
            ensure!(
                marker["schema_version"] == 1 && marker["owner"] == "vocal-more-rust",
                "unsupported Rust store format"
            );
        }
        let store = Self(Arc::new(StoreInner {
            dir,
            lock,
            pending: Mutex::default(),
        }));
        let (index, accounted) = load_index(store.directory())?;
        let recovered = store.recover(&accounted).await?;
        Ok((store, index, recovered))
    }

    pub(crate) fn begin_commit(&self, id: Uuid) -> tokio::sync::watch::Sender<()> {
        let (sender, receiver) = tokio::sync::watch::channel(());
        self.0.pending.lock().unwrap().insert(id, receiver);
        sender
    }

    pub(crate) fn end_commit(&self, id: Uuid) {
        self.0.pending.lock().unwrap().remove(&id);
    }

    /// Wait for a terminal sidecar write before removing a recording's files.
    pub async fn wait_for_commit(&self, id: Uuid) {
        let pending = self.0.pending.lock().unwrap().get(&id).cloned();
        if let Some(mut receipt) = pending {
            let _ = receipt.changed().await;
        }
    }

    pub fn directory(&self) -> &Path {
        &self.0.dir
    }

    pub async fn create(&self, generation: u64, model: &str) -> Result<RecordingWriter> {
        let mut writer = self.reserve(generation, model)?;
        writer.ensure_open().await?;
        Ok(writer)
    }

    /// Reserve identity without putting durable file creation on the control
    /// path. The session opens it on its first append (or terminal commit).
    pub fn reserve(&self, generation: u64, model: &str) -> Result<RecordingWriter> {
        let id = Uuid::new_v4();
        let partial = self.0.dir.join(format!("{id}.wav.part"));
        let record = Recording {
            schema_version: 1,
            id,
            generation,
            created_unix_ms: SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis() as u64,
            status: "recording".into(),
            pcm_bytes: 0,
            sample_rate: crate::SAMPLE_RATE,
            channels: 1,
            filename: format!("{id}.wav.part"),
            model: model.into(),
            transcript: String::new(),
            error: None,
            audio_discontinuity: false,
        };
        Ok(RecordingWriter {
            store: self.clone(),
            writer: None,
            pending_pcm: Vec::new(),
            flushed_pcm_bytes: 0,
            initialized: false,
            seal_state: SealState::Open,
            record,
            partial,
            #[cfg(test)]
            fail_next_pcm_flush: false,
            #[cfg(test)]
            fail_next_wav_directory_sync: false,
        })
    }

    pub async fn get(&self, id: Uuid) -> Result<Recording> {
        self.read_metadata(&self.0.dir.join(format!("{id}.json")))
            .await
    }

    pub async fn recording_recovery(&self, id: Uuid) -> Result<Option<RecordingRecovery>> {
        #[derive(Deserialize)]
        struct StoredRecovery {
            #[serde(default)]
            segment_recovery: Option<RecordingRecovery>,
        }
        let path = self.directory().join(format!("{id}.json"));
        let metadata = fs::symlink_metadata(&path).await?;
        ensure!(
            metadata.is_file() && metadata.len() <= MAX_METADATA_BYTES as u64,
            "invalid recording metadata file"
        );
        let stored: StoredRecovery = serde_json::from_slice(&fs::read(path).await?)?;
        if let Some(recovery) = &stored.segment_recovery {
            recovery.validate()?;
        }
        Ok(stored.segment_recovery)
    }

    pub async fn list(&self) -> Result<Vec<Recording>> {
        self.list_unindexed(&HashSet::new()).await
    }

    pub async fn list_unindexed(&self, accounted: &HashSet<String>) -> Result<Vec<Recording>> {
        let mut result = Vec::new();
        let mut entries = fs::read_dir(&self.0.dir).await?;
        while let Some(entry) = entries.next_entry().await? {
            let path = entry.path();
            if path.extension().is_some_and(|x| x == "json")
                && path
                    .file_stem()
                    .and_then(|x| x.to_str())
                    .is_some_and(|x| !accounted.contains(x) && Uuid::parse_str(x).is_ok())
                && let Some(record) = self.read_recovery_sidecar(&path).await
            {
                result.push(record);
            }
        }
        result.sort_unstable_by_key(|r| std::cmp::Reverse(r.created_unix_ms));
        Ok(result)
    }

    async fn read_metadata(&self, path: &Path) -> Result<Recording> {
        let metadata = fs::symlink_metadata(path).await?;
        ensure!(
            metadata.is_file() && metadata.len() <= MAX_METADATA_BYTES as u64,
            "invalid recording metadata file"
        );
        let record: Recording = serde_json::from_slice(&fs::read(path).await?)?;
        ensure!(record.schema_version == 1, "unsupported recording schema");
        let file_id = path
            .file_stem()
            .and_then(|s| s.to_str())
            .context("invalid recording path")?;
        ensure!(
            file_id == record.id.to_string(),
            "recording ID does not match metadata path"
        );
        ensure!(
            record.sample_rate == crate::SAMPLE_RATE
                && record.channels == 1
                && record.pcm_bytes <= MAX_PCM_BYTES
                && (record.filename == format!("{file_id}.wav")
                    || record.filename == format!("{file_id}.wav.part")),
            "invalid recording metadata"
        );
        Ok(record)
    }

    async fn read_recovery_sidecar(&self, path: &Path) -> Option<Recording> {
        match self.read_metadata(path).await {
            Ok(record) => Some(record),
            Err(error)
                if error
                    .downcast_ref::<std::io::Error>()
                    .is_some_and(|error| error.kind() == std::io::ErrorKind::NotFound) =>
            {
                None
            }
            Err(_) => {
                let quarantine = self.directory().join(".recovery-quarantine");
                let destination = quarantine.join(format!("{}.json", Uuid::new_v4()));
                if fs::create_dir_all(&quarantine).await.is_ok()
                    && fs::symlink_metadata(&quarantine)
                        .await
                        .is_ok_and(|meta| meta.is_dir())
                    && fs::rename(path, destination).await.is_ok()
                {
                    eprintln!(
                        "Preserved invalid recording sidecar in .recovery-quarantine: {path:?}"
                    );
                } else {
                    eprintln!("Ignored unreadable recording sidecar: {path:?}");
                }
                None
            }
        }
    }

    async fn save_metadata(&self, record: &Recording) -> Result<()> {
        self.save_metadata_with_recovery(record, None).await
    }

    async fn save_metadata_with_recovery(
        &self,
        record: &Recording,
        recovery: Option<&RecordingRecovery>,
    ) -> Result<()> {
        #[derive(Serialize)]
        struct Metadata<'a> {
            #[serde(flatten)]
            record: &'a Recording,
            #[serde(skip_serializing_if = "Option::is_none")]
            segment_recovery: Option<&'a RecordingRecovery>,
        }
        let _timing = crate::diagnostics::Timing::new("core_metadata");
        let encoded = serde_json::to_vec_pretty(&Metadata {
            record,
            segment_recovery: recovery,
        })?;
        ensure!(
            encoded.len() <= MAX_METADATA_BYTES,
            "recording metadata exceeds size limit"
        );
        let path = self.0.dir.join(format!("{}.json", record.id));
        let temporary = path.with_extension("json.tmp");
        let mut file = File::create(&temporary).await?;
        file.write_all(&encoded).await?;
        file.sync_all().await?;
        drop(file);
        fs::rename(&temporary, path).await?;
        self.sync_directory().await
    }

    async fn sync_directory(&self) -> Result<()> {
        #[cfg(unix)]
        File::open(&self.0.dir).await?.sync_all().await?;
        Ok(())
    }

    async fn quarantine_partial(&self, path: &Path, id: Uuid) -> Result<()> {
        let quarantine = self.0.dir.join(".recovery-quarantine");
        fs::create_dir_all(&quarantine).await?;
        let destination = quarantine.join(format!("{id}-{}.wav.part", Uuid::new_v4()));
        fs::rename(path, &destination).await?;
        #[cfg(unix)]
        File::open(&quarantine).await?.sync_all().await?;
        self.sync_directory().await?;
        eprintln!("Preserved invalid partial recording {id} in .recovery-quarantine");
        Ok(())
    }

    async fn recover(&self, accounted: &HashSet<String>) -> Result<Vec<Recording>> {
        let quarantine = self.directory().join(".recovery-quarantine");
        if fs::symlink_metadata(&quarantine)
            .await
            .is_ok_and(|m| m.is_dir())
        {
            let mut files = fs::read_dir(&quarantine).await?;
            while let Some(entry) = files.next_entry().await? {
                let meta = fs::symlink_metadata(entry.path()).await?;
                if meta.is_file()
                    && meta
                        .modified()
                        .ok()
                        .and_then(|t| t.elapsed().ok())
                        .is_some_and(|age| age >= Duration::from_secs(30 * 86_400))
                {
                    fs::remove_file(entry.path()).await?;
                }
            }
        }
        let mut recovered = Vec::new();
        let mut sealed = Vec::new();
        let mut entries = fs::read_dir(self.directory()).await?;
        while let Some(entry) = entries.next_entry().await? {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name.starts_with(".tmp") && entry.file_type().await?.is_dir() {
                fs::remove_dir_all(entry.path()).await?;
                continue;
            }
            // Legacy history preparation files are never committed state.
            if (name.starts_with(".history-prepared-") || name.starts_with(".commit-prepared-"))
                && name.ends_with(".tmp")
            {
                if entry.file_type().await?.is_file() {
                    fs::remove_file(entry.path()).await?;
                }
                continue;
            }
            if let Some(stem) = name.strip_suffix(".flac") {
                if let Ok(id) = Uuid::parse_str(stem)
                    && !accounted.contains(stem)
                    && entry.file_type().await?.is_file()
                    && entry.metadata().await?.len() == 0
                    && !self.directory().join(format!("{stem}.wav")).exists()
                {
                    fs::remove_file(entry.path()).await?;
                    // A coexisting WAV and its sidecar may still be recoverable.
                    self.remove_orphan_metadata(id).await?;
                }
                continue;
            }
            let (stem, partial) = if let Some(stem) = name.strip_suffix(".wav.part") {
                (stem, true)
            } else if let Some(stem) = name.strip_suffix(".wav") {
                (stem, false)
            } else {
                continue;
            };
            let Ok(id) = Uuid::parse_str(stem) else {
                continue;
            };
            if !entry.file_type().await?.is_file() {
                continue;
            }
            let path = entry.path();
            if !partial {
                if !accounted.contains(stem) {
                    sealed.push((id, path));
                }
                continue;
            }
            let mut file = File::options().read(true).write(true).open(&path).await?;
            let length = file.metadata().await?.len();
            if length == 0 {
                drop(file);
                fs::remove_file(&path).await?;
                self.remove_orphan_metadata(id).await?;
                continue;
            }
            // Preserve a malformed partial for manual recovery.
            if length < HEADER_BYTES {
                drop(file);
                self.quarantine_partial(&path, id).await?;
                continue;
            }
            let mut header = [0u8; 44];
            file.read_exact(&mut header).await?;
            let expected = wav_header(0)?;
            if header[..4] != expected[..4] || header[8..40] != expected[8..40] {
                drop(file);
                self.quarantine_partial(&path, id).await?;
                continue;
            }
            let pcm_bytes = (length - HEADER_BYTES) & !1;
            file.set_len(HEADER_BYTES + pcm_bytes).await?;
            file.seek(std::io::SeekFrom::Start(0)).await?;
            file.write_all(&wav_header(pcm_bytes)?).await?;
            file.sync_all().await?;
            drop(file);
            let finished = self.directory().join(format!("{id}.wav"));
            if finished.exists() {
                self.quarantine_partial(&path, id).await?;
                continue;
            }
            let mut record = self.recovery_metadata(id, &path).await?;
            record.pcm_bytes = pcm_bytes;
            record.filename = format!("{id}.wav");
            if record.status != "completed" || record.transcript.trim().is_empty() {
                record.status = "interrupted".into();
                record.transcript.clear();
                record.error = Some("previous process exited before recording completed".into());
            }
            fs::rename(path, finished).await?;
            if let Err(error) = self.save_metadata(&record).await {
                eprintln!("Could not repair sidecar for recording {id}: {error}");
            }
            if !accounted.contains(&id.to_string()) {
                recovered.push(record);
            }
        }
        // A sole final WAV may predate the index, or have been sealed just
        // before a crash. Its legacy recording sidecar is sufficient evidence.
        let repaired: HashSet<_> = recovered.iter().map(|r| r.id).collect();
        for (id, path) in sealed {
            if repaired.contains(&id) {
                continue;
            }
            let meta = fs::metadata(&path).await?;
            if meta.len() == 0 {
                // History owns integrity decisions when two audio copies exist.
                if !self.directory().join(format!("{id}.flac")).exists() {
                    fs::remove_file(&path).await?;
                    self.remove_orphan_metadata(id).await?;
                }
                continue;
            }
            let mut file = File::open(&path).await?;
            let mut header = [0u8; HEADER_BYTES as usize];
            let Some(pcm_bytes) = meta.len().checked_sub(HEADER_BYTES) else {
                continue;
            };
            if file.read_exact(&mut header).await.is_err()
                || !wav_header(pcm_bytes).is_ok_and(|expected| header == expected)
            {
                continue;
            }
            let mut record = self.recovery_metadata(id, &path).await?;
            let needs_repair = record.pcm_bytes != pcm_bytes
                || record.status == "recording"
                || record.filename != format!("{id}.wav");
            if needs_repair {
                record.pcm_bytes = pcm_bytes;
                record.filename = format!("{id}.wav");
                if record.status == "recording" {
                    record.status = "interrupted".into();
                    record.transcript.clear();
                    record.error = Some("audio saved; completion metadata was interrupted".into());
                }
                if let Err(error) = self.save_metadata(&record).await {
                    eprintln!("Could not repair sidecar for recording {id}: {error}");
                }
            }
            recovered.push(record);
        }
        recovered.sort_unstable_by_key(|r| (r.created_unix_ms, r.id));
        Ok(recovered)
    }

    async fn remove_orphan_metadata(&self, id: Uuid) -> Result<()> {
        if !self.directory().join(format!("{id}.wav")).exists()
            && !self.directory().join(format!("{id}.flac")).exists()
        {
            match fs::remove_file(self.directory().join(format!("{id}.json"))).await {
                Ok(()) => (),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => (),
                Err(error) => return Err(error.into()),
            }
        }
        Ok(())
    }

    async fn recovery_metadata(&self, id: Uuid, audio: &Path) -> Result<Recording> {
        let metadata = self.directory().join(format!("{id}.json"));
        if let Some(record) = self.read_recovery_sidecar(&metadata).await {
            return Ok(record);
        }
        let created_unix_ms = fs::metadata(audio)
            .await?
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map_or(0, |elapsed| elapsed.as_millis() as u64);
        Ok(Recording {
            schema_version: 1,
            id,
            generation: 0,
            created_unix_ms,
            status: "recording".into(),
            pcm_bytes: 0,
            sample_rate: crate::SAMPLE_RATE,
            channels: 1,
            filename: String::new(),
            model: String::new(),
            transcript: String::new(),
            error: None,
            audio_discontinuity: false,
        })
    }
}

pub(crate) struct ArchiveOptions {
    pub(crate) byte_budget: u32,
    pub(crate) before_first_write:
        Option<std::pin::Pin<Box<dyn Future<Output = ()> + Send + Sync>>>,
    pub(crate) subsequent_write_delay: std::time::Duration,
}

impl Default for ArchiveOptions {
    fn default() -> Self {
        Self {
            byte_budget: ARCHIVE_BYTE_BUDGET,
            before_first_write: None,
            subsequent_write_delay: std::time::Duration::ZERO,
        }
    }
}

pub(crate) struct ArchiveWriter {
    input: Option<mpsc::UnboundedSender<(Bytes, OwnedSemaphorePermit)>>,
    budget: Arc<Semaphore>,
    byte_budget: u32,
    failure: watch::Sender<Option<String>>,
    worker: JoinHandle<Result<RecordingWriter>>,
}

pub(crate) enum ArchiveProgress {
    Appended(u64),
    Sealed(u64),
}

impl ArchiveWriter {
    pub(crate) fn spawn(
        mut writer: RecordingWriter,
        options: ArchiveOptions,
        report: impl Fn(ArchiveProgress) + Send + 'static,
    ) -> Self {
        let (input, mut queue) = mpsc::unbounded_channel::<(Bytes, OwnedSemaphorePermit)>();
        let failure = watch::Sender::new(None);
        let worker_failure = failure.clone();
        let worker = tokio::spawn(async move {
            let mut before_first_write = options.before_first_write;
            let subsequent_write_delay = options.subsequent_write_delay;
            while let Some((pcm, _permit)) = queue.recv().await {
                if let Some(stall) = before_first_write.take() {
                    stall.await;
                } else if !subsequent_write_delay.is_zero() {
                    tokio::time::sleep(subsequent_write_delay).await;
                }
                if let Err(error) = writer.append(&pcm).await {
                    Self::fail(
                        &worker_failure,
                        format!("recording archive write failed: {error}"),
                    );
                    break;
                }
                report(ArchiveProgress::Appended(writer.pcm_bytes()));
            }
            drop(queue);
            if let Err(error) = writer.seal_audio().await {
                // The writer retains both its handle and buffered state for a
                // transient failure, including an unsuccessful rename.
                if let Err(error) = writer
                    .seal_audio()
                    .await
                    .with_context(|| format!("recording seal failed (first attempt: {error})"))
                {
                    Self::fail(&worker_failure, error.to_string());
                    return Err(error);
                }
            }
            report(ArchiveProgress::Sealed(writer.pcm_bytes()));
            Ok(writer)
        });
        Self {
            input: Some(input),
            budget: Arc::new(Semaphore::new(options.byte_budget as usize)),
            byte_budget: options.byte_budget,
            failure,
            worker,
        }
    }

    fn fail(failure: &watch::Sender<Option<String>>, error: String) {
        failure.send_if_modified(|current| {
            if current.is_some() {
                return false;
            }
            *current = Some(error);
            true
        });
    }

    pub(crate) fn failure(&self) -> Option<String> {
        self.failure.borrow().clone()
    }

    pub(crate) fn subscribe_failure(&self) -> watch::Receiver<Option<String>> {
        self.failure.subscribe()
    }

    pub(crate) fn try_append(&self, pcm: Bytes) -> Result<()> {
        if let Some(error) = self.failure() {
            bail!(error);
        }
        let input = self
            .input
            .as_ref()
            .context("recording archive is closing")?;
        // Every admitted block holds its bytes until append completes. There
        // is no separate unaccounted block in flight during a stalled write.
        ensure!(!pcm.is_empty(), "empty PCM block");
        let Ok(permit) = self.budget.clone().try_acquire_many_owned(pcm.len() as u32) else {
            Self::fail(
                &self.failure,
                format!(
                    "recording archive byte budget exhausted ({} bytes); capture stopped",
                    self.byte_budget
                ),
            );
            bail!(self.failure().expect("archive failure was latched"));
        };
        input.send((pcm, permit)).map_err(|_| {
            anyhow::anyhow!(
                self.failure()
                    .unwrap_or_else(|| "recording archive worker stopped".into())
            )
        })
    }

    pub(crate) fn close(&mut self) {
        self.input.take();
    }

    pub(crate) async fn join(&mut self) -> Result<RecordingWriter> {
        self.close();
        (&mut self.worker)
            .await
            .context("recording archive worker failed")?
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SealState {
    Open,
    Sealing,
    Renamed,
    Durable,
}

pub struct RecordingWriter {
    store: RecordingStore,
    writer: Option<File>,
    pending_pcm: Vec<u8>,
    flushed_pcm_bytes: u64,
    initialized: bool,
    seal_state: SealState,
    record: Recording,
    partial: PathBuf,
    #[cfg(test)]
    fail_next_pcm_flush: bool,
    #[cfg(test)]
    fail_next_wav_directory_sync: bool,
}

impl RecordingWriter {
    async fn ensure_open(&mut self) -> Result<()> {
        if self.writer.is_none() {
            let file = File::options()
                .create_new(true)
                .write(true)
                .read(true)
                .open(&self.partial)
                .await?;
            self.writer = Some(file);
            self.pending_pcm.reserve_exact(PCM_BUFFER_BYTES);
        }
        if !self.initialized {
            let writer = self.writer.as_mut().unwrap();
            writer.seek(std::io::SeekFrom::Start(0)).await?;
            writer.write_all(&wav_header(0)?).await?;
            writer.flush().await?;
            writer.sync_all().await?;
            self.store.save_metadata(&self.record).await?;
            self.initialized = true;
        }
        Ok(())
    }
    pub fn id(&self) -> Uuid {
        self.record.id
    }
    pub fn pcm_bytes(&self) -> u64 {
        self.record.pcm_bytes
    }

    pub(crate) fn set_audio_discontinuity(&mut self, value: bool) {
        self.record.audio_discontinuity = value;
    }

    pub(crate) fn sealed_record(&self) -> Option<Recording> {
        (self.seal_state == SealState::Durable).then(|| self.record.clone())
    }

    pub async fn append(&mut self, mut pcm: &[u8]) -> Result<()> {
        ensure!(
            self.seal_state == SealState::Open,
            "recording audio sealing has already started"
        );
        ensure!(
            pcm.len().is_multiple_of(2),
            "PCM16 input must contain complete samples"
        );
        ensure!(
            self.record.pcm_bytes + pcm.len() as u64 <= MAX_PCM_BYTES,
            "WAV size limit reached"
        );
        self.ensure_open().await?;
        while !pcm.is_empty() {
            if self.pending_pcm.len() + pcm.len() > PCM_BUFFER_BYTES {
                self.flush_pcm().await?;
            }
            let (block, rest) = pcm.split_at(pcm.len().min(PCM_BUFFER_BYTES));
            self.pending_pcm.extend_from_slice(block);
            self.record.pcm_bytes += block.len() as u64;
            pcm = rest;
        }
        Ok(())
    }

    async fn flush_pcm(&mut self) -> Result<()> {
        if self.pending_pcm.is_empty() {
            return Ok(());
        }
        let file = self.writer.as_mut().unwrap();
        // Tokio File can accept a write before the OS reports its result.
        // Retain the bytes until flush confirms success. After a partial
        // write, retry from the same offset so the prefix isn't duplicated.
        file.seek(std::io::SeekFrom::Start(
            HEADER_BYTES + self.flushed_pcm_bytes,
        ))
        .await?;
        #[cfg(test)]
        if std::mem::take(&mut self.fail_next_pcm_flush) {
            file.write_all(&self.pending_pcm[..3]).await?;
            file.flush().await?;
            bail!("injected PCM flush failure after a partial write");
        }
        file.write_all(&self.pending_pcm).await?;
        file.flush().await?;
        self.flushed_pcm_bytes += self.pending_pcm.len() as u64;
        self.pending_pcm.clear();
        Ok(())
    }

    /// Seal accepted audio while the provider finalizes its response.
    pub async fn seal_audio(&mut self) -> Result<()> {
        if self.seal_state == SealState::Durable {
            return Ok(());
        }
        let started = std::time::Instant::now();
        let _timing = crate::diagnostics::Timing::new("core_seal");
        if self.seal_state != SealState::Renamed {
            self.seal_state = SealState::Sealing;
            self.ensure_open().await?;
            self.flush_pcm().await?;
            let file = self.writer.as_mut().unwrap();
            let pcm_bytes = self.flushed_pcm_bytes;
            file.seek(std::io::SeekFrom::Start(0)).await?;
            file.write_all(&wav_header(pcm_bytes)?).await?;
            file.flush().await?;
            file.sync_all().await?;
            let filename = format!("{}.wav", self.record.id);
            fs::rename(&self.partial, self.store.0.dir.join(&filename)).await?;
            self.writer.take();
            self.record.pcm_bytes = pcm_bytes;
            self.record.filename = filename;
            self.seal_state = SealState::Renamed;
        }
        // Once renamed, a failed directory sync leaves the final WAV intact.
        // A retry resumes here and makes that same rename durable.
        async {
            #[cfg(test)]
            if std::mem::take(&mut self.fail_next_wav_directory_sync) {
                bail!("injected WAV directory sync failure");
            }
            self.store.sync_directory().await
        }
        .await
        .context("recording WAV was renamed, but parent directory sync failed")?;
        self.seal_state = SealState::Durable;
        crate::diagnostics::record(crate::diagnostics::Stage::WavSealed, started.elapsed());
        Ok(())
    }

    pub async fn finish(
        self,
        status: &str,
        transcript: String,
        error: Option<String>,
    ) -> Result<Recording> {
        self.finish_with_recovery(status, transcript, error, None)
            .await
    }

    pub(crate) async fn finish_with_recovery(
        mut self,
        status: &str,
        transcript: String,
        error: Option<String>,
        recovery: Option<&RecordingRecovery>,
    ) -> Result<Recording> {
        ensure!(
            matches!(status, "completed" | "cancelled" | "failed"),
            "invalid terminal recording status"
        );
        self.seal_audio().await?;
        self.record.status = status.into();
        self.record.transcript = if status == "completed" {
            transcript
        } else {
            String::new()
        };
        self.record.error = error;
        self.store
            .save_metadata_with_recovery(&self.record, recovery)
            .await?;
        Ok(self.record)
    }
}

fn wav_header(pcm_bytes: u64) -> Result<[u8; 44]> {
    if pcm_bytes > MAX_PCM_BYTES || !pcm_bytes.is_multiple_of(2) {
        bail!("invalid WAV PCM length")
    }
    let mut header = [0u8; 44];
    header[0..4].copy_from_slice(b"RIFF");
    header[4..8].copy_from_slice(&(36 + pcm_bytes as u32).to_le_bytes());
    header[8..16].copy_from_slice(b"WAVEfmt ");
    header[16..20].copy_from_slice(&16u32.to_le_bytes());
    header[20..22].copy_from_slice(&1u16.to_le_bytes());
    header[22..24].copy_from_slice(&1u16.to_le_bytes());
    header[24..28].copy_from_slice(&crate::SAMPLE_RATE.to_le_bytes());
    header[28..32].copy_from_slice(&(crate::SAMPLE_RATE * 2).to_le_bytes());
    header[32..34].copy_from_slice(&2u16.to_le_bytes());
    header[34..36].copy_from_slice(&16u16.to_le_bytes());
    header[36..40].copy_from_slice(b"data");
    header[40..44].copy_from_slice(&(pcm_bytes as u32).to_le_bytes());
    Ok(header)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[tokio::test]
    async fn dropping_the_last_store_releases_the_lock_with_a_duplicated_handle() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = RecordingStore::open(dir.path()).await?;
        let inherited = store.0.lock.try_clone()?;
        assert!(RecordingStore::open(dir.path()).await.is_err());
        drop(store);
        let reopened = RecordingStore::open(dir.path()).await?;
        drop(inherited);
        assert!(RecordingStore::open(dir.path()).await.is_err());
        drop(reopened);
        Ok(())
    }

    #[tokio::test]
    async fn corrupt_sidecar_does_not_block_other_recordings() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = RecordingStore::open(dir.path()).await?;
        let mut broken = store.create(1, "fixture").await?;
        broken.append(&[1, 0, 2, 0]).await?;
        let broken = broken
            .finish("completed", "damaged metadata".into(), None)
            .await?;
        let mut intact = store.create(2, "fixture").await?;
        intact.append(&[3, 0, 4, 0]).await?;
        let intact = intact
            .finish("completed", "preserved transcript".into(), None)
            .await?;
        let invalid = br#"{"status":"completed""#;
        fs::write(dir.path().join(format!("{}.json", broken.id)), invalid).await?;
        drop(store);

        let store = RecordingStore::open(dir.path()).await?;
        assert_eq!(
            store.get(intact.id).await?.transcript,
            "preserved transcript"
        );
        let recovered = store.get(broken.id).await?;
        assert_eq!(recovered.status, "interrupted");
        assert_eq!(recovered.pcm_bytes, 4);
        let mut quarantine = fs::read_dir(dir.path().join(".recovery-quarantine")).await?;
        assert_eq!(
            fs::read(quarantine.next_entry().await?.unwrap().path()).await?,
            invalid
        );
        Ok(())
    }

    #[tokio::test]
    async fn streamed_file_is_readable_and_cancel_does_not_publish_text() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let store = RecordingStore::open(temp.path()).await?;
        let mut writer = store.create(1, "test").await?;
        writer.append(&[1, 0, 255, 127]).await?;
        assert!(writer.append(&[1]).await.is_err());
        writer.seal_audio().await?;
        assert!(writer.append(&[1, 0]).await.is_err());
        let record = writer
            .finish("cancelled", "must not escape".into(), None)
            .await?;
        assert!(record.transcript.is_empty());
        let reader = hound::WavReader::open(temp.path().join(record.filename))?;
        assert_eq!(reader.spec().sample_rate, 16_000);
        assert_eq!(
            reader
                .into_samples::<i16>()
                .collect::<Result<Vec<_>, _>>()?,
            [1, 32767]
        );
        Ok(())
    }

    #[tokio::test]
    async fn seal_retries_failed_pcm_flush_and_rename_with_exact_buffered_pcm() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let store = RecordingStore::open(temp.path()).await?;
        let mut writer = store.create(1, "test").await?;
        let pcm: Vec<u8> = (0..40_000u32)
            .flat_map(|sample| (sample.wrapping_mul(31) as i16).to_le_bytes())
            .collect();
        for block in pcm.chunks(1024) {
            writer.append(block).await?;
        }
        let buffered = writer.pending_pcm.len();
        assert!(buffered > 3);
        writer.fail_next_pcm_flush = true;
        assert!(
            writer
                .seal_audio()
                .await
                .unwrap_err()
                .to_string()
                .contains("injected PCM flush failure")
        );
        assert_eq!(writer.pending_pcm.len(), buffered);
        assert_eq!(
            fs::metadata(&writer.partial).await?.len(),
            HEADER_BYTES + writer.flushed_pcm_bytes + 3
        );
        let final_path = temp.path().join(format!("{}.wav", writer.id()));
        fs::create_dir(&final_path).await?;
        assert!(writer.seal_audio().await.is_err());
        assert!(writer.sealed_record().is_none());
        assert!(writer.partial.is_file());
        assert!(writer.writer.is_some());
        fs::remove_dir(&final_path).await?;

        writer.seal_audio().await?;
        let wav = fs::read(final_path).await?;
        assert_eq!(&wav[..44], &wav_header(pcm.len() as u64)?);
        assert_eq!(&wav[44..], pcm);
        assert_eq!(writer.sealed_record().unwrap().pcm_bytes, pcm.len() as u64);
        Ok(())
    }

    #[tokio::test]
    async fn seal_retries_directory_sync_on_the_already_renamed_wav() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let store = RecordingStore::open(temp.path()).await?;
        let mut writer = store.create(1, "test").await?;
        writer.append(&[1, 0, 2, 0]).await?;
        writer.fail_next_wav_directory_sync = true;
        let error = writer.seal_audio().await.unwrap_err();
        assert!(error.to_string().contains("parent directory sync failed"));
        assert!(writer.sealed_record().is_none());
        assert!(!writer.partial.exists());
        let final_path = temp.path().join(format!("{}.wav", writer.id()));
        let wav = fs::read(&final_path).await?;
        assert_eq!(&wav[..44], &wav_header(4)?);
        assert_eq!(&wav[44..], &[1, 0, 2, 0]);

        writer.seal_audio().await?;
        assert_eq!(writer.sealed_record().unwrap().pcm_bytes, 4);
        assert_eq!(fs::read(final_path).await?, wav);
        Ok(())
    }

    #[tokio::test]
    async fn restores_interrupted_audio_and_excludes_other_hosts() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let store = RecordingStore::open(temp.path()).await?;
        assert!(RecordingStore::open(temp.path()).await.is_err());
        let mut writer = store.create(2, "test").await?;
        writer.append(&[2, 0, 3, 0]).await?;
        writer.flush_pcm().await?;
        drop(writer);
        drop(store);
        let recovered = RecordingStore::open(temp.path()).await?;
        let records = recovered.list().await?;
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].status, "interrupted");
        assert_eq!(records[0].pcm_bytes, 4);
        assert_eq!(
            hound::WavReader::open(temp.path().join(&records[0].filename))?.duration(),
            2
        );
        Ok(())
    }

    #[tokio::test]
    async fn reserved_identity_and_early_audio_seal_remain_recoverable() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let store = RecordingStore::open(temp.path()).await?;
        let mut writer = store.reserve(7, "reserved-model")?;
        let id = writer.id();
        assert!(store.list().await?.is_empty());
        writer.append(&[7, 0, 9, 0]).await?;
        assert_eq!(store.get(id).await?.generation, 7);
        writer.seal_audio().await?;
        assert!(temp.path().join(format!("{id}.wav")).exists());
        drop(writer);
        drop(store);
        let recovered = RecordingStore::open(temp.path()).await?;
        let record = recovered.get(id).await?;
        assert_eq!(record.status, "interrupted");
        assert_eq!(record.model, "reserved-model");
        assert_eq!(record.pcm_bytes, 4);
        assert!(record.transcript.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn recovery_discards_empty_orphans_and_preserves_nonempty_invalid_partials() -> Result<()>
    {
        let temp = tempfile::tempdir()?;
        let store = RecordingStore::open(temp.path()).await?;
        let mut writer = store.create(1, "healthy").await?;
        writer.append(&[1, 0, 2, 0]).await?;
        let healthy = writer
            .finish("completed", "healthy text".into(), None)
            .await?;
        let empty = temp.path().join(format!("{}.wav.part", Uuid::new_v4()));
        fs::write(&empty, []).await?;
        let invalid = [b"RIFF".to_vec(), vec![0_u8; 64]];
        for bytes in &invalid {
            fs::write(
                temp.path().join(format!("{}.wav.part", Uuid::new_v4())),
                bytes,
            )
            .await?;
        }
        drop(store);

        let recovered = RecordingStore::open(temp.path()).await?;
        assert!(!empty.exists());
        let records = recovered.list().await?;
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].id, healthy.id);
        assert_eq!(records[0].transcript, "healthy text");
        let mut preserved = Vec::new();
        let mut files = fs::read_dir(temp.path().join(".recovery-quarantine")).await?;
        while let Some(file) = files.next_entry().await? {
            preserved.push(fs::read(file.path()).await?);
        }
        preserved.sort();
        let mut expected = invalid.to_vec();
        expected.sort();
        assert_eq!(preserved, expected);
        drop(recovered);
        assert_eq!(
            RecordingStore::open(temp.path()).await?.list().await?.len(),
            1
        );
        Ok(())
    }

    #[tokio::test]
    async fn refuses_existing_foreign_data_directory() -> Result<()> {
        let temp = tempfile::tempdir()?;
        fs::write(temp.path().join("config.yaml"), b"existing user config").await?;
        assert!(RecordingStore::open(temp.path()).await.is_err());
        assert!(!temp.path().join(STORE_MARKER).exists());
        Ok(())
    }
}
