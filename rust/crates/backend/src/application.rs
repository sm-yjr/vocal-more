// SPDX-License-Identifier: GPL-3.0-only
//! One command owner, bounded messages, independent cancellable network jobs.
use crate::{
    always_on::{
        self, AlwaysOnController, AlwaysOnState, CaptureFactory, LiveTapEvent, MarkedSpan,
        NativeCaptureFactory, RetentionPolicy, RuntimeConfig as AlwaysOnRuntimeConfig,
        TimelineEvent,
    },
    billing,
    catalog::CONTRACT,
    config::{
        Config, ConfigMutation, ConfigRepository, ConfigWriteHook, ConfigWriteProgress,
        ConfigWriteResult, ConfigWriter,
    },
    context,
    dictionary::{Dictionary, DictionarySyncDelta, apply_dictionary_sync_deltas},
    history::{CommitJournal, History, PublishFailure, SaveFailure, delivered_transcript},
    http::Completion,
    learning::{self, Decision},
    learning_store::{self, DictionarySnapshot, Job, LearningStore, LearningWorker},
    observation::{Observation, Progress},
    provider::{Endpoints, Provider},
    semantic_memory::{
        self, AppCompactionMeta, AppCompactionOutput, DeepDreamMeta, DeepDreamOutput,
        PendingSignal, SemanticMemoryState, SignalKind,
    },
    smart_context::{
        self, ContextAccess, ContextDiagnostics, ContextInput, InjectionStatus, PreparedContext,
        SmartContextEngine,
    },
    sync::{
        DeviceFileTransport, DictionaryCrdt, LocalSyncLedger, OwnDeviceWriteOutcome,
        RemoteScanResult, SIDECAR_FILE_NAME, SYNC_SCHEMA_VERSION, SyncDocument, document_sha256,
    },
    workflow::{self, Outcome},
};
use anyhow::{Context, Result, bail, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use std::{
    collections::{BTreeSet, HashMap, HashSet, VecDeque},
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio::{
    sync::{Semaphore, broadcast, mpsc, oneshot, watch},
    task::{AbortHandle, JoinSet},
};
use tokio_util::{sync::CancellationToken, task::TaskTracker};
use uuid::Uuid;
use vocal_more_core::{
    audio::{DeviceOptions, Dsp, NativeAudio, Source},
    diagnostics::{self, Span, Stage},
    recording::{Recording, RecordingRecovery, RecordingStore},
    runtime::{
        ARCHIVE_RECOVERY_FAILURE, CommitOutcome, FINISH_OPERATION_BUDGET, Host, Phase,
        SPEECH_RMS_THRESHOLD, ScreenImage, StartRequest, Status,
    },
};

type EmbeddingSyncHook = Arc<dyn Fn(&[String]) + Send + Sync>;

#[derive(Clone)]
pub struct Options {
    pub data_dir: PathBuf,
    pub native: Option<NativeAudio>,
    pub endpoints: Endpoints,
    pub environment_key: Option<String>,
    pub allow_test_sources: bool,
    pub import_from: Option<PathBuf>,
    pub icloud_sync_dir: Option<PathBuf>,
    icloud_cloud_root: Option<PathBuf>,
    icloud_stage1_hook: Option<Arc<dyn Fn() + Send + Sync>>,
    icloud_stage3_hook: Option<Arc<dyn Fn() + Send + Sync>>,
    icloud_stage5_before_write_hook: Option<Arc<dyn Fn(u64) + Send + Sync>>,
    config_write_hook: Option<ConfigWriteHook>,
    config_sync_hook: Option<crate::persistence::DirectorySyncHook>,
    observation_write_hook: Option<Arc<dyn Fn() + Send + Sync>>,
    history_write_hook: Option<Arc<dyn Fn() + Send + Sync>>,
    embedding_sync_hook: Option<EmbeddingSyncHook>,
    archive_stall: Option<(u32, CancellationToken)>,
    always_on_capture_factory: Option<Arc<dyn CaptureFactory>>,
    always_on_backoff_ms: Option<Vec<u64>>,
    #[cfg(feature = "perf-test")]
    observation_projection_hook: Option<crate::observation::ProjectionHook>,
    #[cfg(test)]
    diagnostics_publish_hook: Option<Arc<dyn Fn() + Send + Sync>>,
    #[cfg(test)]
    before_close_drain: Option<fn(&mut State) -> Result<()>>,
}
impl Options {
    pub fn new(data_dir: PathBuf) -> Self {
        Self {
            data_dir,
            native: None,
            endpoints: Endpoints::default(),
            environment_key: None,
            allow_test_sources: false,
            import_from: None,
            icloud_sync_dir: None,
            icloud_cloud_root: None,
            icloud_stage1_hook: None,
            icloud_stage3_hook: None,
            icloud_stage5_before_write_hook: None,
            config_write_hook: None,
            config_sync_hook: None,
            observation_write_hook: None,
            history_write_hook: None,
            embedding_sync_hook: None,
            archive_stall: None,
            always_on_capture_factory: None,
            always_on_backoff_ms: None,
            #[cfg(feature = "perf-test")]
            observation_projection_hook: None,
            #[cfg(test)]
            diagnostics_publish_hook: None,
            #[cfg(test)]
            before_close_drain: None,
        }
    }

    #[doc(hidden)]
    pub fn set_config_write_hook_for_test(&mut self, hook: impl Fn(u64) + Send + Sync + 'static) {
        assert!(self.allow_test_sources);
        self.config_write_hook = Some(Arc::new(hook));
    }

    #[doc(hidden)]
    pub fn set_config_directory_sync_hook_for_test(
        &mut self,
        hook: impl Fn() -> std::io::Result<()> + Send + Sync + 'static,
    ) {
        assert!(self.allow_test_sources);
        self.config_sync_hook = Some(Arc::new(hook));
    }

    #[doc(hidden)]
    pub fn set_observation_write_hook_for_test(&mut self, hook: impl Fn() + Send + Sync + 'static) {
        assert!(self.allow_test_sources);
        self.observation_write_hook = Some(Arc::new(hook));
    }

    #[doc(hidden)]
    pub fn set_history_write_hook_for_test(&mut self, hook: impl Fn() + Send + Sync + 'static) {
        assert!(self.allow_test_sources);
        self.history_write_hook = Some(Arc::new(hook));
    }

    #[doc(hidden)]
    pub fn set_embedding_sync_hook_for_test(
        &mut self,
        hook: impl Fn(&[String]) + Send + Sync + 'static,
    ) {
        assert!(self.allow_test_sources);
        self.embedding_sync_hook = Some(Arc::new(hook));
    }

    #[doc(hidden)]
    pub fn set_icloud_cloud_and_sync_root_for_test(
        &mut self,
        cloud_root: PathBuf,
        sync_root: PathBuf,
    ) {
        self.icloud_cloud_root = Some(cloud_root);
        self.icloud_sync_dir = Some(sync_root);
    }

    #[doc(hidden)]
    pub fn set_icloud_stage1_hook_for_test(&mut self, hook: impl Fn() + Send + Sync + 'static) {
        self.icloud_stage1_hook = Some(Arc::new(hook));
    }

    #[doc(hidden)]
    pub fn set_icloud_stage3_hook_for_test(&mut self, hook: impl Fn() + Send + Sync + 'static) {
        self.icloud_stage3_hook = Some(Arc::new(hook));
    }

    #[doc(hidden)]
    pub fn set_icloud_stage5_before_write_hook_for_test(
        &mut self,
        hook: impl Fn(u64) + Send + Sync + 'static,
    ) {
        self.icloud_stage5_before_write_hook = Some(Arc::new(hook));
    }

    #[doc(hidden)]
    pub fn stall_first_archive_write_for_test(
        &mut self,
        byte_budget: u32,
        release: CancellationToken,
    ) {
        assert!(self.allow_test_sources);
        self.archive_stall = Some((byte_budget, release));
    }

    #[doc(hidden)]
    pub fn set_always_on_capture_factory_for_test(
        &mut self,
        factory: Arc<dyn CaptureFactory>,
        backoff_ms: Option<Vec<u64>>,
    ) {
        assert!(self.allow_test_sources);
        self.always_on_capture_factory = Some(factory);
        self.always_on_backoff_ms = backoff_ms;
    }

    #[cfg(feature = "perf-test")]
    #[doc(hidden)]
    pub fn set_observation_projection_hook_for_test(
        &mut self,
        hook: impl Fn() + Send + Sync + 'static,
    ) {
        assert!(self.allow_test_sources);
        self.observation_projection_hook = Some(Arc::new(hook));
    }
}
#[derive(Clone)]
pub struct Application {
    commands: mpsc::Sender<Command>,
    events: broadcast::Sender<Value>,
    closed: watch::Receiver<Option<std::result::Result<(), CloseFailure>>>,
}
/// Reports which shutdown work failed so callers can avoid counting an
/// already-reported config RPC failure again as an independent cleanup error.
#[derive(Clone, Debug)]
pub struct CloseFailure {
    message: Arc<str>,
    configuration_only: bool,
    pub durability_uncertain_writes: usize,
}

impl CloseFailure {
    pub fn configuration_only(&self) -> bool {
        self.configuration_only
    }
}

impl std::fmt::Display for CloseFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for CloseFailure {}

type Reply = oneshot::Sender<Result<Value>>;
struct Command {
    method: String,
    params: Value,
    reply: Reply,
}
type StorageCompletion = Box<dyn FnOnce(&mut State) -> Result<()> + Send>;
type BlockingJob = Box<dyn FnOnce() -> Option<Internal> + Send>;
struct ObservationTarget {
    id: String,
    target_id: String,
    bundle_id: String,
    deadline: f64,
    has_baseline: bool,
    projection: Arc<Mutex<ObservationProjection>>,
}

#[derive(Clone)]
struct ObservedCorrection {
    evidence: Value,
    candidates: Vec<Value>,
}

enum ObservationProjection {
    Active(Box<Observation>),
    Finished(Option<ObservedCorrection>),
}

enum ProjectedObservation {
    Pending {
        delay: Duration,
        deadline: f64,
        has_baseline: bool,
        target_id: String,
        bundle_id: String,
    },
    Finished(Option<ObservedCorrection>),
}

enum ObservationRead {
    Snapshot {
        focused: Value,
        retained: Value,
        finishing: bool,
        focused_matches_target: bool,
    },
    Deadline,
    Flush,
}

enum ObservationCompletion {
    Rpc(Reply),
    PreviousPaste,
    Deadline,
}

impl ObservationCompletion {
    fn report(self, result: Result<()>) -> Result<()> {
        if let Self::Rpc(reply) = self {
            let _ = reply.send(result.map(|()| json!({"ok":true})));
            Ok(())
        } else {
            result
        }
    }
}

struct MicroCompactionOutcome {
    meta: AppCompactionMeta,
    result: Option<Result<AppCompactionOutput>>,
}

const ICLOUD_SYNC_DEBOUNCE: Duration = Duration::from_secs(2);
const ICLOUD_SYNC_ACTIVATE_INTERVAL: Duration = Duration::from_secs(30);

#[derive(Clone, Debug, PartialEq, Eq)]
struct ICloudSyncStatus {
    available: bool,
    status: &'static str,
    device_count: usize,
    last_synced_at: Option<u64>,
    pending_downloads: usize,
    last_error: Option<String>,
}

impl Default for ICloudSyncStatus {
    fn default() -> Self {
        Self {
            available: true,
            status: "disabled",
            device_count: 0,
            last_synced_at: None,
            pending_downloads: 0,
            last_error: None,
        }
    }
}

struct ActiveICloudSyncRun {
    epoch: u64,
    excluded_epoch: u64,
    ledger: LocalSyncLedger,
    transport: DeviceFileTransport,
    is_bootstrap: bool,
    excluded_config_changed: bool,
    remote_docs: Vec<SyncDocument>,
    pending_downloads: usize,
    total_remote_valid: usize,
    now_ms: u64,
    now_secs: u64,
}

enum ICloudPushOutcome {
    Synced,
    AbortedForExclusionChange,
    PermissionDenied,
    Error(String),
}

struct ICloudPushFinishedPayload {
    epoch: u64,
    expected_excluded_epoch: u64,
    push_ledger_rev: u64,
    ledger: Box<LocalSyncLedger>,
    pending_downloads: usize,
    total_remote_valid: usize,
    outcome: ICloudPushOutcome,
}

enum Internal {
    Core(u64, Status, Option<Arc<str>>),
    Finished(u64, Arc<Recording>, Result<Outcome>),
    MicStop(u64),
    TailFinish(u64),
    Stage(u64, String),
    Partial(u64, String),
    Retry(String, Result<Completion>),
    Compact(Result<Value>),
    CompactReady,
    Models(Value),
    Learning(Box<Job>, Result<(Decision, HashSet<String>)>),
    WakeLearning(Instant),
    WakeSemanticMemory(u64),
    SemanticMemoryMicroFinished {
        force_dream: bool,
        billed_cost_cny: f64,
        outcomes: Vec<MicroCompactionOutcome>,
        cancelled: bool,
    },
    SemanticMemoryDreamFinished {
        meta: DeepDreamMeta,
        billed_cost_cny: f64,
        result: Result<DeepDreamOutput>,
        cancelled: bool,
    },
    SemanticMemoryPersistFailed(String),
    EmbeddingsComputed {
        epoch: u64,
        entries: Vec<(String, String, Vec<f32>)>,
    },
    ObservationPoll(String, u64),
    Devices(u64, Result<Value>, Option<Reply>),
    ObservationProjected {
        id: String,
        seq: u64,
        completion: ObservationCompletion,
        progress: ProjectedObservation,
    },
    WakeICloudSync(u64),
    ICloudScanFinished {
        epoch: u64,
        result: std::result::Result<
            (Box<LocalSyncLedger>, DeviceFileTransport, RemoteScanResult),
            String,
        >,
    },
    ICloudConfigSaved {
        epoch: u64,
        result: std::result::Result<(), String>,
    },
    ICloudPushFinished(ICloudPushFinishedPayload),
    AlwaysOnTimeline(TimelineEvent),
    AlwaysOnTapPcm {
        generation: u64,
        core_generation: u64,
        bytes: bytes::Bytes,
        rms: f64,
    },
    AlwaysOnTapDiscontinuity {
        generation: u64,
        core_generation: u64,
    },
    ReconcileAlwaysOn,
    BackgroundError(anyhow::Error),
}

fn send_result_durable(
    events: &broadcast::Sender<Value>,
    recording_id: &str,
    generation: u64,
    error: Option<&str>,
) {
    let _ = events.send(json!({"jsonrpc":"2.0","method":"result_durable","params":{
        "recording_id":recording_id,"generation":generation,"durable":error.is_none(),"error":error
    }}));
}

struct ResultDurability {
    events: broadcast::Sender<Value>,
    recording_id: String,
    generation: u64,
    armed: bool,
}

impl ResultDurability {
    fn complete(&mut self, error: Option<&str>) {
        if std::mem::take(&mut self.armed) {
            send_result_durable(&self.events, &self.recording_id, self.generation, error);
        }
    }
}

impl Drop for ResultDurability {
    fn drop(&mut self) {
        self.complete(Some("history publication did not complete"));
    }
}

enum DictationOutcome {
    Workflow(Result<Outcome>),
    ArchiveFailed(String),
}

enum ContextOrigin {
    Unverified,
    Excluded,
    Allowed { bundle_id: String, app_name: String },
}

struct ActiveAlwaysOnMark {
    mark_id: u64,
    start_unix_ms: u64,
    end_unix_ms: Option<u64>,
    tap_stop: CancellationToken,
    detached: bool,
}

struct Active {
    generation: u64,
    core_generation: u64,
    active_gesture_id: Option<u64>,
    cancel: CancellationToken,
    provider: Arc<Provider>,
    context_origin: ContextOrigin,
    mode: String,
    microphone_test: bool,
    is_native: bool,
    always_on_mark: Option<ActiveAlwaysOnMark>,
    mic_started: bool,
    finish_at: Option<Instant>,
    tail_finish: Option<CancellationToken>,
    core_done: bool,
    recording_id: String,
    last_speech_at: Option<Instant>,
    speech_present: bool,
    last_coach_at: Option<Instant>,
    screen_context: bool,
}
#[derive(Clone, Copy, PartialEq, Eq)]
enum StandbyLifecycle {
    /// Before the desktop host confirms an active, unlocked session (also the
    /// steady state for standalone CLI and integration tests): never arm live
    /// hot standby, but still allow standard stopped-graph warm preparation.
    Initial,
    /// Desktop host confirmed awake, unlocked, and active on console.
    Active,
    /// Desktop host reported system sleep, screen lock, or inactive session:
    /// release hot standby immediately and avoid touching audio hardware.
    Suspended,
}

struct State {
    cached_devices: Value,
    user_customized_audio_dsp: bool,
    options: Options,
    config: ConfigRepository,
    config_writer: ConfigWriter,
    config_revision: u64,
    pending_config: VecDeque<(u64, ConfigMutation)>,
    device_jobs: Option<mpsc::Sender<BlockingJob>>,
    device_requested: u64,
    device_applied: u64,
    diagnostics_jobs: mpsc::Sender<BlockingJob>,
    observation_jobs: mpsc::Sender<BlockingJob>,
    dictionary: DictionarySnapshot,
    dictionary_path: PathBuf,
    learning: LearningWorker,
    learning_reads: Arc<Semaphore>,
    storage_edits: Arc<Semaphore>,
    storage_completions: mpsc::UnboundedSender<StorageCompletion>,
    learning_snapshot_revision: u64,
    host: Host,
    preview: Host,
    _preview_dir: crate::history::PreviewDirectory,
    preview_path: Option<PathBuf>,
    history: History,
    pending_commits: HashMap<(bool, u64, Uuid), u64>,
    active: Option<Active>,
    state: String,
    mode: String,
    generation: u64,
    pressed_at: Option<Instant>,
    pressed_edge_ms: Option<u64>,
    latched: bool,
    events: broadcast::Sender<Value>,
    internal: mpsc::Sender<Internal>,
    tasks: JoinSet<()>,
    blocking_jobs: TaskTracker,
    shutdown: CancellationToken,
    retry: Option<(String, CancellationToken, bool)>,
    compacting: bool,
    compact_again: bool,
    checking_models: bool,
    learning_busy: bool,
    learning_deadline: Option<Instant>,
    learning_timer: Option<AbortHandle>,
    learning_renamed_terms: Arc<Mutex<HashSet<String>>>,
    pending_pastes: HashMap<String, Value>,
    paste_seq: u64,
    archive_failed_generation: Option<u64>,
    platform_status: Value,
    claimed_paste: Option<Value>,
    last_result: Value,
    paste_blocked: bool,
    observation: Option<ObservationTarget>,
    observation_writes: usize,
    observation_poll_inflight: bool,
    observation_poll_seq: u64,
    observation_timer: Option<AbortHandle>,
    semantic_memory_path: PathBuf,
    semantic_memory: SemanticMemoryState,
    semantic_memory_busy: bool,
    semantic_memory_view_rev: u64,
    semantic_memory_debounce_token: u64,
    semantic_memory_deferred: bool,
    semantic_memory_deferred_force: bool,
    semantic_memory_timer: Option<AbortHandle>,
    semantic_memory_cancel: Option<CancellationToken>,
    semantic_memory_persist: Arc<Mutex<(Option<SemanticMemoryState>, bool)>>,
    semantic_memory_write_lock: Arc<Mutex<()>>,
    semantic_memory_persist_error: Arc<Mutex<Option<String>>>,
    embedding_cache_path: PathBuf,
    embeddings: crate::embedding::EmbeddingIndex,
    embedding_epoch: Arc<std::sync::atomic::AtomicU64>,
    embedding_write_lock: Arc<Mutex<()>>,
    embedding_sync_inflight: bool,
    embedding_cancel: Option<CancellationToken>,
    last_excluded_bundle_ids: HashSet<String>,
    effective_excluded_rev: u64,
    excluded_sync_epoch: Arc<AtomicU64>,
    last_semantic_memory_enabled: bool,
    last_semantic_memory_model: String,
    last_icloud_sync_enabled: bool,
    last_semantic_memory_sync_revision: u64,
    icloud_sync_ledger: Option<LocalSyncLedger>,
    icloud_ledger_dirty: bool,
    icloud_write_lock: Arc<Mutex<()>>,
    icloud_sync_epoch_atomic: Arc<AtomicU64>,
    icloud_ledger_rev: Arc<AtomicU64>,
    icloud_applied_dict_delta_seq: u64,
    icloud_acked_dict_delta_seq: Arc<AtomicU64>,
    icloud_sync_status: ICloudSyncStatus,
    icloud_sync_in_flight: bool,
    icloud_sync_pending: bool,
    icloud_sync_epoch: u64,
    icloud_sync_debounce_scheduled: bool,
    icloud_sync_debounce_token: u64,
    icloud_sync_debounce_timer: Option<AbortHandle>,
    icloud_last_completed_at: Option<Instant>,
    icloud_sync_active_run: Option<ActiveICloudSyncRun>,
    icloud_applying_config_sync: bool,
    smart_context_diagnostics: Option<ContextDiagnostics>,
    smart_context_view_rev: u64,
    started_at: Instant,
    standby_lifecycle: StandbyLifecycle,
    always_on: Option<AlwaysOnController>,
    always_on_paused_for_mic_test: bool,
    last_always_on_enabled: bool,
    last_always_on_policy: RetentionPolicy,
    last_always_on_preroll_ms: u64,
    last_always_on_audio_sig: Value,
}
fn ordered_pastes(pastes: &HashMap<String, Value>) -> Vec<&Value> {
    let mut pending: Vec<_> = pastes.values().collect();
    pending.sort_unstable_by_key(|paste| paste["paste_seq"].as_u64());
    pending
}

fn remaining_tail_ms(configured: u64, speech_present: bool, since_speech: Option<Duration>) -> u64 {
    match since_speech {
        Some(elapsed) if !speech_present => {
            let elapsed_ms = elapsed.as_millis().min(u64::MAX as u128) as u64;
            if elapsed_ms >= 120 {
                0
            } else {
                configured.saturating_sub(elapsed_ms)
            }
        }
        _ => configured,
    }
}

fn now() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}
fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}
fn unix_now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(u64::MAX as u128) as u64
}
fn extract_snapshot_app(snapshot: &Value) -> Option<(String, String)> {
    let bundle_id = snapshot
        .get("app_bundle_id")
        .and_then(Value::as_str)
        .and_then(semantic_memory::normalize_bundle_id)?;
    let app_name = snapshot
        .get("app_name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| bundle_id.clone());
    Some((bundle_id, app_name))
}
fn cursor_snippet(cursor: Option<&context::CursorContext>) -> String {
    let Some(cursor) = cursor else {
        return String::new();
    };
    context::format_cursor_snippet(cursor, 200)
}
fn required<'a>(params: &'a Value, key: &str) -> Result<&'a str> {
    params[key]
        .as_str()
        .filter(|s| !s.is_empty())
        .with_context(|| format!("{key} is required"))
}

fn gesture_id(params: &Value) -> Option<u64> {
    params["gesture_id"].as_u64().filter(|id| *id != 0)
}

fn rpc_method<'a>(method: &'a str, params: &Value) -> Result<&'a str> {
    if method == "ui_action" {
        ui_method(required(params, "action")?)
    } else {
        Ok(match method {
            "getSemanticMemory" => "get_semantic_memory",
            "deleteSemanticMemoryItem" => "delete_semantic_memory_item",
            "addSemanticMemoryNote" => "add_semantic_memory_note",
            "clearSemanticMemory" => "clear_semantic_memory",
            "refreshSemanticMemory" => "refresh_semantic_memory",
            "syncIcloudNow" => "sync_icloud_now",
        "alwaysOnStatus" => "always_on_status",
        "alwaysOnStart" => "always_on_start",
        "alwaysOnStop" => "always_on_stop",
        "alwaysOnPause" => "always_on_pause",
        "alwaysOnResume" => "always_on_resume",
        "alwaysOnListSegments" => "always_on_list_segments",
        "alwaysOnListSpans" => "always_on_list_spans",
        "alwaysOnListEvents" => "always_on_list_events",
        "alwaysOnTranscribeRange" => "always_on_transcribe_range",
        "alwaysOnClearStorage" => "always_on_clear_storage",
            "openFilesAndFoldersSettings" => "open_files_and_folders_settings",
            _ => method,
        })
    }
}

fn is_config_edit(method: &str) -> bool {
    matches!(
        method,
        "set_config"
            | "set_config_batch"
            | "set_api_key"
            | "sync_form_state"
            | "set_asr_model"
            | "set_device"
            | "set_active_hotkeys"
            | "set_mode"
            | "save_dictation_scene"
            | "select_dictation_scene"
            | "delete_dictation_scene"
    )
}

const MANUAL_AUDIO_DSP_KEYS: &[&str] = &[
    "audio.gain_mode",
    "audio.gain",
    "audio.highpass_filter",
    "audio.highpass_freq",
    "audio.soft_limiter",
    "audio.noise_gate",
    "audio.noise_gate_threshold_db",
    "audio.capture_backend",
];

fn is_manual_audio_dsp_key(key: &str) -> bool {
    MANUAL_AUDIO_DSP_KEYS.contains(&key)
}

fn select_input_device<'a>(devices: &'a Value, selected: &Value) -> Option<&'a Value> {
    let list = devices.as_array()?;
    if selected.is_null() {
        list.iter().find(|d| d["is_default"] == true)
    } else {
        list.iter()
            .find(|d| d["name"] == *selected || d["uid"] == *selected)
    }
}

#[derive(Clone, Copy, Default)]
struct ConfigEditIntent {
    touches_manual_audio_dsp: bool,
    touches_input_device: bool,
    touches_onboarding_completed: bool,
    explicit_auto_preset_applied: bool,
}

impl ConfigEditIntent {
    fn record_key(&mut self, key: &str) {
        if is_manual_audio_dsp_key(key) {
            self.touches_manual_audio_dsp = true;
        }
        if key == "audio.input_device" {
            self.touches_input_device = true;
        }
        if key == "ui.onboarding_completed" {
            self.touches_onboarding_completed = true;
        }
        if key == "audio.auto_preset_applied" {
            self.explicit_auto_preset_applied = true;
        }
    }

    fn from_edit(method: &str, params: &Value) -> Self {
        let mut intent = Self::default();
        match method {
            "set_config" => {
                if let Some(key) = params["key"].as_str() {
                    intent.record_key(key);
                }
            }
            "set_device" => intent.record_key("audio.input_device"),
            "set_config_batch" => match &params["updates"] {
                Value::Object(updates) => {
                    for key in updates.keys() {
                        intent.record_key(key);
                    }
                }
                Value::Array(updates) => {
                    for update in updates {
                        if let Some(key) = update["key"].as_str() {
                            intent.record_key(key);
                        }
                    }
                }
                _ => {}
            },
            "sync_form_state" => {
                if let Some(form) = params.get("state").or_else(|| params.get("payload")) {
                    if let Some(audio) = form.get("audio").and_then(Value::as_object) {
                        for field in audio.keys() {
                            intent.record_key(&format!("audio.{field}"));
                        }
                    }
                    if let Some(ui) = form.get("ui").and_then(Value::as_object)
                        && ui.contains_key("onboarding_completed")
                    {
                        intent.record_key("ui.onboarding_completed");
                    }
                }
            }
            _ => {}
        }
        intent
    }
}

fn is_dictionary_edit(method: &str) -> bool {
    matches!(
        method,
        "add_dict_entry"
            | "update_dict_entry"
            | "batch_add_dict_entries"
            | "remove_dict_entry"
            | "restore_dict_entries"
            | "reload_dict"
            | "submit_correction"
            | "approve_dictionary_learning"
            | "reject_dictionary_learning"
            | "undo_dictionary_learning"
            | "reject_all_dictionary_learning"
            | "clear_dictionary_learning_history"
    )
}

fn enumerate_devices(native: Option<NativeAudio>) -> Result<Value> {
    let _timing = Span::new(Stage::DeviceEnum);
    Ok(native
        .as_ref()
        .map(NativeAudio::list_devices)
        .transpose()?
        .unwrap_or(json!([])))
}

fn device_owner(
    blocking: &TaskTracker,
    internal: mpsc::Sender<Internal>,
    shutdown: CancellationToken,
) -> Result<mpsc::Sender<BlockingJob>> {
    let (sender, mut jobs) = mpsc::channel::<BlockingJob>(16);
    let tracked = blocking.token();
    // A stuck native call must outlive the Tokio runtime without delaying
    // its shutdown. The actor still accounts for the owner up to its deadline.
    std::thread::Builder::new()
        .name("vocal-more-device-enumeration".into())
        .spawn(move || {
            let _tracked = tracked;
            while let Some(job) = jobs.blocking_recv() {
                if shutdown.is_cancelled() {
                    break;
                }
                if let Some(completion) = job()
                    && internal.blocking_send(completion).is_err()
                {
                    break;
                }
            }
        })?;
    Ok(sender)
}

fn blocking_owner(
    tasks: &mut JoinSet<()>,
    blocking: &TaskTracker,
    internal: &mpsc::Sender<Internal>,
    shutdown: &CancellationToken,
    capacity: usize,
) -> mpsc::Sender<BlockingJob> {
    let (sender, mut jobs) = mpsc::channel::<BlockingJob>(capacity);
    let blocking = blocking.clone();
    let internal = internal.clone();
    let shutdown = shutdown.clone();
    tasks.spawn(async move {
        loop {
            let job = tokio::select! {
                biased;
                _ = shutdown.cancelled() => break,
                job = jobs.recv() => job,
            };
            let Some(job) = job else { break };
            let stopped = shutdown.clone();
            // Keep the blocking join handle owned until the operation returns.
            let running =
                blocking.spawn_blocking(move || if stopped.is_cancelled() { None } else { job() });
            let completion = match running.await {
                Ok(completion) => completion,
                Err(error) => Some(Internal::BackgroundError(error.into())),
            };
            if let Some(completion) = completion
                && internal.send(completion).await.is_err()
            {
                break;
            }
        }
    });
    sender
}
fn initial_screen_image(params: &Value) -> Result<Option<ScreenImage>> {
    params
        .get("screen_frame_base64")
        .map(|value| {
            ScreenImage::from_base64(value.as_str().context("invalid screen_frame_base64")?)
        })
        .transpose()
}

fn appended_screen_image(params: &Value) -> Result<ScreenImage> {
    ScreenImage::from_base64(required(params, "jpeg_base64")?)
}

fn dsp(config: &Config) -> Dsp {
    Dsp {
        automatic_gain: config.get("audio.gain_mode") == "automatic",
        gain: config.get("audio.gain").as_f64().unwrap() as f32,
        highpass_enabled: config.get("audio.highpass_filter") == true,
        highpass_hz: config.get("audio.highpass_freq").as_f64().unwrap() as f32,
        soft_limiter: config.get("audio.soft_limiter") == true,
        noise_gate_enabled: config.get("audio.noise_gate") == true,
        noise_gate_threshold_db: config
            .get("audio.noise_gate_threshold_db")
            .as_f64()
            .unwrap_or(-38.0) as f32,
    }
}

impl Application {
    pub async fn open(mut options: Options) -> Result<Self> {
        diagnostics::init();
        if let Some(source) = &options.import_from {
            crate::migration::import_python(source, &options.data_dir).await?;
        }
        std::fs::create_dir_all(&options.data_dir)?;
        let history = History::open_directory(options.data_dir.join("recordings")).await?;
        history.set_write_hook_for_test(options.history_write_hook.take());
        let store = history.store().clone();
        let mut config = ConfigRepository::open(&options.data_dir.join("config.yaml"))?;
        if !config.path.exists() {
            crate::persistence::write_yaml_with_sync_hook(&config.path, &config.config.0, None)?
                .warn_if_uncertain();
        }
        // Match Python startup: environment credentials initialize the live
        // config; later explicit UI edits own that value until the next launch.
        if let Some(key) = options
            .environment_key
            .take()
            .filter(|s| !s.trim().is_empty())
        {
            config.config.apply_update("api_key", &json!(key))?;
        }
        let dictionary_path = options.data_dir.join("dictionary.yaml");
        let semantic_memory_path = options.data_dir.join("semantic-memory.json");
        let embedding_cache_path = crate::embedding::cache_path(&options.data_dir);
        let embeddings = crate::embedding::EmbeddingIndex::load(&embedding_cache_path);
        let semantic_now = unix_now();
        let startup_excluded: Vec<String> = config
            .config
            .get("dictionary_learning.excluded_bundle_ids")
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect();
        let last_always_on_enabled = config.config.get("always_on.enabled") == true;
        let last_always_on_policy = always_on_policy_from_config(&config.config);
        let last_always_on_preroll_ms = config
            .config
            .get("always_on.preroll_ms")
            .as_u64()
            .unwrap_or(150);
        let last_always_on_audio_sig = always_on_audio_sig_from_config(&config.config);
        let last_icloud_sync_enabled = config.config.get("icloud_sync.enabled") == true;
        let sidecar_exists = options
            .data_dir
            .join(SIDECAR_FILE_NAME)
            .try_exists()
            .unwrap_or(false);
        let icloud_sync_ledger = if sidecar_exists || last_icloud_sync_enabled {
            LocalSyncLedger::load_or_init(&options.data_dir).ok()
        } else {
            None
        };
        let mut startup_effective_excluded: HashSet<String> = startup_excluded
            .iter()
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty())
            .collect();
        if let Some(ledger) = &icloud_sync_ledger {
            startup_effective_excluded.extend(ledger.state.excluded.all_active_bundle_ids_lower());
        }
        let startup_effective_excluded_vec: Vec<String> =
            startup_effective_excluded.into_iter().collect();
        let mut semantic_memory = SemanticMemoryState::load(&semantic_memory_path, semantic_now);
        let startup_purged = !semantic_memory.read_only_future_schema
            && semantic_memory.purge_excluded(&startup_effective_excluded_vec);
        let last_semantic_memory_enabled = config.config.get("semantic_memory.enabled") == true;
        let last_semantic_memory_model = config
            .config
            .get("semantic_memory.model")
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(semantic_memory::DEFAULT_SEMANTIC_MEMORY_MODEL)
            .to_owned();
        let last_semantic_memory_sync_revision = semantic_memory.sync_revision();
        let (learning, dictionary) = LearningWorker::open(options.data_dir.clone(), now()).await?;
        crate::history::PreviewDirectory::cleanup_legacy_microphone_previews(&options.data_dir)?;
        let previews = options.data_dir.join(".previews");
        crate::history::PreviewDirectory::cleanup(&previews)?;
        let preview_dir = crate::history::PreviewDirectory::open(&previews)?;
        let preview_store = RecordingStore::open(preview_dir.path().join("recordings")).await?;
        let (commands, mut receiver) = mpsc::channel::<Command>(64);
        let (events, _) = broadcast::channel(256);
        let (internal, mut incoming) = mpsc::channel(128);
        let (storage_completions, mut storage_results) =
            mpsc::unbounded_channel::<StorageCompletion>();
        let config_writer = ConfigWriter::new(
            config.path.clone(),
            config.config.clone(),
            options.config_write_hook.take(),
            options.config_sync_hook.take(),
        );
        let mut config_writes = config_writer.subscribe();
        let mut tasks = JoinSet::new();
        let blocking_jobs = TaskTracker::new();
        let shutdown = CancellationToken::new();
        let device_jobs = device_owner(&blocking_jobs, internal.clone(), shutdown.clone())?;
        let diagnostics_jobs = blocking_owner(&mut tasks, &blocking_jobs, &internal, &shutdown, 8);
        let observation_jobs = blocking_owner(&mut tasks, &blocking_jobs, &internal, &shutdown, 8);
        let mut host = Host::new(store, options.native.clone(), None);
        if let Some((byte_budget, release)) = options.archive_stall.take() {
            host.stall_first_archive_write_for_test(byte_budget, release);
        }
        let mut state = State {
            cached_devices: json!([]),
            user_customized_audio_dsp: config.config.get("audio.auto_preset_applied") == true,
            host,
            preview: Host::new(preview_store, options.native.clone(), None),
            mode: config.config.get("default_mode").as_str().unwrap().into(),
            config,
            config_writer,
            config_revision: 1,
            pending_config: VecDeque::new(),
            device_jobs: Some(device_jobs),
            device_requested: 0,
            device_applied: 0,
            diagnostics_jobs,
            observation_jobs,
            dictionary,
            dictionary_path,
            learning,
            learning_reads: Arc::new(Semaphore::new(16)),
            storage_edits: Arc::new(Semaphore::new(128)),
            storage_completions,
            learning_snapshot_revision: 0,
            options,
            _preview_dir: preview_dir,
            preview_path: None,
            history,
            pending_commits: HashMap::new(),
            active: None,
            state: "idle".into(),
            generation: 0,
            pressed_at: None,
            pressed_edge_ms: None,
            latched: false,
            events: events.clone(),
            internal,
            tasks,
            blocking_jobs,
            shutdown,
            retry: None,
            compacting: false,
            compact_again: false,
            checking_models: false,
            learning_busy: false,
            learning_deadline: None,
            learning_timer: None,
            learning_renamed_terms: Arc::default(),
            pending_pastes: HashMap::new(),
            paste_seq: 0,
            archive_failed_generation: None,
            platform_status: json!({}),
            claimed_paste: None,
            last_result: Value::Null,
            paste_blocked: false,
            observation: None,
            observation_writes: 0,
            observation_poll_inflight: false,
            observation_poll_seq: 0,
            observation_timer: None,
            semantic_memory_path,
            semantic_memory,
            semantic_memory_busy: false,
            semantic_memory_view_rev: 0,
            semantic_memory_debounce_token: 0,
            semantic_memory_deferred: false,
            semantic_memory_deferred_force: false,
            semantic_memory_timer: None,
            semantic_memory_cancel: None,
            semantic_memory_persist: Arc::new(Mutex::new((None, false))),
            semantic_memory_write_lock: Arc::new(Mutex::new(())),
            semantic_memory_persist_error: Arc::new(Mutex::new(None)),
            embedding_cache_path,
            embeddings,
            embedding_epoch: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            embedding_write_lock: Arc::new(Mutex::new(())),
            embedding_sync_inflight: false,
            embedding_cancel: None,
            last_excluded_bundle_ids: startup_excluded
                .iter()
                .map(|s| s.trim().to_ascii_lowercase())
                .filter(|s| !s.is_empty())
                .collect(),
            effective_excluded_rev: 0,
            excluded_sync_epoch: Arc::new(AtomicU64::new(0)),
            last_semantic_memory_enabled,
            last_semantic_memory_model,
            last_icloud_sync_enabled,
            last_semantic_memory_sync_revision,
            icloud_sync_ledger,
            icloud_ledger_dirty: false,
            icloud_write_lock: Arc::new(Mutex::new(())),
            icloud_sync_epoch_atomic: Arc::new(AtomicU64::new(0)),
            icloud_ledger_rev: Arc::new(AtomicU64::new(0)),
            icloud_applied_dict_delta_seq: 0,
            icloud_acked_dict_delta_seq: Arc::new(AtomicU64::new(0)),
            icloud_sync_status: ICloudSyncStatus::default(),
            icloud_sync_in_flight: false,
            icloud_sync_pending: false,
            icloud_sync_epoch: 0,
            icloud_sync_debounce_scheduled: false,
            icloud_sync_debounce_token: 0,
            icloud_sync_debounce_timer: None,
            icloud_last_completed_at: None,
            icloud_sync_active_run: None,
            icloud_applying_config_sync: false,
            smart_context_diagnostics: None,
            smart_context_view_rev: 0,
            started_at: Instant::now(),
            standby_lifecycle: StandbyLifecycle::Initial,
            always_on: None,
            always_on_paused_for_mic_test: false,
            last_always_on_enabled,
            last_always_on_policy,
            last_always_on_preroll_ms,
            last_always_on_audio_sig,
        };
        if startup_purged {
            state.persist_semantic_memory();
            state.invalidate_embeddings();
            state.flush_semantic_memory_sync_ops_to_ledger();
        }
        if !state.options.endpoints.fixture {
            state.schedule_embedding_sync(Vec::new());
        }
        state.schedule_compaction();
        state.schedule_learning(Duration::ZERO);
        if state.semantic_memory_config_enabled()
            && state.key_present()
            && state.semantic_memory.should_schedule_digest(semantic_now)
        {
            state.schedule_semantic_memory_digest();
        }
        if state.icloud_sync_enabled() {
            state.start_icloud_sync();
        }
        if state.always_on_enabled() {
            let _ = state.internal.try_send(Internal::ReconcileAlwaysOn);
        }
        let mut core_commits = state.host.subscribe_commits();
        let mut preview_commits = state.preview.subscribe_commits();
        let mut history_failures = state.history.subscribe_failures();
        let (closed_tx, closed) = watch::channel(None);
        tokio::spawn(async move {
            tokio::task::spawn_blocking(SmartContextEngine::warm_up);
            state.queue_device_enumeration(None);
            loop {
                tokio::select! {
                    command=receiver.recv()=>{
                        let Some(command)=command else {break};
                        if command.method == "shutdown" { break; }
                        // The writer publishes before replying. Reconcile here
                        // even when the command wins the select against that update.
                        if config_writes.has_changed().unwrap_or(false) {
                            let completed = config_writes.borrow_and_update().clone();
                            state.reconcile_config_write(&completed);
                        }
                        state.handle_command(command).await;
                    },
                    Ok(())=config_writes.changed()=>{
                        let completed = config_writes.borrow_and_update().clone();
                        state.reconcile_config_write(&completed);
                    },
                    Some(completed)=storage_results.recv()=>{
                        if let Err(error) = completed(&mut state) {
                            state.emit("error", json!({"message":error.to_string()}));
                        }
                    },
                    message=incoming.recv()=>{if let Some(message)=message && let Err(error)=state.handle_internal(message).await {state.emit("error",json!({"message":error.to_string()}));}},
                    Ok(commit)=core_commits.recv()=>state.commit_outcome(false, commit),
                    Ok(commit)=preview_commits.recv()=>state.commit_outcome(true, commit),
                    Ok(failure)=history_failures.recv()=>state.history_failure(failure),
                    _=state.tasks.join_next(),if !state.tasks.is_empty()=>{},
                }
            }
            drop(receiver);
            #[cfg(test)]
            if let Some(hook) = state.options.before_close_drain.take() {
                hook(&mut state).expect("prepare close regression fixture");
            }
            incoming.close();
            state.drain_terminal_results(&mut incoming).await;
            drop(incoming);

            let result = state.close().await;
            while let Ok(completed) = storage_results.try_recv() {
                if let Err(error) = completed(&mut state) {
                    state.emit("error", json!({"message":error.to_string()}));
                }
            }
            state.flush_semantic_memory_sync_ops_to_ledger();
            if state.icloud_ledger_dirty
                && let Err(err) = state.save_local_icloud_ledger()
            {
                eprintln!(
                    "Failed to persist dirty local iCloud sync ledger during shutdown: {err}"
                );
            }
            while let Ok(commit) = core_commits.try_recv() {
                state.commit_outcome(false, commit);
            }
            while let Ok(commit) = preview_commits.try_recv() {
                state.commit_outcome(true, commit);
            }
            while let Ok(failure) = history_failures.try_recv() {
                state.history_failure(failure);
            }
            drop(state);
            closed_tx.send_replace(Some(result));
        });
        Ok(Self {
            commands,
            events,
            closed,
        })
    }
    pub fn subscribe(&self) -> broadcast::Receiver<Value> {
        self.events.subscribe()
    }
    pub async fn call(&self, method: &str, params: Value) -> Result<Value> {
        if method == "shutdown" {
            ensure!(params.is_object(), "params must be an object");
            self.close().await?;
            return Ok(json!({"ok":true,"closed":true}));
        }
        self.submit(method, params)
            .await?
            .await
            .context("backend stopped before replying")?
    }

    /// Bulk callers can admit these requests in order and keep forwarding
    /// priority control while the reply's background work runs.
    pub fn has_background_reply(method: &str, params: &Value) -> bool {
        rpc_method(method, params).is_ok_and(|method| {
            is_config_edit(method)
                || is_dictionary_edit(method)
                || matches!(
                    method,
                    "list_devices"
                        | "refresh_devices"
                        | "export_diagnostics"
                        | "poll_observation"
                        | "finish_observation"
                        | "initialize"
                        | "snapshot"
                        | "get_dictionary_learning"
                        | "delete_recording"
                        | "flush_recording_saves"
                )
        })
    }

    pub async fn submit(
        &self,
        method: &str,
        params: Value,
    ) -> Result<oneshot::Receiver<Result<Value>>> {
        ensure!(params.is_object(), "params must be an object");
        ensure!(method != "shutdown", "use Application::close for shutdown");
        let (reply, result) = oneshot::channel();
        self.commands
            .send(Command {
                method: method.into(),
                params,
                reply,
            })
            .await
            .context("backend is closed")?;
        Ok(result)
    }
    pub async fn close(&self) -> Result<()> {
        let mut closed = self.closed.clone();
        if closed.borrow().is_none() {
            let (reply, _) = oneshot::channel();
            let _ = self
                .commands
                .send(Command {
                    method: "shutdown".into(),
                    params: json!({}),
                    reply,
                })
                .await;
        }
        let result = closed
            .wait_for(Option::is_some)
            .await
            .context("backend stopped during shutdown")?;
        result
            .as_ref()
            .unwrap()
            .as_ref()
            .map_err(|error| anyhow::Error::new(error.clone()))?;
        Ok(())
    }
}
impl State {
    fn emit(&self, method: &str, params: Value) {
        let _ = self
            .events
            .send(json!({"jsonrpc":"2.0","method":method,"params":params}));
    }
    fn change_state(&mut self, state: &str) {
        if self.state != state {
            self.state = state.into();
            self.emit("state_changed",json!({"state":state,"generation":self.generation,"current_mode":self.mode,"latched":self.latched,"microphone_test":self.active.as_ref().is_some_and(|a|a.microphone_test)}));
            self.emit("audio_input_status", self.input_status());
        }
    }
    fn provider(&self, context: &str) -> Provider {
        Provider::with_dictionary(
            self.config.config.clone(),
            self.dictionary.entries.clone(),
            self.dictionary.compiled.clone(),
            context,
            self.options.endpoints.clone(),
            self.options.environment_key.as_deref(),
        )
    }
    fn public_config(&self) -> Value {
        self.config.config.public()
    }
    fn config_changed(&mut self) {
        self.config_revision += 1;
        if self.active.is_none() {
            self.mode = self
                .config
                .config
                .get("default_mode")
                .as_str()
                .unwrap()
                .into();
        }
        let excluded = self.excluded_bundle_ids();
        let excluded_set: HashSet<String> = excluded
            .iter()
            .filter_map(|s| semantic_memory::normalize_bundle_id(s))
            .collect();
        let excluded_changed = excluded_set != self.last_excluded_bundle_ids;
        let added_ids: BTreeSet<String> = excluded_set
            .difference(&self.last_excluded_bundle_ids)
            .cloned()
            .collect();
        let removed_ids: BTreeSet<String> = self
            .last_excluded_bundle_ids
            .difference(&excluded_set)
            .cloned()
            .collect();
        let added_exclusion = !added_ids.is_empty();
        self.last_excluded_bundle_ids = excluded_set;
        let mut excluded_ledger_changed = false;
        if !self.icloud_applying_config_sync && excluded_changed {
            self.bump_excluded_sync_epoch();
            let now_ms = unix_now_ms();
            if let Some(ledger) = self.icloud_sync_ledger.as_mut() {
                for id in &added_ids {
                    let stamp = ledger.clock.tick(now_ms);
                    excluded_ledger_changed |= ledger.state.excluded.record_add(id, stamp);
                }
                for id in &removed_ids {
                    let stamp = ledger.clock.tick(now_ms);
                    excluded_ledger_changed |= ledger.state.excluded.record_remove(id, stamp);
                }
                if !added_ids.is_empty() {
                    excluded_ledger_changed |= ledger
                        .state
                        .semantic_memory
                        .purge_excluded_deterministic(&ledger.state.excluded);
                }
            }
        }
        if excluded_changed {
            self.effective_excluded_rev += 1;
        }
        let effective_excluded = self.effective_excluded_bundle_ids_sorted();
        self.emit(
            "config_changed",
            json!({"config":self.public_config(),"api_key_set":self.key_present(),
                "config_revision":self.config_revision,
                "effective_excluded_bundle_ids":effective_excluded,
                "effective_excluded_rev":self.effective_excluded_rev}),
        );
        self.emit("audio_input_status", self.input_status());
        self.prepare_audio(false);
        if excluded_ledger_changed {
            self.icloud_ledger_rev.fetch_add(1, Ordering::AcqRel);
            if self.icloud_ledger_persistable()
                && let Err(err) = self.save_local_icloud_ledger()
            {
                self.record_icloud_ledger_save_error(&err);
            }
        }
        let (purged_excluded, active_newly_excluded) = self.enforce_excluded_privacy_cleanup(
            &effective_excluded,
            added_exclusion,
            self.icloud_applying_config_sync,
        );
        let mut memory_view_changed = purged_excluded;
        let sm_enabled = self.semantic_memory_config_enabled();
        if !active_newly_excluded {
            let live_policy = smart_context::ContextPolicy::from_config(&self.config.config);
            let active_context_patch = self.active.as_ref().and_then(|active| {
                if active.microphone_test
                    || matches!(active.context_origin, ContextOrigin::Excluded)
                {
                    return None;
                }
                let prev_policy =
                    smart_context::ContextPolicy::from_config(&active.provider.config);
                let bundle_id = match &active.context_origin {
                    ContextOrigin::Allowed { bundle_id, .. } => Some(bundle_id.as_str()),
                    ContextOrigin::Unverified | ContextOrigin::Excluded => None,
                };
                let refreshed_memory = if sm_enabled {
                    self.semantic_memory
                        .render_prompt_block(bundle_id, unix_now())
                } else {
                    String::new()
                };
                let memory_changed =
                    active.provider.semantic_memory_block.as_ref() != refreshed_memory.as_str();
                let policy_changed = prev_policy != live_policy;
                (memory_changed || policy_changed).then_some((
                    refreshed_memory,
                    bundle_id.map(str::to_owned),
                    policy_changed,
                ))
            });
            if let Some((memory_block, bundle_id, policy_changed)) = active_context_patch {
                let context_config_patch = self.smart_context_config_patch();
                let (
                    core_generation,
                    sanitized_snap,
                    cursor,
                    recent_turns,
                    disable_screen,
                    prepared_arc,
                    provider_arc,
                    generation,
                ) = {
                    let active = self.active.as_mut().unwrap();
                    let disable_screen = active.screen_context && !live_policy.screen_enabled;
                    if disable_screen {
                        active.screen_context = false;
                    }
                    let provider = Arc::make_mut(&mut active.provider);
                    if policy_changed {
                        let _ =
                            Arc::make_mut(&mut provider.config).apply_form(&context_config_patch);
                    }
                    if disable_screen {
                        provider.disable_screen_context();
                    }
                    let existing_snap = if live_policy.cursor_enabled {
                        provider
                            .prepared_context
                            .as_deref()
                            .and_then(|p| p.snapshot.as_ref())
                            .map(smart_context::sanitized_snapshot_json)
                            .or_else(|| {
                                provider
                                    .cursor_context
                                    .as_deref()
                                    .and_then(|c| serde_json::to_value(c).ok())
                            })
                    } else {
                        None
                    };
                    let recent = if sm_enabled {
                        if let Some(bundle) = bundle_id.as_deref() {
                            self.semantic_memory.recent_turns_for(bundle)
                        } else {
                            provider.recent_turns.as_ref().clone()
                        }
                    } else {
                        Vec::new()
                    };
                    provider.set_recent_turns(recent.clone());
                    provider.set_semantic_memory_block(Arc::from(memory_block.as_str()));
                    let prepared = SmartContextEngine::prepare(
                        &provider.config,
                        ContextInput {
                            snapshot: existing_snap.as_ref(),
                            scene: &provider.scene,
                            manual_context: &provider.context,
                            semantic_memory: &provider.semantic_memory_block,
                            recent_turns: &provider.recent_turns,
                            entries: &provider.entries,
                        },
                    );
                    let sanitized = prepared
                        .snapshot
                        .as_ref()
                        .map(smart_context::sanitized_snapshot_json)
                        .unwrap_or(Value::Null);
                    let cursor = prepared.snapshot.as_ref().map(|s| s.cursor.clone());
                    let prepared_arc = Arc::new(prepared);
                    provider.set_prepared_context(Arc::clone(&prepared_arc));
                    (
                        active.core_generation,
                        sanitized,
                        cursor,
                        recent,
                        disable_screen,
                        prepared_arc,
                        active.provider.clone(),
                        active.generation,
                    )
                };
                let _ = self.active_host().update_context(
                    core_generation,
                    json!({
                        "resolved": true,
                        "disable_screen": disable_screen,
                        "context_config": context_config_patch,
                        "snapshot": sanitized_snap,
                        "cursor": cursor,
                        "recent_turns": recent_turns,
                        "semantic_memory_block": memory_block
                    }),
                );
                let injection = Self::compute_injection_status(&provider_arc, &prepared_arc, false);
                self.publish_smart_context_diagnostics(
                    &prepared_arc,
                    &provider_arc,
                    generation,
                    injection,
                    false,
                );
            }
        }
        let sm_model = self.semantic_memory_model();
        if sm_enabled != self.last_semantic_memory_enabled
            || sm_model != self.last_semantic_memory_model
        {
            self.last_semantic_memory_enabled = sm_enabled;
            self.last_semantic_memory_model = sm_model;
            memory_view_changed = true;
        }
        if !sm_enabled {
            self.semantic_memory_deferred = false;
            self.semantic_memory_deferred_force = false;
            self.abort_semantic_memory_timer();
            if let Some(cancel) = &self.semantic_memory_cancel {
                cancel.cancel();
            }
        } else if self.key_present()
            && !self.semantic_memory_busy
            && self.semantic_memory.should_schedule_digest(unix_now())
            && self.semantic_memory_timer.is_none()
        {
            self.schedule_semantic_memory_digest();
        }
        if memory_view_changed {
            self.emit_semantic_memory_changed();
        }
        self.schedule_learning(Duration::ZERO);
        if self
            .observation
            .as_ref()
            .is_some_and(|o| !self.observation_allowed(&json!({"app_bundle_id":o.bundle_id})))
        {
            self.end_observation(None);
        }
        if self.icloud_applying_config_sync {
            self.last_semantic_memory_sync_revision = self.semantic_memory.sync_revision();
        }
        let icloud_enabled = self.icloud_sync_enabled();
        if icloud_enabled != self.last_icloud_sync_enabled {
            self.last_icloud_sync_enabled = icloud_enabled;
            if icloud_enabled {
                self.start_icloud_sync();
            } else {
                self.bump_icloud_sync_epoch();
                self.abort_icloud_sync_debounce();
                self.icloud_sync_in_flight = false;
                self.icloud_sync_pending = false;
                self.icloud_sync_active_run = None;
                if !self.icloud_ledger_ready_for_edit_recording()
                    && !self
                        .icloud_sync_ledger
                        .as_ref()
                        .is_some_and(|l| !l.state.excluded.entries.is_empty())
                {
                    self.icloud_sync_ledger = None;
                }
                self.icloud_sync_status = ICloudSyncStatus::default();
                self.emit_icloud_sync_changed();
            }
        } else if !self.icloud_applying_config_sync && excluded_changed && icloud_enabled {
            self.schedule_icloud_sync_debounced();
        }
        let ao_enabled = self.always_on_enabled();
        let ao_policy = self.always_on_policy();
        let ao_preroll = self.always_on_preroll_ms();
        let ao_audio_sig = self.always_on_audio_sig();
        if ao_enabled != self.last_always_on_enabled
            || ao_policy != self.last_always_on_policy
            || ao_preroll != self.last_always_on_preroll_ms
            || ao_audio_sig != self.last_always_on_audio_sig
        {
            let _ = self.internal.try_send(Internal::ReconcileAlwaysOn);
        } else if ao_enabled
            && self
                .always_on
                .as_ref()
                .is_some_and(|ao| ao.status().state.is_capturing())
            && let Some(native) = &self.options.native
        {
            let _ = native.preview_dsp(dsp(&self.config.config));
        }
    }
    fn enforce_excluded_privacy_cleanup(
        &mut self,
        effective_excluded: &[String],
        added_exclusion: bool,
        suppress_sync_ops: bool,
    ) -> (bool, bool) {
        let purged_excluded = self.semantic_memory.purge_excluded(effective_excluded);
        if purged_excluded || added_exclusion {
            self.invalidate_embeddings();
        }
        if purged_excluded {
            if let Some(cancel) = &self.semantic_memory_cancel {
                cancel.cancel();
            }
            self.persist_semantic_memory();
            if suppress_sync_ops {
                let _ = self.semantic_memory.drain_sync_ops();
            } else {
                self.flush_semantic_memory_sync_ops_to_ledger();
            }
        }
        let active_newly_excluded = self.active.as_ref().is_some_and(|active| {
            !active.microphone_test
                && matches!(
                    &active.context_origin,
                    ContextOrigin::Allowed { bundle_id, .. }
                        if context::bundle_id_is_excluded(bundle_id, effective_excluded)
                )
        });
        if active_newly_excluded {
            let (core_generation, revoked_prepared, revoked_provider, generation) = {
                let active = self.active.as_mut().unwrap();
                active.context_origin = ContextOrigin::Excluded;
                active.screen_context = false;
                let provider = Arc::make_mut(&mut active.provider);
                provider.revoke_smart_context();
                (
                    active.core_generation,
                    provider.resolve_prepared_context(),
                    active.provider.clone(),
                    active.generation,
                )
            };
            let _ = self.active_host().update_context(
                core_generation,
                json!({
                    "resolved": true,
                    "excluded": true,
                    "cursor": null,
                    "recent_turns": [],
                    "semantic_memory_block": ""
                }),
            );
            self.publish_smart_context_diagnostics(
                &revoked_prepared,
                &revoked_provider,
                generation,
                InjectionStatus::Skipped,
                false,
            );
        } else {
            let diag_excluded = self
                .smart_context_diagnostics
                .as_ref()
                .is_some_and(|d| d.matches_excluded(effective_excluded));
            if diag_excluded
                || (purged_excluded
                    && self.active.is_none()
                    && self.smart_context_diagnostics.is_some())
            {
                self.clear_smart_context_diagnostics();
            }
        }
        if self
            .observation
            .as_ref()
            .is_some_and(|o| !self.observation_allowed(&json!({"app_bundle_id": o.bundle_id})))
        {
            self.end_observation(None);
        }
        (purged_excluded, active_newly_excluded)
    }
    fn key_present(&self) -> bool {
        self.options.endpoints.fixture
            || !self
                .config
                .config
                .get("api_key")
                .as_str()
                .unwrap_or("")
                .trim()
                .is_empty()
            || self
                .options
                .environment_key
                .as_ref()
                .is_some_and(|s| !s.trim().is_empty())
    }
    fn devices(&self) -> Result<Value> {
        Ok(self.cached_devices.clone())
    }
    fn prepare_audio(&self, arm_burst_standby: bool) {
        let Some(native) = &self.options.native else {
            return;
        };
        if self.always_on_enabled()
            && self
                .always_on
                .as_ref()
                .is_some_and(|ao| ao.status().state.is_capturing())
        {
            return;
        }
        if self.standby_lifecycle == StandbyLifecycle::Suspended {
            let _ = native.release_standby();
            return;
        }
        if self.active.is_some() {
            return;
        }
        let source = self.native_source();
        let cfg = &self.config.config;
        let want_standby = self.standby_lifecycle != StandbyLifecycle::Suspended
            && cfg.get("audio.instant_capture") == true
            && cfg.get("audio.capture_backend") != "voice_processing";
        if arm_burst_standby && want_standby {
            match native.enter_standby(&source, 150) {
                Ok(true) => (),
                Ok(false) | Err(_) => {
                    let _ = native.prepare_idle(&source);
                }
            }
        } else {
            // Cold launch, wake, audio config change, device route refresh, or mic test:
            // release any stale standby stream and keep only a lightweight stopped warm graph.
            let _ = native.release_standby();
            let _ = native.prepare_idle(&source);
        }
    }
    fn input_status(&self) -> Value {
        let cfg = self
            .active
            .as_ref()
            .map(|a| a.provider.config.as_ref())
            .unwrap_or(&self.config.config);
        let devices = self.devices().unwrap_or(json!([]));
        let selected = cfg.get("audio.input_device");
        let device = select_input_device(&devices, selected);
        let native = self
            .options
            .native
            .as_ref()
            .map(NativeAudio::diagnostics)
            .unwrap_or(json!({}));
        let active = native["phase"] == "active" && self.active.is_some();
        let voice = cfg.get("audio.capture_backend") == "voice_processing";
        let automatic = cfg.get("audio.gain_mode") == "automatic";
        let channels = device
            .and_then(|d| d["max_input_channels"].as_u64())
            .unwrap_or(1)
            .min(cfg.get("audio.capture_channels").as_u64().unwrap_or(1))
            .max(1);
        let permission = self
            .options
            .native
            .as_ref()
            .and_then(|n| n.microphone_authorization().ok());
        let software = active && !(voice && automatic);
        let phase = if self.state == "starting" {
            "starting"
        } else if active {
            "active"
        } else if self
            .options
            .native
            .as_ref()
            .is_some_and(NativeAudio::quarantined)
        {
            "failed"
        } else {
            "planned"
        };
        let timing = if self.active.as_ref().is_some_and(|a| a.microphone_test) {
            self.preview.status()
        } else {
            self.host.status()
        };
        let instant_capture = cfg.get("audio.instant_capture") == true;
        let (standby_state, standby_reason) = if !instant_capture {
            ("disabled", Some("disabled"))
        } else if voice {
            ("bypassed", Some("voice_processing"))
        } else if self.standby_lifecycle != StandbyLifecycle::Active {
            ("suspended", Some("suspended"))
        } else {
            (
                native["standby_state"].as_str().unwrap_or("inactive"),
                native["standby_reason"].as_str(),
            )
        };
        let preferred_microphone_mode = native
            .get("preferred_microphone_mode")
            .and_then(Value::as_str)
            .or_else(|| {
                device
                    .and_then(|d| d.get("preferred_microphone_mode"))
                    .and_then(Value::as_str)
            });
        let active_microphone_mode = native
            .get("active_microphone_mode")
            .and_then(Value::as_str)
            .or_else(|| {
                device
                    .and_then(|d| d.get("active_microphone_mode"))
                    .and_then(Value::as_str)
            });
        let advisory_device = match (device, active_microphone_mode) {
            (Some(d), Some(mode)) if d.get("active_microphone_mode").is_none() => {
                let mut merged = d.clone();
                merged["active_microphone_mode"] = json!(mode);
                Some(merged)
            }
            (Some(d), _) => Some(d.clone()),
            (None, Some(mode)) => Some(json!({"active_microphone_mode": mode})),
            (None, None) => None,
        };
        let profile = crate::audio_profile::classify_device(device);
        let advisory =
            crate::audio_profile::evaluate_advisory(profile, advisory_device.as_ref(), cfg);
        let mut status = json!({"session_startup_timing_ms":timing.startup_timing_ms,"warm_prepared":native["warm_prepared"],"instant_capture":instant_capture,"standby_state":standby_state,"standby_reason":standby_reason,"phase":phase,"device_name":device.map(|d|d["name"].clone()).unwrap_or(json!("")),
            "device_profile":profile.as_str(),
            "device_transport":device.and_then(|d|d.get("transport")).cloned().unwrap_or(Value::Null),
            "device_manufacturer":device.and_then(|d|d.get("manufacturer")).cloned().unwrap_or(Value::Null),
            "input_volume":device.and_then(|d|d.get("input_volume")).cloned().unwrap_or(Value::Null),
            "input_muted":device.and_then(|d|d.get("input_muted")).cloned().unwrap_or(Value::Null),
            "preferred_microphone_mode":preferred_microphone_mode.map(|m|json!(m)).unwrap_or(Value::Null),
            "active_microphone_mode":active_microphone_mode.map(|m|json!(m)).unwrap_or(Value::Null),
            "system_default":selected.is_null() || device.is_some_and(|d|d["is_default"]==true),
            "max_input_channels":device.map(|d|d["max_input_channels"].clone()).unwrap_or(json!(1)),"capture_channels":channels,
            "processing_mode":if voice {"macos_voice_processing"}else if channels>1 {"vocal_more_array"}else{"standard"},
            "processing_active":active,"array_processing_active":active && !voice && channels>1,
            "echo_cancellation":if voice {if active {"active"}else{"ready"}}else{"unavailable"},
            "requested_gain_mode":cfg.get("audio.gain_mode"),"gain_control":if automatic {if voice {"apple_agc"}else{"software_fallback"}}else{"software"},
            "gain_control_verified":active && (!voice || native["agc_enabled_observed"].as_bool()==Some(automatic)),
            "microphone_permission":match permission{Some(3)=>"authorized",Some(0)=>"not_determined",Some(1)=>"restricted",Some(2)=>"denied",_=>"unknown"},
            "native_backend":"objective_cpp","output_sample_rate_hz":16000,"output_channels":1,"capture_block_frames":cfg.get("audio.blocksize"),
            "software_gain_effective":if software {cfg.get("audio.gain").clone()}else{Value::Null},
            "soft_limiter_effective":active.then_some(software && cfg.get("audio.soft_limiter")==true),
            "noise_gate_effective":active.then_some(software && cfg.get("audio.noise_gate")==true),
            "noise_gate_threshold_db":cfg.get("audio.noise_gate_threshold_db").clone(),
            "profile_advisory":advisory.map(crate::audio_profile::ProfileAdvisory::as_str),
            "highpass_effective":active.then_some(cfg.get("audio.highpass_filter")==true),"fallback_reason":null,
            "last_session":native.get("last_session").cloned().unwrap_or(Value::Null)});
        if active {
            for key in [
                "voice_processing_enabled_observed",
                "agc_enabled_observed",
                "start_verified",
                "warm_reused",
                "standby_promoted",
                "preroll_frames",
                "diagnostics_fresh",
                "source_sample_rate_hz",
                "first_pcm_observed",
                "startup_timing_ms",
                "queue_dropped_blocks",
                "runtime_fault_count",
            ] {
                status[key] = native.get(key).cloned().unwrap_or(Value::Null);
            }
        }
        status
    }

    fn environment(&self) -> Value {
        let permission = self
            .options
            .native
            .as_ref()
            .and_then(|n| n.microphone_authorization().ok());
        let count = self
            .devices()
            .ok()
            .and_then(|v| v.as_array().map(Vec::len))
            .unwrap_or(0);
        let platform = |key: &str| match self.platform_status[key].as_bool() {
            Some(true) => "ok",
            Some(false) => "error",
            None => "unknown",
        };
        json!([{"key":"api_key","status":if self.key_present(){"ok"}else{"error"},"details":if self.key_present(){"configured"}else{"API key is missing"}},
            {"key":"microphone_permission","status":match permission{Some(3)=>"ok",Some(1|2)=>"error",_=>"unknown"},
                "details":match permission{Some(3)=>"authorized",Some(0)=>"not_determined",Some(1)=>"restricted",Some(2)=>"denied",_=>"unavailable"}},
            {"key":"input_device","status":if permission!=Some(3) || self.device_applied == 0 {"unknown"}else if count>0{"ok"}else{"error"},
                "details":if permission!=Some(3){"visibility_limited".into()}else if self.device_applied == 0 {"enumerating".into()}else{format!("{count} available")}},
            {"key":"accessibility","status":platform("accessibility"),"details":if self.platform_status["accessibility"]==true{"trusted"}else{"missing"}},
            {"key":"screen_recording","status":platform("screen_recording"),"details":if self.platform_status["screen_recording"]==true{"authorized"}else{"missing"}},
            {"key":"hotkey_listener","status":platform("hotkey_listener"),"details":if self.platform_status["hotkey_listener"]==true{"running"}else{"not started"}}])
    }
    fn queue_learning<T: Send + 'static>(
        &self,
        operation: impl FnOnce(&mut LearningStore, &mut Dictionary) -> Result<T> + Send + 'static,
        complete: impl FnOnce(&mut State, Result<T>) -> Result<()> + Send + 'static,
    ) -> Result<()> {
        let completions = self.storage_completions.clone();
        let tracked = self.blocking_jobs.token();
        // Enqueue on the actor and publish completions from the same FIFO
        // owner. Independently scheduled receipt tasks could reorder edits.
        self.learning.enqueue(move |store, dictionary| {
            let _tracked = tracked;
            let result = operation(store, dictionary);
            let _ = completions.send(Box::new(move |state| complete(state, result)));
        })
    }

    fn learning_records_on_worker(
        store: &LearningStore,
        page: Option<(usize, usize)>,
    ) -> Result<Value> {
        let jobs = store.list_display(page)?;
        let mut metadata =
            store.review_metadata_batch(jobs.iter().filter(|job| job.status == "review"))?;
        let mut out = Vec::with_capacity(jobs.len());
        for j in jobs {
            let (confirmation_count, conflict_target) = metadata.remove(&j.id).unwrap_or_default();
            out.push(json!({
                "id": j.id,
                "status": j.status,
                "created_at": j.created_at,
                "updated_at": j.updated_at,
                "term": j.result.as_ref().map(|d| d.term.clone()).unwrap_or_default(),
                "aliases": j.result.as_ref().map(|d| d.aliases.clone()).unwrap_or_default(),
                "term_type": j.result.as_ref().map(|d| d.term_type.clone()).unwrap_or_default(),
                "confidence": j.result.as_ref().map(|d| d.confidence),
                "reason_code": j.result.as_ref().map(|d| d.reason_code.clone()).unwrap_or_default(),
                "apply_origin": j.apply_origin,
                "app_name": j.app_name,
                "confirmation_count": confirmation_count,
                "conflict_target": conflict_target,
                "error": j.error,
                "observation_id": j.observation_id,
                "candidate_index": j.candidate_index,
                "candidate_count": j.candidate_count,
                "model": j.model,
                "prompt_version": j.prompt_version
            }));
        }
        Ok(json!(out))
    }
    fn snapshot(&self) -> Result<Value> {
        let pending_pastes = ordered_pastes(&self.pending_pastes);
        Ok(
            json!({"version":crate::PRODUCT_VERSION,"runtime":"rust","state":self.state,"current_mode":self.mode,"generation":self.generation,
            "latched":self.latched,"microphone_test":self.active.as_ref().is_some_and(|active|active.microphone_test),
            "config":self.public_config(),"api_key_set":self.key_present(),"config_revision":self.config_revision,
            "effective_excluded_bundle_ids":self.effective_excluded_bundle_ids_sorted(),
            "effective_excluded_rev":self.effective_excluded_rev,
            "asr_models":CONTRACT["asr_models"],"llm_models":CONTRACT["llm_models"],
            "polish_prompt_presets":CONTRACT["prompt_presets"],"devices":self.devices()?,
            "dictionary_path":self.dictionary_path,
            "recordings":self.history.list(),"recording_storage":self.history.storage_summary(),
            "audio_input_status":self.input_status(),"environment_checks":self.environment(),"backend_data_dir":self.options.data_dir,
            "pending_pastes":pending_pastes,"last_result":self.last_result,
            "semantic_memory":self.semantic_memory_public_view(),
            "smart_context":self.smart_context_public_view(),
            "icloud_sync":self.icloud_sync_public_view(),
            "always_on":self.always_on_public_view(),
            "devices_revision":self.device_applied}),
        )
    }
    fn defer_learning_read(&mut self, method: &str, params: &Value, reply: Reply) {
        let page = if method == "get_dictionary_learning"
            && (params.get("limit").is_some() || params.get("offset").is_some())
        {
            Some((
                params["limit"].as_u64().unwrap_or(100).clamp(1, 100) as usize,
                params["offset"].as_u64().unwrap_or(0).min(i64::MAX as u64) as usize,
            ))
        } else {
            None
        };
        let read = (|| {
            let permit = self
                .learning_reads
                .clone()
                .try_acquire_owned()
                .context("learning read queue is full")?;
            let snapshot = if method == "get_dictionary_learning" {
                None
            } else {
                Some(self.snapshot()?)
            };
            Ok((permit, snapshot))
        })();
        let (permit, snapshot) = match read {
            Ok(read) => read,
            Err(error) => {
                let _ = reply.send(Err(error));
                return;
            }
        };
        if let Err(error) = self.queue_learning(
            move |store, _| Self::learning_records_on_worker(store, page),
            move |state, result| {
                let _permit = permit;
                let _ = reply.send(result.map(|records| {
                    if let Some(mut snapshot) = snapshot {
                        snapshot["dictionary_learning_records"] = records;
                        snapshot["dictionary"] = json!(state.dictionary.entries.as_ref());
                        snapshot["learning_snapshot_revision"] =
                            json!(state.learning_snapshot_revision);
                        snapshot
                    } else {
                        records
                    }
                }));
                Ok(())
            },
        ) {
            self.emit("error", json!({"message":error.to_string()}));
        }
    }

    fn active_host(&mut self) -> &mut Host {
        if self.active.as_ref().is_some_and(|a| a.microphone_test) {
            &mut self.preview
        } else {
            &mut self.host
        }
    }
    fn source(&self, params: &Value) -> Result<Source> {
        if let Some(source) = params.get("source") {
            ensure!(self.options.allow_test_sources, "test sources are disabled");
            return Ok(serde_json::from_value(source.clone())?);
        }
        let native = self
            .options
            .native
            .as_ref()
            .context("Native audio library is unavailable")?;
        if native.microphone_authorization()? != 3 {
            self.emit(
                "microphone_permission_required",
                json!({"retry_after_grant":true}),
            );
            bail!(
                "Microphone permission is required; press the shortcut again after granting access"
            );
        }
        Ok(self.native_source())
    }
    fn native_source(&self) -> Source {
        let cfg = &self.config.config;
        Source::ConfiguredNative {
            dsp: dsp(cfg),
            device: DeviceOptions {
                voice_processing: cfg.get("audio.capture_backend") == "voice_processing",
                input_device: cfg.get("audio.input_device").as_str().map(str::to_owned),
                capture_channels: cfg.get("audio.capture_channels").as_u64().unwrap() as u32,
                block_frames: cfg.get("audio.blocksize").as_u64().unwrap() as u32,
            },
        }
    }
    async fn start(&mut self, params: &Value, microphone_test: bool) -> Result<Value> {
        let started = Instant::now();
        ensure!(
            self.active.is_none(),
            "a recording or microphone test is already active"
        );
        ensure!(
            microphone_test || self.key_present(),
            "DashScope API key is missing"
        );
        if microphone_test
            && let Some(controller) = &self.always_on
            && controller.status().state.is_capturing()
        {
            let _ = controller.pause("microphone_test", false).await;
            self.always_on_paused_for_mic_test = true;
            self.emit_always_on_changed();
        }
        let use_always_on_mark = !microphone_test
            && params.get("source").is_none()
            && self.always_on_enabled()
            && self
                .always_on
                .as_ref()
                .is_some_and(|ao| ao.status().state == AlwaysOnState::Listening);
        let (source, started_mark) = if use_always_on_mark {
            let preroll_ms = self.always_on_preroll_ms();
            let mark = self
                .always_on
                .as_ref()
                .unwrap()
                .begin_mark(preroll_ms)
                .await?;
            (Source::Stream, Some(mark))
        } else {
            (self.source(params)?, None)
        };
        let is_native = source.is_native();
        let mut provider = self.provider(params["context"].as_str().unwrap_or(""));
        if !microphone_test && let Some(scene) = provider.config.shared_scenes().active() {
            provider.scene = Arc::from(scene.description.as_str());
        }
        let mut context_origin = ContextOrigin::Unverified;
        let mut initial_snapshot: Option<&Value> = None;
        let mut awaiting_cursor_context = false;
        if !microphone_test {
            let now_secs = unix_now();
            if let Some(snapshot) = params.get("cursor_context").filter(|v| !v.is_null()) {
                let excluded = self.effective_excluded_bundle_ids_vec();
                if context::snapshot_is_excluded(snapshot, &excluded) {
                    context_origin = ContextOrigin::Excluded;
                    provider.revoke_smart_context();
                } else {
                    initial_snapshot = Some(snapshot);
                    let parsed_cursor = if provider.config.get("cursor_context_enabled") == true {
                        context::parse_cursor_context(snapshot, &excluded)
                    } else {
                        None
                    };
                    let query = parsed_cursor
                        .as_ref()
                        .map(context::CursorContext::semantic_query)
                        .filter(|q| !q.is_empty());
                    if let Some((bundle_id, app_name)) = extract_snapshot_app(snapshot) {
                        if self.semantic_memory_config_enabled() {
                            let block = self.semantic_memory.render_prompt_block_ranked(
                                Some(&bundle_id),
                                query.as_deref(),
                                Some(&self.embeddings),
                                now_secs,
                            );
                            if !block.is_empty() {
                                provider.set_semantic_memory_block(Arc::from(block));
                            }
                            let mem_hotwords = self.semantic_memory.hotword_candidates(
                                Some(&bundle_id),
                                query.as_deref(),
                                Some(&self.embeddings),
                                now_secs,
                                25,
                            );
                            if !mem_hotwords.is_empty() {
                                provider.set_semantic_memory_hotwords(mem_hotwords);
                            }
                            let recent = self.semantic_memory.recent_turns_for(&bundle_id);
                            if !recent.is_empty() {
                                provider.set_recent_turns(recent);
                            }
                        }
                        context_origin = ContextOrigin::Allowed {
                            bundle_id,
                            app_name,
                        };
                    } else if self.semantic_memory_config_enabled() {
                        let block = self.semantic_memory.render_prompt_block_ranked(
                            None,
                            query.as_deref(),
                            Some(&self.embeddings),
                            now_secs,
                        );
                        if !block.is_empty() {
                            provider.set_semantic_memory_block(Arc::from(block));
                        }
                        let mem_hotwords = self.semantic_memory.hotword_candidates(
                            None,
                            query.as_deref(),
                            Some(&self.embeddings),
                            now_secs,
                            25,
                        );
                        if !mem_hotwords.is_empty() {
                            provider.set_semantic_memory_hotwords(mem_hotwords);
                        }
                    }
                    if let Some(prompt_dict) = crate::dictionary::format_prompt_for_context(
                        &self.dictionary.entries,
                        query.as_deref(),
                        Some(&self.embeddings),
                        crate::dictionary::DICTIONARY_PROMPT_TOP_K,
                    ) {
                        provider.set_prompt_dictionary_override(Some(Arc::from(prompt_dict)));
                    }
                    if self.dictionary.entries.len() > 35
                        && let Some(q) = query.as_deref()
                    {
                        provider.set_vocabulary_entries_order(
                            crate::dictionary::rank_entry_indices_by_embedding(
                                &self.dictionary.entries,
                                q,
                                &self.embeddings,
                            ),
                        );
                    }
                    if let Some(ctx) = parsed_cursor {
                        provider.set_cursor_context(Some(ctx));
                    }
                    if let Some(q) = query {
                        self.schedule_embedding_sync(vec![q]);
                    }
                }
            } else if params["await_cursor_context"] == true
                && (provider.config.get("cursor_context_enabled") == true
                    || self.semantic_memory_config_enabled())
            {
                awaiting_cursor_context = true;
                provider.set_await_cursor_context(true);
            } else if self.semantic_memory_config_enabled() {
                let block = self.semantic_memory.render_prompt_block(None, now_secs);
                if !block.is_empty() {
                    provider.set_semantic_memory_block(Arc::from(block));
                }
            }
        }
        let screen_context = !microphone_test
            && params["screen_context"] == true
            && provider.supports_any_screen_context()
            && !matches!(context_origin, ContextOrigin::Excluded);
        let initial_screen_frame = if screen_context {
            provider.enable_screen_context()?;
            if provider.supports_screen_context() {
                provider.context = [
                    provider.context.as_ref(),
                    "屏幕图像仅用于理解当前听写场景、专有名词、代码和界面文本；仍只输出用户所说内容，不描述或复述屏幕。",
                ]
                .into_iter()
                .filter(|part| !part.is_empty())
                .collect::<Vec<_>>()
                .join("\n")
                .into();
            }
            let frame = initial_screen_image(params)?;
            if let Some(ref image) = frame
                && provider.supports_stage2_screen_context()
            {
                provider.set_screen_image(Some(image.clone()));
            }
            frame
        } else {
            None
        };
        if !microphone_test && !matches!(context_origin, ContextOrigin::Excluded) {
            let prepared = SmartContextEngine::prepare(
                &provider.config,
                ContextInput {
                    snapshot: initial_snapshot,
                    scene: &provider.scene,
                    manual_context: &provider.context,
                    semantic_memory: &provider.semantic_memory_block,
                    recent_turns: &provider.recent_turns,
                    entries: &provider.entries,
                },
            );
            if prepared.access == ContextAccess::Revoked {
                context_origin = ContextOrigin::Excluded;
                provider.revoke_smart_context();
            } else {
                provider.set_prepared_context(Arc::new(prepared));
            }
        }
        if let Some(intent) = params["intent"]
            .as_str()
            .filter(|s| ["dictation", "prompt"].contains(s))
        {
            Arc::make_mut(&mut provider.config).apply_update("llm.polish_mode", &json!(intent))?;
        }
        self.pending_pastes.clear();
        self.claimed_paste = None;
        self.paste_blocked = false;
        self.preview_path = None;
        if !microphone_test {
            self.flush_and_end_observation();
        }
        self.generation += 1;
        self.paste_seq = 0;
        let generation = self.generation;
        let external = (!microphone_test && provider.model_info()["transport"] == "realtime_ws")
            .then(|| provider.clone().external())
            .transpose()?;
        if !microphone_test {
            let _ = provider.prewarm_http();
        }
        let host = if microphone_test {
            &mut self.preview
        } else {
            &mut self.host
        };
        let include_preroll = !microphone_test
            && started_mark.is_none()
            && provider.config.get("audio.instant_capture") == true;
        let core_result = host
            .start_with_acceptance_preroll(
                StartRequest { source, asr: None },
                external,
                include_preroll,
                || {
                    if !microphone_test {
                        diagnostics::record(Stage::AcceptedGeneration, started.elapsed());
                    }
                },
            )
            .await;
        let core = match core_result {
            Ok(core) => core,
            Err(error) => {
                if let Some(mark) = started_mark {
                    let mark_id = mark.mark_id;
                    drop(mark.guard);
                    if let Some(controller) = &self.always_on {
                        let _ = controller.end_mark(mark_id).await;
                    }
                }
                return Err(error);
            }
        };
        let always_on_mark = if let Some(mark) = started_mark {
            for frame in &mark.preroll {
                let _ = self
                    .host
                    .append_with_rms(core.generation, frame.bytes.clone(), Some(frame.rms));
            }
            let tap_stop = self.shutdown.child_token();
            let tap_stop_task = tap_stop.clone();
            let internal = self.internal.clone();
            let core_gen = core.generation;
            let mut rx = mark.rx;
            let guard = mark.guard;
            self.tasks.spawn(async move {
                let _guard = guard;
                loop {
                    tokio::select! {
                        biased;
                        _ = tap_stop_task.cancelled() => break,
                        event = rx.recv() => {
                            let Some(event) = event else { break };
                            match event {
                                LiveTapEvent::Pcm(frame) => {
                                    let _ = internal.try_send(Internal::AlwaysOnTapPcm {
                                        generation,
                                        core_generation: core_gen,
                                        bytes: frame.bytes,
                                        rms: frame.rms,
                                    });
                                }
                                LiveTapEvent::Discontinuity => {
                                    let _ = internal.try_send(Internal::AlwaysOnTapDiscontinuity {
                                        generation,
                                        core_generation: core_gen,
                                    });
                                }
                                LiveTapEvent::Ended => break,
                            }
                        }
                    }
                }
            });
            Some(ActiveAlwaysOnMark {
                mark_id: mark.mark_id,
                start_unix_ms: mark.audio_start_unix_ms,
                end_unix_ms: None,
                tap_stop,
                detached: false,
            })
        } else {
            None
        };
        if let Some(jpeg) = initial_screen_frame
            && provider.supports_screen_context()
            && let Err(error) = self.host.append_image(core.generation, jpeg)
        {
            let _ = self.host.cancel(core.generation);
            return Err(error);
        }
        let recording_id = core.recording_id.context("core recording ID missing")?;
        self.pending_commits
            .insert((microphone_test, core.generation, recording_id), generation);
        self.active = Some(Active {
            generation,
            core_generation: core.generation,
            active_gesture_id: None,
            cancel: self.shutdown.child_token(),
            provider: Arc::new(provider),
            context_origin,
            mode: self.mode.clone(),
            microphone_test,
            is_native,
            always_on_mark,
            mic_started: false,
            finish_at: None,
            tail_finish: None,
            core_done: false,
            recording_id: recording_id.to_string(),
            last_speech_at: None,
            speech_present: true,
            last_coach_at: None,
            screen_context,
        });
        if !microphone_test && !awaiting_cursor_context {
            let provider = self.active.as_ref().unwrap().provider.clone();
            let prepared = provider.resolve_prepared_context();
            let injection = Self::compute_injection_status(&provider, &prepared, true);
            self.publish_smart_context_diagnostics(
                &prepared, &provider, generation, injection, false,
            );
        }
        self.change_state("starting");
        let active = self.active.as_mut().unwrap();
        if active.provider.config.get("enable_polish") == true
            && active.provider.config.get("llm.polish_mode") == "prompt"
        {
            active.last_coach_at = Some(Instant::now());
            let hint = crate::coach::assess(
                "",
                active.provider.config.get("ui.language").as_str().unwrap(),
            );
            self.emit("prompt_hint", hint);
        }
        let mut status = self
            .active_host()
            .subscribe_capture()
            .context("capture status unavailable")?;
        let internal = self.internal.clone();
        self.tasks.spawn(async move {
            loop {
                let (value, partial) = status.snapshot();
                let terminal = value.phase.terminal();
                if internal
                    .send(Internal::Core(generation, value, partial))
                    .await
                    .is_err()
                    || terminal
                {
                    break;
                }
                if status.changed().await.is_err() {
                    break;
                }
            }
        });
        Ok(
            json!({"ok":true,"state":self.state,"current_mode":self.mode,
            "generation":generation,"recording_id":core.recording_id}),
        )
    }
    fn excluded_bundle_ids(&self) -> Vec<String> {
        self.config
            .config
            .get("dictionary_learning.excluded_bundle_ids")
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect()
    }
    fn effective_excluded_bundle_ids(&self) -> HashSet<String> {
        let mut set: HashSet<String> = self
            .excluded_bundle_ids()
            .into_iter()
            .map(|id| id.trim().to_ascii_lowercase())
            .filter(|id| !id.is_empty())
            .collect();
        if let Some(ledger) = &self.icloud_sync_ledger {
            set.extend(ledger.state.excluded.all_active_bundle_ids_lower());
        }
        set
    }
    fn effective_excluded_bundle_ids_vec(&self) -> Vec<String> {
        self.effective_excluded_bundle_ids().into_iter().collect()
    }
    fn effective_excluded_bundle_ids_sorted(&self) -> Vec<String> {
        let mut ids: Vec<String> = self.effective_excluded_bundle_ids().into_iter().collect();
        ids.sort();
        ids
    }
    fn finish(&mut self) -> Result<Value> {
        let Some(active) = &mut self.active else {
            return Ok(json!({"ok":true}));
        };
        if active.finish_at.is_some() {
            return Ok(json!({"ok":true}));
        }
        let started = Instant::now();
        active.finish_at = Some(started);
        let deadline = (started + FINISH_OPERATION_BUDGET).into();
        if !active.core_done {
            let tail_ms = if !active.microphone_test
                && (active.is_native || active.always_on_mark.is_some())
            {
                active
                    .provider
                    .config
                    .get("audio.tail_padding_ms")
                    .as_u64()
                    .unwrap_or(0)
                    .min(500)
            } else {
                0
            };
            let tail_ms = remaining_tail_ms(
                tail_ms,
                active.speech_present,
                active.last_speech_at.map(|at| at.elapsed()),
            );
            if tail_ms > 0 {
                if active.tail_finish.is_none() {
                    let generation = active.generation;
                    let token = active.cancel.child_token();
                    active.tail_finish = Some(token.clone());
                    let internal = self.internal.clone();
                    self.tasks.spawn(async move {
                        tokio::select! {
                            biased;
                            _ = token.cancelled() => {},
                            _ = tokio::time::sleep(Duration::from_millis(tail_ms)) => {
                                let _ = internal.send(Internal::TailFinish(generation)).await;
                            }
                        }
                    });
                    self.change_state("processing");
                }
            } else {
                let generation = active.core_generation;
                self.detach_active_always_on_mark();
                if let Err(error) = self.active_host().finish_until(generation, deadline) {
                    self.active.as_mut().unwrap().finish_at = None;
                    return Err(error);
                }
                self.change_state("processing");
            }
        }
        self.pressed_at = None;
        self.pressed_edge_ms = None;
        self.latched = false;
        Ok(json!({"ok":true}))
    }
    fn cancel(&mut self) -> Result<Value> {
        self.pending_pastes.clear();
        self.claimed_paste = None;
        self.pressed_at = None;
        self.pressed_edge_ms = None;
        self.latched = false;
        if let Some(active) = &mut self.active {
            if let Some(tail) = active.tail_finish.take() {
                tail.cancel();
            }
            active.cancel.cancel();
            let generation = active.core_generation;
            let core_done = active.core_done;
            self.detach_active_always_on_mark();
            if !core_done {
                let _ = self.active_host().cancel(generation);
            }
            self.change_state("cancelling");
        }
        Ok(json!({"ok":true}))
    }
    fn idle(&mut self, arm_burst_standby: bool) {
        self.detach_active_always_on_mark();
        self.active = None;
        self.pressed_at = None;
        self.pressed_edge_ms = None;
        self.latched = false;
        self.mode = self
            .config
            .config
            .get("default_mode")
            .as_str()
            .unwrap()
            .into();
        self.change_state("idle");
        if std::mem::take(&mut self.always_on_paused_for_mic_test) && self.always_on_enabled() {
            let _ = self.internal.try_send(Internal::ReconcileAlwaysOn);
        } else {
            self.prepare_audio(arm_burst_standby);
        }
        if arm_burst_standby {
            let warm_provider = self.provider("");
            let _ = warm_provider.prewarm_realtime();
            let _ = warm_provider.prewarm_http();
        }
        self.schedule_compaction();
        self.drain_deferred_semantic_memory_digest();
    }
    fn schedule_compaction(&mut self) {
        if self.compacting {
            self.compact_again = true;
            return;
        }
        if !self.history.list().iter().skip(3).any(|r| {
            matches!(r["status"].as_str(), Some("success" | "failed"))
                && r["storage_format"] == "wav"
        }) {
            return;
        }
        self.compacting = true;
        let cancel = self.shutdown.child_token();
        let internal = self.internal.clone();
        self.tasks.spawn(async move {
            tokio::select! {
                _ = cancel.cancelled() => {},
                _ = tokio::time::sleep(Duration::from_millis(250)) => {
                    let _ = internal.send(Internal::CompactReady).await;
                }
            }
        });
    }
    fn begin_compaction(&mut self) {
        if self.active.is_some() {
            // New input has priority. The next idle transition will reschedule.
            self.compacting = false;
            self.compact_again = false;
            return;
        }
        let history = self.history.clone();
        let cancel = self.shutdown.child_token();
        let internal = self.internal.clone();
        self.tasks.spawn(async move {
            let result = history.compact(3, 30, &cancel).await;
            let _ = internal.send(Internal::Compact(result)).await;
        });
    }

    fn paste(
        &mut self,
        text: String,
        raw: String,
        recording: Option<String>,
        provider: &Provider,
        boundary_adjusted: bool,
    ) {
        if text.is_empty()
            || self.paste_blocked
            || self.archive_failed_generation == Some(self.generation)
        {
            return;
        }
        if self.pending_pastes.len() >= 64 {
            self.paste_blocked = true;
            self.pending_pastes.clear();
            self.emit("error",json!({"message":"Paste queue is full; copy the final result from the menu after processing"}));
            return;
        }
        let id = Uuid::new_v4().to_string();
        let Some(seq) = self.paste_seq.checked_add(1) else {
            return;
        };
        self.paste_seq = seq;
        let data = json!({"token":id,"generation":self.generation,"paste_seq":seq,"text":text,"raw_text":raw,"recording_id":recording,
            "mode":self.mode,"streaming":false,"native_fast_paste":provider.config.get("native_fast_paste"),
            "restore_clipboard":provider.config.get("restore_clipboard"),
            "observe_correction":provider.config.get("dictionary_learning.enabled")==true,
            "boundary_adjusted":boundary_adjusted,
            "delivery_kind": if boundary_adjusted { "complete_adjusted" } else { "complete" }});
        self.pending_pastes.insert(id, data.clone());
        self.emit("paste_requested", data);
    }

    fn revoke_archive_pastes(&mut self, generation: u64) {
        self.archive_failed_generation = Some(generation);
        self.pending_pastes
            .retain(|_, paste| paste["generation"].as_u64() != Some(generation));
    }
    async fn handle_command(
        &mut self,
        Command {
            method,
            params,
            reply,
        }: Command,
    ) {
        let method = match rpc_method(&method, &params) {
            Ok(method) => method,
            Err(error) => {
                let _ = reply.send(Err(error));
                return;
            }
        };
        match method {
            method if is_config_edit(method) => {
                self.save_config(method, &params, reply);
            }
            method if is_dictionary_edit(method) => {
                self.defer_dictionary_edit(method, params, reply)
            }
            "delete_recording" => self.defer_recording_delete(&params, reply),
            "flush_recording_saves" if self.options.allow_test_sources => {
                match self
                    .host
                    .flush_commits()
                    .await
                    .and_then(|()| self.history.queue_flush())
                {
                    Ok(receipt) => {
                        self.blocking_jobs.spawn(async move {
                            let result = async {
                                receipt.await?.map_err(anyhow::Error::msg)?;
                                Ok(json!({"ok":true}))
                            }
                            .await;
                            let _ = reply.send(result);
                        });
                    }
                    Err(error) => {
                        let _ = reply.send(Err(error));
                    }
                }
            }
            "initialize" | "snapshot" | "get_dictionary_learning" => {
                self.defer_learning_read(method, &params, reply);
            }
            "list_devices" | "refresh_devices" => self.queue_device_enumeration(Some(reply)),
            "export_diagnostics" => {
                let path = match required(&params, "path") {
                    Ok(path) => PathBuf::from(path),
                    Err(error) => {
                        let _ = reply.send(Err(error));
                        return;
                    }
                };
                let Ok(slot) = self.diagnostics_jobs.try_reserve() else {
                    let _ = reply.send(Err(anyhow::anyhow!(
                        "diagnostics export queue is unavailable"
                    )));
                    return;
                };
                let data = json!({"version":crate::PRODUCT_VERSION,"runtime":"rust","state":self.state,
                    "uptime_seconds":self.started_at.elapsed().as_secs(),"environment":self.environment(),
                    "storage":self.history.storage_summary(),"audio_input_status":self.input_status(),"asr_model":self.config.config.get("asr.model"),
                    "llm_model":self.config.config.get("llm.model"),"learning_enabled":self.config.config.get("dictionary_learning.enabled")});
                #[cfg(test)]
                let before_publish = self.options.diagnostics_publish_hook.clone();
                let shutdown = self.shutdown.clone();
                slot.send(Box::new(move || {
                    let result = (|| {
                        let prepared = crate::persistence::prepare_atomic_write_limited(
                            &path,
                            &serde_json::to_vec_pretty(&data)?,
                            crate::persistence::MAX_DOCUMENT_BYTES,
                        )?;
                        #[cfg(test)]
                        if let Some(hook) = before_publish {
                            hook();
                        }
                        ensure!(
                            !shutdown.is_cancelled(),
                            "diagnostics export cancelled during shutdown"
                        );
                        prepared.commit()?;
                        Ok(json!({"ok":true}))
                    })();
                    let _ = reply.send(result);
                    None
                }));
            }
            "poll_observation" | "finish_observation" => {
                let finishing = method == "finish_observation";
                if !self
                    .observation
                    .as_ref()
                    .is_some_and(|o| params["observation_id"] == o.id)
                {
                    let _ = reply.send(Ok(json!({"ok":true})));
                } else if !finishing
                    && params["poll_seq"]
                        .as_u64()
                        .is_some_and(|seq| seq != self.observation_poll_seq)
                {
                    let _ = reply.send(Ok(json!({"ok":true,"stale":true})));
                } else {
                    let result = self.queue_observation(
                        ObservationRead::Snapshot {
                            focused: params["focused"].clone(),
                            retained: params["retained"].clone(),
                            finishing,
                            focused_matches_target: params["focused_matches_target"]
                                .as_bool()
                                .unwrap_or(false),
                        },
                        ObservationCompletion::Rpc(reply),
                    );
                    if let Err(error) = result {
                        self.emit("error", json!({"message":error.to_string()}));
                    }
                }
            }
            _ => {
                let _ = reply.send(self.dispatch(method, params).await);
            }
        }
    }

    fn defer_dictionary_edit(&mut self, method: &str, params: Value, reply: Reply) {
        let admitted = (|| {
            let permit = self
                .storage_edits
                .clone()
                .try_acquire_owned()
                .context("storage edit queue is full")?;
            let evidence = if method == "submit_correction" {
                let payload = params.get("evidence").unwrap_or(&params);
                let evidence = learning::evidence(payload)?;
                ensure!(
                    self.learning_allowed(payload),
                    "dictionary learning is disabled or this app is excluded"
                );
                Some(evidence)
            } else {
                None
            };
            Ok((permit, evidence))
        })();
        let (permit, evidence) = match admitted {
            Ok(admitted) => admitted,
            Err(error) => {
                let _ = reply.send(Err(error));
                return;
            }
        };
        let method = method.to_owned();
        let renamed_terms = self.learning_renamed_terms.clone();
        let acked_seq = self.icloud_acked_dict_delta_seq.clone();
        if let Err(error) = self.queue_learning(
            move |store, dictionary| {
                let mut change = None;
                let result =
                    store.recover_dictionary(dictionary, now()).and_then(|()| {
                        match method.as_str() {
                            "add_dict_entry"
                            | "update_dict_entry"
                            | "batch_add_dict_entries"
                            | "remove_dict_entry"
                            | "restore_dict_entries"
                            | "reload_dict" => Self::edit_dictionary(
                                &method,
                                &params,
                                store,
                                dictionary,
                                &renamed_terms,
                                &mut change,
                            )
                            .map(|value| (value, true)),
                            _ => Self::edit_learning(
                                &method,
                                &params,
                                store,
                                dictionary,
                                evidence,
                                &mut change,
                            )
                            .map(|value| (value, false)),
                        }
                    });
                let acked = acked_seq.load(Ordering::Acquire);
                dictionary.prune_sync_deltas_through(acked);
                let sync_deltas = dictionary.pending_sync_deltas_after(acked);
                Ok((
                    DictionarySnapshot::from(&*dictionary),
                    sync_deltas,
                    change,
                    result,
                ))
            },
            move |state, receipt| {
                let _permit = permit;
                let result = receipt.and_then(|(dictionary, sync_deltas, change, result)| {
                    let prev_entries = state.dictionary.entries.clone();
                    state.dictionary = dictionary;
                    state.record_dictionary_deltas_to_ledger(&sync_deltas);
                    let (response, dictionary_edit) = result?;
                    let entries_changed = !Arc::ptr_eq(&prev_entries, &state.dictionary.entries);
                    if dictionary_edit {
                        state.learning_snapshot_revision += 1;
                        state.emit(
                            "dictionary_changed",
                            json!(state.dictionary.entries.as_ref()),
                        );
                    }
                    if let Some(change) = change {
                        if change["source"] == "observation" && !state.shutdown.is_cancelled() {
                            state.schedule_learning(Duration::ZERO);
                        }
                        state.learning_changed(change);
                    }
                    if dictionary_edit || entries_changed {
                        state.schedule_icloud_sync_debounced();
                    }
                    Ok(response)
                });
                let _ = reply.send(result);
                Ok(())
            },
        ) {
            self.emit("error", json!({"message":error.to_string()}));
        }
    }

    fn edit_dictionary(
        method: &str,
        params: &Value,
        store: &mut LearningStore,
        dictionary: &mut Dictionary,
        renamed_terms: &Mutex<HashSet<String>>,
        change: &mut Option<Value>,
    ) -> Result<Value> {
        Ok(match method {
            "add_dict_entry" => {
                dictionary.add(required(params, "term")?, &params["aliases"])?;
                json!({"ok":true})
            }
            "update_dict_entry" => {
                let old_term = required(params, "old_term")?;
                let term = required(params, "term")?;
                let expected = params
                    .get("expected_aliases")
                    .filter(|value| !value.is_null())
                    .map(|value| serde_json::from_value::<Vec<String>>(value.clone()))
                    .transpose()
                    .context("invalid expected_aliases")?;
                let superseded = store.update_dictionary(
                    dictionary,
                    old_term,
                    term,
                    &params["aliases"],
                    expected.as_deref(),
                    now(),
                )?;
                if old_term != term.trim() {
                    renamed_terms.lock().unwrap().insert(old_term.into());
                }
                if superseded > 0 {
                    *change = Some(Self::learning_data(store, None, "rename"));
                }
                json!({"ok":true})
            }
            "batch_add_dict_entries" => {
                let raw = params["entries"]
                    .as_array()
                    .context("entries array is required")?;
                let items = raw
                    .iter()
                    .map(|entry| {
                        (
                            entry["term"].as_str().unwrap_or_default().to_owned(),
                            entry["aliases"].clone(),
                        )
                    })
                    .collect::<Vec<_>>();
                json!({"ok":true,"summary":dictionary.batch_add(&items)?})
            }
            "remove_dict_entry" => {
                json!({"ok":true,"removed":dictionary.remove(required(params, "term")?)?})
            }
            "restore_dict_entries" => {
                let entries: Vec<crate::dictionary::RemovedEntry> = serde_json::from_value(
                    params
                        .get("entries")
                        .cloned()
                        .context("entries array is required")?,
                )
                .context("invalid restore entries")?;
                json!({"ok":true,"restored":dictionary.restore(&entries)?})
            }
            "reload_dict" => json!({"ok":true,"count":dictionary.reload()?}),
            _ => unreachable!("unsupported dictionary edit"),
        })
    }

    fn edit_learning(
        method: &str,
        params: &Value,
        store: &mut LearningStore,
        dictionary: &mut Dictionary,
        evidence: Option<Value>,
        change: &mut Option<Value>,
    ) -> Result<Value> {
        let (response, id, source) = match method {
            "submit_correction" => {
                let evidence = evidence.expect("validated correction evidence");
                let observation = learning::string(&evidence, "observation_id");
                let observation = if observation.is_empty() {
                    Uuid::new_v4().to_string()
                } else {
                    observation.to_owned()
                };
                let candidates = learning::split(&evidence, &observation);
                let queued = store.enqueue(&candidates, now())?.len();
                (
                    json!({"ok":true,"queued":queued,"observation_id":observation}),
                    None,
                    "observation",
                )
            }
            "approve_dictionary_learning"
            | "reject_dictionary_learning"
            | "undo_dictionary_learning" => {
                let id = required(params, "id")?;
                let ok = match method {
                    "approve_dictionary_learning" => store.approve_with_override(
                        id,
                        dictionary,
                        params.get("term").and_then(Value::as_str),
                        params.get("aliases").filter(|value| !value.is_null()),
                        now(),
                    ),
                    "reject_dictionary_learning" => store.reject(id, now()),
                    _ => store.undo(id, dictionary, now()),
                }?;
                let source = if method == "undo_dictionary_learning" {
                    "undo"
                } else {
                    "review"
                };
                (json!({"ok":ok}), Some(id), source)
            }
            "reject_all_dictionary_learning" => {
                let ids = params["ids"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect::<Vec<_>>();
                let rejected = store.reject_many(&ids, now())?;
                (json!({"ok":true,"rejected":rejected}), None, "review")
            }
            "clear_dictionary_learning_history" => (
                json!({"ok":true,"cleared":store.clear_history()?}),
                None,
                "clear",
            ),
            _ => unreachable!("unsupported learning edit"),
        };
        *change = Some(Self::learning_data(store, id, source));
        Ok(response)
    }

    fn defer_recording_delete(&mut self, params: &Value, reply: Reply) {
        let admitted = (|| {
            let id = required(params, "id")?;
            ensure!(crate::history::safe_basename(id), "invalid recording ID");
            ensure!(
                self.active
                    .as_ref()
                    .is_none_or(|active| active.recording_id != id)
                    && self
                        .retry
                        .as_ref()
                        .is_none_or(|(recording, _, _)| recording != id),
                "Recording is still processing"
            );
            let permit = self
                .storage_edits
                .clone()
                .try_acquire_owned()
                .context("storage edit queue is full")?;
            Ok((id.to_owned(), permit))
        })();
        let (id, permit) = match admitted {
            Ok(admitted) => admitted,
            Err(error) => {
                let _ = reply.send(Err(error));
                return;
            }
        };
        let tracked = self.blocking_jobs.token();
        let completions = self.storage_completions.clone();
        let deleted_id = id.clone();
        if let Err(error) = self.history.delete_deferred(&id, move |result| {
            let _tracked = tracked;
            let _ = completions.send(Box::new(move |state| {
                let _permit = permit;
                let _ = reply.send(result.map(|deleted| {
                    state.emit("recording_deleted", json!({"id":deleted_id}));
                    json!({"ok":deleted})
                }));
                Ok(())
            }));
        }) {
            self.emit("error", json!({"message":error.to_string()}));
        }
    }

    fn queue_device_enumeration(&mut self, reply: Option<Reply>) {
        let Ok(slot) = self.device_jobs.as_ref().unwrap().try_reserve() else {
            let error = anyhow::anyhow!("device enumeration queue is unavailable");
            if let Some(reply) = reply {
                let _ = reply.send(Err(error));
            } else {
                self.emit("error", json!({"message":error.to_string()}));
            }
            return;
        };
        self.device_requested += 1;
        let seq = self.device_requested;
        let native = self.options.native.clone();
        slot.send(Box::new(move || {
            Some(Internal::Devices(seq, enumerate_devices(native), reply))
        }));
    }

    fn config_edit(
        base: &Config,
        method: &str,
        params: &Value,
        new_scene_id: Option<Uuid>,
    ) -> Result<Config> {
        let mut next = base.clone();
        match method {
            "set_config" => next.apply_update(required(params, "key")?, &params["value"])?,
            "set_api_key" => next.apply_update(
                "api_key",
                params
                    .get("api_key")
                    .or_else(|| params.get("value"))
                    .context("API key value is required")?,
            )?,
            "set_config_batch" => match &params["updates"] {
                Value::Object(updates) => {
                    for (key, value) in updates {
                        next.apply_update(key, value)?;
                    }
                }
                Value::Array(updates) => {
                    for update in updates {
                        next.apply_update(required(update, "key")?, &update["value"])?;
                    }
                }
                _ => bail!("updates must be an object or an array of key/value edits"),
            },
            "sync_form_state" => {
                let mut form = params
                    .get("state")
                    .or_else(|| params.get("payload"))
                    .context("state is required")?
                    .clone();
                // A masked blank form field must preserve the stored key.
                // An explicit set_config(api_key, "") can still clear it.
                if form["api_key"] == "" {
                    form.as_object_mut()
                        .context("state must be an object")?
                        .remove("api_key");
                }
                next.apply_form(&form)?;
            }
            "save_dictation_scene" | "select_dictation_scene" | "delete_dictation_scene" => {
                let id: Option<Uuid> = serde_json::from_value(params["id"].clone())?;
                let mut scenes = next.scenes();
                match method {
                    "save_dictation_scene" => scenes.save(
                        id,
                        new_scene_id.expect("scene save needs a stable creation ID"),
                        required(params, "name")?,
                        required(params, "description")?,
                    )?,
                    "select_dictation_scene" => scenes.active_id = id,
                    _ => scenes.delete(id.context("Dictation scene ID is required")?),
                }
                next.apply_update("asr.scenes", &json!(scenes))?;
            }
            "set_asr_model" => {
                next.apply_update("asr.model", &params["model"])?;
                if !next
                    .get("asr.model")
                    .as_str()
                    .unwrap_or("")
                    .contains("omni")
                {
                    next.apply_update("asr.whisper_omni_route", &json!(false))?;
                }
            }
            "set_device" => next.apply_update("audio.input_device", &params["device"])?,
            "set_active_hotkeys" => {
                next.apply_update("hotkey.active_hotkeys", &params["hotkeys"])?
            }
            "set_mode" => {
                ensure!(
                    ["walkie_talkie", "realtime_long"].contains(&required(params, "mode")?),
                    "unknown mode"
                );
                next.apply_update("default_mode", &params["mode"])?;
            }
            _ => unreachable!("unsupported config edit"),
        }
        Ok(next)
    }

    fn enqueue_config_mutation(
        &mut self,
        mutation: ConfigMutation,
    ) -> Result<oneshot::Receiver<ConfigWriteResult>> {
        let next = mutation(&self.config.config)?;
        let yaml =
            serde_saphyr::to_string(&next.0).context("cannot serialize settings document")?;
        ensure!(
            yaml.len() as u64 <= crate::persistence::MAX_DOCUMENT_BYTES,
            "document exceeds size limit"
        );
        let (revision, receipt) = self.config_writer.enqueue(mutation.clone())?;
        self.pending_config.push_back((revision, mutation));
        self.config.config = next;
        Ok(receipt)
    }

    fn maybe_apply_auto_audio_preset(&mut self) -> bool {
        if self.user_customized_audio_dsp
            || self.config.config.get("audio.auto_preset_applied") == true
            || self.config.config.get("ui.onboarding_completed") == true
        {
            return false;
        }
        let Some(device) = select_input_device(
            &self.cached_devices,
            self.config.config.get("audio.input_device"),
        ) else {
            return false;
        };
        let profile = crate::audio_profile::classify_device(Some(device));
        let preset = crate::audio_profile::recommended_preset(profile);
        let mut updates = crate::audio_profile::audio_preset_updates(preset);
        updates.insert("audio.auto_preset_applied".into(), json!(true));
        let mutation: ConfigMutation = Arc::new(move |base| {
            let mut next = base.clone();
            for (key, value) in &updates {
                next.apply_update(key, value)?;
            }
            Ok(next)
        });
        if self.enqueue_config_mutation(mutation).is_ok() {
            self.config_changed();
            true
        } else {
            false
        }
    }

    fn save_config(&mut self, method: &str, params: &Value, reply: Reply) {
        let intent = ConfigEditIntent::from_edit(method, params);
        let user_customized_audio_dsp = self.user_customized_audio_dsp;
        let devices_snapshot = (intent.touches_input_device
            && (method == "sync_form_state" || !intent.touches_manual_audio_dsp)
            && !user_customized_audio_dsp)
            .then(|| self.cached_devices.clone());
        let edit_method = method.to_owned();
        let edit_params = params.clone();
        let new_scene_id = (method == "save_dictation_scene").then(Uuid::new_v4);
        let locks_audio_dsp = Arc::new(AtomicBool::new(false));
        let locks_audio_dsp_in_mutation = Arc::clone(&locks_audio_dsp);
        let mutation: ConfigMutation = Arc::new(move |base| {
            let mut next = Self::config_edit(base, &edit_method, &edit_params, new_scene_id)?;
            let manual_dsp_edited = if edit_method == "sync_form_state" {
                MANUAL_AUDIO_DSP_KEYS
                    .iter()
                    .any(|key| next.get(key) != base.get(key))
            } else {
                intent.touches_manual_audio_dsp
            };
            let input_device_edited = if edit_method == "sync_form_state" {
                next.get("audio.input_device") != base.get("audio.input_device")
            } else {
                intent.touches_input_device
            };
            let completes_onboarding =
                intent.touches_onboarding_completed && next.get("ui.onboarding_completed") == true;
            if let Some(devices) = devices_snapshot.as_ref()
                && input_device_edited
                && !manual_dsp_edited
                && !completes_onboarding
                && next.get("ui.onboarding_completed") != true
                && let Some(device) = select_input_device(devices, next.get("audio.input_device"))
            {
                let profile = crate::audio_profile::classify_device(Some(device));
                let preset = crate::audio_profile::recommended_preset(profile);
                for (key, value) in crate::audio_profile::audio_preset_updates(preset) {
                    next.apply_update(&key, &value)?;
                }
                if !intent.explicit_auto_preset_applied || edit_method == "sync_form_state" {
                    next.apply_update("audio.auto_preset_applied", &json!(true))?;
                }
            }
            if manual_dsp_edited || completes_onboarding {
                next.apply_update("audio.auto_preset_applied", &json!(true))?;
                locks_audio_dsp_in_mutation.store(true, Ordering::Relaxed);
            } else if edit_method == "sync_form_state"
                && base.get("audio.auto_preset_applied") == true
            {
                next.apply_update("audio.auto_preset_applied", &json!(true))?;
            }
            Ok(next)
        });
        let receipt = match self.enqueue_config_mutation(mutation) {
            Ok(receipt) => receipt,
            Err(error) => {
                let _ = reply.send(Err(error));
                return;
            }
        };
        if locks_audio_dsp.load(Ordering::Relaxed) {
            self.user_customized_audio_dsp = true;
        } else if intent.explicit_auto_preset_applied
            && method != "sync_form_state"
            && self.config.config.get("audio.auto_preset_applied") != true
        {
            self.user_customized_audio_dsp = false;
        }
        let outcome = match method {
            "set_config" if params["key"].as_str().unwrap().starts_with("audio.") => self
                .preview_setting(params["key"].as_str().unwrap(), &params["value"])
                .map(|()| json!({"ok":true})),
            "set_device" if self.active.as_ref().is_some_and(|a| a.microphone_test) => {
                self.cancel().inspect(|_| {
                    self.emit(
                        "mic_test_error",
                        json!({"generation":self.generation,"message":"Input device changed; start the microphone test again"}),
                    );
                })
            }
            "set_mode" => Ok(json!({"ok":true,"mode":params["mode"]})),
            _ => Ok(json!({"ok":true})),
        };
        self.config_changed();
        self.tasks.spawn(async move {
            let saved = receipt
                .await
                .context("configuration writer stopped")
                .and_then(|saved| saved.map_err(|error| anyhow::anyhow!("{error}")));
            let _ = reply.send(saved.and_then(|status| {
                outcome.map(|mut response| {
                    if matches!(status, crate::persistence::Durability::DirectorySyncFailed) {
                        response["durability"] = json!("directory_sync_failed");
                    }
                    response
                })
            }));
        });
    }

    fn reconcile_config_write(&mut self, completed: &ConfigWriteProgress) {
        while self
            .pending_config
            .front()
            .is_some_and(|(revision, _)| *revision <= completed.revision)
        {
            self.pending_config.pop_front();
        }
        let mut live = completed.last_persisted_config.as_ref().clone();
        for (_, edit) in &self.pending_config {
            if let Ok(next) = edit(&live) {
                live = next;
            }
        }
        if self.config.config.0 != live.0 || completed.result.is_err() {
            self.config.config = live;
            let prev = std::mem::replace(&mut self.icloud_applying_config_sync, true);
            self.config_changed();
            self.icloud_applying_config_sync = prev;
        }
        if matches!(
            completed.result,
            Ok(crate::persistence::Durability::DirectorySyncFailed)
        ) {
            self.emit(
                "warning",
                json!({
                    "message":"Configuration published, but parent-directory sync failed twice",
                    "durability":"directory_sync_failed"
                }),
            );
        }
    }

    async fn dispatch(&mut self, method: &str, params: Value) -> Result<Value> {
        match method {
            "status" => Ok(
                json!({"state":self.state,"generation":self.generation,"latched":self.latched,"current_mode":self.mode,"history_compacting":self.compacting,
                "core":if self.active.as_ref().is_some_and(|a|a.microphone_test){self.preview.status()}else{self.host.status()}}),
            ),
            "get_config" => Ok(self.public_config()),
            "reveal_api_key" => {
                // Only an explicit local UI action reveals the field. Public
                // snapshots, environment checks and diagnostics stay masked.
                let data = json!({"value":self.config.config.get("api_key")});
                self.emit("api_key_revealed", data);
                Ok(json!({"ok":true}))
            }
            "preview_config" => {
                self.preview_setting(required(&params, "key")?, &params["value"])?;
                Ok(json!({"ok":true}))
            }
            "refresh_environment" => {
                self.prepare_audio(false);
                self.emit("environment_changed", self.environment());
                Ok(self.environment())
            }
            "audio_lifecycle" => {
                let suspended = params["suspended"] == true;
                self.standby_lifecycle = if suspended {
                    StandbyLifecycle::Suspended
                } else {
                    StandbyLifecycle::Active
                };
                if let Some(controller) = &self.always_on {
                    if suspended {
                        let _ = controller.suspend().await;
                    } else {
                        let cfg = self.always_on_runtime_config();
                        let _ = controller.wake(cfg).await;
                    }
                    self.emit_always_on_changed();
                } else if !suspended && self.always_on_enabled() {
                    self.reconcile_always_on().await;
                }
                self.prepare_audio(false);
                self.emit("audio_input_status", self.input_status());
                Ok(json!({"ok":true,"suspended":suspended}))
            }
            "platform_status" => {
                let changed = ["accessibility", "screen_recording", "hotkey_listener"]
                    .iter()
                    .any(|&key| self.platform_status[key] != params[key]);
                self.platform_status = params;
                if changed {
                    self.emit("environment_changed", self.environment());
                }
                Ok(json!({"ok":true}))
            }
            "start" => self.start(&params, false).await,
            "finish" | "stop" => self.finish(),
            "cancel" => self.cancel(),
            "toggle_recording" => {
                if self.state == "idle" {
                    let result = self.start(&params, false).await?;
                    self.latched = true;
                    Ok(result)
                } else {
                    self.finish()
                }
            }
            "hotkey_pressed" => {
                if self.state == "idle" {
                    self.latched = false;
                    self.pressed_at = Some(Instant::now());
                    self.pressed_edge_ms = params["edge_ms"].as_u64();
                    let result = self.start(&params, false).await;
                    if result.is_ok() {
                        self.active.as_mut().unwrap().active_gesture_id = gesture_id(&params);
                    } else {
                        self.pressed_at = None;
                        self.pressed_edge_ms = None;
                    }
                    result
                } else if ["starting", "recording"].contains(&self.state.as_str()) && self.latched {
                    self.finish()
                } else {
                    Ok(json!({"ok":true,"ignored":true}))
                }
            }
            "hotkey_released" | "hotkey_reconcile_released" => {
                if let Some(id) = gesture_id(&params)
                    && self
                        .active
                        .as_ref()
                        .and_then(|active| active.active_gesture_id)
                        != Some(id)
                {
                    return Ok(json!({"ok":true,"ignored":true}));
                }
                let press_edge = self.pressed_edge_ms.take();
                if let Some(pressed) = self.pressed_at.take()
                    && ["starting", "recording"].contains(&self.state.as_str())
                {
                    if method == "hotkey_reconcile_released" {
                        return if self
                            .active_host()
                            .status()
                            .startup_timing_ms
                            .first_pcm_ms
                            .is_none()
                        {
                            self.cancel()
                        } else {
                            self.finish()
                        };
                    }
                    let held = match (press_edge, params["edge_ms"].as_u64()) {
                        (Some(press), Some(release)) => {
                            Duration::from_millis(release.saturating_sub(press))
                        }
                        _ => pressed.elapsed(),
                    };
                    if self.mode == "walkie_talkie" || held >= Duration::from_millis(350) {
                        return self.finish();
                    }
                    self.latched = true;
                    self.emit(
                        "gesture_changed",
                        json!({"latched":true,"generation":self.generation}),
                    );
                }
                Ok(json!({"ok":true}))
            }
            "append" => {
                ensure!(
                    self.options.allow_test_sources,
                    "test PCM streaming is disabled"
                );
                let active = self.active.as_ref().context("no active session")?;
                ensure!(
                    params["generation"].as_u64() == Some(active.generation),
                    "stale session generation"
                );
                let generation = active.core_generation;
                let encoded = required(&params, "pcm_base64")?;
                ensure!(
                    encoded.len() <= 1712,
                    "encoded PCM block exceeds size limit"
                );
                self.active_host()
                    .append(generation, STANDARD.decode(encoded)?.into())?;
                Ok(json!({"accepted":true}))
            }
            "append_screen_frame" => {
                let active = self.active.as_ref().context("no active session")?;
                ensure!(
                    params["generation"].as_u64() == Some(active.generation),
                    "stale session generation"
                );
                if matches!(active.context_origin, ContextOrigin::Excluded) {
                    return Ok(json!({"accepted":false}));
                }
                if let Some(bundle_id) = params["bundle_id"].as_str()
                    && context::bundle_id_is_excluded(
                        bundle_id,
                        &self.effective_excluded_bundle_ids_vec(),
                    )
                {
                    return Ok(json!({"accepted":false}));
                }
                ensure!(active.screen_context, "screen context is not active");
                let jpeg = appended_screen_image(&params)?;
                if active.provider.supports_stage2_screen_context() {
                    active.provider.set_screen_image(Some(jpeg.clone()));
                }
                if active.provider.supports_screen_context() {
                    let generation = active.core_generation;
                    self.active_host().append_image(generation, jpeg)?;
                }
                Ok(json!({"accepted":true}))
            }
            "update_session_context" => {
                let excluded = self.effective_excluded_bundle_ids_vec();
                let cursor_enabled = self.config.config.get("cursor_context_enabled") == true;
                let sm_enabled = self.semantic_memory_config_enabled();
                let context_config_patch = self.smart_context_config_patch();
                let Some(active) = &mut self.active else {
                    return Ok(json!({"accepted":false}));
                };
                if active.microphone_test
                    || params["generation"].as_u64() != Some(active.generation)
                {
                    return Ok(json!({"accepted":false}));
                }
                let generation = active.generation;
                let snapshot = &params["snapshot"];
                let core_generation = active.core_generation;
                if context::snapshot_is_excluded(snapshot, &excluded) {
                    active.context_origin = ContextOrigin::Excluded;
                    active.screen_context = false;
                    let provider = Arc::make_mut(&mut active.provider);
                    provider.revoke_smart_context();
                    let prepared = provider.resolve_prepared_context();
                    let provider_arc = active.provider.clone();
                    let _ = self.active_host().update_context(
                        core_generation,
                        json!({
                            "resolved": true,
                            "excluded": true,
                            "cursor": null,
                            "recent_turns": [],
                            "semantic_memory_block": ""
                        }),
                    );
                    self.publish_smart_context_diagnostics(
                        &prepared,
                        &provider_arc,
                        generation,
                        InjectionStatus::Skipped,
                        false,
                    );
                    return Ok(json!({"accepted": false}));
                }
                if matches!(active.context_origin, ContextOrigin::Excluded) {
                    return Ok(json!({"accepted": false}));
                }
                if let Some((bundle_id, app_name)) = extract_snapshot_app(snapshot) {
                    let parsed_cursor = if cursor_enabled {
                        context::parse_cursor_context(snapshot, &excluded)
                    } else {
                        None
                    };
                    let query = parsed_cursor
                        .as_ref()
                        .map(context::CursorContext::semantic_query)
                        .filter(|q| !q.is_empty());
                    let (memory_block, memory_hotwords, recent_turns) = if sm_enabled {
                        let now_secs = unix_now();
                        (
                            self.semantic_memory.render_prompt_block_ranked(
                                Some(&bundle_id),
                                query.as_deref(),
                                Some(&self.embeddings),
                                now_secs,
                            ),
                            self.semantic_memory.hotword_candidates(
                                Some(&bundle_id),
                                query.as_deref(),
                                Some(&self.embeddings),
                                now_secs,
                                25,
                            ),
                            self.semantic_memory.recent_turns_for(&bundle_id),
                        )
                    } else {
                        (String::new(), Vec::new(), Vec::new())
                    };
                    let prompt_dict = crate::dictionary::format_prompt_for_context(
                        &self.dictionary.entries,
                        query.as_deref(),
                        Some(&self.embeddings),
                        crate::dictionary::DICTIONARY_PROMPT_TOP_K,
                    );
                    let vocab_order = if self.dictionary.entries.len() > 35 {
                        query.as_deref().and_then(|q| {
                            crate::dictionary::rank_entry_indices_by_embedding(
                                &self.dictionary.entries,
                                q,
                                &self.embeddings,
                            )
                        })
                    } else {
                        None
                    };
                    active.context_origin = ContextOrigin::Allowed {
                        bundle_id,
                        app_name,
                    };
                    let provider = Arc::make_mut(&mut active.provider);
                    let _ = Arc::make_mut(&mut provider.config).apply_form(&context_config_patch);
                    provider.set_recent_turns(recent_turns.clone());
                    provider.set_semantic_memory_block(Arc::from(memory_block.as_str()));
                    provider.set_semantic_memory_hotwords(memory_hotwords.clone());
                    provider.set_prompt_dictionary_override(
                        prompt_dict.as_deref().map(Arc::<str>::from),
                    );
                    provider.set_vocabulary_entries_order(vocab_order.clone());
                    let prepared = SmartContextEngine::prepare(
                        &provider.config,
                        ContextInput {
                            snapshot: (!snapshot.is_null()).then_some(snapshot),
                            scene: &provider.scene,
                            manual_context: &provider.context,
                            semantic_memory: &provider.semantic_memory_block,
                            recent_turns: &provider.recent_turns,
                            entries: &provider.entries,
                        },
                    );
                    let sanitized_snap = prepared
                        .snapshot
                        .as_ref()
                        .map(smart_context::sanitized_snapshot_json)
                        .unwrap_or(Value::Null);
                    let cursor = prepared.snapshot.as_ref().map(|s| s.cursor.clone());
                    let accepted = prepared.access == ContextAccess::Allowed
                        && (cursor.is_some()
                            || !memory_block.is_empty()
                            || !recent_turns.is_empty());
                    let prepared_arc = Arc::new(prepared);
                    provider.set_prepared_context(Arc::clone(&prepared_arc));
                    let provider_arc = active.provider.clone();
                    let _ = self.active_host().update_context(
                        core_generation,
                        json!({
                            "resolved": true,
                            "context_config": context_config_patch,
                            "snapshot": sanitized_snap,
                            "cursor": cursor,
                            "recent_turns": recent_turns,
                            "semantic_memory_block": memory_block,
                            "semantic_memory_hotwords": memory_hotwords,
                            "prompt_dictionary": prompt_dict,
                            "vocabulary_entries_order": vocab_order
                        }),
                    );
                    let injection =
                        Self::compute_injection_status(&provider_arc, &prepared_arc, false);
                    self.publish_smart_context_diagnostics(
                        &prepared_arc,
                        &provider_arc,
                        generation,
                        injection,
                        false,
                    );
                    if let Some(q) = query {
                        self.schedule_embedding_sync(vec![q]);
                    }
                    return Ok(json!({"accepted": accepted}));
                }
                let fallback_memory = if sm_enabled {
                    self.semantic_memory.render_prompt_block(None, unix_now())
                } else {
                    String::new()
                };
                let provider = Arc::make_mut(&mut active.provider);
                let _ = Arc::make_mut(&mut provider.config).apply_form(&context_config_patch);
                provider.set_recent_turns(Vec::new());
                provider.set_semantic_memory_block(Arc::from(fallback_memory.as_str()));
                let prepared = SmartContextEngine::prepare(
                    &provider.config,
                    ContextInput {
                        snapshot: None,
                        scene: &provider.scene,
                        manual_context: &provider.context,
                        semantic_memory: &provider.semantic_memory_block,
                        recent_turns: &provider.recent_turns,
                        entries: &provider.entries,
                    },
                );
                let prepared_arc = Arc::new(prepared);
                provider.set_prepared_context(Arc::clone(&prepared_arc));
                let provider_arc = active.provider.clone();
                let _ = self.active_host().update_context(
                    core_generation,
                    json!({
                        "resolved": true,
                        "context_config": context_config_patch,
                        "snapshot": null,
                        "cursor": null,
                        "recent_turns": [],
                        "semantic_memory_block": fallback_memory
                    }),
                );
                let injection = Self::compute_injection_status(&provider_arc, &prepared_arc, false);
                self.publish_smart_context_diagnostics(
                    &prepared_arc,
                    &provider_arc,
                    generation,
                    injection,
                    false,
                );
                Ok(json!({"accepted": false}))
            }
            "claim_paste" => {
                let token = required(&params, "token")?;
                // Core's live state can lead the status message in the actor queue.
                if let Some(active) = self.active.as_ref().filter(|a| !a.microphone_test)
                    && self.host.subscribe().is_some_and(|state| {
                        let status = state.borrow();
                        status.generation == active.core_generation
                            && status.archive_error.is_some()
                    })
                {
                    self.revoke_archive_pastes(active.generation);
                }
                let data = self
                    .pending_pastes
                    .remove(token)
                    .filter(|paste| paste["generation"].as_u64() != self.archive_failed_generation)
                    .unwrap_or(json!({"cancelled":true}));
                self.claimed_paste = (data["cancelled"] != true).then_some(data.clone());
                if self.claimed_paste.is_some() {
                    diagnostics::record(Stage::PasteClaim, Duration::ZERO);
                }
                Ok(data)
            }
            "prepare_paste_observation" => {
                let Some(paste) = self.claimed_paste.take().filter(|p| {
                    p["token"] == params["token"]
                        && p["generation"].as_u64() == Some(self.generation)
                }) else {
                    return Ok(json!({"cancelled":true,"observation_id":null}));
                };
                if paste["observe_correction"] != true {
                    return Ok(json!({"cancelled":false,"observation_id":null}));
                }
                let post_paste = params["post_paste"] == true && params["snapshot"].is_null();
                if self.observation.is_some() {
                    if post_paste {
                        self.flush_and_end_observation();
                    } else {
                        let result = self.queue_observation(
                            ObservationRead::Snapshot {
                                focused: params["snapshot"].clone(),
                                retained: Value::Null,
                                finishing: true,
                                focused_matches_target: false,
                            },
                            ObservationCompletion::PreviousPaste,
                        );
                        self.end_observation(None);
                        if let Err(error) = result {
                            self.emit("error", json!({"message":error.to_string()}));
                        }
                    }
                }
                let prepared = if post_paste {
                    if !self.observation_allowed(&json!({})) {
                        None
                    } else {
                        let id = Uuid::new_v4().to_string();
                        Observation::prepare_post_paste(
                            id.clone(),
                            &paste,
                            self.started_at.elapsed().as_secs_f64(),
                        )
                        .map(|observation| (id, observation))
                    }
                } else if params["snapshot"].is_null()
                    || !self.observation_allowed(&params["snapshot"])
                {
                    None
                } else {
                    let id = Uuid::new_v4().to_string();
                    Observation::prepare(
                        id.clone(),
                        params["snapshot"].clone(),
                        &paste,
                        self.started_at.elapsed().as_secs_f64(),
                    )
                    .map(|observation| (id, observation))
                };
                self.observation = prepared.map(|(id, observation)| {
                    #[cfg(feature = "perf-test")]
                    let observation = observation
                        .with_projection_hook(self.options.observation_projection_hook.clone());
                    ObservationTarget {
                        id,
                        target_id: observation.target_id().into(),
                        bundle_id: observation.app_bundle_id().into(),
                        deadline: observation.deadline_at(),
                        has_baseline: observation.has_baseline(),
                        projection: Arc::new(Mutex::new(ObservationProjection::Active(Box::new(
                            observation,
                        )))),
                    }
                });
                if let Some(observation) = &self.observation {
                    let id = observation.id.clone();
                    self.observation_poll_inflight = false;
                    self.schedule_observation(id.clone());
                    Ok(json!({"observation_id":id}))
                } else {
                    Ok(json!({"observation_id":null}))
                }
            }
            "cancel_observation" => {
                match params.get("observation_id").and_then(Value::as_str) {
                    Some(expected_id) => {
                        if self
                            .observation
                            .as_ref()
                            .is_some_and(|obs| obs.id == expected_id)
                        {
                            self.end_observation(Some(expected_id.to_owned()));
                        }
                    }
                    None => {
                        self.end_observation(None);
                    }
                }
                Ok(json!({"ok":true}))
            }
            "get_dictionary" => Ok(json!(self.dictionary.entries.as_ref())),
            "get_semantic_memory" => Ok(self.semantic_memory_public_view()),
            "get_smart_context_diagnostics" => Ok(self.smart_context_public_view()),
            "clear_smart_context_diagnostics" => {
                let view = self.clear_smart_context_diagnostics();
                Ok(json!({"ok":true,"smart_context":view}))
            }
            "add_semantic_memory_note" => {
                let text = params["text"].as_str().unwrap_or("");
                let previous = self.semantic_memory.clone();
                let item = self.semantic_memory.add_manual_note(text, unix_now())?;
                if let Err(error) = self.save_semantic_memory_sync() {
                    self.semantic_memory = previous;
                    return Err(error);
                }
                self.note_semantic_memory_local_change();
                let view = self.emit_semantic_memory_changed();
                Ok(json!({"ok":true,"item":item,"semantic_memory":view}))
            }
            "delete_semantic_memory_item" => {
                let layer = required(&params, "layer")?;
                let id = required(&params, "id")?;
                let app_bundle_id = params.get("app_bundle_id").and_then(Value::as_str);
                let previous = self.semantic_memory.clone();
                let deleted = self.semantic_memory.delete_item(layer, id, app_bundle_id);
                if deleted {
                    if let Err(error) = self.save_semantic_memory_sync() {
                        self.semantic_memory = previous;
                        return Err(error);
                    }
                    self.note_semantic_memory_local_change();
                    let view = self.emit_semantic_memory_changed();
                    return Ok(json!({"ok":true,"deleted":true,"semantic_memory":view}));
                }
                let view = self.semantic_memory_public_view();
                Ok(json!({"ok":true,"deleted":false,"semantic_memory":view}))
            }
            "clear_semantic_memory" => {
                let scope = params
                    .get("scope")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .context("clear_semantic_memory requires an explicit scope")?;
                let app_bundle_id = params.get("app_bundle_id").and_then(Value::as_str);
                let previous = self.semantic_memory.clone();
                self.semantic_memory.clear(scope, app_bundle_id)?;
                if let Err(error) = self.save_semantic_memory_sync() {
                    self.semantic_memory = previous;
                    return Err(error);
                }
                if matches!(scope, "all" | "apps") {
                    self.semantic_memory_deferred = false;
                    self.semantic_memory_deferred_force = false;
                    self.abort_semantic_memory_timer();
                    if let Some(cancel) = &self.semantic_memory_cancel {
                        cancel.cancel();
                    }
                } else if scope == "app"
                    && let Some(cancel) = &self.semantic_memory_cancel
                {
                    cancel.cancel();
                }
                self.invalidate_embeddings();
                self.note_semantic_memory_local_change();
                let view = self.emit_semantic_memory_changed();
                Ok(json!({"ok":true,"scope":scope,"semantic_memory":view}))
            }
            "refresh_semantic_memory" => {
                let started = self.start_semantic_memory_digest(true);
                let mut view = if started {
                    self.semantic_memory_public_view()
                } else {
                    self.emit_semantic_memory_changed()
                };
                if let Some(obj) = view.as_object_mut() {
                    obj.insert("started".into(), json!(started));
                }
                Ok(view)
            }
            "list_recordings" | "get_recordings" => {
                self.emit("recordings_changed",json!({"recordings":self.history.list(),"storage":self.history.storage_summary()}));
                Ok(json!(self.history.list()))
            }
            "storage_summary" => Ok(self.history.storage_summary()),
            "play_recording" => {
                let id = required(&params, "id")?;
                let path = self.history.path(id).context("Recording file not found")?;
                self.emit("play_recording", json!({"id":id,"path":path}));
                Ok(json!({"id":id,"path":path}))
            }
            "stop_recording" => {
                self.emit("stop_recording", params);
                Ok(json!({"ok":true}))
            }
            "copy_transcript" => {
                let id = required(&params, "id")?;
                let record = self.history.get(id).context("Recording not found")?;
                let data = json!({"id":id,"text":delivered_transcript(&record)});
                self.emit("copy_transcript", data.clone());
                Ok(data)
            }
            "retry_transcription" => self.start_retry(required(&params, "id")?),
            "cancel_retry" => {
                if let Some((_, cancel, _)) = &self.retry {
                    cancel.cancel();
                }
                Ok(json!({"ok":true}))
            }
            "compact_recording_history" => {
                if self.compacting {
                    return Ok(json!({"ok":false,"status":"busy"}));
                }
                self.compacting = true;
                self.emit("recording_compaction_started", json!({}));
                let history = self.history.clone();
                let cancel = self.shutdown.child_token();
                let internal = self.internal.clone();
                self.tasks.spawn(async move {
                    let result = history.compact(3, 30, &cancel).await;
                    let _ = internal.send(Internal::Compact(result)).await;
                });
                Ok(json!({"ok":true}))
            }
            "start_mic_test" => self.start(&params, true).await,
            "stop_mic_test" => {
                if self.active.as_ref().is_some_and(|a| a.microphone_test) {
                    self.finish()
                } else {
                    Ok(json!({"ok":true}))
                }
            }
            "play_mic_test" => {
                let path = self
                    .preview_path
                    .as_ref()
                    .context("No microphone test recording is available")?;
                let bytes = tokio::fs::read(path).await?;
                ensure!(
                    bytes.len() <= 32000 * 6 + 44,
                    "microphone test exceeds playback limit"
                );
                let data =
                    json!({"generation":self.generation,"wav_base64":STANDARD.encode(bytes)});
                self.emit("mic_test_playback", data.clone());
                Ok(data)
            }
            "check_dashscope_models" => {
                self.start_model_check();
                Ok(json!({"ok":true}))
            }
            "open_config_file" | "open_dict_file" => {
                let path = if method == "open_config_file" {
                    &self.config.path
                } else {
                    &self.dictionary_path
                };
                let data = json!({"path":path});
                self.emit("open_file", data.clone());
                Ok(data)
            }
            "sync_icloud_now" => {
                let reason = params
                    .get("reason")
                    .and_then(Value::as_str)
                    .unwrap_or("manual");
                let started = self.trigger_icloud_sync_rpc(reason);
                Ok(json!({"started": started, "status": self.icloud_sync_public_view()}))
            }
            "always_on_status" => Ok(self.always_on_public_view()),
            "always_on_start" => self.always_on_resume_rpc().await,
            "always_on_stop" => self.always_on_stop_rpc().await,
            "always_on_pause" => self.always_on_pause_rpc().await,
            "always_on_resume" => self.always_on_resume_rpc().await,
            "always_on_list_segments" => {
                let start = params.get("start_unix_ms").and_then(Value::as_u64);
                let end = params.get("end_unix_ms").and_then(Value::as_u64);
                let limit = params
                    .get("limit")
                    .and_then(Value::as_u64)
                    .unwrap_or(100) as usize;
                let (segments, storage) = if let Some(controller) = &self.always_on {
                    (
                        controller.list_segments(start, end, limit)?,
                        controller.storage_summary()?,
                    )
                } else {
                    (Vec::new(), always_on::StorageSummary::default())
                };
                Ok(json!({"segments": segments, "storage": storage}))
            }
            "always_on_list_spans" => {
                let start = params.get("start_unix_ms").and_then(Value::as_u64);
                let end = params.get("end_unix_ms").and_then(Value::as_u64);
                let limit = params
                    .get("limit")
                    .and_then(Value::as_u64)
                    .unwrap_or(100) as usize;
                let spans = if let Some(controller) = &self.always_on {
                    controller.list_spans(start, end, limit)?
                } else {
                    Vec::new()
                };
                Ok(json!({"spans": spans}))
            }
            "always_on_list_events" => {
                let limit = params
                    .get("limit")
                    .and_then(Value::as_u64)
                    .unwrap_or(100) as usize;
                let events = if let Some(controller) = &self.always_on {
                    controller.list_events(limit)?
                } else {
                    Vec::new()
                };
                Ok(json!({"events": events}))
            }
            "always_on_clear_storage" => {
                if let Some(controller) = &self.always_on {
                    let status = controller.clear_storage().await?;
                    self.emit_always_on_changed();
                    Ok(always_on::public_status_json(&status))
                } else {
                    Ok(self.always_on_public_view())
                }
            }
            "always_on_transcribe_range" => self.always_on_transcribe_range_rpc(&params).await,
            "open_files_and_folders_settings" => {
                self.emit(
                    "open_url",
                    json!({"url":"x-apple.systempreferences:com.apple.preference.security?Privacy_FilesAndFolders"}),
                );
                Ok(json!({"ok":true}))
            }
            "open_accessibility_settings" => {
                self.emit("open_url",json!({"url":"x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility"}));
                Ok(json!({"ok":true}))
            }
            "open_external" => {
                let url = url::Url::parse(required(&params, "url")?)?;
                ensure!(
                    url.scheme() == "https"
                        && url.host_str() == Some("dashscope.console.aliyun.com")
                        && url.port().is_none()
                        && url.username().is_empty()
                        && url.password().is_none(),
                    "external URL is not allowed"
                );
                self.emit("open_url", json!({"url":url.as_str()}));
                Ok(json!({"ok":true}))
            }
            _ => bail!("unknown method: {method}"),
        }
    }
    fn preview_setting(&mut self, key: &str, value: &Value) -> Result<()> {
        let nullable_key = matches!(
            key,
            "ui.capsule_custom_x" | "ui.capsule_custom_y" | "update_channel" | "hotkey.custom_key"
        );
        ensure!(
            key.starts_with("audio.")
                || nullable_key
                || self.config.config.get(key) != &Value::Null,
            "unknown setting"
        );
        if !key.starts_with("audio.") {
            return Ok(());
        }
        let Some(active) = &mut self.active else {
            return Ok(());
        };
        if !active.microphone_test {
            return Ok(());
        }
        Arc::make_mut(&mut Arc::make_mut(&mut active.provider).config).apply_update(key, value)?;
        if [
            "audio.capture_backend",
            "audio.input_device",
            "audio.capture_channels",
            "audio.blocksize",
            "audio.gain_mode",
        ]
        .contains(&key)
        {
            self.cancel()?;
            self.emit("mic_test_error",json!({"generation":self.generation,"message":"Audio capture settings changed; start the microphone test again"}));
        } else if let Some(native) = &self.options.native {
            native.preview_dsp(dsp(&active.provider.config))?;
        }
        Ok(())
    }
    fn start_retry(&mut self, id: &str) -> Result<Value> {
        if self.retry.is_some() {
            return Ok(json!({"ok":false,"status":"busy"}));
        }
        let record = self.history.get(id).context("Recording not found")?;
        ensure!(
            self.active
                .as_ref()
                .is_none_or(|active| active.recording_id != id),
            "Recording is still processing"
        );
        let mut provider = self.provider("");
        Arc::make_mut(&mut provider.config).apply_update("asr.language", &record["language"])?;
        // Retry is the original offline transcription operation, independent of
        // the current microphone model and of live dictation polishing.
        Arc::make_mut(&mut provider.config).apply_update("enable_polish", &json!(false))?;
        let recovery: Option<RecordingRecovery> = record
            .get("segment_recovery")
            .cloned()
            .map(serde_json::from_value::<RecordingRecovery>)
            .transpose()?;
        if let Some(plan) = &recovery {
            plan.validate()?;
        }
        let partial = record["audio_discontinuity"] == true || record["status"] == "partial";
        let deadline = tokio::time::Instant::now() + FINISH_OPERATION_BUDGET;
        self.history
            .queue_update((None, id), "pending", None, None, None)?;
        self.history.pin(id);
        let cancel = self.shutdown.child_token();
        self.retry = Some((id.into(), cancel.clone(), partial));
        let history = self.history.clone();
        let internal = self.internal.clone();
        let id = id.to_owned();
        self.emit("retry_started", json!({"id":id}));
        self.tasks.spawn(async move {
            let result = async {
                let path = history.path(&id).context("recording file not found")?;
                if let Some(recovery) = recovery {
                    workflow::retry_segments(&provider, &path, recovery, &cancel, deadline).await
                } else {
                    provider
                        .transcribe_file_until(
                            &path,
                            "qwen3.5-omni-plus",
                            &cancel,
                            None,
                            None,
                            deadline,
                        )
                        .await
                }
            }
            .await;
            let _ = internal.send(Internal::Retry(id, result)).await;
        });
        Ok(json!({"ok":true,"status":"accepted"}))
    }
    fn finish_retry(&mut self, id: String, result: Result<Completion>) -> Result<()> {
        let Some((_, cancel, partial)) = self.retry.take_if(|(current, _, _)| *current == id)
        else {
            return Ok(());
        };
        let record = self.history.get(&id);
        let saved = if let Some(record) = record {
            let completion = if cancel.is_cancelled() {
                Err(anyhow::anyhow!("Retry cancelled"))
            } else {
                result
            };
            self.save_retry_result(&id, &record, partial, completion)
        } else {
            Ok(())
        };
        self.history.unpin(&id);
        saved?;
        self.emit(
            "recordings_changed",
            json!({
                "recordings":self.history.list(),"storage":self.history.storage_summary()
            }),
        );
        Ok(())
    }

    fn save_retry_result(
        &self,
        id: &str,
        record: &Value,
        partial: bool,
        result: Result<Completion>,
    ) -> Result<()> {
        let result = result.and_then(|completed| {
            ensure!(!completed.text.trim().is_empty(), "Empty transcription");
            Ok(completed)
        });
        match result {
            Ok(completed) => {
                let bills = workflow::completion_billing(
                    &completed,
                    record["duration_seconds"].as_f64().unwrap_or_default(),
                );
                let text = if record.get("segment_recovery").is_some() {
                    completed.text.as_str()
                } else {
                    completed.text.trim()
                };
                let bill = billing::merge(&bills);
                let is_partial = partial
                    || record["audio_discontinuity"] == true
                    || record["status"] == "partial";
                let journal = CommitJournal {
                    recording_id: id.into(),
                    generation: self.generation,
                    commit_id: Some(Uuid::new_v4()),
                    status: if is_partial { "partial" } else { "success" }.into(),
                    raw_text: text.into(),
                    final_text: text.into(),
                    billing: bill.clone(),
                    mode: record["mode"].as_str().unwrap_or_default().into(),
                    language: record["language"].as_str().unwrap_or("auto").into(),
                };
                self.history
                    .queue_result(None, &journal, false, Box::new(|_| {}))?;
                self.emit(
                    "retry_completed",
                    json!({"id":id,"transcript":text,"billing":bill}),
                );
            }
            Err(error) => {
                let message = error.to_string();
                self.history
                    .queue_update((None, id), "failed", None, Some(&message), None)?;
                self.emit("retry_failed", json!({"id":id,"error":message}));
            }
        }
        Ok(())
    }

    fn start_model_check(&mut self) {
        if self.checking_models {
            return;
        }
        self.checking_models = true;
        self.emit("model_check_started", json!({}));
        let provider = self.provider("");
        let cancel = self.shutdown.child_token();
        let internal = self.internal.clone();
        self.tasks.spawn(async move {
            let model = provider.model().to_string();
            let display_name = CONTRACT["asr_models"]
                .as_array()
                .into_iter()
                .flatten()
                .find(|entry| entry["id"].as_str() == Some(model.as_str()))
                .and_then(|entry| entry["display_name"].as_str())
                .unwrap_or(model.as_str())
                .to_string();
            let start = Instant::now();
            let result = tokio::time::timeout(
                Duration::from_secs(12),
                provider.probe_realtime_model(&model, &cancel),
            )
            .await;
            let error = match result {
                Ok(Ok(_)) => String::new(),
                Ok(Err(e)) => e.to_string(),
                Err(_) => "Model check timed out".into(),
            };
            let results = vec![json!({
                "family": "asr",
                "model": model,
                "display_name": display_name,
                "status": if error.is_empty() { "ok" } else { "error" },
                "latency_ms": start.elapsed().as_millis(),
                "error": error
            })];
            let _ = internal.send(Internal::Models(json!(results))).await;
        });
    }
    fn schedule_learning(&mut self, delay: Duration) {
        let deadline = Instant::now() + delay;
        if self
            .learning_deadline
            .is_some_and(|scheduled| scheduled <= deadline)
        {
            return;
        }
        self.learning_deadline = Some(deadline);
        if let Some(timer) = self.learning_timer.take() {
            timer.abort();
        }
        let internal = self.internal.clone();
        self.learning_timer = Some(self.tasks.spawn(async move {
            tokio::time::sleep_until(deadline.into()).await;
            let _ = internal.send(Internal::WakeLearning(deadline)).await;
        }));
    }
    fn semantic_memory_config_enabled(&self) -> bool {
        self.config.config.get("semantic_memory.enabled") == true
    }
    fn semantic_memory_model(&self) -> String {
        self.config
            .config
            .get("semantic_memory.model")
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(semantic_memory::DEFAULT_SEMANTIC_MEMORY_MODEL)
            .to_owned()
    }
    fn semantic_memory_public_view(&self) -> Value {
        self.semantic_memory.public_view(
            self.semantic_memory_config_enabled(),
            &self.semantic_memory_model(),
            self.semantic_memory_busy,
            self.semantic_memory_view_rev,
            unix_now(),
        )
    }
    fn emit_semantic_memory_changed(&mut self) -> Value {
        self.semantic_memory_view_rev = self.semantic_memory_view_rev.wrapping_add(1);
        let view = self.semantic_memory_public_view();
        self.emit("semantic_memory_changed", view.clone());
        view
    }
    fn smart_context_config_patch(&self) -> Value {
        json!({
            "cursor_context_enabled": self.config.config.get("cursor_context_enabled"),
            "screen_context_enabled": self.config.config.get("screen_context_enabled"),
            "semantic_memory": {
                "enabled": self.config.config.get("semantic_memory.enabled"),
            },
            "smart_context": self.config.config.get("smart_context"),
            "dictionary_learning": {
                "excluded_bundle_ids": self.config.config.get("dictionary_learning.excluded_bundle_ids"),
            },
        })
    }
    fn smart_context_public_view(&self) -> Value {
        if let Some(diag) = &self.smart_context_diagnostics {
            diag.to_public_json()
        } else {
            json!({
                "view_rev": self.smart_context_view_rev,
                "empty": true
            })
        }
    }
    fn compute_injection_status(
        provider: &Provider,
        prepared: &PreparedContext,
        at_start: bool,
    ) -> InjectionStatus {
        if prepared.access != ContextAccess::Allowed {
            return InjectionStatus::Skipped;
        }
        let info = provider.model_info();
        if at_start {
            if info["transport"] == "realtime_ws"
                && (info["protocol"] == "realtime_conversation" || provider.wants_response())
            {
                InjectionStatus::InlinePromptSent
            } else {
                InjectionStatus::IncludedInStart
            }
        } else if info["protocol"] == "audio_recognition" {
            if info["supports_continue_context"] == true {
                InjectionStatus::ContextUpdateSent
            } else if provider.needs_second_stage_polish() {
                InjectionStatus::PolishOnly
            } else {
                InjectionStatus::LocalOnly
            }
        } else if info["protocol"] == "realtime_conversation" || provider.wants_response() {
            InjectionStatus::InlinePromptSent
        } else if provider.needs_second_stage_polish() {
            InjectionStatus::PolishOnly
        } else {
            InjectionStatus::LocalOnly
        }
    }
    fn publish_smart_context_diagnostics(
        &mut self,
        prepared: &PreparedContext,
        provider: &Provider,
        generation: u64,
        injection: InjectionStatus,
        boundary_adjusted: bool,
    ) {
        self.smart_context_view_rev = self.smart_context_view_rev.wrapping_add(1);
        let mut diag = prepared.diagnostics(self.smart_context_view_rev, generation, injection);
        if prepared.access != ContextAccess::Revoked
            && provider.model_info()["supports_instant_hotwords"] == true
        {
            let use_dict = provider.config.get("asr.use_dictionary_corpus") == true;
            let dict_count = if use_dict { provider.entries.len() } else { 0 };
            let dynamic_count = if prepared.policy.dynamic_hotwords_enabled {
                prepared.ranked_terms.len()
            } else {
                0
            };
            let total = (dict_count + dynamic_count).min(2000);
            let super_count = if provider.model_info()["supports_super_hotwords"] == true {
                total.min(50)
            } else {
                0
            };
            diag = diag.with_counts(total, super_count);
        }
        diag.boundary_adjusted = boundary_adjusted;
        let payload = diag.to_public_json();
        self.smart_context_diagnostics = Some(diag);
        self.emit("smart_context_updated", payload);
    }
    fn clear_smart_context_diagnostics(&mut self) -> Value {
        self.smart_context_view_rev = self.smart_context_view_rev.wrapping_add(1);
        self.smart_context_diagnostics = None;
        let payload = self.smart_context_public_view();
        self.emit("smart_context_cleared", payload.clone());
        payload
    }
    fn save_semantic_memory_sync(&self) -> Result<()> {
        let _write_guard = self.semantic_memory_write_lock.lock().unwrap();
        self.semantic_memory_persist.lock().unwrap().0 = None;
        self.semantic_memory
            .save(&self.semantic_memory_path)
            .context("cannot save semantic memory")?;
        *self.semantic_memory_persist_error.lock().unwrap() = None;
        Ok(())
    }
    fn persist_semantic_memory(&self) {
        if self.semantic_memory.read_only_future_schema {
            return;
        }
        let mut guard = self.semantic_memory_persist.lock().unwrap();
        guard.0 = Some(self.semantic_memory.clone());
        if guard.1 {
            return;
        }
        guard.1 = true;
        drop(guard);
        let persist = self.semantic_memory_persist.clone();
        let write_lock = self.semantic_memory_write_lock.clone();
        let persist_error = self.semantic_memory_persist_error.clone();
        let internal = self.internal.clone();
        let path = self.semantic_memory_path.clone();
        self.blocking_jobs.spawn_blocking(move || {
            loop {
                let write_guard = write_lock.lock().unwrap();
                let next = {
                    let mut guard = persist.lock().unwrap();
                    match guard.0.take() {
                        Some(snapshot) => snapshot,
                        None => {
                            guard.1 = false;
                            return;
                        }
                    }
                };
                let failure = match next.save(&path) {
                    Ok(()) => {
                        *persist_error.lock().unwrap() = None;
                        None
                    }
                    Err(error) => {
                        let message = format!("cannot save semantic memory: {error}");
                        *persist_error.lock().unwrap() = Some(message.clone());
                        Some(message)
                    }
                };
                // Release the write lock before notifying the actor so a full internal queue
                // cannot deadlock against a synchronous Settings edit waiting on `write_lock`.
                drop(write_guard);
                if let Some(message) = failure {
                    let _ = internal.try_send(Internal::SemanticMemoryPersistFailed(message));
                }
            }
        });
    }
    fn abort_semantic_memory_timer(&mut self) {
        self.semantic_memory_debounce_token = self.semantic_memory_debounce_token.wrapping_add(1);
        if let Some(timer) = self.semantic_memory_timer.take() {
            timer.abort();
        }
    }
    fn schedule_semantic_memory_digest(&mut self) {
        self.abort_semantic_memory_timer();
        if self.shutdown.is_cancelled()
            || !self.semantic_memory_config_enabled()
            || !self.key_present()
        {
            return;
        }
        let token = self.semantic_memory_debounce_token;
        let internal = self.internal.clone();
        let shutdown = self.shutdown.child_token();
        self.semantic_memory_timer = Some(self.tasks.spawn(async move {
            tokio::select! {
                biased;
                _ = shutdown.cancelled() => {},
                _ = tokio::time::sleep(Duration::from_secs(semantic_memory::DEBOUNCE_SECS)) => {
                    let _ = internal.send(Internal::WakeSemanticMemory(token)).await;
                }
            }
        }));
    }
    fn spawn_deep_dream_task(
        &mut self,
        snapshot: semantic_memory::DeepDreamSnapshot,
        cancel: CancellationToken,
    ) {
        let provider = self.provider("");
        let model = self.semantic_memory_model();
        let thinking = crate::http::semantic_memory_uses_low_reasoning(&model);
        let internal = self.internal.clone();
        self.tasks.spawn(async move {
            let messages = semantic_memory::build_deep_dream_messages(&snapshot);
            let mut billed_cost_cny = 0.0_f64;
            let result = match provider
                .call_semantic_memory_llm(&model, messages, &cancel)
                .await
            {
                Ok(completion) => {
                    let cost = billing::polish(&model, thinking, &completion.usage)["cost_cny"]
                        .as_f64()
                        .unwrap_or(0.0);
                    if cost.is_finite() && cost > 0.0 {
                        billed_cost_cny += cost;
                    }
                    semantic_memory::parse_deep_dream_response(&completion.text)
                }
                Err(error) => Err(error),
            };
            let _ = internal
                .send(Internal::SemanticMemoryDreamFinished {
                    meta: snapshot.meta,
                    billed_cost_cny,
                    result,
                    cancelled: cancel.is_cancelled(),
                })
                .await;
        });
    }
    fn invalidate_embeddings(&mut self) {
        self.embedding_epoch
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.embedding_sync_inflight = false;
        if let Some(cancel) = self.embedding_cancel.take() {
            cancel.cancel();
        }
        self.embeddings.clear();
        let _guard = self.embedding_write_lock.lock().unwrap();
        let _ = std::fs::remove_file(&self.embedding_cache_path);
    }

    fn schedule_embedding_sync(&mut self, extra_queries: Vec<String>) {
        if self.embedding_sync_inflight || self.shutdown.is_cancelled() {
            return;
        }
        let sm_enabled = self.semantic_memory_config_enabled();
        let cursor_enabled = self.config.config.get("cursor_context_enabled") == true;
        let learning_enabled = self.config.config.get("dictionary_learning.enabled") == true;
        if !sm_enabled && !cursor_enabled && !learning_enabled {
            return;
        }
        let now_secs = unix_now();
        let mut candidates = extra_queries;
        if sm_enabled {
            candidates.extend(self.semantic_memory.embeddable_texts(now_secs));
        }
        let use_dict_corpus = self.config.config.get("asr.use_dictionary_corpus") == true;
        if (learning_enabled || use_dict_corpus) && self.dictionary.entries.len() > 35 {
            candidates.extend(
                self.dictionary
                    .entries
                    .iter()
                    .map(crate::dictionary::entry_embed_text),
            );
        }
        if candidates.is_empty() {
            return;
        }

        if self.key_present() {
            let missing =
                self.embeddings
                    .missing_texts(crate::embedding::DASHSCOPE_SPACE, &candidates, 30);
            if missing.is_empty() {
                return;
            }
            if let Some(hook) = &self.options.embedding_sync_hook {
                hook(&missing);
            }
            let provider = self.provider("");
            let internal = self.internal.clone();
            let cancel = self.shutdown.child_token();
            let epoch = self
                .embedding_epoch
                .load(std::sync::atomic::Ordering::SeqCst);
            self.embedding_sync_inflight = true;
            self.embedding_cancel = Some(cancel.clone());
            self.tasks.spawn(async move {
                let entries = match provider.call_embeddings(&missing, &cancel).await {
                    Ok(vectors) => missing
                        .into_iter()
                        .zip(vectors)
                        .map(|(text, vec)| {
                            (crate::embedding::DASHSCOPE_SPACE.to_owned(), text, vec)
                        })
                        .collect(),
                    Err(_) => Vec::new(),
                };
                let _ = internal
                    .send(Internal::EmbeddingsComputed { epoch, entries })
                    .await;
            });
            return;
        }

        // Offline local fallback via macOS NLEmbedding (never inside test fixtures).
        if self.options.endpoints.fixture {
            return;
        }
        let mut missing =
            self.embeddings
                .missing_texts(crate::embedding::APPLE_ZH_SPACE, &candidates, 20);
        missing.retain(|text| {
            self.embeddings
                .get(crate::embedding::APPLE_EN_SPACE, text)
                .is_none()
        });
        if missing.is_empty() {
            return;
        }
        let internal = self.internal.clone();
        let cancel = self.shutdown.child_token();
        let blocking_jobs = self.blocking_jobs.clone();
        let epoch = self
            .embedding_epoch
            .load(std::sync::atomic::Ordering::SeqCst);
        self.embedding_sync_inflight = true;
        self.embedding_cancel = Some(cancel.clone());
        self.tasks.spawn(async move {
            let computed = blocking_jobs
                .spawn_blocking(move || {
                    if cancel.is_cancelled() {
                        Vec::new()
                    } else {
                        crate::embedding::EmbeddingIndex::compute_local_batch(&missing)
                            .into_iter()
                            .map(|(text, space, vec)| (space.to_owned(), text, vec))
                            .collect()
                    }
                })
                .await
                .unwrap_or_default();
            let _ = internal
                .send(Internal::EmbeddingsComputed {
                    epoch,
                    entries: computed,
                })
                .await;
        });
    }

    fn drain_deferred_semantic_memory_digest(&mut self) -> bool {
        if self.active.is_some() || self.semantic_memory_busy || self.shutdown.is_cancelled() {
            return false;
        }
        if self.semantic_memory_deferred_force {
            return self.start_semantic_memory_digest(true);
        }
        if self.semantic_memory_deferred {
            self.semantic_memory_deferred = false;
            return self.start_semantic_memory_digest(false);
        }
        false
    }
    fn start_semantic_memory_digest(&mut self, force: bool) -> bool {
        let now_secs = unix_now();
        if self.active.is_some() {
            if force {
                if self.key_present() {
                    self.semantic_memory_deferred_force = true;
                }
            } else if self.semantic_memory_config_enabled()
                && self.key_present()
                && self.semantic_memory.should_schedule_digest(now_secs)
            {
                self.semantic_memory_deferred = true;
            }
            return false;
        }
        if self.semantic_memory_busy {
            if force && self.key_present() {
                self.semantic_memory_deferred_force = true;
            }
            return false;
        }
        if !self.key_present() || (!force && !self.semantic_memory_config_enabled()) {
            if force {
                self.semantic_memory_deferred_force = false;
            }
            return false;
        }
        let dictionary_terms: Vec<String> = self
            .dictionary
            .entries
            .iter()
            .map(|entry| entry.term.clone())
            .collect();
        let micro_snapshots = self.semantic_memory.prepare_micro_compaction(
            dictionary_terms.clone(),
            now_secs,
            force,
        );
        if !micro_snapshots.is_empty() {
            self.abort_semantic_memory_timer();
            self.semantic_memory_deferred = false;
            if force {
                self.semantic_memory_deferred_force = false;
            }
            self.semantic_memory_busy = true;
            let cancel = self.shutdown.child_token();
            self.semantic_memory_cancel = Some(cancel.clone());
            self.emit_semantic_memory_changed();
            let provider = self.provider("");
            let model = self.semantic_memory_model();
            let thinking = crate::http::semantic_memory_uses_low_reasoning(&model);
            let internal = self.internal.clone();
            self.tasks.spawn(async move {
                let mut billed_cost_cny = 0.0_f64;
                let mut outcomes = Vec::with_capacity(micro_snapshots.len());
                for snapshot in micro_snapshots {
                    if cancel.is_cancelled() {
                        outcomes.push(MicroCompactionOutcome {
                            meta: snapshot.meta,
                            result: None,
                        });
                        continue;
                    }
                    let messages = semantic_memory::build_app_compaction_messages(&snapshot);
                    let outcome = match provider
                        .call_semantic_memory_llm(&model, messages, &cancel)
                        .await
                    {
                        Ok(completion) => {
                            let cost =
                                billing::polish(&model, thinking, &completion.usage)["cost_cny"]
                                    .as_f64()
                                    .unwrap_or(0.0);
                            if cost.is_finite() && cost > 0.0 {
                                billed_cost_cny += cost;
                            }
                            semantic_memory::parse_app_compaction_response(&completion.text)
                        }
                        Err(error) => Err(error),
                    };
                    outcomes.push(MicroCompactionOutcome {
                        meta: snapshot.meta,
                        result: Some(outcome),
                    });
                }
                let _ = internal
                    .send(Internal::SemanticMemoryMicroFinished {
                        force_dream: force,
                        billed_cost_cny,
                        outcomes,
                        cancelled: cancel.is_cancelled(),
                    })
                    .await;
            });
            return true;
        }
        let Some(dream_snapshot) =
            self.semantic_memory
                .prepare_deep_dream(dictionary_terms, now_secs, force)
        else {
            if force {
                self.semantic_memory_deferred_force = false;
            }
            return false;
        };
        self.abort_semantic_memory_timer();
        self.semantic_memory_deferred = false;
        if force {
            self.semantic_memory_deferred_force = false;
        }
        self.semantic_memory_busy = true;
        let cancel = self.shutdown.child_token();
        self.semantic_memory_cancel = Some(cancel.clone());
        self.emit_semantic_memory_changed();
        self.spawn_deep_dream_task(dream_snapshot, cancel);
        true
    }
    fn bundle_is_excluded(&self, evidence: &Value) -> bool {
        context::snapshot_is_excluded(evidence, &self.effective_excluded_bundle_ids_vec())
    }
    fn observation_allowed(&self, evidence: &Value) -> bool {
        self.learning_allowed(evidence)
    }
    fn semantic_memory_allowed(&self, evidence: &Value) -> bool {
        self.semantic_memory_config_enabled() && !self.bundle_is_excluded(evidence)
    }
    fn learning_allowed(&self, evidence: &Value) -> bool {
        self.config.config.get("dictionary_learning.enabled") == true
            && self.key_present()
            && !self.bundle_is_excluded(evidence)
    }
    fn learning_data(store: &LearningStore, id: Option<&str>, source: &str) -> Value {
        let job = id.and_then(|id| store.get(id).ok().flatten());
        json!({"id":id,"source":source,"status":job.as_ref().map(|j|j.status.clone()),
            "term":job.as_ref().and_then(|j|j.result.as_ref()).map(|d|d.term.clone()),
            "aliases":job.as_ref().and_then(|j|j.result.as_ref()).map(|d|d.aliases.clone()),
            "records":Self::learning_records_on_worker(store, None).unwrap_or(json!([]))})
    }

    fn learning_changed(&mut self, mut data: Value) {
        self.learning_snapshot_revision += 1;
        data["dictionary"] = json!(self.dictionary.entries.as_ref());
        data["learning_snapshot_revision"] = json!(self.learning_snapshot_revision);
        self.emit("dictionary_learning_changed", data);
    }

    fn start_learning(&mut self) -> Result<()> {
        if self.learning_busy || self.observation_writes != 0 {
            return Ok(());
        }
        let enabled =
            self.config.config.get("dictionary_learning.enabled") == true && self.key_present();
        let acked_seq = self.icloud_acked_dict_delta_seq.clone();
        self.queue_learning(
            move |store, dictionary| {
                store.recover_dictionary(dictionary, now())?;
                let snapshot = DictionarySnapshot::from(&*dictionary);
                let acked = acked_seq.load(Ordering::Acquire);
                dictionary.prune_sync_deltas_through(acked);
                let sync_deltas = dictionary.pending_sync_deltas_after(acked);
                let job = if enabled { store.claim(now())? } else { None };
                let due = if enabled && job.is_none() {
                    store.next_due()?
                } else {
                    None
                };
                let prefiltered = job
                    .as_ref()
                    .filter(|job| job.result.is_none() && job.apply_origin != "review")
                    .and_then(|job| learning::prefilter_indexed(&job.evidence, &dictionary.folded));
                Ok((job, due, prefiltered, snapshot, sync_deltas))
            },
            |state, result| {
                state.learning_busy = false;
                if state.shutdown.is_cancelled() {
                    return Ok(());
                }
                if let Err(error) = &result
                    && learning_store::retryable(error)
                {
                    state.schedule_learning(Duration::from_secs(1));
                }
                let (job, due, prefiltered, dictionary, sync_deltas) = result?;
                if !Arc::ptr_eq(&dictionary.entries, &state.dictionary.entries) {
                    state.dictionary = dictionary;
                    state.record_dictionary_deltas_to_ledger(&sync_deltas);
                    state.learning_changed(json!({"source":"recovery"}));
                    state.schedule_icloud_sync_debounced();
                } else if !sync_deltas.is_empty() {
                    state.record_dictionary_deltas_to_ledger(&sync_deltas);
                }
                if let Some(job) = job {
                    state.learning_snapshot_revision += 1;
                    state.learning_busy = true;
                    state.launch_learning(job, prefiltered);
                } else if let Some(due) = due {
                    state.schedule_learning(Duration::from_secs_f64(
                        (due - now()).clamp(0.05, 60.0),
                    ));
                }
                Ok(())
            },
        )?;
        self.learning_busy = true;
        self.learning_renamed_terms = Arc::default();
        Ok(())
    }

    fn launch_learning(&mut self, job: Job, prefiltered: Option<Decision>) {
        let excluded = !self.learning_allowed(&job.evidence);
        self.learning_busy = true;
        let internal = self.internal.clone();
        let provider = self.provider("");
        let embeddings_snapshot = self.embeddings.clone();
        let native = self.options.native.clone();
        let cancel = self.shutdown.child_token();
        let blocking_jobs = self.blocking_jobs.clone();
        self.tasks.spawn(async move {
            let decision = if let Some(decision) = prefiltered {
                Ok(decision)
            } else if let Some(decision) = &job.result {
                Ok(decision.clone())
            } else if excluded && job.apply_origin != "review" {
                Ok(Decision::ignore("learning_disabled_or_excluded"))
            } else {
                learning_store::classify(
                    &provider,
                    &job.evidence,
                    Some(&embeddings_snapshot),
                    &cancel,
                )
                .await
            };
            let result = match decision {
                Ok(decision)
                    if !cancel.is_cancelled()
                        && decision.action == "add"
                        && job.apply_origin != "review" =>
                {
                    blocking_jobs
                        .spawn_blocking(move || {
                            let term = decision.term.trim();
                            let matches = decision
                                .aliases
                                .iter()
                                .map(|alias| alias.trim())
                                .filter(|alias| {
                                    learning::same_identity(alias, term, native.as_ref())
                                })
                                .map(str::to_owned)
                                .collect();
                            (decision, matches)
                        })
                        .await
                        .map_err(Into::into)
                }
                result => result.map(|decision| (decision, HashSet::new())),
            };
            let _ = internal
                .send(Internal::Learning(Box::new(job), result))
                .await;
        });
    }
    fn finish_result(
        &mut self,
        generation: u64,
        outcome: DictationOutcome,
        record: Option<&Recording>,
    ) {
        let Some(active) = self.active.as_ref().filter(|a| a.generation == generation) else {
            return;
        };
        let id = active.recording_id.clone();
        let provider = active.provider.clone();
        let mode = active.mode.clone();
        let is_excluded_origin = matches!(active.context_origin, ContextOrigin::Excluded);
        let allowed_app = match &active.context_origin {
            ContextOrigin::Allowed {
                bundle_id,
                app_name,
            } => Some((bundle_id.clone(), app_name.clone())),
            _ => None,
        };
        let language = provider.config.get("asr.language").as_str().unwrap();
        let result = match outcome {
            DictationOutcome::ArchiveFailed(message) => Some(Err(anyhow::anyhow!(message))),
            DictationOutcome::Workflow(result) => (!active.cancel.is_cancelled()).then_some(result),
        };
        let arm_burst = matches!(&result, Some(Ok(_)));
        let finish_at = active.finish_at;
        let mark_span_info = active.always_on_mark.as_ref().map(|mark| {
            (
                mark.start_unix_ms,
                mark.end_unix_ms.unwrap_or_else(always_on::unix_now_ms),
            )
        });
        let cursor_for_span = provider.cursor_context.as_deref().map(|c| {
            (
                c.app_bundle_id.clone(),
                c.app_name.clone(),
                c.window_title.clone(),
            )
        });
        // The actor owns delivery. No persistence callback can re-enter this
        // path, and clearing Active below consumes this generation's outcome.
        let journal = result
            .as_ref()
            .and_then(|result| result.as_ref().ok())
            .map(|result| {
                let journal_status = if result.audio_discontinuity {
                    "partial"
                } else {
                    "success"
                };
                CommitJournal {
                    recording_id: id.clone(),
                    generation,
                    commit_id: Some(Uuid::new_v4()),
                    status: journal_status.into(),
                    raw_text: result.raw_text.clone(),
                    final_text: result.final_text.clone(),
                    billing: result.billing.clone(),
                    mode: mode.clone(),
                    language: language.into(),
                }
            });
        if let Some(Ok(result)) = &result {
            for warning in &result.warnings {
                self.emit(
                    "warning",
                    json!({"message":warning,"generation":generation}),
                );
            }
            if let Some(start) = finish_at {
                vocal_more_core::diagnostics::record(
                    vocal_more_core::diagnostics::Stage::FinishToFinalResult,
                    start.elapsed(),
                );
            }
            let excluded = self.effective_excluded_bundle_ids_vec();
            self.last_result = json!({
                "text":result.final_text,"raw_text":result.raw_text,"recording_id":id,
                "billing":result.billing,"generation":generation,
                "audio_discontinuity":result.audio_discontinuity,"partial":result.audio_discontinuity
            });
            self.emit("final_result", self.last_result.clone());
            if let (Some((mark_start, mark_end)), Some(controller)) =
                (mark_span_info, self.always_on.as_ref())
            {
                let (bundle_id, app_name, window_title) = if is_excluded_origin {
                    (None, None, None)
                } else if let Some((b, a, w)) = cursor_for_span.clone() {
                    (
                        (!b.is_empty()).then_some(b),
                        (!a.is_empty()).then_some(a),
                        (!w.is_empty()).then_some(w),
                    )
                } else if let Some((b, a)) = allowed_app.clone() {
                    (Some(b), Some(a), None)
                } else {
                    (None, None, None)
                };
                let _ = controller.record_span(MarkedSpan {
                    id: Uuid::new_v4().to_string(),
                    kind: "dictation_mark".into(),
                    start_unix_ms: mark_start,
                    end_unix_ms: mark_end.max(mark_start),
                    recording_id: Some(id.clone()),
                    app_bundle_id: bundle_id,
                    app_name,
                    window_title,
                    transcript: result.final_text.clone(),
                    status: if result.audio_discontinuity {
                        "partial".into()
                    } else {
                        "completed".into()
                    },
                    metadata: json!({
                        "mode": mode,
                        "raw_text": result.raw_text,
                        "audio_discontinuity": result.audio_discontinuity,
                    }),
                    created_unix_ms: always_on::unix_now_ms(),
                });
                self.emit_always_on_changed();
            }
            if let Some(text) = &result.paste_text {
                self.paste(
                    text.clone(),
                    result.raw_text.clone(),
                    Some(id.clone()),
                    &provider,
                    result.boundary_adjusted,
                );
            }
            if result.boundary_adjusted
                && let Some(diag) = self
                    .smart_context_diagnostics
                    .as_mut()
                    .filter(|d| d.generation == generation)
            {
                self.smart_context_view_rev = self.smart_context_view_rev.wrapping_add(1);
                diag.view_rev = self.smart_context_view_rev;
                diag.boundary_adjusted = true;
                let payload = diag.to_public_json();
                self.emit("smart_context_updated", payload);
            }
            if self.semantic_memory_config_enabled() && !is_excluded_origin {
                let cursor = provider.cursor_context.as_deref();
                let bundle = cursor
                    .map(|c| c.app_bundle_id.as_str())
                    .filter(|b| !b.is_empty())
                    .or(allowed_app.as_ref().map(|(b, _)| b.as_str()))
                    .unwrap_or("");
                let app_name = cursor
                    .map(|c| c.app_name.as_str())
                    .filter(|n| !n.is_empty())
                    .or(allowed_app.as_ref().map(|(_, n)| n.as_str()))
                    .unwrap_or("");
                if !bundle.is_empty() && !context::bundle_id_is_excluded(bundle, &excluded) {
                    let now = unix_now();
                    let signal = PendingSignal {
                        id: Uuid::new_v4().to_string(),
                        recording_id: id.clone(),
                        timestamp: now,
                        kind: SignalKind::Dictation,
                        app_bundle_id: bundle.to_owned(),
                        app_name: app_name.to_owned(),
                        window_title: cursor.map(|c| c.window_title.clone()).unwrap_or_default(),
                        raw_text: result.raw_text.clone(),
                        final_text: result.final_text.clone(),
                        cursor_snippet: cursor_snippet(cursor),
                    };
                    if self.semantic_memory.record_dictation(signal, now) {
                        self.persist_semantic_memory();
                        self.emit_semantic_memory_changed();
                        if self.semantic_memory.should_schedule_digest(now) && self.key_present() {
                            self.schedule_semantic_memory_digest();
                        }
                    }
                }
            }
        }
        let recording = (Some(generation), id.as_str());
        let save = (|| -> Result<()> {
            match result {
                Some(Ok(_)) => {
                    let journal = journal.as_ref().unwrap();
                    let events = self.events.clone();
                    let recording_id = id.clone();
                    let mut receipt = ResultDurability {
                        events,
                        recording_id,
                        generation,
                        armed: true,
                    };
                    self.history.queue_result(
                        record,
                        journal,
                        false,
                        Box::new(move |result| {
                            let error = match result {
                                Ok(()) | Err(PublishFailure::CleanupPending(_)) => None,
                                Err(error) => Some(error.to_string()),
                            };
                            receipt.complete(error.as_deref());
                        }),
                    )?;
                }
                result => {
                    let message = match result {
                        Some(Err(error)) => {
                            let message = error.to_string();
                            self.emit("error",json!({"message":message,"generation":generation,"recording_id":id}));
                            message
                        }
                        _ => "Recording cancelled".into(),
                    };
                    if let Some(record) = record {
                        if let Some(recovery) = self.host.recording_recovery(record.generation) {
                            self.history.queue_failed_recovery(
                                record, &mode, language, &recovery, generation,
                            )?;
                            return Ok(());
                        }
                        self.history.queue_registration(
                            record,
                            &mode,
                            language,
                            None,
                            Some(generation),
                        )?;
                    }
                    self.history
                        .queue_update(recording, "failed", None, Some(&message), None)?;
                }
            }
            Ok(())
        })();
        self.idle(arm_burst);
        if let Err(error) = save {
            self.history_failure(SaveFailure {
                generation: Some(generation),
                recording_id: Some(id),
                message: error.to_string(),
            });
        }
        self.emit(
            "recordings_changed",
            json!({"recordings":self.history.list(),"storage":self.history.storage_summary()}),
        );
    }

    fn commit_outcome(&mut self, preview: bool, commit: CommitOutcome) {
        let generation =
            self.pending_commits
                .remove(&(preview, commit.generation, commit.recording_id));
        if let (Some(generation), Some(message)) = (generation, commit.error) {
            self.emit(
                "warning",
                json!({
                    "message": format!("Recording metadata save failed: {message}"),
                    "generation": generation, "recording_id": commit.recording_id,
                }),
            );
        }
    }

    fn history_failure(&self, failure: SaveFailure) {
        self.emit(
            "warning",
            json!({
                "message": format!("Recording history save failed: {}", failure.message),
                "generation": failure.generation, "recording_id": failure.recording_id,
            }),
        );
    }

    async fn handle_internal(&mut self, message: Internal) -> Result<()> {
        match message {
            Internal::Core(generation, status, partial) => {
                if let Err(error) = self.core_status(generation, status, partial).await {
                    if self
                        .active
                        .as_ref()
                        .is_some_and(|a| a.generation == generation && a.core_done)
                    {
                        self.idle(false);
                    }
                    return Err(error);
                }
            }
            Internal::Finished(generation, record, result) => self.finish_result(
                generation,
                DictationOutcome::Workflow(result),
                Some(&record),
            ),
            Internal::Stage(generation, stage) => {
                if self
                    .active
                    .as_ref()
                    .is_some_and(|a| a.generation == generation && !a.cancel.is_cancelled())
                {
                    self.emit(
                        "processing_stage",
                        json!({"stage":stage,"generation":generation}),
                    );
                }
            }
            Internal::Partial(generation, text) => {
                if self
                    .active
                    .as_ref()
                    .is_some_and(|a| a.generation == generation && !a.cancel.is_cancelled())
                {
                    self.emit(
                        "partial_result",
                        json!({"text":text,"generation":generation}),
                    );
                }
            }
            Internal::MicStop(generation) => {
                if self.active.as_ref().is_some_and(|a| {
                    a.generation == generation && a.microphone_test && !a.core_done
                }) {
                    let _ = self.finish();
                }
            }
            Internal::TailFinish(generation) => {
                let core_finish = self
                    .active
                    .as_mut()
                    .filter(|a| {
                        a.generation == generation && !a.core_done && !a.cancel.is_cancelled()
                    })
                    .and_then(|a| {
                        a.tail_finish.take()?;
                        Some((
                            a.core_generation,
                            (a.finish_at? + FINISH_OPERATION_BUDGET).into(),
                        ))
                    });
                if let Some((core_generation, deadline)) = core_finish {
                    self.detach_active_always_on_mark();
                    if let Err(error) = self.active_host().finish_until(core_generation, deadline) {
                        self.active.as_mut().unwrap().finish_at = None;
                        return Err(error);
                    }
                }
            }
            Internal::Retry(id, result) => self.finish_retry(id, result)?,
            Internal::CompactReady => self.begin_compaction(),
            Internal::Compact(result) => {
                self.compacting = false;
                match result {Ok(result)=>self.emit("recording_compaction_complete",json!({"result":result,"storage":self.history.storage_summary(),"recordings":self.history.list()})),Err(error)=>self.emit("recording_compaction_failed",json!({"message":error.to_string()}))}
                if std::mem::take(&mut self.compact_again) {
                    self.schedule_compaction();
                }
            }
            Internal::Models(results) => {
                self.checking_models = false;
                self.emit("model_check_complete", results);
            }
            Internal::Devices(seq, result, reply) => {
                if let Ok(devices) = &result
                    && seq > self.device_applied
                {
                    self.device_applied = seq;
                    self.cached_devices = devices.clone();
                    if !self.maybe_apply_auto_audio_preset() {
                        self.prepare_audio(false);
                    }
                    self.emit("devices_changed",json!({"devices":devices,"selected_device":self.config.config.get("audio.input_device"),
                        "audio_input_status":self.input_status(),"devices_revision":self.device_applied}));
                    self.emit("environment_changed", self.environment());
                }
                if let Some(reply) = reply {
                    let _ = reply.send(result);
                } else {
                    result?;
                }
            }
            Internal::BackgroundError(error) => return Err(error),
            Internal::ObservationProjected {
                id,
                seq,
                completion,
                progress,
            } => {
                let current = self.observation.as_mut().filter(|o| o.id == id);
                let result = match progress {
                    ProjectedObservation::Pending {
                        delay,
                        deadline,
                        has_baseline,
                        target_id,
                        bundle_id,
                    } => {
                        if let Some(observation) = current {
                            if !target_id.is_empty() {
                                observation.target_id = target_id;
                            }
                            if !bundle_id.is_empty() {
                                observation.bundle_id = bundle_id;
                            }
                            observation.has_baseline = has_baseline;
                            let allowed_bundle = observation.bundle_id.clone();
                            if !self.observation_allowed(&json!({"app_bundle_id": allowed_bundle}))
                            {
                                self.end_observation(Some(id));
                            } else if seq == self.observation_poll_seq {
                                if let Some(observation) =
                                    self.observation.as_mut().filter(|o| o.id == id)
                                {
                                    observation.deadline = deadline;
                                }
                                let remaining =
                                    (deadline - self.started_at.elapsed().as_secs_f64()).max(0.0);
                                self.schedule_observation_after(
                                    id,
                                    delay.min(Duration::from_secs_f64(remaining)),
                                );
                            }
                        }
                        Ok(())
                    }
                    ProjectedObservation::Finished(correction) => {
                        let is_current = current.is_some();
                        if is_current {
                            self.end_observation(Some(id));
                        }
                        if matches!(completion, ObservationCompletion::PreviousPaste) || is_current
                        {
                            self.observation_progress(correction)
                        } else {
                            Ok(())
                        }
                    }
                };
                completion.report(result)?;
            }
            Internal::WakeLearning(deadline) => {
                if self.learning_deadline == Some(deadline) {
                    self.learning_deadline = None;
                    self.learning_timer = None;
                    if let Err(error) = self.start_learning() {
                        self.schedule_learning(Duration::from_secs(1));
                        return Err(error);
                    }
                }
            }
            Internal::WakeSemanticMemory(token) => {
                if token != self.semantic_memory_debounce_token {
                    return Ok(());
                }
                self.semantic_memory_timer = None;
                if self.active.is_some() {
                    if self.semantic_memory_config_enabled()
                        && self.key_present()
                        && self.semantic_memory.should_schedule_digest(unix_now())
                    {
                        self.semantic_memory_deferred = true;
                    }
                } else {
                    self.semantic_memory_deferred = false;
                    let force = self.semantic_memory_deferred_force;
                    self.start_semantic_memory_digest(force);
                }
            }
            Internal::SemanticMemoryPersistFailed(message) => {
                self.semantic_memory.last_error = Some(message);
                self.emit_semantic_memory_changed();
            }
            Internal::EmbeddingsComputed { epoch, entries } => {
                if epoch
                    != self
                        .embedding_epoch
                        .load(std::sync::atomic::Ordering::SeqCst)
                {
                    return Ok(());
                }
                self.embedding_sync_inflight = false;
                self.embedding_cancel = None;
                if self.shutdown.is_cancelled() || entries.is_empty() {
                    return Ok(());
                }
                let now = unix_now();
                let mut inserted = false;
                for (space, text, vec) in entries {
                    if self.embeddings.insert(&space, &text, &vec, now) {
                        inserted = true;
                    }
                }
                if inserted {
                    let mut snapshot = self.embeddings.clone();
                    let path = self.embedding_cache_path.clone();
                    let epoch_ref = self.embedding_epoch.clone();
                    let write_lock = self.embedding_write_lock.clone();
                    self.blocking_jobs.spawn_blocking(move || {
                        let _guard = write_lock.lock().unwrap();
                        if epoch_ref.load(std::sync::atomic::Ordering::SeqCst) != epoch {
                            return;
                        }
                        let _ = snapshot.save_if_dirty(&path);
                    });
                }
            }
            Internal::SemanticMemoryMicroFinished {
                force_dream,
                billed_cost_cny,
                outcomes,
                cancelled,
            } => {
                let token_cancelled = self
                    .semantic_memory_cancel
                    .as_ref()
                    .is_some_and(|token| token.is_cancelled());
                let was_cancelled = cancelled || token_cancelled;
                let billed_recorded = billed_cost_cny.is_finite() && billed_cost_cny > 0.0;
                if billed_recorded {
                    self.semantic_memory.record_digest_cost(billed_cost_cny);
                }
                let excluded = self.effective_excluded_bundle_ids_vec();
                if self.shutdown.is_cancelled() {
                    self.semantic_memory_cancel = None;
                    self.semantic_memory_busy = false;
                    self.semantic_memory.restore_all_in_flight(&excluded);
                    if billed_recorded {
                        self.persist_semantic_memory();
                    }
                    return Ok(());
                }
                let now = unix_now();
                let mut error_message: Option<String> = None;
                for outcome in outcomes {
                    if was_cancelled {
                        self.semantic_memory.restore_in_flight_for_app(
                            &outcome.meta.app_bundle_id,
                            &outcome.meta.incarnation,
                            &excluded,
                        );
                        continue;
                    }
                    match outcome.result {
                        Some(Ok(output)) => {
                            let applied = self.semantic_memory.apply_app_compaction(
                                &outcome.meta,
                                output,
                                0.0,
                                now,
                            );
                            if !applied {
                                self.semantic_memory.restore_in_flight_for_app(
                                    &outcome.meta.app_bundle_id,
                                    &outcome.meta.incarnation,
                                    &excluded,
                                );
                            }
                        }
                        Some(Err(error)) => {
                            error_message.get_or_insert_with(|| error.to_string());
                            self.semantic_memory.restore_in_flight_for_app(
                                &outcome.meta.app_bundle_id,
                                &outcome.meta.incarnation,
                                &excluded,
                            );
                        }
                        None => {
                            self.semantic_memory.restore_in_flight_for_app(
                                &outcome.meta.app_bundle_id,
                                &outcome.meta.incarnation,
                                &excluded,
                            );
                        }
                    }
                }
                if let Some(message) = error_message {
                    self.semantic_memory.last_error = Some(message);
                }
                self.note_semantic_memory_local_change();

                // Seamlessly advance to Stage 2 (Deep Dreaming) if eligible, keeping digesting=true.
                if !was_cancelled
                    && self.semantic_memory.last_error.is_none()
                    && self.key_present()
                    && (force_dream || self.semantic_memory_config_enabled())
                {
                    let dictionary_terms: Vec<String> = self
                        .dictionary
                        .entries
                        .iter()
                        .map(|entry| entry.term.clone())
                        .collect();
                    if let Some(dream_snapshot) =
                        self.semantic_memory
                            .prepare_deep_dream(dictionary_terms, now, force_dream)
                    {
                        self.persist_semantic_memory();
                        let cancel = self.semantic_memory_cancel.clone().unwrap_or_else(|| {
                            let token = self.shutdown.child_token();
                            self.semantic_memory_cancel = Some(token.clone());
                            token
                        });
                        self.spawn_deep_dream_task(dream_snapshot, cancel);
                        return Ok(());
                    }
                }

                self.semantic_memory_cancel = None;
                self.semantic_memory_busy = false;
                self.persist_semantic_memory();
                self.emit_semantic_memory_changed();
                self.schedule_embedding_sync(Vec::new());
                if !self.drain_deferred_semantic_memory_digest()
                    && self.semantic_memory.last_error.is_none()
                    && self.semantic_memory_config_enabled()
                    && self.key_present()
                    && self.semantic_memory.should_schedule_digest(now)
                {
                    self.schedule_semantic_memory_digest();
                }
            }
            Internal::SemanticMemoryDreamFinished {
                meta,
                billed_cost_cny,
                result,
                cancelled,
            } => {
                let token_cancelled = self
                    .semantic_memory_cancel
                    .take()
                    .is_some_and(|token| token.is_cancelled());
                let was_cancelled = cancelled || token_cancelled;
                self.semantic_memory_busy = false;
                let billed_recorded = billed_cost_cny.is_finite() && billed_cost_cny > 0.0;
                if billed_recorded {
                    self.semantic_memory.record_digest_cost(billed_cost_cny);
                }
                if self.shutdown.is_cancelled() {
                    if billed_recorded {
                        self.persist_semantic_memory();
                    }
                    return Ok(());
                }
                let now = unix_now();
                if !was_cancelled {
                    match result {
                        Ok(output) => {
                            let excluded = self.effective_excluded_bundle_ids_vec();
                            self.semantic_memory
                                .apply_deep_dream(&meta, output, &excluded, 0.0, now);
                        }
                        Err(error) => {
                            self.semantic_memory.last_error = Some(error.to_string());
                        }
                    }
                }
                self.persist_semantic_memory();
                self.note_semantic_memory_local_change();
                self.emit_semantic_memory_changed();
                self.schedule_embedding_sync(Vec::new());
                if !self.drain_deferred_semantic_memory_digest()
                    && self.semantic_memory.last_error.is_none()
                    && self.semantic_memory_config_enabled()
                    && self.key_present()
                    && self.semantic_memory.should_schedule_digest(now)
                {
                    self.schedule_semantic_memory_digest();
                }
            }
            Internal::ObservationPoll(id, seq) => {
                if seq == self.observation_poll_seq
                    && let Some(observation) = &self.observation
                    && observation.id == id
                {
                    if self.started_at.elapsed().as_secs_f64() >= observation.deadline {
                        if let Err(error) = self.queue_observation(
                            ObservationRead::Deadline,
                            ObservationCompletion::Deadline,
                        ) {
                            self.schedule_observation_after(id, Duration::from_millis(100));
                            return Err(error);
                        }
                    } else if !self.observation_poll_inflight {
                        self.observation_poll_inflight = true;
                        let poll_seq = self.observation_poll_seq.wrapping_add(1);
                        self.observation_poll_seq = poll_seq;
                        self.emit(
                            "observation_poll",
                            json!({"observation_id":id,"target_id":observation.target_id,"poll_seq":poll_seq}),
                        );
                        // Safety watchdog in case a frontend reply is lost; normal
                        // cadence is driven by the poll_observation response handler.
                        self.schedule_observation_watchdog(
                            id,
                            poll_seq,
                            Duration::from_millis(350),
                        );
                    } else {
                        // Previous poll timed out / lost its reply; clear inflight and re-poll.
                        self.observation_poll_inflight = false;
                        self.schedule_observation_after(id, Duration::from_millis(100));
                    }
                }
            }
            Internal::Learning(job, result) => {
                let renamed = self.learning_renamed_terms.clone();
                let allowed = self.learning_allowed(&job.evidence);
                let id = job.id.clone();
                let observation_id = job.observation_id.clone();
                let acked_seq = self.icloud_acked_dict_delta_seq.clone();
                self.queue_learning(
                    move |store, dictionary| {
                        (|| -> Result<()> {
                            if !store.owns_claim(&job)? {
                                return Ok(());
                            }
                            if let Some(decision) = &job.result {
                                // Legacy journal rows must replay the recorded
                                // choice before evaluating current policy.
                                if let Err(error) = store.apply(
                                    &job,
                                    decision,
                                    dictionary,
                                    &job.apply_origin,
                                    now(),
                                ) {
                                    if !store.owns_claim(&job)? {
                                        return Err(error);
                                    }
                                    store.failure(
                                        &job,
                                        &error.to_string(),
                                        learning_store::retryable(&error),
                                        now(),
                                    )?;
                                }
                                return Ok(());
                            }
                            if !allowed && job.apply_origin != "review" {
                                store.finish(
                                    &job.id,
                                    "ignored",
                                    &Decision::ignore("learning_disabled_or_excluded"),
                                    None,
                                    now(),
                                )?;
                                return Ok(());
                            }
                            match result {
                                Ok((decision, identities)) => {
                                    let decision =
                                        if renamed.lock().unwrap().contains(decision.term.trim()) {
                                            Decision::ignore("dictionary_conflict")
                                        } else if job.apply_origin == "review" {
                                            decision
                                        } else {
                                            let checked = learning::validate_indexed(
                                                &decision,
                                                &job.evidence,
                                                &dictionary.folded,
                                            );
                                            store.authorize(&job, checked, now(), |a, _| {
                                                identities.contains(a)
                                            })?
                                        };
                                    if decision.action == "add"
                                        || (job.apply_origin == "review"
                                            && decision.action != "ignore")
                                    {
                                        if let Err(error) = store.apply(
                                            &job,
                                            &decision,
                                            dictionary,
                                            &job.apply_origin,
                                            now(),
                                        ) {
                                            if store.owns_claim(&job)? {
                                                store.failure(
                                                    &job,
                                                    &error.to_string(),
                                                    learning_store::retryable(&error),
                                                    now(),
                                                )?;
                                            } else {
                                                // The apply was staged. Keep it intact for replay.
                                                return Err(error);
                                            }
                                        }
                                    } else {
                                        store.finish(
                                            &job.id,
                                            if decision.action == "review" {
                                                "review"
                                            } else {
                                                "ignored"
                                            },
                                            &decision,
                                            None,
                                            now(),
                                        )?;
                                    }
                                }
                                Err(error) => {
                                    let message = error.to_string();
                                    store.failure(
                                        &job,
                                        &message,
                                        learning_store::retryable(&error),
                                        now(),
                                    )?;
                                }
                            }
                            Ok(())
                        })()?;
                        let change = Self::learning_data(store, Some(&id), "automatic");
                        let notification = store.claim_notification(&observation_id);
                        let acked = acked_seq.load(Ordering::Acquire);
                        dictionary.prune_sync_deltas_through(acked);
                        let sync_deltas = dictionary.pending_sync_deltas_after(acked);
                        Ok((
                            DictionarySnapshot::from(&*dictionary),
                            sync_deltas,
                            change,
                            observation_id,
                            notification,
                        ))
                    },
                    |state, result| {
                        state.learning_busy = false;
                        if !state.shutdown.is_cancelled() {
                            state.schedule_learning(if result.is_err() {
                                Duration::from_secs(1)
                            } else {
                                Duration::ZERO
                            });
                        }
                        let (dictionary, sync_deltas, change, observation_id, notification) =
                            result?;
                        let entries_changed =
                            !Arc::ptr_eq(&state.dictionary.entries, &dictionary.entries);
                        state.dictionary = dictionary;
                        state.record_dictionary_deltas_to_ledger(&sync_deltas);
                        state.learning_changed(change);
                        if entries_changed {
                            state.schedule_icloud_sync_debounced();
                        }
                        if let Some(terms) = notification?
                            && !terms.is_empty()
                        {
                            state.emit(
                                "dictionary_learning_summary",
                                json!({"id":observation_id,"terms":terms}),
                            );
                        }
                        Ok(())
                    },
                )?;
            }
            Internal::WakeICloudSync(token) => {
                if token == self.icloud_sync_debounce_token {
                    self.icloud_sync_debounce_scheduled = false;
                    self.icloud_sync_debounce_timer = None;
                    if self.icloud_sync_enabled() && !self.shutdown.is_cancelled() {
                        self.start_icloud_sync();
                    }
                }
            }
            Internal::ICloudScanFinished { epoch, result } => {
                self.handle_icloud_scan_finished(epoch, result);
            }
            Internal::ICloudConfigSaved { epoch, result } => {
                self.handle_icloud_config_saved(epoch, result);
            }
            Internal::ICloudPushFinished(payload) => {
                self.handle_icloud_push_finished(payload);
            }
            Internal::AlwaysOnTimeline(_event) => {
                self.emit_always_on_changed();
            }
            Internal::AlwaysOnTapPcm {
                generation,
                core_generation,
                bytes,
                rms,
            } => {
                if self.active.as_ref().is_some_and(|a| {
                    a.generation == generation
                        && a.core_generation == core_generation
                        && !a.core_done
                        && !a.cancel.is_cancelled()
                        && a.always_on_mark.as_ref().is_some_and(|m| !m.detached)
                }) {
                    let _ = self
                        .host
                        .append_with_rms(core_generation, bytes, Some(rms));
                }
            }
            Internal::AlwaysOnTapDiscontinuity {
                generation,
                core_generation,
            } => {
                if self.active.as_ref().is_some_and(|a| {
                    a.generation == generation
                        && a.core_generation == core_generation
                        && !a.core_done
                }) {
                    let _ = self.host.append_discontinuity(core_generation);
                }
            }
            Internal::ReconcileAlwaysOn => {
                self.reconcile_always_on().await;
            }
        }
        Ok(())
    }
    async fn core_status(
        &mut self,
        generation: u64,
        status: Status,
        partial: Option<Arc<str>>,
    ) -> Result<()> {
        if !self.active.as_ref().is_some_and(|a| {
            a.generation == generation && a.core_generation == status.generation && !a.core_done
        }) {
            return Ok(());
        }
        if status.archive_error.is_some() {
            self.revoke_archive_pastes(generation);
        }
        let active = self.active.as_mut().unwrap();
        let microphone_test = active.microphone_test;
        let cancelled = active.cancel.is_cancelled();
        if !status.phase.terminal() {
            active.last_speech_at = status.last_speech_at;
            active.speech_present =
                status.pcm_bytes == 0 || status.audio_rms >= SPEECH_RMS_THRESHOLD;
            let provider = &active.provider;
            let first_preview =
                microphone_test && status.phase == Phase::Recording && !active.mic_started;
            if first_preview {
                active.mic_started = true;
            }

            let update_coach = !cancelled
                && partial.is_some()
                && provider.config.get("enable_polish") == true
                && provider.config.get("llm.polish_mode") == "prompt"
                && active
                    .last_coach_at
                    .is_none_or(|at| at.elapsed() >= Duration::from_millis(100));
            let hint = update_coach.then(|| {
                active.last_coach_at = Some(Instant::now());
                crate::coach::assess(
                    partial.as_deref().unwrap_or_default(),
                    provider.config.get("ui.language").as_str().unwrap(),
                )
            });
            let ceiling = provider
                .config
                .get("audio.waveform_ceiling_dbfs")
                .as_f64()
                .unwrap();
            if !cancelled {
                if status.phase == Phase::Recording && self.state == "starting" {
                    self.change_state("recording");
                } else if matches!(status.phase, Phase::Finishing | Phase::Committing) {
                    self.change_state("processing");
                }
                if first_preview {
                    self.emit("mic_test_started", json!({"generation":generation}));
                    let internal = self.internal.clone();
                    let cancel = self.active.as_ref().unwrap().cancel.clone();
                    self.tasks.spawn(async move {tokio::select!{_=cancel.cancelled()=>{},_=tokio::time::sleep(Duration::from_secs(5))=>{let _=internal.send(Internal::MicStop(generation)).await;}}});
                }
                self.emit(
                    if microphone_test {
                        "mic_test_level"
                    } else {
                        "audio_level"
                    },
                    json!({"rms":status.audio_rms,"generation":generation,
                    "waveform_level":crate::coach::waveform(status.audio_rms,ceiling)}),
                );
                if let Some(partial) = partial {
                    if let Some(hint) = hint {
                        self.emit("prompt_hint", hint);
                    }
                    self.emit(
                        "partial_result",
                        json!({"text":partial.as_ref(),"generation":generation}),
                    );
                }
            }
            return Ok(());
        }
        active.core_done = true;
        let stop_deadline = active
            .finish_at
            .map(|time| tokio::time::Instant::from_std(time + FINISH_OPERATION_BUDGET));
        let cancel = active.cancel.clone();
        let provider = active.provider.as_ref().clone();
        let mode = active.mode.clone();
        if microphone_test {
            let id = status
                .recording_id
                .context("microphone test recording missing")?;
            if !cancelled && status.phase == Phase::Completed && status.pcm_bytes > 0 {
                self.preview_path =
                    Some(self.preview.store().directory().join(format!("{id}.wav")));
                self.emit("mic_test_complete",json!({"generation":generation,"duration_seconds":status.pcm_bytes as f64/32000.0}));
            } else if !cancelled {
                self.emit("mic_test_error",json!({"generation":generation,"message":status.error.unwrap_or("No microphone audio captured".into())}));
            }
            if status.recording.is_none() {
                self.pending_commits.remove(&(true, status.generation, id));
            }
            cancel.cancel();
            self.idle(false);
            return Ok(());
        }
        if status.recording.is_none()
            && let Some(id) = status.recording_id
        {
            self.pending_commits.remove(&(false, status.generation, id));
        }
        if let Some(error) = status.archive_error {
            self.finish_result(
                generation,
                DictationOutcome::ArchiveFailed(error),
                status.recording.as_deref(),
            );
            return Ok(());
        }
        let Some(record) = status.recording.clone() else {
            self.finish_result(
                generation,
                DictationOutcome::Workflow(Err(anyhow::anyhow!(
                    status
                        .error
                        .unwrap_or_else(|| { "Recording audio could not be sealed".into() })
                ))),
                None,
            );
            return Ok(());
        };
        let path = self.host.store().directory().join(&record.filename);
        let deadline = self
            .host
            .operation_deadline(status.generation)
            .into_iter()
            .chain(stop_deadline)
            .min()
            .unwrap_or_else(|| tokio::time::Instant::now() + FINISH_OPERATION_BUDGET);
        if let Some(error) = status
            .error
            .as_deref()
            .filter(|error| error.starts_with(ARCHIVE_RECOVERY_FAILURE))
        {
            self.finish_result(
                generation,
                DictationOutcome::Workflow(Err(anyhow::anyhow!(error.to_owned()))),
                Some(&record),
            );
            return Ok(());
        }
        if !cancelled && workflow::finishes_locally(&provider, &status, "") {
            let result = workflow::finish_until(
                provider,
                status,
                &path,
                "",
                &cancel,
                deadline,
                (Arc::new(|_| {}), None),
            )
            .await;
            self.finish_result(
                generation,
                DictationOutcome::Workflow(result),
                Some(&record),
            );
            return Ok(());
        }
        if cancelled || status.phase == Phase::Cancelled || status.pcm_bytes == 0 {
            let message = status.error.unwrap_or_else(|| "No audio captured".into());
            self.finish_result(
                generation,
                DictationOutcome::Workflow(Err(anyhow::anyhow!(message))),
                Some(&record),
            );
            return Ok(());
        }
        if let Err(error) = self.history.queue_registration(
            &record,
            &mode,
            provider.config.get("asr.language").as_str().unwrap(),
            None,
            Some(generation),
        ) {
            self.history_failure(SaveFailure {
                generation: Some(generation),
                recording_id: Some(record.id.to_string()),
                message: error.to_string(),
            });
        }
        self.change_state("processing");
        let internal = self.internal.clone();
        let stage = internal.clone();
        let partial = internal.clone();
        self.tasks.spawn(async move {
            let last_partial = std::sync::Mutex::new(None::<Instant>);
            let result = workflow::finish_until(
                provider,
                status,
                &path,
                "",
                &cancel,
                deadline,
                (
                    Arc::new(move |value| {
                        let _ = stage.try_send(Internal::Stage(generation, value.into()));
                    }),
                    Some(Arc::new(move |value| {
                        let mut last = last_partial.lock().unwrap();
                        if last.is_none_or(|at| at.elapsed() >= Duration::from_millis(35)) {
                            *last = Some(Instant::now());
                            let _ = partial.try_send(Internal::Partial(generation, value.into()));
                        }
                    })),
                ),
            )
            .await;
            let _ = internal
                .send(Internal::Finished(generation, record, result))
                .await;
        });
        Ok(())
    }
    async fn drain_terminal_results(&mut self, incoming: &mut mpsc::Receiver<Internal>) {
        // Revoking delivery prevents a fresh Cmd-V while the host is quitting.
        // Preserve results already produced by local/async workflows.
        self.paste_blocked = true;
        self.pending_pastes.clear();
        self.claimed_paste = None;
        while let Ok(message) = incoming.try_recv() {
            if (matches!(&message, Internal::Finished(..) | Internal::Retry(..))
                || matches!(&message, Internal::Core(_, status, _) if status.phase.terminal()))
                && let Err(error) = self.handle_internal(message).await
            {
                self.emit("error", json!({"message":error.to_string()}));
            }
        }
    }

    async fn close(&mut self) -> std::result::Result<(), CloseFailure> {
        self.shutdown.cancel();
        crate::provider::clear_warm_socket_pool();
        self.device_jobs.take();
        self.pending_pastes.clear();
        self.observation = None;
        self.abort_observation_timer();
        if let Some(timer) = self.learning_timer.take() {
            timer.abort();
        }
        self.abort_semantic_memory_timer();
        if let Some(cancel) = self.semantic_memory_cancel.take() {
            cancel.cancel();
        }
        self.abort_icloud_sync_debounce();
        self.bump_icloud_sync_epoch();
        self.icloud_sync_in_flight = false;
        self.icloud_sync_pending = false;
        self.icloud_sync_active_run = None;
        if let Some(cancel) = self.embedding_cancel.take() {
            cancel.cancel();
        }
        self.claimed_paste = None;
        if let Some(active) = &self.active {
            active.cancel.cancel();
        }
        if let Some((_, cancel, _)) = &self.retry {
            cancel.cancel();
        }
        if let Some(mut always_on) = self.always_on.take() {
            always_on.shutdown().await;
        }
        if let Some(native) = &self.options.native {
            let _ = native.release_standby();
        }
        let core = self.host.shutdown().await;
        let preview = self.preview.shutdown().await;
        let (durability_uncertain_writes, config) = self.config_writer.flush().await;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        let mut blocking_timed_out = false;
        if tokio::time::timeout_at(deadline, async {
            while self.tasks.join_next().await.is_some() {}
        })
        .await
        .is_err()
        {
            blocking_timed_out = !self.blocking_jobs.is_empty();
            self.tasks.shutdown().await;
        }
        // Blocking jobs keep their tracker tokens even if their async owners
        // were aborted. After the owners stop, no more jobs can be registered.
        self.blocking_jobs.close();
        let blocking = if blocking_timed_out
            || tokio::time::timeout_at(deadline, self.blocking_jobs.wait())
                .await
                .is_err()
        {
            Err(anyhow::anyhow!(
                "blocking jobs did not finish before the shutdown deadline"
            ))
        } else {
            Ok(())
        };
        let preview_cleanup =
            crate::history::PreviewDirectory::cleanup(&self.options.data_dir.join(".previews"));
        let history = self.history.close().await;
        let learning = self.learning.close().await;
        if self.icloud_ledger_dirty
            && let Err(err) = self.save_local_icloud_ledger()
        {
            eprintln!("Failed to persist dirty local iCloud sync ledger on close: {err}");
        }
        let semantic_memory_persist = self
            .semantic_memory_persist_error
            .lock()
            .unwrap()
            .clone()
            .map_or(Ok(()), |message| Err(anyhow::anyhow!(message)));
        let mut failures = [
            core,
            preview,
            preview_cleanup,
            history,
            learning,
            blocking,
            semantic_memory_persist,
        ]
        .into_iter()
        .filter_map(Result::err)
        .map(|error| error.to_string())
        .collect::<Vec<_>>();
        let configuration_only = failures.is_empty();
        failures.extend(config.err().map(|error| error.to_string()));
        if durability_uncertain_writes > 0 {
            failures.push("configuration crash durability could not be confirmed".into());
        }
        if failures.is_empty() {
            Ok(())
        } else {
            Err(CloseFailure {
                message: Arc::from(failures.join("; ")),
                configuration_only,
                durability_uncertain_writes,
            })
        }
    }
    fn schedule_observation(&mut self, id: String) {
        self.schedule_observation_after(id, Duration::from_millis(100));
    }
    fn schedule_observation_after(&mut self, id: String, delay: Duration) {
        self.observation_poll_seq = self.observation_poll_seq.wrapping_add(1);
        let seq = self.observation_poll_seq;
        self.schedule_observation_watchdog(id, seq, delay);
    }
    fn abort_observation_timer(&mut self) {
        if let Some(timer) = self.observation_timer.take() {
            timer.abort();
        }
    }
    fn schedule_observation_watchdog(&mut self, id: String, seq: u64, delay: Duration) {
        self.abort_observation_timer();
        let internal = self.internal.clone();
        self.observation_timer = Some(self.tasks.spawn(async move {
            tokio::time::sleep(delay).await;
            let _ = internal.send(Internal::ObservationPoll(id, seq)).await;
        }));
    }
    fn flush_and_end_observation(&mut self) {
        let Some(observation) = &self.observation else {
            return;
        };
        if observation.has_baseline {
            let _ = self
                .queue_observation(ObservationRead::Flush, ObservationCompletion::PreviousPaste);
        }
        self.end_observation(None);
    }
    fn end_observation(&mut self, id: Option<String>) {
        self.abort_observation_timer();
        let id = id.or_else(|| self.observation.as_ref().map(|o| o.id.clone()));
        self.observation = None;
        self.observation_poll_inflight = false;
        self.observation_poll_seq = self.observation_poll_seq.wrapping_add(1);
        self.emit("observation_ended", json!({"observation_id":id}));
    }
    fn queue_observation(
        &mut self,
        read: ObservationRead,
        completion: ObservationCompletion,
    ) -> Result<()> {
        let Some(observation) = &self.observation else {
            return completion.report(Err(anyhow::anyhow!("no active observation")));
        };
        let Ok(slot) = self.observation_jobs.try_reserve() else {
            return completion.report(Err(anyhow::anyhow!(
                "observation projection queue is unavailable"
            )));
        };
        let id = observation.id.clone();
        let projection = observation.projection.clone();
        let now = self.started_at.elapsed().as_secs_f64();
        self.observation_poll_seq = self.observation_poll_seq.wrapping_add(1);
        let seq = self.observation_poll_seq;
        slot.send(Box::new(move || {
            let mut projection = projection.lock().unwrap();
            let progress = match &mut *projection {
                ObservationProjection::Finished(correction) => {
                    ProjectedObservation::Finished(correction.clone())
                }
                ObservationProjection::Active(observation) => {
                    let progress = match read {
                        ObservationRead::Snapshot {
                            focused,
                            retained,
                            finishing,
                            focused_matches_target,
                        } => observation.poll(
                            &focused,
                            &retained,
                            now,
                            finishing,
                            focused_matches_target,
                        ),
                        ObservationRead::Deadline => observation.deadline(now),
                        ObservationRead::Flush => observation.flush(now),
                    };
                    match progress {
                        Progress::Pending => ProjectedObservation::Pending {
                            delay: observation.next_poll_delay(now),
                            deadline: observation.deadline_at(),
                            has_baseline: observation.has_baseline(),
                            target_id: observation.target_id().into(),
                            bundle_id: observation.app_bundle_id().into(),
                        },
                        Progress::Finished(evidence) => {
                            let correction = evidence.map(|evidence| ObservedCorrection {
                                candidates: observation.candidates(&evidence),
                                evidence,
                            });
                            *projection = ObservationProjection::Finished(correction.clone());
                            ProjectedObservation::Finished(correction)
                        }
                    }
                }
            };
            Some(Internal::ObservationProjected {
                id,
                seq,
                completion,
                progress,
            })
        }));
        self.observation_poll_inflight = false;
        self.abort_observation_timer();
        Ok(())
    }

    fn observation_progress(&mut self, correction: Option<ObservedCorrection>) -> Result<()> {
        let Some(correction) = correction else {
            return Ok(());
        };
        if self.semantic_memory_allowed(&correction.evidence) {
            let pasted = correction.evidence["pasted_text"]
                .as_str()
                .unwrap_or("")
                .trim();
            let raw = correction.evidence["raw_text"]
                .as_str()
                .unwrap_or("")
                .trim();
            let edited = correction.evidence["edited_text"]
                .as_str()
                .unwrap_or("")
                .trim();
            let before = if !pasted.is_empty() { pasted } else { raw };
            if !before.is_empty() && !edited.is_empty() && before != edited {
                let now = unix_now();
                let signal = PendingSignal {
                    id: Uuid::new_v4().to_string(),
                    recording_id: correction.evidence["recording_id"]
                        .as_str()
                        .unwrap_or("")
                        .trim()
                        .to_owned(),
                    timestamp: now,
                    kind: SignalKind::Correction,
                    app_bundle_id: correction.evidence["app_bundle_id"]
                        .as_str()
                        .unwrap_or("")
                        .to_owned(),
                    app_name: correction.evidence["app_name"]
                        .as_str()
                        .unwrap_or("")
                        .to_owned(),
                    window_title: correction.evidence["window_title"]
                        .as_str()
                        .unwrap_or("")
                        .to_owned(),
                    raw_text: before.to_owned(),
                    final_text: edited.to_owned(),
                    cursor_snippet: String::new(),
                };
                if self.semantic_memory.record_correction(signal, now) {
                    self.persist_semantic_memory();
                    self.emit_semantic_memory_changed();
                    if self.semantic_memory.should_schedule_digest(now) && self.key_present() {
                        self.schedule_semantic_memory_digest();
                    }
                }
            }
        }
        if !self.learning_allowed(&correction.evidence) {
            return Ok(());
        }
        ensure!(
            self.observation_writes < 16,
            "observation storage queue is full"
        );
        let before_write = self.options.observation_write_hook.clone();
        self.queue_learning(
            move |store, _| {
                if let Some(hook) = before_write {
                    hook();
                }
                store.enqueue(&correction.candidates, now())?;
                Ok(Self::learning_data(store, None, "observation"))
            },
            |state, result| {
                state.observation_writes -= 1;
                if !state.shutdown.is_cancelled() {
                    state.schedule_learning(Duration::ZERO);
                }
                state.learning_changed(result?);
                Ok(())
            },
        )?;
        self.observation_writes += 1;
        Ok(())
    }

    fn icloud_sync_enabled(&self) -> bool {
        self.config.config.get("icloud_sync.enabled") == true
    }

    fn icloud_sync_public_view(&self) -> Value {
        if !self.icloud_sync_enabled() {
            return json!({
                "enabled": false,
                "available": true,
                "status": "disabled",
                "device_count": 0,
                "last_synced_at": null,
                "pending_downloads": 0,
                "last_error": self.icloud_sync_status.last_error
            });
        }
        json!({
            "enabled": true,
            "available": self.icloud_sync_status.available,
            "status": self.icloud_sync_status.status,
            "device_count": self.icloud_sync_status.device_count,
            "last_synced_at": self.icloud_sync_status.last_synced_at,
            "pending_downloads": self.icloud_sync_status.pending_downloads,
            "last_error": self.icloud_sync_status.last_error
        })
    }

    fn emit_icloud_sync_changed(&self) {
        self.emit("icloud_sync_changed", self.icloud_sync_public_view());
    }

    fn bump_icloud_sync_epoch(&mut self) -> u64 {
        let _guard = self.icloud_write_lock.lock().unwrap();
        self.icloud_sync_epoch = self.icloud_sync_epoch.wrapping_add(1);
        self.icloud_sync_epoch_atomic
            .store(self.icloud_sync_epoch, Ordering::Release);
        self.icloud_sync_epoch
    }

    fn current_excluded_sync_epoch(&self) -> u64 {
        self.excluded_sync_epoch.load(Ordering::Acquire)
    }

    fn bump_excluded_sync_epoch(&self) -> u64 {
        let _guard = self.icloud_write_lock.lock().unwrap();
        self.excluded_sync_epoch
            .fetch_add(1, Ordering::AcqRel)
            .wrapping_add(1)
    }

    fn icloud_ledger_ready_for_edit_recording(&self) -> bool {
        self.icloud_sync_ledger
            .as_ref()
            .is_some_and(|l| l.bootstrapped && !l.recovery_mode)
    }

    fn icloud_ledger_persistable(&self) -> bool {
        self.icloud_sync_ledger.as_ref().is_some_and(|l| {
            !l.recovery_mode && (l.bootstrapped || !l.state.excluded.entries.is_empty())
        })
    }

    fn save_local_icloud_ledger(&mut self) -> Result<()> {
        let Some(ledger) = self.icloud_sync_ledger.as_ref().filter(|l| {
            !l.recovery_mode && (l.bootstrapped || !l.state.excluded.entries.is_empty())
        }) else {
            return Ok(());
        };
        let _guard = self.icloud_write_lock.lock().unwrap();
        ledger.save(&self.options.data_dir)?;
        self.icloud_ledger_dirty = false;
        Ok(())
    }

    fn record_icloud_ledger_save_error(&mut self, err: &anyhow::Error) {
        self.icloud_ledger_dirty = true;
        let message = format!("Failed to persist local iCloud sync ledger: {err}");
        eprintln!("{message}");
        self.icloud_sync_status.last_error = Some(message);
        self.emit_icloud_sync_changed();
    }

    fn advance_hlc_clock(target: &mut crate::sync::HlcClock, other: &crate::sync::HlcClock) {
        if (other.ms, other.counter) > (target.ms, target.counter) {
            target.ms = other.ms;
            target.counter = other.counter;
        }
    }

    fn record_dictionary_deltas_to_ledger(&mut self, deltas: &[(u64, DictionarySyncDelta)]) {
        if !self.icloud_ledger_ready_for_edit_recording() || deltas.is_empty() {
            return;
        }
        let mut max_seq = self.icloud_applied_dict_delta_seq;
        let mut unapplied = Vec::new();
        for (seq, delta) in deltas {
            if *seq > self.icloud_applied_dict_delta_seq {
                max_seq = max_seq.max(*seq);
                unapplied.push(delta.clone());
            }
        }
        if unapplied.is_empty() {
            return;
        }
        let now_ms = unix_now_ms();
        let changed = if let Some(ledger) = self.icloud_sync_ledger.as_mut() {
            apply_dictionary_sync_deltas(
                &mut ledger.state.dictionary,
                &unapplied,
                &self.dictionary.entries,
                &mut ledger.clock,
                now_ms,
            )
        } else {
            false
        };
        if changed || self.icloud_ledger_dirty {
            if changed {
                self.icloud_ledger_rev.fetch_add(1, Ordering::AcqRel);
            }
            match self.save_local_icloud_ledger() {
                Ok(()) => {
                    self.icloud_applied_dict_delta_seq = max_seq;
                    self.icloud_acked_dict_delta_seq
                        .store(max_seq, Ordering::Release);
                }
                Err(err) => {
                    self.record_icloud_ledger_save_error(&err);
                }
            }
        } else {
            self.icloud_applied_dict_delta_seq = max_seq;
            self.icloud_acked_dict_delta_seq
                .store(max_seq, Ordering::Release);
        }
    }

    fn flush_semantic_memory_sync_ops_to_ledger(&mut self) {
        if !self.icloud_ledger_ready_for_edit_recording() {
            return;
        }
        let ops = self.semantic_memory.drain_sync_ops();
        if ops.is_empty() {
            return;
        }
        let now_ms = unix_now_ms();
        let changed = if let Some(ledger) = self.icloud_sync_ledger.as_mut() {
            SemanticMemoryState::apply_ops_to_crdt(
                &ops,
                &mut ledger.state.semantic_memory,
                &mut ledger.clock,
                now_ms,
            )
        } else {
            false
        };
        if changed || self.icloud_ledger_dirty {
            if changed {
                self.icloud_ledger_rev.fetch_add(1, Ordering::AcqRel);
            }
            if let Err(err) = self.save_local_icloud_ledger() {
                self.record_icloud_ledger_save_error(&err);
            }
        }
    }

    fn abort_stale_icloud_sync_for_exclusion_change(&mut self) {
        self.icloud_sync_in_flight = false;
        self.icloud_sync_active_run = None;
        self.icloud_sync_pending = true;
        if self.icloud_sync_enabled() && !self.shutdown.is_cancelled() {
            self.icloud_sync_pending = false;
            self.start_icloud_sync();
        }
    }

    fn abort_icloud_sync_debounce(&mut self) {
        self.icloud_sync_debounce_token = self.icloud_sync_debounce_token.wrapping_add(1);
        self.icloud_sync_debounce_scheduled = false;
        if let Some(timer) = self.icloud_sync_debounce_timer.take() {
            timer.abort();
        }
    }

    fn schedule_icloud_sync_debounced(&mut self) {
        if !self.icloud_sync_enabled() || self.shutdown.is_cancelled() {
            return;
        }
        if self.icloud_sync_in_flight {
            self.icloud_sync_pending = true;
            return;
        }
        if self.icloud_sync_debounce_scheduled {
            return;
        }
        self.icloud_sync_debounce_scheduled = true;
        self.icloud_sync_debounce_token = self.icloud_sync_debounce_token.wrapping_add(1);
        let token = self.icloud_sync_debounce_token;
        let internal = self.internal.clone();
        let shutdown = self.shutdown.child_token();
        self.icloud_sync_debounce_timer = Some(self.tasks.spawn(async move {
            tokio::select! {
                biased;
                _ = shutdown.cancelled() => {},
                _ = tokio::time::sleep(ICLOUD_SYNC_DEBOUNCE) => {
                    let _ = internal.send(Internal::WakeICloudSync(token)).await;
                }
            }
        }));
    }

    fn note_semantic_memory_local_change(&mut self) {
        self.flush_semantic_memory_sync_ops_to_ledger();
        let rev = self.semantic_memory.sync_revision();
        if rev != self.last_semantic_memory_sync_revision {
            self.last_semantic_memory_sync_revision = rev;
            self.schedule_icloud_sync_debounced();
        }
    }

    fn trigger_icloud_sync_rpc(&mut self, reason: &str) -> bool {
        if !self.icloud_sync_enabled() || self.shutdown.is_cancelled() {
            return false;
        }
        if reason == "activate" {
            if self.icloud_sync_in_flight
                || self
                    .icloud_last_completed_at
                    .is_some_and(|at| at.elapsed() < ICLOUD_SYNC_ACTIVATE_INTERVAL)
            {
                return false;
            }
            return self.start_icloud_sync();
        }
        if self.icloud_sync_in_flight {
            self.icloud_sync_pending = true;
            return false;
        }
        self.start_icloud_sync()
    }

    fn start_icloud_sync(&mut self) -> bool {
        if !self.icloud_sync_enabled() || self.shutdown.is_cancelled() {
            return false;
        }
        if self.icloud_sync_in_flight {
            self.icloud_sync_pending = true;
            return false;
        }
        self.abort_icloud_sync_debounce();
        // Eagerly initialize the local sidecar ledger (pure local I/O, never
        // touches iCloud Drive) so exclusion add/remove barriers recorded while
        // Stage 1 is scanning remote devices are never lost.
        if self.icloud_sync_ledger.is_none() {
            match LocalSyncLedger::load_or_init(&self.options.data_dir) {
                Ok(ledger) => {
                    self.icloud_sync_ledger = Some(ledger);
                }
                Err(err) => {
                    self.fail_icloud_sync(err.to_string());
                    return true;
                }
            }
        }
        self.icloud_sync_in_flight = true;
        self.icloud_sync_status.status = "syncing";
        self.icloud_sync_status.last_error = None;
        self.emit_icloud_sync_changed();

        let epoch = self.icloud_sync_epoch;
        let data_dir = self.options.data_dir.clone();
        let cloud_root_override = self.options.icloud_cloud_root.clone();
        let sync_dir_override = self.options.icloud_sync_dir.clone();
        let existing_ledger = self.icloud_sync_ledger.clone();
        let stage1_hook = self.options.icloud_stage1_hook.clone();
        let internal = self.internal.clone();
        let cancel = self.shutdown.child_token();
        let blocking_jobs = self.blocking_jobs.clone();
        self.tasks.spawn(async move {
            let scan_cancel = cancel.clone();
            let result = blocking_jobs
                .spawn_blocking(move || {
                    if scan_cancel.is_cancelled() {
                        return None;
                    }
                    if let Some(hook) = stage1_hook {
                        hook();
                    }
                    if scan_cancel.is_cancelled() {
                        return None;
                    }
                    let ledger = match existing_ledger {
                        Some(ledger) => ledger,
                        None => match LocalSyncLedger::load_or_init(&data_dir) {
                            Ok(ledger) => ledger,
                            Err(err) => return Some(Err(err.to_string())),
                        },
                    };
                    let transport = match (cloud_root_override, sync_dir_override) {
                        (Some(cloud_root), Some(sync_root)) => {
                            DeviceFileTransport::with_cloud_and_sync_root(cloud_root, sync_root)
                        }
                        (_, Some(dir)) => DeviceFileTransport::with_root(dir),
                        (Some(cloud_root), None) => {
                            let sync_root = cloud_root.join("Vocal More").join("sync");
                            DeviceFileTransport::with_cloud_and_sync_root(cloud_root, sync_root)
                        }
                        (None, None) => DeviceFileTransport::default_icloud(),
                    };
                    let scan = transport.read_remote_devices(&ledger.device_id);
                    Some(Ok((Box::new(ledger), transport, scan)))
                })
                .await
                .unwrap_or_else(|err| Some(Err(err.to_string())));
            let Some(result) = result else {
                return;
            };
            tokio::select! {
                biased;
                _ = cancel.cancelled() => {},
                _ = internal.send(Internal::ICloudScanFinished { epoch, result }) => {},
            }
        });
        true
    }

    fn fail_icloud_sync(&mut self, message: String) {
        self.icloud_sync_in_flight = false;
        self.icloud_sync_pending = false;
        self.icloud_sync_active_run = None;
        self.icloud_sync_status.status = "error";
        self.icloud_sync_status.last_error = Some(message);
        self.emit_icloud_sync_changed();
    }

    fn handle_icloud_scan_finished(
        &mut self,
        epoch: u64,
        result: std::result::Result<
            (Box<LocalSyncLedger>, DeviceFileTransport, RemoteScanResult),
            String,
        >,
    ) {
        if epoch != self.icloud_sync_epoch
            || !self.icloud_sync_enabled()
            || self.shutdown.is_cancelled()
        {
            return;
        }
        let (ledger_box, transport, scan) = match result {
            Ok(tuple) => tuple,
            Err(message) => {
                self.fail_icloud_sync(message);
                return;
            }
        };
        let mut ledger = match self.icloud_sync_ledger.clone() {
            Some(current) => current,
            None => {
                let loaded = *ledger_box;
                self.icloud_sync_ledger = Some(loaded.clone());
                loaded
            }
        };

        let (remote_docs, pending_downloads, total_remote_valid) = match scan {
            RemoteScanResult::Unavailable => {
                self.icloud_sync_in_flight = false;
                self.icloud_sync_pending = false;
                self.icloud_sync_active_run = None;
                self.icloud_sync_status.available = false;
                self.icloud_sync_status.status = "unavailable";
                self.icloud_sync_status.device_count = 0;
                self.icloud_sync_status.pending_downloads = 0;
                self.icloud_sync_status.last_error = None;
                self.emit_icloud_sync_changed();
                return;
            }
            RemoteScanResult::PermissionDenied => {
                self.icloud_sync_in_flight = false;
                self.icloud_sync_pending = false;
                self.icloud_sync_active_run = None;
                self.icloud_sync_status.available = false;
                self.icloud_sync_status.status = "permission_denied";
                self.icloud_sync_status.device_count = 0;
                self.icloud_sync_status.pending_downloads = 0;
                self.icloud_sync_status.last_error = None;
                self.emit_icloud_sync_changed();
                return;
            }
            RemoteScanResult::Ok {
                documents,
                pending_downloads,
                skipped_malformed: _,
                total_device_files: _,
            } => {
                let total_remote_valid = documents.len();
                (documents, pending_downloads, total_remote_valid)
            }
        };

        self.icloud_sync_status.available = true;

        // Stage 2: Actor-side privacy exclusion-first rebase.
        let now_ms = unix_now_ms();
        let now_secs = now_ms / 1000;
        let excluded_epoch = self.current_excluded_sync_epoch();
        let is_bootstrap = !ledger.bootstrapped || ledger.recovery_mode;
        let local_excluded = self.excluded_bundle_ids();

        for remote in &remote_docs {
            if let Some(stamp) = remote.excluded.max_stamp() {
                ledger.clock.observe(stamp, now_ms);
            }
            ledger.state.excluded.merge(&remote.excluded);
        }
        if is_bootstrap {
            ledger.state.excluded.reconcile_local_bundle_ids(
                &local_excluded,
                true,
                &mut ledger.clock,
                now_ms,
            );
        }

        let merged_excluded = ledger.state.excluded.active_bundle_ids();
        let current_excluded_normalized: Vec<String> = local_excluded
            .iter()
            .filter_map(|id| semantic_memory::normalize_bundle_id(id))
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();

        let excluded_config_changed = current_excluded_normalized != merged_excluded;
        let run = ActiveICloudSyncRun {
            epoch,
            excluded_epoch,
            ledger,
            transport,
            is_bootstrap,
            excluded_config_changed,
            remote_docs,
            pending_downloads,
            total_remote_valid,
            now_ms,
            now_secs,
        };

        if excluded_config_changed {
            let merged_value = json!(merged_excluded);
            let mutation: ConfigMutation = Arc::new(move |base| {
                let mut next = base.clone();
                next.apply_update("dictionary_learning.excluded_bundle_ids", &merged_value)?;
                Ok(next)
            });
            let receipt = match self.enqueue_config_mutation(mutation) {
                Ok(receipt) => receipt,
                Err(error) => {
                    self.fail_icloud_sync(format!("failed to apply synced excluded apps: {error}"));
                    return;
                }
            };
            self.icloud_sync_active_run = Some(run);
            self.icloud_applying_config_sync = true;
            self.config_changed();
            self.icloud_applying_config_sync = false;

            let internal = self.internal.clone();
            let cancel = self.shutdown.child_token();
            self.tasks.spawn(async move {
                let persisted = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => return,
                    res = receipt => match res {
                        Ok(Ok(_durability)) => Ok(()),
                        Ok(Err(error)) => Err(error.to_string()),
                        Err(_) => Err("configuration writer stopped".into()),
                    }
                };
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => {},
                    _ = internal.send(Internal::ICloudConfigSaved { epoch, result: persisted }) => {},
                }
            });
            return;
        }

        let mut effective_excluded_updated = false;
        if let Some(saved) = self.icloud_sync_ledger.as_mut() {
            let merged = saved.state.excluded.merge(&run.ledger.state.excluded);
            if merged {
                effective_excluded_updated = true;
                if saved.bootstrapped && !saved.recovery_mode {
                    self.icloud_ledger_dirty = true;
                }
            }
            Self::advance_hlc_clock(&mut saved.clock, &run.ledger.clock);
        }
        if effective_excluded_updated {
            self.apply_merged_effective_exclusions();
        }
        self.run_icloud_stage3_dictionary(run);
    }

    fn apply_merged_effective_exclusions(&mut self) {
        self.effective_excluded_rev += 1;
        let effective_excluded = self.effective_excluded_bundle_ids_sorted();
        self.emit(
            "effective_excluded_changed",
            json!({
                "bundle_ids": effective_excluded,
                "effective_excluded_rev": self.effective_excluded_rev,
            }),
        );
        let (purged_excluded, _) =
            self.enforce_excluded_privacy_cleanup(&effective_excluded, true, true);
        if purged_excluded {
            self.last_semantic_memory_sync_revision = self.semantic_memory.sync_revision();
            self.emit_semantic_memory_changed();
        }
    }

    fn handle_icloud_config_saved(&mut self, epoch: u64, result: std::result::Result<(), String>) {
        if epoch != self.icloud_sync_epoch
            || !self.icloud_sync_enabled()
            || self.shutdown.is_cancelled()
        {
            return;
        }
        let Some(run) = self.icloud_sync_active_run.take() else {
            return;
        };
        if run.epoch != epoch {
            return;
        }
        if let Err(error) = result {
            self.fail_icloud_sync(format!("failed to persist synced excluded apps: {error}"));
            return;
        }
        if run.excluded_epoch != self.current_excluded_sync_epoch() {
            self.abort_stale_icloud_sync_for_exclusion_change();
            return;
        }
        let mut effective_excluded_updated = false;
        if let Some(saved) = self.icloud_sync_ledger.as_mut() {
            let merged = saved.state.excluded.merge(&run.ledger.state.excluded);
            if merged {
                effective_excluded_updated = true;
                if saved.bootstrapped && !saved.recovery_mode {
                    self.icloud_ledger_dirty = true;
                }
            }
            Self::advance_hlc_clock(&mut saved.clock, &run.ledger.clock);
        }
        if effective_excluded_updated {
            self.apply_merged_effective_exclusions();
        }
        self.run_icloud_stage3_dictionary(run);
    }

    fn run_icloud_stage3_dictionary(&mut self, run: ActiveICloudSyncRun) {
        if run.excluded_epoch != self.current_excluded_sync_epoch() {
            self.abort_stale_icloud_sync_for_exclusion_change();
            return;
        }
        let mut remote_dict = DictionaryCrdt::default();
        for doc in &run.remote_docs {
            remote_dict.merge(&doc.dictionary);
        }
        let local_crdt = self
            .icloud_sync_ledger
            .as_ref()
            .map(|l| l.state.dictionary.clone())
            .unwrap_or_else(|| run.ledger.state.dictionary.clone());
        let clock = self
            .icloud_sync_ledger
            .as_ref()
            .map(|l| l.clock.clone())
            .unwrap_or_else(|| run.ledger.clock.clone());
        let is_bootstrap = run.is_bootstrap;
        let discard_pending_deltas = is_bootstrap;
        let applied_delta_seq = self.icloud_applied_dict_delta_seq;
        let now_ms = run.now_ms;
        let epoch = run.epoch;
        let stage3_hook = self.options.icloud_stage3_hook.clone();

        self.icloud_sync_active_run = Some(run);
        if let Err(error) = self.queue_learning(
            move |store, dictionary| {
                if let Some(hook) = stage3_hook {
                    hook();
                }
                learning_store::reconcile_dictionary_sync(
                    store,
                    dictionary,
                    local_crdt,
                    remote_dict,
                    is_bootstrap,
                    discard_pending_deltas,
                    applied_delta_seq,
                    clock,
                    now_ms,
                )
            },
            move |state, result| {
                state.handle_icloud_dict_reconciled(epoch, result);
                Ok(())
            },
        ) {
            self.fail_icloud_sync(format!("dictionary sync worker unavailable: {error}"));
        }
    }

    fn handle_icloud_dict_reconciled(
        &mut self,
        epoch: u64,
        result: Result<learning_store::DictionarySyncOutcome>,
    ) {
        let stale = epoch != self.icloud_sync_epoch
            || !self.icloud_sync_enabled()
            || self.shutdown.is_cancelled();
        if stale {
            if let Ok(outcome) = result {
                if self.icloud_ledger_ready_for_edit_recording()
                    && (outcome.crdt_changed || self.icloud_ledger_dirty)
                    && let Some(saved) = self.icloud_sync_ledger.as_mut()
                {
                    saved.state.dictionary.merge(&outcome.crdt);
                    Self::advance_hlc_clock(&mut saved.clock, &outcome.clock);
                    if outcome.crdt_changed {
                        self.icloud_ledger_rev.fetch_add(1, Ordering::AcqRel);
                    }
                    match self.save_local_icloud_ledger() {
                        Ok(()) => {
                            self.icloud_applied_dict_delta_seq = self
                                .icloud_applied_dict_delta_seq
                                .max(outcome.applied_through_seq);
                            self.icloud_acked_dict_delta_seq
                                .store(self.icloud_applied_dict_delta_seq, Ordering::Release);
                        }
                        Err(err) => {
                            self.record_icloud_ledger_save_error(&err);
                        }
                    }
                } else if !self.icloud_ledger_dirty {
                    self.icloud_applied_dict_delta_seq = self
                        .icloud_applied_dict_delta_seq
                        .max(outcome.applied_through_seq);
                    self.icloud_acked_dict_delta_seq
                        .store(self.icloud_applied_dict_delta_seq, Ordering::Release);
                }
                if outcome.local_changed {
                    self.dictionary = outcome.snapshot;
                    self.learning_snapshot_revision += 1;
                    self.emit(
                        "dictionary_changed",
                        json!(self.dictionary.entries.as_ref()),
                    );
                }
            }
            return;
        }

        let Some(mut run) = self.icloud_sync_active_run.take() else {
            return;
        };
        if run.epoch != epoch {
            return;
        }
        let outcome = match result {
            Ok(outcome) => outcome,
            Err(error) => {
                self.fail_icloud_sync(format!("dictionary sync failed: {error}"));
                return;
            }
        };

        let mut dict_crdt_changed = outcome.crdt_changed;
        let is_bootstrapped_ledger = self
            .icloud_sync_ledger
            .as_ref()
            .is_some_and(|l| l.bootstrapped && !l.recovery_mode);
        if let Some(saved) = self.icloud_sync_ledger.as_mut() {
            dict_crdt_changed |= saved.state.dictionary.merge(&outcome.crdt);
            Self::advance_hlc_clock(&mut saved.clock, &outcome.clock);
            run.ledger.state.dictionary = saved.state.dictionary.clone();
            run.ledger.clock = saved.clock.clone();
        } else {
            run.ledger.state.dictionary = outcome.crdt;
            run.ledger.clock = outcome.clock;
        }
        if outcome.local_changed {
            self.dictionary = outcome.snapshot;
            self.learning_snapshot_revision += 1;
            self.emit(
                "dictionary_changed",
                json!(self.dictionary.entries.as_ref()),
            );
            if !self.options.endpoints.fixture {
                self.schedule_embedding_sync(Vec::new());
            }
        }
        if is_bootstrapped_ledger {
            if dict_crdt_changed {
                self.icloud_ledger_dirty = true;
                self.icloud_ledger_rev.fetch_add(1, Ordering::AcqRel);
            }
            if self.icloud_ledger_dirty
                || outcome.applied_through_seq > self.icloud_applied_dict_delta_seq
            {
                match self.save_local_icloud_ledger() {
                    Ok(()) => {
                        self.icloud_applied_dict_delta_seq = self
                            .icloud_applied_dict_delta_seq
                            .max(outcome.applied_through_seq);
                        self.icloud_acked_dict_delta_seq
                            .store(self.icloud_applied_dict_delta_seq, Ordering::Release);
                    }
                    Err(err) => {
                        self.record_icloud_ledger_save_error(&err);
                        self.fail_icloud_sync(format!(
                            "Failed to persist local iCloud sync ledger: {err}"
                        ));
                        return;
                    }
                }
            }
        } else {
            self.icloud_applied_dict_delta_seq = self
                .icloud_applied_dict_delta_seq
                .max(outcome.applied_through_seq);
            self.icloud_acked_dict_delta_seq
                .store(self.icloud_applied_dict_delta_seq, Ordering::Release);
        }

        if run.excluded_epoch != self.current_excluded_sync_epoch() {
            self.abort_stale_icloud_sync_for_exclusion_change();
            return;
        }

        self.run_icloud_stage4_semantic_memory(run);
    }

    fn run_icloud_stage4_semantic_memory(&mut self, mut run: ActiveICloudSyncRun) {
        if run.excluded_epoch != self.current_excluded_sync_epoch() {
            self.abort_stale_icloud_sync_for_exclusion_change();
            return;
        }

        if let Some(saved) = self.icloud_sync_ledger.as_ref() {
            run.ledger.state.excluded.merge(&saved.state.excluded);
            run.ledger.state.dictionary.merge(&saved.state.dictionary);
            run.ledger
                .state
                .semantic_memory
                .merge(&saved.state.semantic_memory);
            Self::advance_hlc_clock(&mut run.ledger.clock, &saved.clock);
        }

        if self.semantic_memory.is_read_only_future_schema() {
            for remote in &run.remote_docs {
                if let Some(stamp) = remote.semantic_memory.max_stamp() {
                    run.ledger.clock.observe(stamp, run.now_ms);
                }
                run.ledger
                    .state
                    .semantic_memory
                    .merge_with_excluded(&remote.semantic_memory, Some(&run.ledger.state.excluded));
            }
            run.ledger
                .state
                .semantic_memory
                .purge_excluded_deterministic(&run.ledger.state.excluded);
            if let Some(saved) = self.icloud_sync_ledger.as_mut() {
                saved.state.semantic_memory = run.ledger.state.semantic_memory.clone();
                Self::advance_hlc_clock(&mut saved.clock, &run.ledger.clock);
                saved.bootstrapped = true;
                saved.recovery_mode = false;
                self.icloud_ledger_dirty = true;
            }
            self.icloud_ledger_rev.fetch_add(1, Ordering::AcqRel);
            self.run_icloud_stage5_push(run);
            return;
        }

        let previous_sm = self.semantic_memory.clone();
        let ops = self.semantic_memory.drain_sync_ops();
        if !run.is_bootstrap {
            SemanticMemoryState::apply_ops_to_crdt(
                &ops,
                &mut run.ledger.state.semantic_memory,
                &mut run.ledger.clock,
                run.now_ms,
            );
        }
        for remote in &run.remote_docs {
            if let Some(stamp) = remote.semantic_memory.max_stamp() {
                run.ledger.clock.observe(stamp, run.now_ms);
            }
            run.ledger
                .state
                .semantic_memory
                .merge_with_excluded(&remote.semantic_memory, Some(&run.ledger.state.excluded));
        }
        if run.is_bootstrap {
            self.semantic_memory.seed_crdt_bootstrap(
                &mut run.ledger.state.semantic_memory,
                &mut run.ledger.clock,
                run.now_ms,
            );
        }
        run.ledger
            .state
            .semantic_memory
            .purge_excluded_deterministic(&run.ledger.state.excluded);

        let projected = run
            .ledger
            .state
            .semantic_memory
            .project_semantic_memory(&run.ledger.state.excluded);
        let excluded_lower = run.ledger.state.excluded.all_active_bundle_ids_lower();
        let sm_changed =
            self.semantic_memory
                .apply_synced_projection(&projected, &excluded_lower, run.now_secs);

        if (sm_changed || run.excluded_config_changed)
            && let Err(error) = self.save_semantic_memory_sync()
        {
            self.semantic_memory = previous_sm;
            self.fail_icloud_sync(format!("semantic memory save failed: {error}"));
            return;
        }
        if sm_changed {
            if let Some(cancel) = &self.semantic_memory_cancel {
                cancel.cancel();
            }
            let shrunk = self.semantic_memory.long_term.len() < previous_sm.long_term.len()
                || self.semantic_memory.apps.len() < previous_sm.apps.len();
            if shrunk {
                self.invalidate_embeddings();
            }
            if !self.options.endpoints.fixture {
                self.schedule_embedding_sync(Vec::new());
            }
            self.emit_semantic_memory_changed();
        }
        self.last_semantic_memory_sync_revision = self.semantic_memory.sync_revision();

        if let Some(saved) = self.icloud_sync_ledger.as_mut() {
            saved.state.excluded = run.ledger.state.excluded.clone();
            saved.state.dictionary = run.ledger.state.dictionary.clone();
            saved.state.semantic_memory = run.ledger.state.semantic_memory.clone();
            Self::advance_hlc_clock(&mut saved.clock, &run.ledger.clock);
            saved.bootstrapped = true;
            saved.recovery_mode = false;
            saved.state.schema_version = SYNC_SCHEMA_VERSION;
            saved.state.device_id = saved.device_id.clone();
            self.icloud_ledger_dirty = true;
        }
        self.icloud_ledger_rev.fetch_add(1, Ordering::AcqRel);

        self.run_icloud_stage5_push(run);
    }

    fn run_icloud_stage5_push(&mut self, mut run: ActiveICloudSyncRun) {
        if run.excluded_epoch != self.current_excluded_sync_epoch() {
            self.abort_stale_icloud_sync_for_exclusion_change();
            return;
        }

        run.ledger.bootstrapped = true;
        run.ledger.recovery_mode = false;
        run.ledger.state.schema_version = SYNC_SCHEMA_VERSION;
        run.ledger.state.device_id = run.ledger.device_id.clone();

        let epoch = run.epoch;
        let expected_excluded_epoch = run.excluded_epoch;
        let push_ledger_rev = self.icloud_ledger_rev.load(Ordering::Acquire);
        let mut ledger = self.icloud_sync_ledger.clone().unwrap_or(run.ledger);
        ledger.bootstrapped = true;
        ledger.recovery_mode = false;
        ledger.state.schema_version = SYNC_SCHEMA_VERSION;
        ledger.state.device_id = ledger.device_id.clone();

        let transport = run.transport;
        let data_dir = self.options.data_dir.clone();
        let now_secs = run.now_secs;
        let pending_downloads = run.pending_downloads;
        let total_remote_valid = run.total_remote_valid;
        let internal = self.internal.clone();
        let cancel = self.shutdown.child_token();
        let blocking_jobs = self.blocking_jobs.clone();
        let write_lock = self.icloud_write_lock.clone();
        let epoch_atomic = self.icloud_sync_epoch_atomic.clone();
        let excluded_epoch_atomic = self.excluded_sync_epoch.clone();
        let ledger_rev = self.icloud_ledger_rev.clone();
        let stage5_hook = self.options.icloud_stage5_before_write_hook.clone();

        self.tasks.spawn(async move {
            let push_cancel = cancel.clone();
            let result = blocking_jobs
                .spawn_blocking(move || {
                    if push_cancel.is_cancelled() || epoch_atomic.load(Ordering::Acquire) != epoch {
                        return None;
                    }
                    if excluded_epoch_atomic.load(Ordering::Acquire) != expected_excluded_epoch {
                        return Some((
                            Box::new(ledger),
                            ICloudPushOutcome::AbortedForExclusionChange,
                        ));
                    }
                    if let Some(hook) = stage5_hook {
                        hook(epoch);
                    }
                    if push_cancel.is_cancelled() || epoch_atomic.load(Ordering::Acquire) != epoch {
                        return None;
                    }
                    if excluded_epoch_atomic.load(Ordering::Acquire) != expected_excluded_epoch {
                        return Some((
                            Box::new(ledger),
                            ICloudPushOutcome::AbortedForExclusionChange,
                        ));
                    }
                    let can_commit = || {
                        !push_cancel.is_cancelled()
                            && epoch_atomic.load(Ordering::Acquire) == epoch
                            && excluded_epoch_atomic.load(Ordering::Acquire)
                                == expected_excluded_epoch
                    };
                    let write_result = (|| -> Result<OwnDeviceWriteOutcome> {
                        let sanitized = ledger.state.sanitize_for_upload();
                        let (_, pre_hash) = document_sha256(&sanitized)?;
                        if ledger.last_published_hash.as_deref() == Some(pre_hash.as_str()) {
                            return transport.write_own_device_checked(
                                &ledger.state,
                                ledger.last_published_hash.as_deref(),
                                &write_lock,
                                can_commit,
                            );
                        }
                        let mut doc_to_write = ledger.state.clone();
                        doc_to_write.updated_at = now_secs.max(doc_to_write.updated_at);
                        let outcome = transport.write_own_device_checked(
                            &doc_to_write,
                            ledger.last_published_hash.as_deref(),
                            &write_lock,
                            can_commit,
                        )?;
                        if let OwnDeviceWriteOutcome::Written(new_hash) = &outcome {
                            ledger.state.updated_at = doc_to_write.updated_at;
                            ledger.last_published_hash = Some(new_hash.clone());
                        }
                        Ok(outcome)
                    })();

                    if push_cancel.is_cancelled() || epoch_atomic.load(Ordering::Acquire) != epoch {
                        return None;
                    }

                    let outcome = match write_result {
                        Ok(OwnDeviceWriteOutcome::Aborted) => {
                            ICloudPushOutcome::AbortedForExclusionChange
                        }
                        Ok(
                            OwnDeviceWriteOutcome::Written(_) | OwnDeviceWriteOutcome::Unchanged,
                        ) => {
                            ledger.last_synced_at = Some(now_secs);
                            let _save_guard = write_lock.lock().unwrap();
                            if ledger_rev.load(Ordering::Acquire) == push_ledger_rev {
                                match ledger.save(&data_dir) {
                                    Ok(()) => ICloudPushOutcome::Synced,
                                    Err(err) => ICloudPushOutcome::Error(err.to_string()),
                                }
                            } else {
                                ICloudPushOutcome::Synced
                            }
                        }
                        Err(err) => {
                            let is_perm_denied =
                                err.downcast_ref::<std::io::Error>().is_some_and(|io_err| {
                                    io_err.kind() == std::io::ErrorKind::PermissionDenied
                                });
                            // Persist already-reconciled CRDT baseline without advancing
                            // last_published_hash so drained local ops are not lost.
                            let _save_guard = write_lock.lock().unwrap();
                            if ledger_rev.load(Ordering::Acquire) == push_ledger_rev {
                                let _ = ledger.save(&data_dir);
                            }
                            if is_perm_denied {
                                ICloudPushOutcome::PermissionDenied
                            } else {
                                ICloudPushOutcome::Error(err.to_string())
                            }
                        }
                    };
                    Some((Box::new(ledger), outcome))
                })
                .await
                .ok()
                .flatten();

            let Some((ledger, outcome)) = result else {
                return;
            };
            tokio::select! {
                biased;
                _ = cancel.cancelled() => {},
                _ = internal.send(Internal::ICloudPushFinished(ICloudPushFinishedPayload {
                    epoch,
                    expected_excluded_epoch,
                    push_ledger_rev,
                    ledger,
                    pending_downloads,
                    total_remote_valid,
                    outcome,
                })) => {},
            }
        });
    }

    fn handle_icloud_push_finished(&mut self, payload: ICloudPushFinishedPayload) {
        let ICloudPushFinishedPayload {
            epoch,
            expected_excluded_epoch,
            push_ledger_rev,
            ledger,
            pending_downloads,
            total_remote_valid,
            outcome,
        } = payload;
        let ledger = *ledger;
        if epoch != self.icloud_sync_epoch
            || !self.icloud_sync_enabled()
            || self.shutdown.is_cancelled()
        {
            return;
        }
        if matches!(outcome, ICloudPushOutcome::AbortedForExclusionChange) {
            self.abort_stale_icloud_sync_for_exclusion_change();
            return;
        }
        let newer_local_edits = self.icloud_ledger_rev.load(Ordering::Acquire) != push_ledger_rev;
        let excluded_changed_during_push =
            self.current_excluded_sync_epoch() != expected_excluded_epoch;
        let mut local_save_error: Option<String> = None;
        if let Some(current) = self.icloud_sync_ledger.as_mut() {
            current.bootstrapped = true;
            current.recovery_mode = false;
            current.last_published_hash = ledger.last_published_hash;
            current.last_synced_at = ledger.last_synced_at;
            current.state.updated_at = current.state.updated_at.max(ledger.state.updated_at);
            if newer_local_edits || self.icloud_ledger_dirty {
                if let Err(err) = self.save_local_icloud_ledger() {
                    self.icloud_ledger_dirty = true;
                    let msg = format!("Failed to persist local iCloud sync ledger: {err}");
                    eprintln!("{msg}");
                    local_save_error = Some(msg);
                }
                if newer_local_edits {
                    self.icloud_sync_pending = true;
                }
            } else if matches!(outcome, ICloudPushOutcome::Synced) {
                self.icloud_ledger_dirty = false;
            }
        } else {
            self.icloud_sync_ledger = Some(ledger);
            if matches!(outcome, ICloudPushOutcome::Synced) {
                self.icloud_ledger_dirty = false;
            }
        }
        if excluded_changed_during_push {
            self.icloud_sync_pending = true;
        }
        self.icloud_sync_in_flight = false;

        match outcome {
            ICloudPushOutcome::Synced => {
                self.icloud_last_completed_at = Some(Instant::now());
                self.icloud_sync_status.available = true;
                self.icloud_sync_status.device_count = total_remote_valid + 1;
                self.icloud_sync_status.last_synced_at = self
                    .icloud_sync_ledger
                    .as_ref()
                    .and_then(|l| l.last_synced_at);
                self.icloud_sync_status.pending_downloads = pending_downloads;
                self.icloud_sync_status.last_error = local_save_error;
                if std::mem::take(&mut self.icloud_sync_pending) {
                    self.start_icloud_sync();
                } else {
                    self.icloud_sync_status.status = if pending_downloads > 0 {
                        "downloading"
                    } else {
                        "synced"
                    };
                    self.emit_icloud_sync_changed();
                }
            }
            ICloudPushOutcome::AbortedForExclusionChange => unreachable!(),
            ICloudPushOutcome::PermissionDenied => {
                self.icloud_sync_status.available = false;
                self.icloud_sync_status.status = "permission_denied";
                self.icloud_sync_status.pending_downloads = 0;
                self.icloud_sync_status.last_error = local_save_error;
                self.icloud_sync_pending = false;
                self.emit_icloud_sync_changed();
            }
            ICloudPushOutcome::Error(message) => {
                self.icloud_ledger_dirty = true;
                self.icloud_sync_status.status = "error";
                self.icloud_sync_status.last_error = Some(message);
                self.icloud_sync_pending = false;
                self.emit_icloud_sync_changed();
            }
        }
    }

    fn always_on_enabled(&self) -> bool {
        self.config.config.get("always_on.enabled") == true
    }

    fn always_on_policy(&self) -> RetentionPolicy {
        always_on_policy_from_config(&self.config.config)
    }

    fn always_on_preroll_ms(&self) -> u64 {
        self.config
            .config
            .get("always_on.preroll_ms")
            .as_u64()
            .unwrap_or(150)
            .min(500)
    }

    fn always_on_audio_sig(&self) -> Value {
        always_on_audio_sig_from_config(&self.config.config)
    }

    fn always_on_runtime_config(&self) -> AlwaysOnRuntimeConfig {
        let devices = self.devices().unwrap_or(json!([]));
        let selected = self.config.config.get("audio.input_device");
        let device = select_input_device(&devices, selected);
        let device_name = device
            .and_then(|d| d["name"].as_str())
            .unwrap_or("")
            .to_owned();
        let bluetooth_advisory = device
            .and_then(|d| d["transport"].as_str())
            .is_some_and(|t| t.to_ascii_lowercase().contains("bluetooth"));
        AlwaysOnRuntimeConfig {
            source: self.native_source(),
            device_name,
            bluetooth_advisory,
            policy: self.always_on_policy(),
            preroll_ms: self.always_on_preroll_ms(),
        }
    }

    fn ensure_always_on_controller(&mut self) -> Result<&AlwaysOnController> {
        if self.always_on.is_none() {
            let factory: Arc<dyn CaptureFactory> = self
                .options
                .always_on_capture_factory
                .clone()
                .unwrap_or_else(|| NativeCaptureFactory::new(self.options.native.clone()));
            let controller = AlwaysOnController::open(
                &self.options.data_dir,
                factory,
                self.options.always_on_backoff_ms.clone(),
            )?;
            let mut rx = controller.subscribe_events();
            let internal = self.internal.clone();
            let cancel = self.shutdown.child_token();
            self.tasks.spawn(async move {
                loop {
                    tokio::select! {
                        biased;
                        _ = cancel.cancelled() => break,
                        event = rx.recv() => {
                            match event {
                                Ok(ev) => {
                                    let _ = internal.try_send(Internal::AlwaysOnTimeline(ev));
                                }
                                Err(broadcast::error::RecvError::Lagged(_)) => {}
                                Err(broadcast::error::RecvError::Closed) => break,
                            }
                        }
                    }
                }
            });
            self.always_on = Some(controller);
        }
        Ok(self.always_on.as_ref().unwrap())
    }

    fn always_on_public_view(&self) -> Value {
        if let Some(controller) = &self.always_on {
            always_on::public_status_json(&controller.status())
        } else {
            let mut status = always_on::AlwaysOnStatus {
                enabled: self.always_on_enabled(),
                retention: self.always_on_policy(),
                preroll_ms: self.always_on_preroll_ms(),
                ..Default::default()
            };
            if self.standby_lifecycle == StandbyLifecycle::Suspended && status.enabled {
                status.state = AlwaysOnState::Suspended;
                status.suspended = true;
            }
            always_on::public_status_json(&status)
        }
    }

    fn emit_always_on_changed(&self) {
        self.emit("always_on_changed", self.always_on_public_view());
    }

    fn detach_active_always_on_mark(&mut self) {
        let Some(mark) = self
            .active
            .as_mut()
            .and_then(|active| active.always_on_mark.as_mut())
        else {
            return;
        };
        if mark.detached {
            return;
        }
        mark.detached = true;
        mark.tap_stop.cancel();
        let mark_id = mark.mark_id;
        let now_ms = always_on::unix_now_ms();
        mark.end_unix_ms = Some(now_ms.max(mark.start_unix_ms));
        if let Some(controller) = &self.always_on {
            controller.end_mark_nonblocking(mark_id);
        }
    }

    async fn reconcile_always_on(&mut self) {
        let enabled = self.always_on_enabled();
        let policy = self.always_on_policy();
        let preroll_ms = self.always_on_preroll_ms();
        let audio_sig = self.always_on_audio_sig();
        let enabled_changed = enabled != self.last_always_on_enabled;
        let audio_sig_changed = audio_sig != self.last_always_on_audio_sig;
        self.last_always_on_enabled = enabled;
        self.last_always_on_policy = policy;
        self.last_always_on_preroll_ms = preroll_ms;
        self.last_always_on_audio_sig = audio_sig;

        if !enabled {
            if let Some(controller) = &self.always_on {
                let _ = controller.disable().await;
            }
            self.always_on_paused_for_mic_test = false;
            self.prepare_audio(false);
            self.emit_always_on_changed();
            return;
        }

        if let Some(native) = &self.options.native {
            let _ = native.release_standby();
        }
        let cfg = self.always_on_runtime_config();
        let suspended = self.standby_lifecycle == StandbyLifecycle::Suspended;
        if let Err(error) = self.ensure_always_on_controller() {
            self.emit(
                "error",
                json!({"message": format!("Always-On initialization failed: {error}")}),
            );
            return;
        }
        let controller = self.always_on.as_ref().unwrap();
        let current = controller.status();
        if suspended {
            let _ = controller.suspend().await;
        } else if enabled_changed || current.state == AlwaysOnState::Disabled {
            if let Err(error) = controller.enable(cfg).await
                && error
                    .to_string()
                    .contains("Microphone permission is required")
            {
                self.emit(
                    "microphone_permission_required",
                    json!({"retry_after_grant": false}),
                );
            }
        } else if current.state == AlwaysOnState::Paused
            && current.pause_reason.as_deref() == Some("microphone_test")
            && self.active.is_none()
        {
            let _ = controller.resume(cfg).await;
        } else {
            let _ = controller.reconfigure(cfg, audio_sig_changed).await;
        }
        self.emit_always_on_changed();
    }

    async fn always_on_pause_rpc(&mut self) -> Result<Value> {
        if let Some(controller) = &self.always_on {
            let status = controller.pause("user", true).await?;
            self.emit_always_on_changed();
            return Ok(always_on::public_status_json(&status));
        }
        Ok(self.always_on_public_view())
    }

    async fn always_on_resume_rpc(&mut self) -> Result<Value> {
        if !self.always_on_enabled() {
            self.config
                .config
                .apply_update("always_on.enabled", &json!(true))?;
            self.last_always_on_enabled = true;
        }
        if let Some(native) = &self.options.native {
            let _ = native.release_standby();
        }
        let cfg = self.always_on_runtime_config();
        self.ensure_always_on_controller()?;
        let status = self.always_on.as_ref().unwrap().resume(cfg).await?;
        self.emit_always_on_changed();
        Ok(always_on::public_status_json(&status))
    }

    async fn always_on_stop_rpc(&mut self) -> Result<Value> {
        self.config
            .config
            .apply_update("always_on.enabled", &json!(false))?;
        self.last_always_on_enabled = false;
        self.always_on_paused_for_mic_test = false;
        let status = if let Some(controller) = &self.always_on {
            always_on::public_status_json(&controller.disable().await?)
        } else {
            self.always_on_public_view()
        };
        self.prepare_audio(false);
        self.emit_always_on_changed();
        Ok(status)
    }

    async fn always_on_transcribe_range_rpc(&mut self, params: &Value) -> Result<Value> {
        ensure!(self.key_present(), "DashScope API key is missing");
        let start_unix_ms = params
            .get("start_unix_ms")
            .and_then(Value::as_u64)
            .context("start_unix_ms is required")?;
        let end_unix_ms = params
            .get("end_unix_ms")
            .and_then(Value::as_u64)
            .context("end_unix_ms is required")?;
        ensure!(
            end_unix_ms > start_unix_ms,
            "end_unix_ms must be greater than start_unix_ms"
        );
        self.ensure_always_on_controller()?;
        let controller = self.always_on.as_ref().unwrap();
        let slice = controller.extract_pcm_range(start_unix_ms, end_unix_ms)?;
        ensure!(
            slice.pcm.len() >= 3_200,
            "selected time range has less than 100ms of recorded audio"
        );
        let temp_dir = tempfile::tempdir()?;
        let wav_path = temp_dir.path().join("slice.wav");
        controller.write_slice_wav(&slice, &wav_path)?;

        let mut provider = self.provider(params["context"].as_str().unwrap_or(""));
        if let Some(intent) = params["intent"]
            .as_str()
            .filter(|s| ["dictation", "prompt"].contains(s))
        {
            Arc::make_mut(&mut provider.config).apply_update("llm.polish_mode", &json!(intent))?;
        }
        let excluded = self.effective_excluded_bundle_ids_vec();
        let mut span_bundle: Option<String> = None;
        let mut span_app: Option<String> = None;
        let mut span_window: Option<String> = None;
        if let Some(snapshot) = params.get("cursor_context").filter(|v| !v.is_null())
            && !context::snapshot_is_excluded(snapshot, &excluded)
            && let Some(parsed) = context::parse_cursor_context(snapshot, &excluded)
        {
            span_bundle = (!parsed.app_bundle_id.is_empty()).then_some(parsed.app_bundle_id.clone());
            span_app = (!parsed.app_name.is_empty()).then_some(parsed.app_name.clone());
            span_window = (!parsed.window_title.is_empty()).then_some(parsed.window_title.clone());
            provider.set_cursor_context(Some(parsed));
        }
        let file_model = provider.fallback_model();
        let cancel = self.shutdown.child_token();
        let completion = provider
            .transcribe_file(&wav_path, &file_model, &cancel, None)
            .await?;
        let raw_text = completion.text.trim().to_owned();
        let normalized = provider.compiled_dict.normalize(&raw_text);
        let mut polished_text = None;
        if provider.needs_second_stage_polish() && !normalized.trim().is_empty() {
            let prepared = provider.resolve_prepared_context();
            let (cursor_before, cursor_after, cursor_selected) = prepared
                .snapshot
                .as_ref()
                .map(|s| {
                    (
                        s.cursor.before_cursor.as_str(),
                        s.cursor.after_cursor.as_str(),
                        s.cursor.selected_text.as_str(),
                    )
                })
                .unwrap_or(("", "", ""));
            let deadline = tokio::time::Instant::now()
                + vocal_more_core::runtime::FINISH_OPERATION_BUDGET;
            match provider
                .polish_normalized_until(&normalized, &cancel, None, deadline)
                .await
            {
                Ok(polished) => {
                    let drifted = crate::guard::detect_answer_drift(
                        &polished.text,
                        &raw_text,
                        &provider.config,
                    )
                    .or_else(|| {
                        crate::guard::detect_context_echo(
                            &polished.text,
                            &raw_text,
                            cursor_before,
                            cursor_after,
                            cursor_selected,
                        )
                    })
                    .or_else(|| {
                        crate::guard::detect_over_deletion(
                            &polished.text,
                            &normalized,
                            &provider.config,
                        )
                    });
                    if drifted.is_none() {
                        polished_text = Some(polished.text);
                    }
                }
                Err(_) if cancel.is_cancelled() => bail!("range transcription cancelled"),
                Err(_) => {}
            }
        }
        let mut final_text =
            crate::text::bilingual(polished_text.as_deref().unwrap_or(&normalized));
        if provider.config.get("enable_polish") == true {
            final_text = crate::text::structured(&final_text, &provider.config);
        }
        let span_id = Uuid::new_v4().to_string();
        let span = MarkedSpan {
            id: span_id.clone(),
            kind: "range_transcription".into(),
            start_unix_ms: slice.actual_start_unix_ms.unwrap_or(start_unix_ms),
            end_unix_ms: slice.actual_end_unix_ms.unwrap_or(end_unix_ms),
            recording_id: None,
            app_bundle_id: span_bundle,
            app_name: span_app,
            window_title: span_window,
            transcript: final_text.clone(),
            status: if slice.has_discontinuity {
                "partial".into()
            } else {
                "completed".into()
            },
            metadata: json!({
                "model": completion.model,
                "requested_start_unix_ms": start_unix_ms,
                "requested_end_unix_ms": end_unix_ms,
                "covered_ms": slice.covered_ms,
                "missing_gap_ms": slice.missing_gap_ms,
                "segment_ids": slice.segment_ids,
            }),
            created_unix_ms: always_on::unix_now_ms(),
        };
        if let Some(controller) = &self.always_on {
            let _ = controller.record_span(span);
        }
        self.emit_always_on_changed();
        Ok(json!({
            "ok": true,
            "span_id": span_id,
            "text": final_text,
            "raw_text": raw_text,
            "model": completion.model,
            "start_unix_ms": start_unix_ms,
            "end_unix_ms": end_unix_ms,
            "actual_start_unix_ms": slice.actual_start_unix_ms,
            "actual_end_unix_ms": slice.actual_end_unix_ms,
            "covered_ms": slice.covered_ms,
            "missing_gap_ms": slice.missing_gap_ms,
            "audio_discontinuity": slice.has_discontinuity,
            "segment_ids": slice.segment_ids,
        }))
    }
}

fn always_on_policy_from_config(cfg: &Config) -> RetentionPolicy {
    RetentionPolicy {
        retention_hours: cfg
            .get("always_on.retention_hours")
            .as_u64()
            .unwrap_or(24)
            .clamp(1, 168),
        max_storage_mb: cfg
            .get("always_on.max_storage_mb")
            .as_u64()
            .unwrap_or(1024)
            .clamp(64, 16384),
        segment_seconds: cfg
            .get("always_on.segment_seconds")
            .as_u64()
            .unwrap_or(60)
            .clamp(10, 300),
    }
}

fn always_on_audio_sig_from_config(cfg: &Config) -> Value {
    json!({
        "input_device": cfg.get("audio.input_device"),
        "capture_backend": cfg.get("audio.capture_backend"),
        "capture_channels": cfg.get("audio.capture_channels"),
        "blocksize": cfg.get("audio.blocksize"),
        "gain_mode": cfg.get("audio.gain_mode"),
    })
}

fn ui_method(action: &str) -> Result<&'static str> {
    Ok(match action {
        "revealApiKey" => "reveal_api_key",
        "setConfig" => "set_config",
        "setConfigBatch" => "set_config_batch",
        "setApiKey" => "set_api_key",
        "previewConfig" => "preview_config",
        "syncFormState" => "sync_form_state",
        "setAsrModel" => "set_asr_model",
        "setDevice" => "set_device",
        "setActiveHotkeys" => "set_active_hotkeys",
        "addDictEntry" => "add_dict_entry",
        "updateDictEntry" => "update_dict_entry",
        "batchAddDictEntries" => "batch_add_dict_entries",
        "removeDictEntry" => "remove_dict_entry",
        "restoreDictEntries" => "restore_dict_entries",
        "reloadDict" => "reload_dict",
        "approveDictionaryLearning" => "approve_dictionary_learning",
        "rejectDictionaryLearning" => "reject_dictionary_learning",
        "rejectAllDictionaryLearning" => "reject_all_dictionary_learning",
        "undoDictionaryLearning" => "undo_dictionary_learning",
        "clearDictionaryLearningHistory" => "clear_dictionary_learning_history",
        "getSemanticMemory" => "get_semantic_memory",
        "deleteSemanticMemoryItem" => "delete_semantic_memory_item",
        "addSemanticMemoryNote" => "add_semantic_memory_note",
        "clearSemanticMemory" => "clear_semantic_memory",
        "refreshSemanticMemory" => "refresh_semantic_memory",
        "syncIcloudNow" => "sync_icloud_now",
        "alwaysOnStatus" => "always_on_status",
        "alwaysOnStart" => "always_on_start",
        "alwaysOnStop" => "always_on_stop",
        "alwaysOnPause" => "always_on_pause",
        "alwaysOnResume" => "always_on_resume",
        "alwaysOnListSegments" => "always_on_list_segments",
        "alwaysOnListSpans" => "always_on_list_spans",
        "alwaysOnListEvents" => "always_on_list_events",
        "alwaysOnTranscribeRange" => "always_on_transcribe_range",
        "alwaysOnClearStorage" => "always_on_clear_storage",
        "openFilesAndFoldersSettings" => "open_files_and_folders_settings",
        "getSmartContextDiagnostics" => "get_smart_context_diagnostics",
        "clearSmartContextDiagnostics" => "clear_smart_context_diagnostics",
        "refreshDevices" => "refresh_devices",
        "refreshEnvironment" => "refresh_environment",
        "checkDashScopeModels" => "check_dashscope_models",
        "openAccessibilitySettings" => "open_accessibility_settings",
        "openConfigFile" => "open_config_file",
        "openDictFile" => "open_dict_file",
        "openExternal" => "open_external",
        "getRecordings" => "get_recordings",
        "retryTranscription" => "retry_transcription",
        "deleteRecording" => "delete_recording",
        "playRecording" => "play_recording",
        "stopRecording" => "stop_recording",
        "copyTranscript" => "copy_transcript",
        "compactRecordingHistory" => "compact_recording_history",
        "startMicTest" => "start_mic_test",
        "stopMicTest" => "stop_mic_test",
        "playMicTest" => "play_mic_test",
        _ => bail!("unsupported settings action"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn close_persists_queued_dictation_and_retry_without_paste() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let recordings = dir.path().join("recordings");
        let history = History::open_directory(&recordings).await?;
        let mut ids = Vec::new();
        for generation in 1..=2 {
            let mut writer = history.store().create(generation, "fixture").await?;
            writer.append(&[1, 0, 2, 0]).await?;
            let record = writer.finish("completed", "old raw".into(), None).await?;
            history.register_completed(
                &record,
                "realtime_long",
                "auto",
                "old wording",
                Value::Null,
            )?;
            ids.push(record.id.to_string());
        }
        history.close().await?;
        drop(history);

        let mut options = Options::new(dir.path().into());
        options.before_close_drain = Some(|state| {
            let rows = state.history.list();
            let dictation = rows[1]["id"].as_str().unwrap();
            let retry = rows[0]["id"].as_str().unwrap().to_owned();
            let path = state
                .history
                .store()
                .directory()
                .join(format!("{dictation}.json"));
            let record: Recording = serde_json::from_slice(&std::fs::read(path)?)?;
            state.active = Some(Active {
                generation: 1,
                core_generation: 1,
                active_gesture_id: None,
                cancel: state.shutdown.child_token(),
                provider: Arc::new(state.provider("")),
                context_origin: ContextOrigin::Unverified,
                mode: "realtime_long".into(),
                microphone_test: false,
                is_native: false,
                always_on_mark: None,
                mic_started: true,
                finish_at: None,
                tail_finish: None,
                core_done: true,
                recording_id: dictation.into(),
                last_speech_at: None,
                speech_present: false,
                last_coach_at: None,
                screen_context: false,
            });
            state.retry = Some((retry.clone(), state.shutdown.child_token(), false));
            state
                .internal
                .try_send(Internal::Finished(
                    1,
                    Arc::new(record),
                    Ok(Outcome {
                        raw_text: "dictated raw".into(),
                        final_text: "Finished dictation.".into(),
                        paste_text: Some("Finished dictation.".into()),
                        boundary_adjusted: false,
                        audio_discontinuity: false,
                        billing: Value::Null,
                        warnings: Vec::new(),
                    }),
                ))
                .map_err(|_| anyhow::anyhow!("fixture mailbox is full"))?;
            state
                .internal
                .try_send(Internal::Retry(
                    retry,
                    Ok(Completion {
                        text: "Finished retry.".into(),
                        ..Completion::default()
                    }),
                ))
                .map_err(|_| anyhow::anyhow!("fixture mailbox is full"))?;
            Ok(())
        });
        let app = Application::open(options).await?;
        let mut events = app.subscribe();
        app.close().await?;
        while let Ok(event) = events.try_recv() {
            assert_ne!(event["method"], "paste_requested");
        }
        let reopened = Application::open(Options::new(dir.path().into())).await?;
        for (id, expected) in ids.iter().zip(["Finished dictation.", "Finished retry."]) {
            let copied = reopened.call("copy_transcript", json!({"id":id})).await?;
            assert_eq!(copied["text"], expected);
        }
        let rows = reopened.call("list_recordings", json!({})).await?;
        assert_eq!(rows[0]["transcript"], rows[0]["final_text"]);
        assert_eq!(rows[0]["raw_text"], "Finished retry.");
        assert_eq!(rows[1]["raw_text"], "dictated raw");
        reopened.close().await
    }

    #[tokio::test]
    async fn shutdown_reports_stalled_diagnostics_and_prevents_late_publication() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("diagnostics.json");
        std::fs::write(&path, b"existing diagnostics")?;
        let mut options = Options::new(dir.path().into());
        let entered = Arc::new(tokio::sync::Notify::new());
        let preparing = entered.clone();
        let (release, gate) = std::sync::mpsc::channel();
        let gate = Mutex::new(gate);
        options.diagnostics_publish_hook = Some(Arc::new(move || {
            preparing.notify_one();
            let _ = gate.lock().unwrap().recv_timeout(Duration::from_secs(8));
        }));
        let app = Application::open(options).await?;
        let export = app
            .submit("export_diagnostics", json!({"path":path}))
            .await?;
        tokio::time::timeout(Duration::from_secs(2), entered.notified()).await?;

        let closing = app.close();
        tokio::pin!(closing);
        assert!(
            tokio::time::timeout(Duration::from_millis(100), &mut closing)
                .await
                .is_err()
        );
        let close_result = tokio::time::timeout(Duration::from_secs(5), closing).await?;
        release.send(())?;
        let export_result = tokio::time::timeout(Duration::from_secs(2), export).await??;
        assert!(
            close_result
                .unwrap_err()
                .to_string()
                .contains("shutdown deadline")
        );
        assert!(export_result.unwrap_err().to_string().contains("cancelled"));
        assert_eq!(std::fs::read(path)?, b"existing diagnostics");
        Ok(())
    }

    #[test]
    fn snapshot_emits_pastes_in_sequence_order() {
        let pending = HashMap::from([
            ("z".into(), json!({"paste_seq":2})),
            ("a".into(), json!({"paste_seq":9})),
            ("m".into(), json!({"paste_seq":1})),
        ]);
        let ordered: Vec<_> = ordered_pastes(&pending)
            .into_iter()
            .map(|item| item["paste_seq"].as_u64().unwrap())
            .collect();
        assert_eq!(ordered, [1, 2, 9]);
    }

    #[test]
    fn initial_and_appended_screen_frames_enforce_the_same_base64_and_jpeg_limits() -> Result<()> {
        use vocal_more_core::runtime::MAX_SCREEN_JPEG_BYTES;
        let mut jpeg = vec![0; MAX_SCREEN_JPEG_BYTES];
        jpeg[..3].copy_from_slice(&[0xff, 0xd8, 0xff]);
        let exact_limit = STANDARD.encode(&jpeg);
        jpeg.push(0);
        let oversized = STANDARD.encode(&jpeg);
        assert_eq!(exact_limit.len(), oversized.len());
        assert!(initial_screen_image(&json!({}))?.is_none());
        assert!(appended_screen_image(&json!({})).is_err());
        for valid in [&exact_limit, "/9j/", "/9j/AA==", "/9j/AAA="] {
            let initial = initial_screen_image(&json!({"screen_frame_base64":valid}))?.unwrap();
            let appended = appended_screen_image(&json!({"jpeg_base64":valid}))?;
            for frame in [initial, appended] {
                assert!(
                    matches!(frame.base64(), std::borrow::Cow::Borrowed(encoded) if encoded == valid)
                );
            }
        }
        for invalid in [
            oversized.as_str(),
            "AAAA",   // Wrong JPEG header.
            "/9j/AA", // Missing padding / invalid length.
        ] {
            assert!(initial_screen_image(&json!({"screen_frame_base64":invalid})).is_err());
            assert!(appended_screen_image(&json!({"jpeg_base64":invalid})).is_err());
        }
        Ok(())
    }

    #[test]
    fn tail_padding_keeps_recent_and_unknown_speech_and_shortens_detected_silence() {
        let ms = |ms| Some(Duration::from_millis(ms));
        assert_eq!(remaining_tail_ms(180, true, ms(20)), 180);
        assert_eq!(remaining_tail_ms(180, false, None), 180);
        assert_eq!(remaining_tail_ms(180, false, ms(90)), 90);
        assert_eq!(remaining_tail_ms(180, false, ms(120)), 0);
        assert_eq!(remaining_tail_ms(180, false, ms(400)), 0);
        assert_eq!(remaining_tail_ms(25, false, ms(100)), 0);
        assert_eq!(remaining_tail_ms(0, false, ms(400)), 0);
    }

    #[tokio::test]
    async fn audio_lifecycle_controls_standby_state_and_bypass() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let app = Application::open(Options::new(dir.path().into())).await?;

        // Initial state before desktop confirms active unlocked session: never arms standby.
        let initial = app.call("snapshot", json!({})).await?;
        assert_eq!(initial["audio_input_status"]["instant_capture"], true);
        assert_eq!(initial["audio_input_status"]["standby_state"], "suspended");
        assert_eq!(initial["audio_input_status"]["standby_reason"], "suspended");

        // Active unlocked desktop session transitions out of Initial/Suspended.
        let active = app
            .call("audio_lifecycle", json!({"suspended": false}))
            .await?;
        assert_eq!(active["suspended"], false);
        let status = app.call("snapshot", json!({})).await?["audio_input_status"].clone();
        assert_ne!(status["standby_state"], "suspended");

        // Voice processing mode reports bypassed regardless of active lifecycle.
        app.call(
            "set_config",
            json!({"key": "audio.capture_backend", "value": "voice_processing"}),
        )
        .await?;
        let vp_status = app.call("snapshot", json!({})).await?["audio_input_status"].clone();
        assert_eq!(vp_status["standby_state"], "bypassed");
        assert_eq!(vp_status["standby_reason"], "voice_processing");

        // Disabling instant_capture reports disabled.
        app.call(
            "set_config_batch",
            json!({"updates": {"audio.capture_backend": "low_latency", "audio.instant_capture": false}}),
        )
        .await?;
        let disabled_status = app.call("snapshot", json!({})).await?["audio_input_status"].clone();
        assert_eq!(disabled_status["instant_capture"], false);
        assert_eq!(disabled_status["standby_state"], "disabled");

        // Re-enabling + sleep/lock suspension reports suspended again.
        app.call(
            "set_config",
            json!({"key": "audio.instant_capture", "value": true}),
        )
        .await?;
        let suspended = app
            .call("audio_lifecycle", json!({"suspended": true}))
            .await?;
        assert_eq!(suspended["suspended"], true);
        let sleep_status = app.call("snapshot", json!({})).await?["audio_input_status"].clone();
        assert_eq!(sleep_status["standby_state"], "suspended");

        app.close().await?;
        Ok(())
    }

    #[tokio::test]
    async fn sidecar_save_failure_does_not_advance_dict_delta_ack_seq() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let sync_dir = dir.path().join("icloud-sync");
        let data_dir = dir.path().join("mac-a");
        std::fs::create_dir_all(&data_dir)?;

        // Pre-seed a bootstrapped sidecar so edit-time delta recording is active immediately.
        let mut ledger = LocalSyncLedger::load_or_init(&data_dir)?;
        ledger.bootstrapped = true;
        ledger.save(&data_dir)?;

        // Replace sidecar with a directory so save_local_icloud_ledger() fails with EISDIR!
        let sidecar = data_dir.join(SIDECAR_FILE_NAME);
        std::fs::remove_file(&sidecar)?;
        std::fs::create_dir(&sidecar)?;

        let mut options = Options::new(data_dir.clone());
        options.endpoints = Endpoints::loopback("http://127.0.0.1:1", "ws://127.0.0.1:1")?;
        options.icloud_sync_dir = Some(sync_dir);
        options.before_close_drain = Some(|state| {
            // Manually install the bootstrapped ledger into state? Already loaded on startup!
            // Actually because sidecar was a dir at open(), load_or_init returned Err -> None.
            // So test directly via record_dictionary_deltas_to_ledger after setting ledger!
            assert_eq!(state.icloud_applied_dict_delta_seq, 0);
            assert_eq!(state.icloud_acked_dict_delta_seq.load(Ordering::Acquire), 0);
            let mut l = LocalSyncLedger::load_or_init_with_fingerprint(
                &state.options.data_dir.join("fresh"),
                Some("hw-test".into()),
            )?;
            l.bootstrapped = true;
            state.icloud_sync_ledger = Some(l);

            let delta = (
                1u64,
                DictionarySyncDelta::Upsert {
                    term: "FailSaveTerm".into(),
                    aliases: vec!["failsave".into()],
                },
            );
            state.record_dictionary_deltas_to_ledger(std::slice::from_ref(&delta));
            assert!(
                state.icloud_ledger_dirty,
                "failed sidecar save must mark ledger dirty"
            );
            assert_eq!(
                state.icloud_applied_dict_delta_seq, 0,
                "failed sidecar save must NOT advance icloud_applied_dict_delta_seq"
            );
            assert_eq!(
                state.icloud_acked_dict_delta_seq.load(Ordering::Acquire),
                0,
                "failed sidecar save must NOT advance icloud_acked_dict_delta_seq"
            );
            assert!(
                state.icloud_sync_status.last_error.is_some(),
                "failed sidecar save must record last_error"
            );

            // Clear the blocking directory and retry the same delta -> now save succeeds & seq advances!
            std::fs::remove_dir(state.options.data_dir.join(SIDECAR_FILE_NAME))?;
            state.record_dictionary_deltas_to_ledger(&[delta]);
            assert!(!state.icloud_ledger_dirty);
            assert_eq!(state.icloud_applied_dict_delta_seq, 1);
            assert_eq!(state.icloud_acked_dict_delta_seq.load(Ordering::Acquire), 1);
            Ok(())
        });

        let app = Application::open(options).await?;
        app.close().await?;
        let saved = LocalSyncLedger::load_or_init(&data_dir)?;
        assert!(saved.state.dictionary.terms.contains_key("failsaveterm"));
        Ok(())
    }
}
