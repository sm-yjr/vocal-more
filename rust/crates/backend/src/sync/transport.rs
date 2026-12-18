// SPDX-License-Identifier: GPL-3.0-only
//! Hermetic per-device JSON transport (`devices/<uuid>.json`) and local
//! sidecar ledger (`icloud-sync-state.json`) with hardware-clone and corrupt
//! sidecar guards.

use crate::{
    persistence,
    sync::{
        crdt::{HlcClock, SYNC_SCHEMA_VERSION, SyncDocument},
        macos,
    },
};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::{ErrorKind, Read, Write},
    path::{Path, PathBuf},
};
use uuid::Uuid;

pub const SIDECAR_FILE_NAME: &str = "icloud-sync-state.json";
pub const MAX_SYNC_DOCUMENT_BYTES: u64 = 8 * 1024 * 1024;

/// Computes compact JSON bytes and lowercase SHA-256 hex digest for a
/// `SyncDocument`.
pub fn document_sha256(doc: &SyncDocument) -> Result<(Vec<u8>, String)> {
    let bytes = serde_json::to_vec(doc).context("cannot serialize sync document")?;
    ensure!(
        bytes.len() as u64 <= MAX_SYNC_DOCUMENT_BYTES,
        "sync document exceeds 8 MiB limit"
    );
    let digest = Sha256::digest(&bytes);
    Ok((bytes, hex_encode(&digest)))
}

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

fn file_matches_sha256(path: &Path, expected_hash: &str) -> bool {
    let Ok(file) = fs::File::open(path) else {
        return false;
    };
    let Ok(meta) = file.metadata() else {
        return false;
    };
    if !meta.is_file() || meta.len() > MAX_SYNC_DOCUMENT_BYTES {
        return false;
    }
    let mut buf = Vec::with_capacity(meta.len() as usize);
    if file
        .take(MAX_SYNC_DOCUMENT_BYTES + 1)
        .read_to_end(&mut buf)
        .is_err()
    {
        return false;
    }
    if buf.len() as u64 > MAX_SYNC_DOCUMENT_BYTES {
        return false;
    }
    let digest = Sha256::digest(&buf);
    hex_encode(&digest) == expected_hash
}

fn is_canonical_uuid(s: &str) -> bool {
    Uuid::parse_str(s)
        .map(|u| u.hyphenated().to_string() == s)
        .unwrap_or(false)
}

fn parse_canonical_device_filename(file_name: &str) -> Option<&str> {
    if file_name.starts_with('.') {
        return None;
    }
    let stem = file_name.strip_suffix(".json")?;
    if is_canonical_uuid(stem) {
        Some(stem)
    } else {
        None
    }
}

// ---------------------------------------------------------------------------
// Local Sidecar Ledger
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalSyncLedger {
    pub schema_version: u32,
    pub device_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hardware_fingerprint: Option<String>,
    #[serde(default)]
    pub bootstrapped: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_published_hash: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_synced_at: Option<u64>,
    pub clock: HlcClock,
    pub state: SyncDocument,
    /// Set to `true` when an existing sidecar file failed validation/parsing so
    /// the caller runs additive recovery rather than manufacturing deletions.
    #[serde(skip)]
    pub recovery_mode: bool,
}

impl LocalSyncLedger {
    fn fresh(hardware_fingerprint: Option<String>, recovery_mode: bool) -> Self {
        let device_id = Uuid::new_v4().to_string();
        Self {
            schema_version: SYNC_SCHEMA_VERSION,
            device_id: device_id.clone(),
            hardware_fingerprint,
            bootstrapped: false,
            last_published_hash: None,
            last_synced_at: None,
            clock: HlcClock::new(device_id.clone()),
            state: SyncDocument::new(device_id),
            recovery_mode,
        }
    }

    pub fn load_or_init(data_dir: &Path) -> Result<Self> {
        Self::load_or_init_with_fingerprint(data_dir, macos::hardware_fingerprint())
    }

    /// Loads `<data_dir>/icloud-sync-state.json` or initializes a new ledger.
    ///
    /// - **Hardware-clone guard**: if stored `hardware_fingerprint` differs
    ///   from `current_hw_fp`, mints a fresh `device_id` so a Migration
    ///   Assistant clone never overwrites the original Mac's device file.
    /// - **Corrupt sidecar guard**: if the sidecar exists on disk but fails to
    ///   parse or is malformed, enters `recovery_mode = true` with
    ///   `bootstrapped = false` so callers never manufacture mass deletions.
    pub fn load_or_init_with_fingerprint(
        data_dir: &Path,
        current_hw_fp: Option<String>,
    ) -> Result<Self> {
        let path = data_dir.join(SIDECAR_FILE_NAME);
        if !path.try_exists()? {
            return Ok(Self::fresh(current_hw_fp, false));
        }

        let meta = fs::metadata(&path)?;
        if meta.len() > MAX_SYNC_DOCUMENT_BYTES {
            return Ok(Self::fresh(current_hw_fp, true));
        }
        let bytes = fs::read(&path)?;
        let Ok(mut ledger) = serde_json::from_slice::<Self>(&bytes) else {
            return Ok(Self::fresh(current_hw_fp, true));
        };
        if ledger.schema_version == 0
            || ledger.schema_version > SYNC_SCHEMA_VERSION
            || !is_canonical_uuid(&ledger.device_id)
        {
            return Ok(Self::fresh(current_hw_fp, true));
        }

        ledger.recovery_mode = false;

        // Hardware-clone guard: auto-mint fresh device_id on cloned Mac.
        if let (Some(old_fp), Some(cur_fp)) = (&ledger.hardware_fingerprint, &current_hw_fp)
            && old_fp != cur_fp
        {
            let fresh_id = Uuid::new_v4().to_string();
            ledger.device_id = fresh_id.clone();
            ledger.clock.device = fresh_id.clone();
            ledger.state.device_id = fresh_id;
            ledger.hardware_fingerprint = Some(cur_fp.clone());
            ledger.last_published_hash = None;
        } else if ledger.hardware_fingerprint.is_none() && current_hw_fp.is_some() {
            ledger.hardware_fingerprint = current_hw_fp;
        }

        // Ensure clock & state device IDs stay aligned with ledger.device_id.
        ledger.clock.device = ledger.device_id.clone();
        ledger.state.device_id = ledger.device_id.clone();

        Ok(ledger)
    }

    pub fn save(&self, data_dir: &Path) -> Result<()> {
        let bytes = serde_json::to_vec(self).context("cannot serialize local sync ledger")?;
        persistence::prepare_atomic_write_limited(
            &data_dir.join(SIDECAR_FILE_NAME),
            &bytes,
            MAX_SYNC_DOCUMENT_BYTES,
        )?
        .commit()
    }
}

// ---------------------------------------------------------------------------
// Per-Device File Transport
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RemoteScanResult {
    Unavailable,
    PermissionDenied,
    Ok {
        documents: Vec<SyncDocument>,
        pending_downloads: usize,
        skipped_malformed: usize,
        total_device_files: usize,
    },
}

#[derive(Deserialize)]
struct SchemaHeader {
    schema_version: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OwnDeviceWriteOutcome {
    Written(String),
    Unchanged,
    Aborted,
}

#[derive(Clone, Debug)]
pub struct DeviceFileTransport {
    cloud_root: Option<PathBuf>,
    sync_root: Option<PathBuf>,
}

impl DeviceFileTransport {
    pub fn default_icloud() -> Self {
        match macos::icloud_drive_root() {
            Some(cloud_root) => {
                let sync_root = cloud_root.join("Vocal More").join("sync");
                Self {
                    cloud_root: Some(cloud_root),
                    sync_root: Some(sync_root),
                }
            }
            None => Self::unavailable(),
        }
    }

    pub fn with_cloud_and_sync_root(cloud_root: PathBuf, sync_root: PathBuf) -> Self {
        Self {
            cloud_root: Some(cloud_root),
            sync_root: Some(sync_root),
        }
    }

    pub fn with_root(root: PathBuf) -> Self {
        let cloud_root = if root.is_dir() {
            None
        } else {
            root.parent().map(Path::to_path_buf)
        };
        Self {
            cloud_root,
            sync_root: Some(root),
        }
    }

    pub fn unavailable() -> Self {
        Self {
            cloud_root: None,
            sync_root: None,
        }
    }

    pub fn sync_root(&self) -> Option<&Path> {
        self.sync_root.as_deref()
    }

    pub fn devices_dir(&self) -> Option<PathBuf> {
        self.sync_root.as_ref().map(|r| r.join("devices"))
    }

    /// Scans `devices/` for remote `<uuid>.json` documents.
    ///
    /// - Strictly reads canonical `<uuid>.json` files (ignores hidden `.tmp`,
    ///   `.DS_Store`, non-UUID names, directories, and `own_device_id`).
    /// - Detects `.<uuid>.json.icloud` evicted placeholders, triggers
    ///   non-blocking download, and increments `pending_downloads` without
    ///   treating them as deletions or errors.
    /// - Validates size `<= 8 MiB`, `schema_version <= SYNC_SCHEMA_VERSION`,
    ///   and `doc.device_id == filename_uuid`.
    pub fn read_remote_devices(&self, own_device_id: &str) -> RemoteScanResult {
        let Some(root) = &self.sync_root else {
            return RemoteScanResult::Unavailable;
        };

        if let Some(cloud_root) = &self.cloud_root {
            match fs::metadata(cloud_root) {
                Ok(m) if m.is_dir() => {}
                Ok(_) => return RemoteScanResult::Unavailable,
                Err(e) if e.kind() == ErrorKind::PermissionDenied => {
                    return RemoteScanResult::PermissionDenied;
                }
                Err(_) => return RemoteScanResult::Unavailable,
            }
        }

        let devices_dir = root.join("devices");
        let read_dir = match fs::read_dir(&devices_dir) {
            Ok(rd) => rd,
            Err(err) => {
                return match err.kind() {
                    ErrorKind::PermissionDenied => RemoteScanResult::PermissionDenied,
                    ErrorKind::NotFound => {
                        if let Some(cloud_root) = &self.cloud_root {
                            match fs::read_dir(cloud_root) {
                                Ok(_) => RemoteScanResult::Ok {
                                    documents: Vec::new(),
                                    pending_downloads: 0,
                                    skipped_malformed: 0,
                                    total_device_files: 0,
                                },
                                Err(e) if e.kind() == ErrorKind::PermissionDenied => {
                                    RemoteScanResult::PermissionDenied
                                }
                                Err(_) => RemoteScanResult::Unavailable,
                            }
                        } else {
                            // Distinguish missing custom root vs brand-new sync dir.
                            match fs::metadata(root) {
                                Ok(m) if m.is_dir() => RemoteScanResult::Ok {
                                    documents: Vec::new(),
                                    pending_downloads: 0,
                                    skipped_malformed: 0,
                                    total_device_files: 0,
                                },
                                Ok(_) => RemoteScanResult::Unavailable,
                                Err(e) if e.kind() == ErrorKind::PermissionDenied => {
                                    RemoteScanResult::PermissionDenied
                                }
                                Err(_) => {
                                    if root.parent().is_some_and(Path::is_dir) {
                                        RemoteScanResult::Ok {
                                            documents: Vec::new(),
                                            pending_downloads: 0,
                                            skipped_malformed: 0,
                                            total_device_files: 0,
                                        }
                                    } else {
                                        RemoteScanResult::Unavailable
                                    }
                                }
                            }
                        }
                    }
                    _ => RemoteScanResult::Unavailable,
                };
            }
        };

        let mut entries: Vec<(String, PathBuf)> = Vec::new();
        for entry in read_dir {
            match entry {
                Ok(e) => {
                    if let Some(name) = e.file_name().to_str() {
                        entries.push((name.to_owned(), e.path()));
                    }
                }
                Err(e) if e.kind() == ErrorKind::PermissionDenied => {
                    return RemoteScanResult::PermissionDenied;
                }
                Err(_) => continue,
            }
        }
        entries.sort_by(|a, b| a.0.cmp(&b.0));

        let mut documents = Vec::new();
        let mut pending_downloads = 0usize;
        let mut skipped_malformed = 0usize;
        let mut total_device_files = 0usize;

        for (name, path) in entries {
            // Handle iCloud evicted placeholder dotfiles: .<uuid>.json.icloud
            if let Some(logical_name) = macos::parse_icloud_placeholder_name(&name) {
                if let Some(uuid_stem) = parse_canonical_device_filename(&logical_name)
                    && uuid_stem != own_device_id
                {
                    let logical_path = devices_dir.join(&logical_name);
                    let _ = macos::trigger_ubiquitous_download(&logical_path);
                    pending_downloads += 1;
                    total_device_files += 1;
                }
                continue;
            }

            let Some(uuid_stem) = parse_canonical_device_filename(&name) else {
                continue;
            };
            if uuid_stem == own_device_id {
                continue;
            }

            let meta = match fs::metadata(&path) {
                Ok(m) => m,
                Err(e) if e.kind() == ErrorKind::PermissionDenied => {
                    return RemoteScanResult::PermissionDenied;
                }
                Err(_) => {
                    total_device_files += 1;
                    skipped_malformed += 1;
                    continue;
                }
            };
            if !meta.is_file() {
                continue;
            }

            total_device_files += 1;

            if meta.len() > MAX_SYNC_DOCUMENT_BYTES {
                skipped_malformed += 1;
                continue;
            }

            let bytes = match fs::read(&path) {
                Ok(b) => b,
                Err(e) if e.kind() == ErrorKind::PermissionDenied => {
                    return RemoteScanResult::PermissionDenied;
                }
                Err(_) => {
                    skipped_malformed += 1;
                    continue;
                }
            };

            // Check schema_version first so future schemas are skipped cleanly
            // even if their body contains incompatible fields.
            let Ok(header) = serde_json::from_slice::<SchemaHeader>(&bytes) else {
                skipped_malformed += 1;
                continue;
            };
            if header.schema_version == 0 || header.schema_version > SYNC_SCHEMA_VERSION {
                skipped_malformed += 1;
                continue;
            }

            let Ok(doc) = serde_json::from_slice::<SyncDocument>(&bytes) else {
                skipped_malformed += 1;
                continue;
            };
            if doc.device_id != uuid_stem {
                skipped_malformed += 1;
                continue;
            }

            documents.push(doc);
        }

        RemoteScanResult::Ok {
            documents,
            pending_downloads,
            skipped_malformed,
            total_device_files,
        }
    }

    /// Publishes a sanitized copy of `doc` to `devices/<device_id>.json`
    /// atomically via a unique hidden temporary file.
    ///
    /// Returns `Ok(None)` without rewriting disk ONLY when the serialized
    /// SHA-256 hash matches `last_hash` AND the on-disk file exists with
    /// matching SHA-256 bytes (preventing unnecessary iCloud upload churn while
    /// still self-healing deleted or corrupted own cloud files).
    /// Returns `Ok(Some(new_hash))` when a new file was atomically written.
    pub fn write_own_device(
        &self,
        doc: &SyncDocument,
        last_hash: Option<&str>,
    ) -> Result<Option<String>> {
        let noop_lock = std::sync::Mutex::new(());
        match self.write_own_device_checked(doc, last_hash, &noop_lock, || true)? {
            OwnDeviceWriteOutcome::Written(hash) => Ok(Some(hash)),
            OwnDeviceWriteOutcome::Unchanged | OwnDeviceWriteOutcome::Aborted => Ok(None),
        }
    }

    /// Serializes and writes the temp file outside `commit_lock`, then acquires
    /// `commit_lock` strictly around `can_commit()` and the atomic `rename(2)`
    /// so concurrent exclusion/epoch invalidation cannot race with publication.
    pub fn write_own_device_checked<F>(
        &self,
        doc: &SyncDocument,
        last_hash: Option<&str>,
        commit_lock: &std::sync::Mutex<()>,
        can_commit: F,
    ) -> Result<OwnDeviceWriteOutcome>
    where
        F: FnOnce() -> bool,
    {
        let Some(root) = &self.sync_root else {
            bail!("iCloud Drive sync directory unavailable");
        };
        if let Some(cloud_root) = &self.cloud_root
            && !cloud_root.is_dir()
        {
            bail!("iCloud Drive root directory unavailable");
        }
        ensure!(
            is_canonical_uuid(&doc.device_id),
            "sync document device_id must be a canonical UUID"
        );
        ensure!(
            doc.schema_version >= 1 && doc.schema_version <= SYNC_SCHEMA_VERSION,
            "invalid sync document schema version"
        );

        let sanitized = doc.sanitize_for_upload();
        let (bytes, hash) = document_sha256(&sanitized)?;
        let devices_dir = root.join("devices");
        let target = devices_dir.join(format!("{}.json", sanitized.device_id));

        if last_hash == Some(hash.as_str()) && file_matches_sha256(&target, &hash) {
            let _guard = commit_lock.lock().unwrap();
            if !can_commit() {
                return Ok(OwnDeviceWriteOutcome::Aborted);
            }
            return Ok(OwnDeviceWriteOutcome::Unchanged);
        }

        fs::create_dir_all(&devices_dir)?;

        let prefix = format!(".vocal-more-sync-{}-", sanitized.device_id);
        let mut tmp = tempfile::Builder::new()
            .prefix(&prefix)
            .suffix(".tmp")
            .tempfile_in(&devices_dir)?;
        tmp.write_all(&bytes)?;
        tmp.flush()?;

        let _guard = commit_lock.lock().unwrap();
        if !can_commit() {
            drop(tmp);
            return Ok(OwnDeviceWriteOutcome::Aborted);
        }
        tmp.persist(&target).map_err(|e| e.error)?;

        Ok(OwnDeviceWriteOutcome::Written(hash))
    }
}

// ---------------------------------------------------------------------------
// Transport & Sidecar Guard Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sync::crdt::Stamp;

    #[test]
    fn atomic_write_unchanged_hash_skips_disk_write_and_leaves_no_tmp_files() {
        let dir = tempfile::tempdir().unwrap();
        let transport = DeviceFileTransport::with_root(dir.path().to_path_buf());

        let dev_id = Uuid::new_v4().to_string();
        let mut doc = SyncDocument::new(dev_id.clone());
        doc.dictionary.record_upsert_term(
            "GPUI",
            &["G P U I".into()],
            Stamp::new(1000, 0, &dev_id),
        );

        let hash1 = transport
            .write_own_device(&doc, None)
            .unwrap()
            .expect("first write should publish");
        let target = dir.path().join("devices").join(format!("{dev_id}.json"));
        assert!(target.is_file());

        // No hidden temp files left behind.
        let names: Vec<String> = fs::read_dir(dir.path().join("devices"))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, vec![format!("{dev_id}.json")]);

        // Unchanged hash with intact on-disk file skips rewriting disk!
        #[cfg(unix)]
        let inode_before = {
            use std::os::unix::fs::MetadataExt;
            fs::metadata(&target).unwrap().ino()
        };
        let skipped = transport.write_own_device(&doc, Some(&hash1)).unwrap();
        assert_eq!(skipped, None);
        assert!(target.is_file());
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            assert_eq!(fs::metadata(&target).unwrap().ino(), inode_before);
        }
    }

    #[test]
    fn missing_or_corrupted_own_device_file_is_rewritten_even_with_unchanged_last_hash() {
        let dir = tempfile::tempdir().unwrap();
        let transport = DeviceFileTransport::with_root(dir.path().to_path_buf());

        let dev_id = Uuid::new_v4().to_string();
        let mut doc = SyncDocument::new(dev_id.clone());
        doc.dictionary.record_upsert_term(
            "GPUI",
            &["G P U I".into()],
            Stamp::new(1000, 0, &dev_id),
        );

        let hash1 = transport
            .write_own_device(&doc, None)
            .unwrap()
            .expect("first write should publish");
        let target = dir.path().join("devices").join(format!("{dev_id}.json"));
        let expected_bytes = fs::read(&target).unwrap();

        // 1. Delete own cloud file -> next write_own_device MUST heal it despite unchanged last_hash.
        fs::remove_file(&target).unwrap();
        let healed_missing = transport.write_own_device(&doc, Some(&hash1)).unwrap();
        assert_eq!(healed_missing.as_deref(), Some(hash1.as_str()));
        assert_eq!(fs::read(&target).unwrap(), expected_bytes);

        // 2. Corrupt own cloud file -> next write_own_device MUST heal it despite unchanged last_hash.
        fs::write(&target, b"{corrupted-cloud-json").unwrap();
        let healed_corrupt = transport.write_own_device(&doc, Some(&hash1)).unwrap();
        assert_eq!(healed_corrupt.as_deref(), Some(hash1.as_str()));
        assert_eq!(fs::read(&target).unwrap(), expected_bytes);

        // 3. Now intact again -> skips write.
        assert_eq!(
            transport.write_own_device(&doc, Some(&hash1)).unwrap(),
            None
        );
    }

    #[test]
    fn fresh_icloud_drive_without_preexisting_vocal_more_dir_succeeds_first_scan_and_write() {
        let cloud_root = tempfile::tempdir().unwrap();
        let sync_root = cloud_root.path().join("Vocal More").join("sync");
        assert!(!cloud_root.path().join("Vocal More").exists());

        let transport = DeviceFileTransport::with_cloud_and_sync_root(
            cloud_root.path().to_path_buf(),
            sync_root.clone(),
        );
        let dev_id = Uuid::new_v4().to_string();

        // First scan on fresh multi-level uncreated Vocal More/sync/devices succeeds cleanly!
        assert_eq!(
            transport.read_remote_devices(&dev_id),
            RemoteScanResult::Ok {
                documents: Vec::new(),
                pending_downloads: 0,
                skipped_malformed: 0,
                total_device_files: 0,
            }
        );

        // Stage 5 write_own_device creates Vocal More/sync/devices cleanly.
        let doc = SyncDocument::new(dev_id.clone());
        let published_hash = transport
            .write_own_device(&doc, None)
            .unwrap()
            .expect("first write should create directories and publish");
        assert!(
            sync_root
                .join("devices")
                .join(format!("{dev_id}.json"))
                .is_file()
        );
        assert_eq!(
            transport
                .write_own_device(&doc, Some(&published_hash))
                .unwrap(),
            None
        );

        // If cloud_root itself disappears, scan reports Unavailable and write refuses to recreate it.
        let missing_cloud = cloud_root.path().join("nonexistent-cloud-docs");
        let unavailable_transport = DeviceFileTransport::with_cloud_and_sync_root(
            missing_cloud.clone(),
            missing_cloud.join("Vocal More").join("sync"),
        );
        assert_eq!(
            unavailable_transport.read_remote_devices(&dev_id),
            RemoteScanResult::Unavailable
        );
        assert!(unavailable_transport.write_own_device(&doc, None).is_err());
        assert!(!missing_cloud.exists());
    }

    #[test]
    fn write_own_device_sanitizes_deleted_semantic_memory_plaintext_before_upload() {
        use crate::semantic_memory::{
            AppMemoryItem, AppMemoryKind, Confidence, LongTermItem, LongTermKind,
        };

        let dir = tempfile::tempdir().unwrap();
        let transport = DeviceFileTransport::with_root(dir.path().to_path_buf());
        let dev_id = Uuid::new_v4().to_string();
        let mut doc = SyncDocument::new(dev_id.clone());

        // Construct unscrubbed dead records directly (e.g., loaded from a legacy sidecar).
        doc.semantic_memory.record_upsert_long_term(
            &LongTermItem {
                id: "lt-secret".into(),
                kind: LongTermKind::UserNote,
                text: "TOP_SECRET_PRIVATE_NOTE".into(),
                updated_at: 100,
                manual: true,
                source_apps: vec!["com.private.bank".into()],
            },
            Stamp::new(1000, 0, &dev_id),
        );
        doc.semantic_memory
            .long_term
            .get_mut("lt-secret")
            .unwrap()
            .deleted_at = Some(Stamp::new(2000, 0, &dev_id));

        doc.semantic_memory.record_upsert_app_item(
            "com.private.app",
            "PrivateBankApp",
            true,
            &AppMemoryItem {
                id: "app-secret".into(),
                kind: AppMemoryKind::Focus,
                text: "SUPER_SECRET_FOCUS".into(),
                confidence: Confidence::High,
                updated_at: 100,
                mentions: 1,
                scope_hint: Some("SECRET_SCOPE".into()),
            },
            Stamp::new(1000, 1, &dev_id),
        );
        doc.semantic_memory
            .apps
            .get_mut("com.private.app")
            .unwrap()
            .focus
            .get_mut("app-secret")
            .unwrap()
            .deleted_at = Some(Stamp::new(2000, 1, &dev_id));

        let hash = transport
            .write_own_device(&doc, None)
            .unwrap()
            .expect("should write sanitized doc");
        let target = dir.path().join("devices").join(format!("{dev_id}.json"));
        let raw_json = fs::read_to_string(&target).unwrap();

        assert!(!raw_json.contains("TOP_SECRET_PRIVATE_NOTE"));
        assert!(!raw_json.contains("com.private.bank"));
        assert!(!raw_json.contains("SUPER_SECRET_FOCUS"));
        assert!(!raw_json.contains("SECRET_SCOPE"));
        assert!(!raw_json.contains("PrivateBankApp"));
        assert_eq!(transport.write_own_device(&doc, Some(&hash)).unwrap(), None);
    }

    #[test]
    fn scan_skips_non_uuid_tmp_icloud_malformed_oversized_mismatched_and_future_schema() {
        let dir = tempfile::tempdir().unwrap();
        let devices_dir = dir.path().join("devices");
        fs::create_dir_all(&devices_dir).unwrap();

        let own_id = Uuid::new_v4().to_string();
        let valid_remote_id = Uuid::new_v4().to_string();
        let evicted_id = Uuid::new_v4().to_string();
        let malformed_id = Uuid::new_v4().to_string();
        let oversized_id = Uuid::new_v4().to_string();
        let mismatch_id = Uuid::new_v4().to_string();
        let future_id = Uuid::new_v4().to_string();

        let transport = DeviceFileTransport::with_root(dir.path().to_path_buf());

        // 1. Own device file (should be ignored)
        let own_doc = SyncDocument::new(own_id.clone());
        transport.write_own_device(&own_doc, None).unwrap();

        // 2. Valid remote device file
        let mut valid_doc = SyncDocument::new(valid_remote_id.clone());
        valid_doc
            .excluded
            .record_add("com.secret.app", Stamp::new(5000, 0, &valid_remote_id));
        transport.write_own_device(&valid_doc, None).unwrap();

        // 3. Ignored junk files: .DS_Store, hidden .tmp, non-UUID json
        fs::write(devices_dir.join(".DS_Store"), b"junk").unwrap();
        fs::write(
            devices_dir.join(format!(".vocal-more-sync-{valid_remote_id}-abc.tmp")),
            b"partial",
        )
        .unwrap();
        fs::write(devices_dir.join("notes.json"), b"{}").unwrap();

        // 4. iCloud evicted placeholder dotfile: .<uuid>.json.icloud
        fs::write(
            devices_dir.join(format!(".{evicted_id}.json.icloud")),
            b"plist",
        )
        .unwrap();

        // 5. Malformed JSON
        fs::write(
            devices_dir.join(format!("{malformed_id}.json")),
            b"{not-json",
        )
        .unwrap();

        // 6. Oversized file (> 8 MiB)
        let huge = vec![b' '; (MAX_SYNC_DOCUMENT_BYTES as usize) + 128];
        fs::write(devices_dir.join(format!("{oversized_id}.json")), huge).unwrap();

        // 7. Mismatched device_id inside valid JSON
        let wrong_doc = SyncDocument::new(Uuid::new_v4().to_string());
        fs::write(
            devices_dir.join(format!("{mismatch_id}.json")),
            serde_json::to_vec(&wrong_doc).unwrap(),
        )
        .unwrap();

        // 8. Future schema_version = 99 with unknown incompatible fields
        fs::write(
            devices_dir.join(format!("{future_id}.json")),
            format!(
                r#"{{"schema_version":99,"device_id":"{future_id}","future_only_field":[1,2,3]}}"#
            ),
        )
        .unwrap();

        let res = transport.read_remote_devices(&own_id);
        match res {
            RemoteScanResult::Ok {
                documents,
                pending_downloads,
                skipped_malformed,
                total_device_files,
            } => {
                assert_eq!(documents.len(), 1);
                assert_eq!(documents[0], valid_doc);
                assert_eq!(pending_downloads, 1);
                assert_eq!(skipped_malformed, 4);
                assert_eq!(total_device_files, 6);
            }
            other => panic!("expected Ok scan result, got {other:?}"),
        }
    }

    #[test]
    fn unavailable_transport_reports_unavailable() {
        let transport = DeviceFileTransport::unavailable();
        assert_eq!(
            transport.read_remote_devices(&Uuid::new_v4().to_string()),
            RemoteScanResult::Unavailable
        );
    }

    #[test]
    fn hardware_clone_guard_auto_mints_fresh_device_id() {
        let data_dir = tempfile::tempdir().unwrap();

        // Original Mac initializes and saves ledger with fingerprint "hw-mac-1".
        let mut orig = LocalSyncLedger::load_or_init_with_fingerprint(
            data_dir.path(),
            Some("hw-mac-1".into()),
        )
        .unwrap();
        let orig_device_id = orig.device_id.clone();
        orig.bootstrapped = true;
        orig.last_published_hash = Some("abc123".into());
        orig.save(data_dir.path()).unwrap();

        // Same Mac reloads -> keeps exact same device_id & last_published_hash.
        let same = LocalSyncLedger::load_or_init_with_fingerprint(
            data_dir.path(),
            Some("hw-mac-1".into()),
        )
        .unwrap();
        assert_eq!(same.device_id, orig_device_id);
        assert_eq!(same.last_published_hash.as_deref(), Some("abc123"));
        assert!(!same.recovery_mode);

        // Migration Assistant clones the data_dir to Mac 2 ("hw-mac-2"):
        // MUST auto-mint a brand-new device_id and clear last_published_hash!
        let cloned = LocalSyncLedger::load_or_init_with_fingerprint(
            data_dir.path(),
            Some("hw-mac-2".into()),
        )
        .unwrap();
        assert_ne!(cloned.device_id, orig_device_id);
        assert!(is_canonical_uuid(&cloned.device_id));
        assert_eq!(cloned.clock.device, cloned.device_id);
        assert_eq!(cloned.state.device_id, cloned.device_id);
        assert_eq!(cloned.hardware_fingerprint.as_deref(), Some("hw-mac-2"));
        assert_eq!(cloned.last_published_hash, None);
        assert!(!cloned.recovery_mode);

        // Verify hardware_fingerprint is NEVER serialized into SyncDocument!
        let (doc_bytes, _) = document_sha256(&cloned.state).unwrap();
        let doc_str = String::from_utf8(doc_bytes).unwrap();
        assert!(!doc_str.contains("hw-mac-2"));
        assert!(!doc_str.contains("hardware_fingerprint"));
    }

    #[test]
    fn corrupt_sidecar_enters_recovery_mode_instead_of_clean_install() {
        let data_dir = tempfile::tempdir().unwrap();
        fs::write(data_dir.path().join(SIDECAR_FILE_NAME), b"{corrupted!!!").unwrap();

        let ledger =
            LocalSyncLedger::load_or_init_with_fingerprint(data_dir.path(), Some("hw-1".into()))
                .unwrap();
        assert!(ledger.recovery_mode);
        assert!(!ledger.bootstrapped);
        assert!(is_canonical_uuid(&ledger.device_id));
    }

    #[test]
    fn sidecar_and_device_transport_support_documents_over_two_mib_up_to_eight_mib() {
        let data_dir = tempfile::tempdir().unwrap();
        let sync_dir = tempfile::tempdir().unwrap();
        let transport = DeviceFileTransport::with_root(sync_dir.path().to_path_buf());

        let mut ledger =
            LocalSyncLedger::load_or_init_with_fingerprint(data_dir.path(), Some("hw-big".into()))
                .unwrap();
        ledger.bootstrapped = true;

        // Populate enough dictionary terms + aliases to exceed 2 MiB JSON (> 2.2 MiB).
        let stamp = Stamp::new(1000, 0, &ledger.device_id);
        let pad = "a".repeat(200);
        for i in 0..8500usize {
            ledger.state.dictionary.record_upsert_term(
                &format!("Term{i:05}_{pad}"),
                &[format!("alias_{i:05}")],
                stamp.clone(),
            );
        }

        let (doc_bytes, _) = document_sha256(&ledger.state).unwrap();
        assert!(
            doc_bytes.len() as u64 > crate::persistence::MAX_DOCUMENT_BYTES,
            "test fixture should exceed 2 MiB (actual: {} bytes)",
            doc_bytes.len()
        );
        assert!(doc_bytes.len() as u64 <= MAX_SYNC_DOCUMENT_BYTES);

        ledger.save(data_dir.path()).unwrap();
        let reloaded =
            LocalSyncLedger::load_or_init_with_fingerprint(data_dir.path(), Some("hw-big".into()))
                .unwrap();
        assert!(!reloaded.recovery_mode);
        assert_eq!(reloaded.state.dictionary.terms.len(), 8500);

        let hash = transport
            .write_own_device(&ledger.state, None)
            .unwrap()
            .expect("should publish >2 MiB device doc");
        assert_eq!(
            transport
                .write_own_device(&ledger.state, Some(&hash))
                .unwrap(),
            None
        );

        let other_id = Uuid::new_v4().to_string();
        match transport.read_remote_devices(&other_id) {
            RemoteScanResult::Ok {
                documents,
                skipped_malformed,
                ..
            } => {
                assert_eq!(skipped_malformed, 0);
                assert_eq!(documents.len(), 1);
                assert_eq!(documents[0].dictionary.terms.len(), 8500);
            }
            other => panic!("expected Ok scan result, got {other:?}"),
        }
    }

    #[test]
    fn write_own_device_checked_aborts_atomically_without_publishing_or_leaking_tmp() {
        let sync_dir = tempfile::tempdir().unwrap();
        let transport = DeviceFileTransport::with_root(sync_dir.path().to_path_buf());
        let doc = SyncDocument::new(Uuid::new_v4().to_string());
        let commit_lock = std::sync::Mutex::new(());

        let outcome = transport
            .write_own_device_checked(&doc, None, &commit_lock, || false)
            .unwrap();
        assert_eq!(outcome, OwnDeviceWriteOutcome::Aborted);

        let devices_dir = sync_dir.path().join("devices");
        let target = devices_dir.join(format!("{}.json", doc.device_id));
        assert!(
            !target.exists(),
            "aborted checked write must never publish target device file"
        );
        if devices_dir.exists() {
            let leftovers: Vec<_> = fs::read_dir(&devices_dir)
                .unwrap()
                .filter_map(|e| e.ok())
                .collect();
            assert!(
                leftovers.is_empty(),
                "aborted checked write must clean up temporary file, found: {leftovers:?}"
            );
        }
    }
}
