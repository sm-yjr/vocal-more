// SPDX-License-Identifier: GPL-3.0-only
//! Multi-device iCloud Drive CRDT sync core, per-device JSON transport,
//! and macOS ubiquitous-item / hardware-fingerprint bridge.

pub mod crdt;
pub mod macos;
pub mod transport;

pub use crdt::{
    AliasRecord, DictTermRecord, DictionaryCrdt, ExcludedAppRecord, ExcludedAppsCrdt, HlcClock,
    MAX_EXCLUDED_APPS, ProjectedAppMemory, ProjectedSemanticMemory, SYNC_SCHEMA_VERSION,
    SemanticMemoryCrdt, Stamp, SyncDocument, SyncState, SyncedAppItemRecord, SyncedAppLedgerRecord,
    SyncedLongTermRecord, canonical_dict_key, normalize_memory_text_key,
};
pub use macos::{
    default_icloud_sync_dir, hardware_fingerprint, parse_icloud_placeholder_name,
    trigger_ubiquitous_download,
};
pub use transport::{
    DeviceFileTransport, LocalSyncLedger, OwnDeviceWriteOutcome, RemoteScanResult,
    SIDECAR_FILE_NAME, document_sha256,
};
