// SPDX-License-Identifier: GPL-3.0-only
//! Per-app semantic memory ledgers, global profile, and two-tier compaction/dreaming.
use crate::sync::crdt::{HlcClock, ProjectedSemanticMemory, SemanticMemoryCrdt};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashMap, HashSet, VecDeque},
    fs,
    path::Path,
};
use unicode_casefold::UnicodeCaseFold;
use unicode_normalization::UnicodeNormalization;
use uuid::Uuid;

pub const DEFAULT_SEMANTIC_MEMORY_MODEL: &str = "qwen4-max";
pub const SEMANTIC_MEMORY_SCHEMA_VERSION: u32 = 2;

pub const MAX_APP_LEDGERS: usize = 32;
pub const MAX_RECENT_UTTERANCES_PER_APP: usize = 3;
pub const MAX_RECENT_UTTERANCE_CHARS: usize = 350;
pub const MAX_PENDING_SIGNALS_PER_APP: usize = 16;
pub const MAX_MICRO_BATCH_SIGNALS: usize = 8;
pub const MAX_MICRO_APPS_PER_PASS: usize = 4;
pub const MAX_APP_FOCUS_ITEMS: usize = 3;
pub const FOCUS_STALE_SECS: u64 = 14 * 86400;
pub const MAX_APP_DURABLE_ITEMS: usize = 12;
pub const MAX_LONG_TERM_ITEMS: usize = 20;
pub const MAX_AUTO_LONG_TERM_ITEMS: usize = 16;
pub const MICRO_COMPACTION_THRESHOLD: usize = 4;
pub const DREAM_COMPACTED_THRESHOLD: u32 = 15;
pub const DREAM_MIN_INTERVAL_SECS: u64 = 12 * 3600;
pub const COLD_LEDGER_PRUNE_SECS: u64 = 60 * 86400;
pub const MAX_DAILY_MICRO_RUNS: u16 = 32;
pub const MAX_DAILY_DREAM_RUNS: u16 = 4;
pub const DEBOUNCE_SECS: u64 = 45;
pub const MAX_LONG_TERM_PROMPT_CHARS: usize = 150;
pub const MAX_APP_LEDGER_PROMPT_CHARS: usize = 180;

const MIN_DICTATION_CHARS: usize = 3;
const MAX_SIGNAL_TEXT_CHARS: usize = 400;
const MAX_WINDOW_TITLE_CHARS: usize = 120;
const MAX_CURSOR_SNIPPET_CHARS: usize = 200;
const MAX_APP_NAME_CHARS: usize = 80;
const MAX_BUNDLE_ID_CHARS: usize = 160;
const MAX_MANUAL_NOTE_CHARS: usize = 120;
const MAX_DIGEST_ITEM_CHARS: usize = 80;
const MAX_SCOPE_HINT_CHARS: usize = 48;
const MAX_SNAPSHOT_DICTIONARY_TERMS: usize = 120;
const MAX_DREAM_APPS: usize = 8;
const MAX_WORKING_THREAD_ITEMS: usize = 4;
const WORKING_THREAD_TTL_SECS: u64 = 15 * 60;
const MAX_CROSS_APP_PROMPT_CHARS: usize = 120;
const CROSS_APP_EMBED_MIN_SIM: f32 = 0.62;

const PROMPT_HEADER: &str = "个人语义记忆（仅用于消歧同音词、人名、专有名词和贴合表达习惯；严禁复述或把记忆中未说出的内容脑补进本次输出）：";

const APP_COMPACTION_SYSTEM_PROMPT: &str = r#"你是语音输入法 Vocal More 的应用记忆台账整理器。你的职责是基于单个应用（app_bundle_id / app_name）内近期语音转写、用户人工纠错与上下文锚点，增量维护该应用的当前焦点（focus）与持久台账（durable），供后续在该应用中语音输入时精准消歧。

核心整理原则：
1. 严格区分信号可信度：
   - 高可信锚点：用户人工纠错（kind="correction" 的 final_text 相对 raw_text 改动）、当前窗口标题（window_title）、光标附近原文（cursor_snippet）、用户词典（dictionary_terms）。
   - 低可信噪声源：普通语音转写文本（kind="dictation"），可能包含同音词误听或口语噪声。
2. 两层应用台账职责：
   - focus（最多 3 条）：该应用内当前正在推进的工作焦点或会话主题。保留仍在进行中的焦点，用新进展替换已完成或被覆盖的旧焦点。
   - durable（最多 12 条）：该应用内跨会话复用的稳定事实，支持四种 kind：
     - "term"：该应用常用专有名词、项目名、代码/产品术语。
     - "entity"：该应用常联系的人名、团队、服务或对象实体。
     - "correction_hint"：易误听消歧提示（格式如 "Omni（易误听为欧米）"）。
     - "style_preference"：该应用特有的表达偏好（如代码评审简洁条目、英文沟通等）。
3. 严控置信度与去重：
   - 仅当条目被高可信锚点印证，或在同一应用多轮中一致复现时，标记 confidence="high"；单次无锚点猜测一律标记 confidence="medium"。
   - 合并语义重复项；新事实与旧事实冲突时，以更新的事实覆盖旧条目。
   - 严禁记录密码、密钥、Token、验证码、银行卡号或无信息量寒暄。
   - 不要照搬 global_profile 中已有的条目，除非本次补充了新的误听消歧提示（correction_hint）。

输出格式要求（严格遵守）：
- 只输出合法 JSON 对象，不要包含任何解释文字。
- 结构：{"focus":[{"source_id":"沿用已有条目id或省略","scope":"可选项目名/仓库名/对话对象","text":"简短中文或中英双语表述","confidence":"high"|"medium","anchor":"correction"|"window_title"|"cursor_snippet"|"dictionary"|"dictation_only","evidence_signal_ids":["信号id"]}],"durable":[{"source_id":"沿用已有条目id或省略","scope":"可选项目名/仓库名/对话对象","kind":"term"|"entity"|"correction_hint"|"style_preference","text":"简短中文或中英双语表述","confidence":"high"|"medium","anchor":"correction"|"window_title"|"cursor_snippet"|"dictionary"|"dictation_only","evidence_signal_ids":["信号id"]}]}
- 改写或更新已有条目时务必保留对应的 source_id；若窗口标题或光标明显指向某个具体仓库、项目或聊天群/联系人，可在 scope 中标出简短归属；evidence_signal_ids 只填写本次 signals 中真实支持该条目的 id；anchor 必须如实标注最强佐证来源（仅来自普通转写时填 "dictation_only"）。
- focus 最多 3 条，durable 最多 12 条，每条 text 精炼准确（建议不超过 40 字）。如果没有值得记录的内容，输出 {"focus":[],"durable":[]}。"#;

const DEEP_DREAM_SYSTEM_PROMPT: &str = r#"你是语音输入法 Vocal More 的跨应用深度记忆整理器。你的职责是从多个应用台账的高置信记忆与既有长期画像中，提炼跨应用稳定有效的全局个人画像（global_profile），并识别各应用中已明显过时或完成的焦点条目（retire_focus）。

核心整理原则：
1. global_profile（最多 16 条自动条目）只保留跨应用、跨天稳定可复用的核心信息：
   - kind="identity"：用户角色、职业身份或长期定位。
   - kind="domain"：长期从事的技术栈、行业领域或工作方向。
   - kind="term"：跨应用高频复现的专有名词、产品名、项目名或团队术语。
   - kind="style_preference"：跨应用一致的稳定表达偏好。
2. 严禁写入一次性临时任务、偶发口语、敏感凭证或单应用短暂细节。
3. 输入中的 manual_notes 为用户手工编写的备注，仅作去重与背景参考；不要在 global_profile 中重复 manual_notes。
4. 合并重复项，若存在新旧矛盾，以更新的高置信事实为准。
5. source_apps 必须只填写输入 apps 列表中真实存在的 app_bundle_id，严禁编造 bundle ID。
6. retire_focus 仅列出输入各应用 focus 列表中明显已结束、被替代或陈旧的条目（需精确匹配 app_bundle_id 与 id）。

输出格式要求（严格遵守）：
- 只输出合法 JSON 对象，不要包含任何解释文字。
- 结构：{"global_profile":[{"kind":"identity"|"domain"|"term"|"style_preference","text":"简短表述","source_apps":["com.example.app"]}],"retire_focus":[{"app_bundle_id":"com.example.app","id":"focus-id"}]}
- 如果没有可沉淀或淘汰的内容，输出 {"global_profile":[],"retire_focus":[]}。"#;

pub fn normalize_bundle_id(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.chars().count() > MAX_BUNDLE_ID_CHARS
        || trimmed.chars().any(char::is_control)
    {
        return None;
    }
    Some(trimmed.to_ascii_lowercase())
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum LongTermKind {
    Identity,
    Domain,
    Term,
    StylePreference,
    UserNote,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct LongTermItem {
    pub id: String,
    pub kind: LongTermKind,
    pub text: String,
    pub updated_at: u64,
    pub manual: bool,
    #[serde(default)]
    pub source_apps: Vec<String>,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AppMemoryKind {
    Focus,
    Term,
    Entity,
    CorrectionHint,
    StylePreference,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Confidence {
    High,
    Medium,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct AppMemoryItem {
    pub id: String,
    pub kind: AppMemoryKind,
    pub text: String,
    pub confidence: Confidence,
    pub updated_at: u64,
    pub mentions: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope_hint: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct WorkingThreadEntry {
    pub recording_id: String,
    pub app_bundle_id: String,
    pub app_name: String,
    pub window_title: String,
    pub text: String,
    pub timestamp: u64,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct RecentUtterance {
    pub recording_id: String,
    pub text: String,
    pub timestamp: u64,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SignalKind {
    Dictation,
    Correction,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct PendingSignal {
    pub id: String,
    #[serde(default)]
    pub recording_id: String,
    pub timestamp: u64,
    pub kind: SignalKind,
    pub app_bundle_id: String,
    pub app_name: String,
    pub window_title: String,
    pub raw_text: String,
    pub final_text: String,
    pub cursor_snippet: String,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
#[serde(default)]
pub struct AppLedger {
    pub incarnation: String,
    pub app_bundle_id: String,
    pub app_name: String,
    pub last_used_at: u64,
    pub last_compacted_at: Option<u64>,
    pub revision: u64,
    pub recent_turns: VecDeque<RecentUtterance>,
    pub pending_signals: VecDeque<PendingSignal>,
    #[serde(skip)]
    pub in_flight_signals: Vec<PendingSignal>,
    pub focus: Vec<AppMemoryItem>,
    pub durable: Vec<AppMemoryItem>,
}

impl AppLedger {
    fn new(bundle_id: String, app_name: String, now: u64) -> Self {
        let display_name = if app_name.is_empty() {
            bundle_id.clone()
        } else {
            app_name
        };
        Self {
            incarnation: Uuid::new_v4().to_string(),
            app_bundle_id: bundle_id,
            app_name: display_name,
            last_used_at: now,
            last_compacted_at: None,
            revision: 0,
            recent_turns: VecDeque::new(),
            pending_signals: VecDeque::new(),
            in_flight_signals: Vec::new(),
            focus: Vec::new(),
            durable: Vec::new(),
        }
    }

    fn has_correction_signal(&self) -> bool {
        self.pending_signals
            .iter()
            .any(|s| s.kind == SignalKind::Correction)
            || self
                .in_flight_signals
                .iter()
                .any(|s| s.kind == SignalKind::Correction)
    }

    fn pending_total(&self) -> usize {
        self.pending_signals.len() + self.in_flight_signals.len()
    }

    fn push_pending_signal(&mut self, signal: PendingSignal) {
        self.pending_signals.push_back(signal);
        while self.pending_signals.len() > MAX_PENDING_SIGNALS_PER_APP {
            if let Some(pos) = self
                .pending_signals
                .iter()
                .position(|s| s.kind == SignalKind::Dictation)
            {
                self.pending_signals.remove(pos);
            } else {
                self.pending_signals.pop_front();
            }
        }
    }

    fn restore_in_flight(&mut self) {
        if self.in_flight_signals.is_empty() {
            return;
        }
        let restored = std::mem::take(&mut self.in_flight_signals);
        let newer = std::mem::take(&mut self.pending_signals);
        let mut combined = VecDeque::with_capacity(restored.len() + newer.len());
        combined.extend(restored);
        combined.extend(newer);
        while combined.len() > MAX_PENDING_SIGNALS_PER_APP {
            if let Some(pos) = combined
                .iter()
                .position(|s| s.kind == SignalKind::Dictation)
            {
                combined.remove(pos);
            } else {
                combined.pop_front();
            }
        }
        self.pending_signals = combined;
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
#[serde(default)]
pub struct DailyBudget {
    pub utc_day: u64,
    pub micro_runs: u16,
    pub dream_runs: u16,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SemanticMemorySyncOp {
    UpsertLongTerm(LongTermItem),
    DeleteLongTerm {
        id: String,
    },
    UpsertAppItem {
        app_bundle_id: String,
        app_name: String,
        is_focus: bool,
        item: AppMemoryItem,
    },
    DeleteAppItem {
        app_bundle_id: String,
        is_focus: bool,
        id: String,
    },
    ClearAll,
    ClearLongTerm,
    ClearApps,
    ClearApp {
        app_bundle_id: String,
    },
}

impl SemanticMemorySyncOp {
    fn is_destructive(&self) -> bool {
        matches!(
            self,
            Self::DeleteLongTerm { .. }
                | Self::DeleteAppItem { .. }
                | Self::ClearAll
                | Self::ClearLongTerm
                | Self::ClearApps
                | Self::ClearApp { .. }
        )
    }
}

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(default)]
pub struct SemanticMemoryState {
    pub schema_version: u32,
    pub profile_revision: u64,
    pub long_term: Vec<LongTermItem>,
    pub apps: BTreeMap<String, AppLedger>,
    #[serde(default)]
    pub working_thread: VecDeque<WorkingThreadEntry>,
    pub compacted_since_dream: u32,
    pub last_compacted_at: Option<u64>,
    pub last_dream_at: Option<u64>,
    pub last_error: Option<String>,
    pub total_digest_cost_cny: f64,
    pub total_digest_runs: u32,
    pub daily_budget: DailyBudget,
    #[serde(skip)]
    pub read_only_future_schema: bool,
    #[serde(skip)]
    loaded_from_corrupt: bool,
    #[serde(skip)]
    sync_revision: u64,
    #[serde(skip)]
    pending_sync_ops: Vec<SemanticMemorySyncOp>,
}

impl Default for SemanticMemoryState {
    fn default() -> Self {
        Self {
            schema_version: SEMANTIC_MEMORY_SCHEMA_VERSION,
            profile_revision: 0,
            long_term: Vec::new(),
            apps: BTreeMap::new(),
            working_thread: VecDeque::new(),
            compacted_since_dream: 0,
            last_compacted_at: None,
            last_dream_at: None,
            last_error: None,
            total_digest_cost_cny: 0.0,
            total_digest_runs: 0,
            daily_budget: DailyBudget::default(),
            read_only_future_schema: false,
            loaded_from_corrupt: false,
            sync_revision: 0,
            pending_sync_ops: Vec::new(),
        }
    }
}

#[derive(Clone, Debug)]
pub struct AppCompactionMeta {
    pub app_bundle_id: String,
    pub incarnation: String,
    pub ledger_revision: u64,
    pub profile_revision: u64,
    pub signal_ids: Vec<String>,
    pub has_strong_anchor: bool,
    pub dictionary_terms: Vec<String>,
}

#[derive(Clone, Debug)]
pub struct AppCompactionSnapshot {
    pub meta: AppCompactionMeta,
    pub app_name: String,
    pub signals: Vec<PendingSignal>,
    pub existing_focus: Vec<AppMemoryItem>,
    pub existing_durable: Vec<AppMemoryItem>,
    pub global_profile: Vec<LongTermItem>,
    pub dictionary_terms: Vec<String>,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AnchorKind {
    Correction,
    WindowTitle,
    CursorSnippet,
    Dictionary,
    DictationOnly,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct FocusDigestItem {
    #[serde(default)]
    pub source_id: Option<String>,
    #[serde(default)]
    pub scope_hint: Option<String>,
    pub text: String,
    pub confidence: Confidence,
    #[serde(default)]
    pub anchor: Option<AnchorKind>,
    #[serde(default)]
    pub evidence_signal_ids: Vec<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct DurableDigestItem {
    #[serde(default)]
    pub source_id: Option<String>,
    #[serde(default)]
    pub scope_hint: Option<String>,
    pub kind: AppMemoryKind,
    pub text: String,
    pub confidence: Confidence,
    #[serde(default)]
    pub anchor: Option<AnchorKind>,
    #[serde(default)]
    pub evidence_signal_ids: Vec<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
pub struct AppCompactionOutput {
    pub focus: Vec<FocusDigestItem>,
    pub durable: Vec<DurableDigestItem>,
}

#[derive(Clone, Debug)]
pub struct DeepDreamAppInput {
    pub app_bundle_id: String,
    pub app_name: String,
    pub incarnation: String,
    pub revision: u64,
    pub last_used_at: u64,
    pub focus: Vec<AppMemoryItem>,
    pub durable: Vec<AppMemoryItem>,
}

#[derive(Clone, Debug)]
pub struct DeepDreamMeta {
    pub profile_revision: u64,
    pub participating_apps: Vec<(String, String, u64)>,
}

#[derive(Clone, Debug)]
pub struct DeepDreamSnapshot {
    pub meta: DeepDreamMeta,
    pub apps: Vec<DeepDreamAppInput>,
    pub existing_long_term: Vec<LongTermItem>,
    pub dictionary_terms: Vec<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct GlobalProfileDigestItem {
    pub kind: LongTermKind,
    pub text: String,
    #[serde(default)]
    pub source_apps: Vec<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct RetireFocusRef {
    pub app_bundle_id: String,
    pub id: String,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
pub struct DeepDreamOutput {
    pub global_profile: Vec<GlobalProfileDigestItem>,
    #[serde(default)]
    pub retire_focus: Vec<RetireFocusRef>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct PublicAppLedger {
    pub app_bundle_id: String,
    pub app_name: String,
    pub last_used_at: u64,
    pub last_compacted_at: Option<u64>,
    pub pending_count: usize,
    pub recent_count: usize,
    pub focus: Vec<AppMemoryItem>,
    pub durable: Vec<AppMemoryItem>,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct PublicSemanticMemory {
    pub schema_version: u32,
    pub view_rev: u64,
    pub enabled: bool,
    pub model: String,
    pub digesting: bool,
    pub pending_count: usize,
    pub last_compacted_at: Option<u64>,
    pub last_dream_at: Option<u64>,
    pub last_error: Option<String>,
    pub total_digest_cost_cny: f64,
    pub total_digest_runs: u32,
    pub long_term: Vec<LongTermItem>,
    pub apps: Vec<PublicAppLedger>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct V1LongTermItem {
    id: String,
    kind: String,
    text: String,
    updated_at: u64,
    manual: bool,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct V1SemanticMemoryState {
    long_term: Vec<V1LongTermItem>,
    last_long_term_at: Option<u64>,
    total_digest_cost_cny: f64,
    total_digest_runs: u32,
}

fn clean_inline(text: &str, max_chars: usize) -> String {
    let mut out = String::new();
    let mut count = 0usize;
    let mut prev_space = true;
    for ch in text.chars() {
        if ch.is_whitespace() || ch.is_control() {
            if !prev_space && count < max_chars {
                out.push(' ');
                count += 1;
                prev_space = true;
            }
            continue;
        }
        if count >= max_chars {
            break;
        }
        out.push(ch);
        count += 1;
        prev_space = false;
    }
    if out.ends_with(' ') {
        out.pop();
    }
    out
}

fn clean_inline_tail(text: &str, max_chars: usize) -> String {
    let collapsed = clean_inline(text, usize::MAX);
    let total = collapsed.chars().count();
    if total <= max_chars {
        return collapsed;
    }
    collapsed
        .chars()
        .skip(total - max_chars)
        .collect::<String>()
        .trim_start()
        .to_owned()
}

fn normalize_key(text: &str) -> String {
    let collapsed = clean_inline(text, usize::MAX);
    collapsed.nfc().case_fold().collect()
}

fn utc_day(now: u64) -> u64 {
    now / 86400
}

fn is_focus_fresh(item: &AppMemoryItem, now: u64) -> bool {
    now.saturating_sub(item.updated_at) <= FOCUS_STALE_SECS
}

fn sanitize_cost(cost: f64) -> f64 {
    if cost.is_finite() && cost > 0.0 {
        cost
    } else {
        0.0
    }
}

fn clean_dictionary_terms(dictionary_terms: Vec<String>) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut cleaned_terms = Vec::new();
    for term in dictionary_terms {
        let cleaned = clean_inline(&term, MAX_DIGEST_ITEM_CHARS);
        if cleaned.is_empty() {
            continue;
        }
        if seen.insert(normalize_key(&cleaned)) {
            cleaned_terms.push(cleaned);
            if cleaned_terms.len() >= MAX_SNAPSHOT_DICTIONARY_TERMS {
                break;
            }
        }
    }
    cleaned_terms
}

fn signal_overlaps_dictionary(signal: &PendingSignal, folded_terms: &[String]) -> bool {
    if folded_terms.is_empty() {
        return false;
    }
    let raw_folded = normalize_key(&signal.raw_text);
    let final_folded = normalize_key(&signal.final_text);
    folded_terms.iter().any(|term| {
        term.chars().count() >= 2
            && (raw_folded.contains(term.as_str()) || final_folded.contains(term.as_str()))
    })
}

fn is_cjk_char(ch: char) -> bool {
    matches!(
        ch,
        '\u{3400}'..='\u{4DBF}'
            | '\u{4E00}'..='\u{9FFF}'
            | '\u{F900}'..='\u{FAFF}'
            | '\u{20000}'..='\u{2A6DF}'
    )
}

fn is_non_cjk_alnum(ch: char) -> bool {
    ch.is_alphanumeric() && !is_cjk_char(ch)
}

fn is_ascii_stopword(token: &str) -> bool {
    matches!(
        token,
        "is" | "to"
            | "in"
            | "of"
            | "on"
            | "at"
            | "or"
            | "an"
            | "as"
            | "by"
            | "it"
            | "be"
            | "we"
            | "he"
            | "do"
            | "no"
            | "so"
            | "if"
            | "up"
            | "the"
            | "and"
            | "for"
            | "are"
            | "but"
            | "not"
            | "you"
            | "all"
            | "can"
            | "was"
            | "one"
            | "our"
            | "out"
            | "has"
            | "had"
            | "use"
    )
}

fn contains_latin_token(haystack: &str, needle: &str) -> bool {
    let mut start = 0;
    while let Some(pos) = haystack[start..].find(needle) {
        let abs_start = start + pos;
        let abs_end = abs_start + needle.len();
        let before_ok = haystack[..abs_start]
            .chars()
            .next_back()
            .is_none_or(|c| !is_non_cjk_alnum(c));
        let after_ok = haystack[abs_end..]
            .chars()
            .next()
            .is_none_or(|c| !is_non_cjk_alnum(c));
        if before_ok && after_ok {
            return true;
        }
        start = abs_start + needle.chars().next().map_or(1, char::len_utf8);
    }
    false
}

fn collect_anchor_corpus(signals: &[PendingSignal], dictionary_terms: &[String]) -> Vec<String> {
    let mut corpus = Vec::new();
    for signal in signals {
        if signal.kind == SignalKind::Correction {
            let folded = normalize_key(&signal.final_text);
            if !folded.is_empty() {
                corpus.push(folded);
            }
        }
        for field in [signal.window_title.as_str(), signal.cursor_snippet.as_str()] {
            let folded = normalize_key(field);
            if !folded.is_empty() {
                corpus.push(folded);
            }
        }
    }
    for term in dictionary_terms {
        let folded = normalize_key(term);
        if !folded.is_empty() {
            corpus.push(folded);
        }
    }
    corpus
}

fn evaluate_item_provenance(
    key: &str,
    anchor: Option<AnchorKind>,
    evidence_signal_ids: &[String],
    consumed_by_id: &HashMap<&str, &PendingSignal>,
    signal_corpus: &[String],
    anchor_corpus: &[String],
    meta: &AppCompactionMeta,
) -> (bool, bool) {
    let cited_signals: Vec<&PendingSignal> = evidence_signal_ids
        .iter()
        .filter_map(|id| consumed_by_id.get(id.trim()).copied())
        .collect();

    let cited_corpus: Vec<String> = if !cited_signals.is_empty() {
        let owned: Vec<PendingSignal> = cited_signals.iter().map(|s| (*s).clone()).collect();
        collect_signal_corpus(&owned)
    } else {
        Vec::new()
    };

    let supported = if !evidence_signal_ids.is_empty() {
        !cited_signals.is_empty() && batch_supports_candidate(key, &cited_corpus)
    } else {
        batch_supports_candidate(key, signal_corpus)
    };

    let cited_field_corpus = |extract: fn(&PendingSignal) -> Option<&str>| -> Vec<String> {
        let source: Box<dyn Iterator<Item = &PendingSignal>> = if !cited_signals.is_empty() {
            Box::new(cited_signals.iter().copied())
        } else {
            Box::new(consumed_by_id.values().copied())
        };
        source
            .filter_map(extract)
            .map(normalize_key)
            .filter(|s| !s.is_empty())
            .collect()
    };

    let anchor_supports = match anchor {
        Some(AnchorKind::DictationOnly) => false,
        Some(AnchorKind::Correction) => {
            let corpus = cited_field_corpus(|s| {
                (s.kind == SignalKind::Correction).then_some(s.final_text.as_str())
            });
            batch_supports_candidate(key, &corpus)
        }
        Some(AnchorKind::WindowTitle) => {
            let corpus = cited_field_corpus(|s| {
                (!s.window_title.is_empty()).then_some(s.window_title.as_str())
            });
            batch_supports_candidate(key, &corpus)
        }
        Some(AnchorKind::CursorSnippet) => {
            let corpus = cited_field_corpus(|s| {
                (!s.cursor_snippet.is_empty()).then_some(s.cursor_snippet.as_str())
            });
            batch_supports_candidate(key, &corpus)
        }
        Some(AnchorKind::Dictionary) => {
            let dict_corpus: Vec<String> = meta
                .dictionary_terms
                .iter()
                .map(|t| normalize_key(t))
                .filter(|s| !s.is_empty())
                .collect();
            batch_supports_candidate(key, &dict_corpus)
        }
        None => meta.has_strong_anchor && batch_supports_candidate(key, anchor_corpus),
    };

    (supported, anchor_supports)
}

fn collect_signal_corpus(signals: &[PendingSignal]) -> Vec<String> {
    let mut corpus = Vec::new();
    for signal in signals {
        for field in [
            signal.raw_text.as_str(),
            signal.final_text.as_str(),
            signal.window_title.as_str(),
            signal.cursor_snippet.as_str(),
        ] {
            let folded = normalize_key(field);
            if !folded.is_empty() {
                corpus.push(folded);
            }
        }
    }
    corpus
}

fn batch_supports_candidate(candidate_key: &str, signal_corpus: &[String]) -> bool {
    if candidate_key.is_empty() || signal_corpus.is_empty() {
        return false;
    }
    if candidate_key.chars().count() >= 2 && signal_corpus.iter().any(|s| s.contains(candidate_key))
    {
        return true;
    }

    let mut ascii_token = String::new();
    let mut cjk_run: Vec<char> = Vec::new();

    let flush_ascii = |tok: &mut String| -> bool {
        if tok.is_empty() {
            return false;
        }
        let matched = tok.chars().count() >= 2
            && !is_ascii_stopword(tok)
            && signal_corpus
                .iter()
                .any(|s| contains_latin_token(s, tok.as_str()));
        tok.clear();
        matched
    };

    let flush_cjk = |run: &mut Vec<char>| -> bool {
        if run.len() < 2 {
            run.clear();
            return false;
        }
        let mut bigram = String::with_capacity(8);
        for pair in run.windows(2) {
            bigram.clear();
            bigram.push(pair[0]);
            bigram.push(pair[1]);
            if signal_corpus.iter().any(|s| s.contains(bigram.as_str())) {
                run.clear();
                return true;
            }
        }
        run.clear();
        false
    };

    for ch in candidate_key.chars() {
        if is_cjk_char(ch) {
            if flush_ascii(&mut ascii_token) {
                return true;
            }
            cjk_run.push(ch);
        } else if ch.is_alphanumeric() {
            if flush_cjk(&mut cjk_run) {
                return true;
            }
            ascii_token.push(ch);
        } else if flush_ascii(&mut ascii_token) || flush_cjk(&mut cjk_run) {
            return true;
        }
    }
    flush_ascii(&mut ascii_token) || flush_cjk(&mut cjk_run)
}

fn sanitize_signal(mut signal: PendingSignal, bundle_id: String, now: u64) -> PendingSignal {
    if signal.id.trim().is_empty() {
        signal.id = Uuid::new_v4().to_string();
    } else {
        signal.id = signal.id.trim().to_string();
    }
    signal.recording_id = clean_inline(&signal.recording_id, 128);
    if signal.timestamp == 0 {
        signal.timestamp = now;
    }
    signal.app_bundle_id = bundle_id;
    signal.app_name = clean_inline(&signal.app_name, MAX_APP_NAME_CHARS);
    signal.window_title = clean_inline(&signal.window_title, MAX_WINDOW_TITLE_CHARS);
    signal.raw_text = clean_inline(&signal.raw_text, MAX_SIGNAL_TEXT_CHARS);
    signal.final_text = clean_inline(&signal.final_text, MAX_SIGNAL_TEXT_CHARS);
    signal.cursor_snippet = clean_inline(&signal.cursor_snippet, MAX_CURSOR_SNIPPET_CHARS);
    signal
}

fn parse_v1_long_term_kind(raw: &str, manual: bool) -> LongTermKind {
    match raw.trim().to_ascii_lowercase().as_str() {
        "identity" => LongTermKind::Identity,
        "domain" => LongTermKind::Domain,
        "term" => LongTermKind::Term,
        "style_preference" | "style" => LongTermKind::StylePreference,
        "user_note" => LongTermKind::UserNote,
        _ if manual => LongTermKind::UserNote,
        _ => LongTermKind::Domain,
    }
}

impl SemanticMemoryState {
    pub fn load(path: &Path, now: u64) -> Self {
        let meta = match fs::metadata(path) {
            Ok(meta) => meta,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Self::default(),
            Err(_) => {
                return Self {
                    loaded_from_corrupt: true,
                    ..Self::default()
                };
            }
        };
        if meta.len() > crate::persistence::MAX_DOCUMENT_BYTES {
            return Self {
                read_only_future_schema: true,
                last_error: Some(format!(
                    "semantic memory file exceeds {} bytes; read-only fallback active",
                    crate::persistence::MAX_DOCUMENT_BYTES
                )),
                ..Self::default()
            };
        }
        let Ok(text) = fs::read_to_string(path) else {
            return Self {
                loaded_from_corrupt: true,
                ..Self::default()
            };
        };
        let Ok(raw_value) = serde_json::from_str::<Value>(&text) else {
            return Self {
                loaded_from_corrupt: true,
                ..Self::default()
            };
        };
        let Some(obj) = raw_value.as_object() else {
            return Self {
                loaded_from_corrupt: true,
                ..Self::default()
            };
        };

        let version = obj
            .get("schema_version")
            .and_then(Value::as_u64)
            .unwrap_or(0);

        if version > SEMANTIC_MEMORY_SCHEMA_VERSION as u64 {
            return Self {
                read_only_future_schema: true,
                last_error: Some(format!(
                    "semantic memory file uses newer schema version {version}; read-only fallback active"
                )),
                ..Self::default()
            };
        }

        let mut state = if version <= 1 {
            let Ok(v1) = serde_json::from_value::<V1SemanticMemoryState>(raw_value) else {
                return Self {
                    loaded_from_corrupt: true,
                    ..Self::default()
                };
            };
            let mut manual_lt = Vec::new();
            let mut auto_lt = Vec::new();
            let mut seen = HashSet::new();
            for item in v1.long_term {
                let cleaned = clean_inline(&item.text, MAX_MANUAL_NOTE_CHARS);
                if cleaned.is_empty() {
                    continue;
                }
                if !seen.insert(normalize_key(&cleaned)) {
                    continue;
                }
                let id = if item.id.trim().is_empty() {
                    Uuid::new_v4().to_string()
                } else {
                    item.id.trim().to_string()
                };
                let migrated = LongTermItem {
                    id,
                    kind: parse_v1_long_term_kind(&item.kind, item.manual),
                    text: cleaned,
                    updated_at: item.updated_at,
                    manual: item.manual,
                    source_apps: Vec::new(),
                };
                if migrated.manual {
                    manual_lt.push(migrated);
                } else {
                    auto_lt.push(migrated);
                }
            }
            let auto_cap = MAX_LONG_TERM_ITEMS.saturating_sub(manual_lt.len());
            let mut long_term = manual_lt;
            long_term.extend(auto_lt.into_iter().take(auto_cap));
            Self {
                schema_version: SEMANTIC_MEMORY_SCHEMA_VERSION,
                long_term,
                last_dream_at: v1.last_long_term_at,
                total_digest_cost_cny: sanitize_cost(v1.total_digest_cost_cny),
                total_digest_runs: v1.total_digest_runs,
                ..Self::default()
            }
        } else {
            let Ok(mut parsed) = serde_json::from_value::<Self>(raw_value) else {
                return Self {
                    loaded_from_corrupt: true,
                    ..Self::default()
                };
            };
            parsed.schema_version = SEMANTIC_MEMORY_SCHEMA_VERSION;
            parsed.read_only_future_schema = false;
            parsed.loaded_from_corrupt = false;
            parsed.total_digest_cost_cny = sanitize_cost(parsed.total_digest_cost_cny);

            // Canonicalize bundle keys and enforce per-ledger invariants on load.
            let raw_apps = std::mem::take(&mut parsed.apps);
            for (raw_key, mut ledger) in raw_apps {
                let candidate = if !ledger.app_bundle_id.is_empty() {
                    ledger.app_bundle_id.as_str()
                } else {
                    raw_key.as_str()
                };
                let Some(bundle_id) = normalize_bundle_id(candidate) else {
                    continue;
                };
                if ledger.incarnation.trim().is_empty() {
                    ledger.incarnation = Uuid::new_v4().to_string();
                }
                ledger.app_bundle_id = bundle_id.clone();
                ledger.app_name = clean_inline(&ledger.app_name, MAX_APP_NAME_CHARS);
                if ledger.app_name.is_empty() {
                    ledger.app_name = bundle_id.clone();
                }
                while ledger.recent_turns.len() > MAX_RECENT_UTTERANCES_PER_APP {
                    ledger.recent_turns.pop_front();
                }
                while ledger.pending_signals.len() > MAX_PENDING_SIGNALS_PER_APP {
                    if let Some(pos) = ledger
                        .pending_signals
                        .iter()
                        .position(|s| s.kind == SignalKind::Dictation)
                    {
                        ledger.pending_signals.remove(pos);
                    } else {
                        ledger.pending_signals.pop_front();
                    }
                }
                ledger.focus.truncate(MAX_APP_FOCUS_ITEMS);
                ledger.durable.truncate(MAX_APP_DURABLE_ITEMS);
                ledger.in_flight_signals.clear();
                parsed.apps.insert(bundle_id, ledger);
            }
            parsed
        };

        state.prune_stale(now);
        state
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        ensure!(
            !self.read_only_future_schema,
            "refusing to overwrite semantic memory file written by a newer schema version"
        );
        let has_in_flight = self
            .apps
            .values()
            .any(|ledger| !ledger.in_flight_signals.is_empty());

        let mut working = if has_in_flight {
            let mut copy = self.clone();
            for ledger in copy.apps.values_mut() {
                ledger.restore_in_flight();
            }
            Some(copy)
        } else {
            None
        };

        let mut bytes = serde_json::to_vec(working.as_ref().unwrap_or(self))
            .context("cannot serialize semantic memory state")?;

        if bytes.len() as u64 > crate::persistence::MAX_DOCUMENT_BYTES {
            let trimmed = working.get_or_insert_with(|| self.clone());
            // 1. Trim weak Dictation pending signals oldest-first across apps.
            while bytes.len() as u64 > crate::persistence::MAX_DOCUMENT_BYTES {
                let Some(key) = trimmed
                    .apps
                    .iter()
                    .filter_map(|(k, l)| {
                        l.pending_signals
                            .iter()
                            .position(|s| s.kind == SignalKind::Dictation)
                            .map(|pos| (l.pending_signals[pos].timestamp, k.clone(), pos))
                    })
                    .min_by_key(|(ts, _, _)| *ts)
                else {
                    break;
                };
                if let Some(ledger) = trimmed.apps.get_mut(&key.1) {
                    ledger.pending_signals.remove(key.2);
                }
                bytes = serde_json::to_vec(&*trimmed)
                    .context("cannot serialize semantic memory state")?;
            }
            // 2. Evict only unprotected cold ledgers (no durable items, no fresh focus,
            //    no pending/in-flight corrections, no in-flight signals).
            let reference_now = trimmed
                .apps
                .values()
                .map(|l| l.last_used_at)
                .max()
                .unwrap_or(0)
                .max(trimmed.last_compacted_at.unwrap_or(0))
                .max(trimmed.last_dream_at.unwrap_or(0));
            while bytes.len() as u64 > crate::persistence::MAX_DOCUMENT_BYTES
                && !trimmed.apps.is_empty()
            {
                if let Some(victim) =
                    trimmed.pick_unprotected_save_eviction_candidate(reference_now)
                {
                    trimmed.apps.remove(&victim);
                    bytes = serde_json::to_vec(&*trimmed)
                        .context("cannot serialize semantic memory state")?;
                } else {
                    break;
                }
            }
        }

        ensure!(
            bytes.len() as u64 <= crate::persistence::MAX_DOCUMENT_BYTES,
            "semantic memory document exceeds size limit"
        );
        crate::persistence::atomic_write(path, &bytes)
    }

    pub fn sync_revision(&self) -> u64 {
        self.sync_revision
    }

    pub fn is_read_only_future_schema(&self) -> bool {
        self.read_only_future_schema
    }

    pub fn was_recovered_from_corrupt(&self) -> bool {
        self.loaded_from_corrupt
    }

    pub fn drain_sync_ops(&mut self) -> Vec<SemanticMemorySyncOp> {
        std::mem::take(&mut self.pending_sync_ops)
    }

    pub fn apply_ops_to_crdt(
        ops: &[SemanticMemorySyncOp],
        crdt: &mut SemanticMemoryCrdt,
        clock: &mut HlcClock,
        now_ms: u64,
    ) -> bool {
        apply_ops_to_crdt(ops, crdt, clock, now_ms)
    }

    pub fn seed_crdt_bootstrap(
        &self,
        crdt: &mut SemanticMemoryCrdt,
        clock: &mut HlcClock,
        _now_ms: u64,
    ) -> bool {
        if self.read_only_future_schema || self.loaded_from_corrupt {
            return false;
        }
        let apps: BTreeMap<String, (String, Vec<AppMemoryItem>, Vec<AppMemoryItem>)> = self
            .apps
            .iter()
            .map(|(bundle_id, ledger)| {
                (
                    bundle_id.clone(),
                    (
                        ledger.app_name.clone(),
                        ledger.focus.clone(),
                        ledger.durable.clone(),
                    ),
                )
            })
            .collect();
        crdt.bootstrap_from_local(&self.long_term, &apps, &clock.device)
    }

    fn push_sync_op(&mut self, op: SemanticMemorySyncOp) -> bool {
        if self.read_only_future_schema {
            return false;
        }
        if self.loaded_from_corrupt && op.is_destructive() {
            return false;
        }
        self.pending_sync_ops.push(op);
        true
    }

    fn bump_sync_revision(&mut self) {
        self.sync_revision = self.sync_revision.wrapping_add(1);
    }

    pub fn apply_synced_projection(
        &mut self,
        projected: &ProjectedSemanticMemory,
        excluded_lower: &HashSet<String>,
        now_secs: u64,
    ) -> bool {
        if self.read_only_future_schema {
            return false;
        }
        let excluded: HashSet<String> = excluded_lower
            .iter()
            .filter_map(|raw| normalize_bundle_id(raw))
            .collect();

        let mut next_long_term = Vec::with_capacity(projected.long_term.len());
        for item in &projected.long_term {
            if item.manual || item.source_apps.is_empty() {
                next_long_term.push(item.clone());
                continue;
            }
            let filtered_sources: Vec<String> = item
                .source_apps
                .iter()
                .filter_map(|raw| normalize_bundle_id(raw))
                .filter(|b| !excluded.contains(b))
                .collect();
            if filtered_sources.is_empty() {
                continue;
            }
            let mut cloned = item.clone();
            cloned.source_apps = filtered_sources;
            next_long_term.push(cloned);
        }

        let mut filtered_apps: BTreeMap<String, (&str, Vec<AppMemoryItem>, Vec<AppMemoryItem>)> =
            BTreeMap::new();
        for (raw_key, proj_app) in &projected.apps {
            let candidate = if !proj_app.app_bundle_id.is_empty() {
                proj_app.app_bundle_id.as_str()
            } else {
                raw_key.as_str()
            };
            let Some(bundle_key) = normalize_bundle_id(candidate) else {
                continue;
            };
            if excluded.contains(&bundle_key) {
                continue;
            }
            let mut focus = proj_app.focus.clone();
            focus.truncate(MAX_APP_FOCUS_ITEMS);
            let mut durable = proj_app.durable.clone();
            durable.truncate(MAX_APP_DURABLE_ITEMS);
            if focus.is_empty() && durable.is_empty() {
                continue;
            }
            filtered_apps.insert(bundle_key, (proj_app.app_name.as_str(), focus, durable));
        }

        let mut durable_changed = false;

        // First pass: clear durable/focus on ledgers absent from the projection,
        // and remove them ONLY when all device-local queues are empty.
        let obsolete_keys: Vec<String> = self
            .apps
            .keys()
            .filter(|k| !filtered_apps.contains_key(*k))
            .cloned()
            .collect();
        for key in obsolete_keys {
            let remove_entry = if let Some(ledger) = self.apps.get_mut(&key) {
                if !ledger.focus.is_empty() || !ledger.durable.is_empty() {
                    ledger.focus.clear();
                    ledger.durable.clear();
                    ledger.revision = ledger.revision.wrapping_add(1);
                    durable_changed = true;
                }
                ledger.recent_turns.is_empty()
                    && ledger.pending_signals.is_empty()
                    && ledger.in_flight_signals.is_empty()
            } else {
                false
            };
            if remove_entry {
                self.apps.remove(&key);
            }
        }

        // Second pass: apply projected focus/durable onto existing or new ledgers.
        for (bundle_key, (raw_name, next_focus, next_durable)) in &filtered_apps {
            let cleaned_name = clean_inline(raw_name, MAX_APP_NAME_CHARS);
            if let Some(ledger) = self.apps.get_mut(bundle_key) {
                if !cleaned_name.is_empty() && ledger.app_name != cleaned_name {
                    ledger.app_name = cleaned_name;
                }
                if ledger.focus != *next_focus || ledger.durable != *next_durable {
                    ledger.focus = next_focus.clone();
                    ledger.durable = next_durable.clone();
                    ledger.revision = ledger.revision.wrapping_add(1);
                    durable_changed = true;
                }
                continue;
            }

            if self.apps.len() >= MAX_APP_LEDGERS {
                let victim = self
                    .apps
                    .iter()
                    .filter(|(k, l)| {
                        !filtered_apps.contains_key(*k)
                            && l.durable.is_empty()
                            && l.focus.is_empty()
                            && l.pending_signals.is_empty()
                            && l.in_flight_signals.is_empty()
                    })
                    .min_by_key(|(k, l)| (l.last_used_at, k.as_str()))
                    .map(|(k, _)| k.clone());
                if let Some(victim_key) = victim {
                    self.apps.remove(&victim_key);
                } else {
                    continue;
                }
            }

            let mut ledger = AppLedger::new(bundle_key.clone(), cleaned_name, now_secs);
            ledger.focus = next_focus.clone();
            ledger.durable = next_durable.clone();
            self.apps.insert(bundle_key.clone(), ledger);
            durable_changed = true;
        }

        if self.long_term != next_long_term {
            self.long_term = next_long_term;
            durable_changed = true;
        }

        if durable_changed {
            self.profile_revision = self.profile_revision.wrapping_add(1);
            self.bump_sync_revision();
            true
        } else {
            false
        }
    }

    pub fn record_digest_cost(&mut self, cost_cny: f64) {
        self.total_digest_cost_cny += sanitize_cost(cost_cny);
    }

    fn rollover_daily_budget(&mut self, now: u64) {
        let day = utc_day(now);
        if self.daily_budget.utc_day != day {
            self.daily_budget = DailyBudget {
                utc_day: day,
                micro_runs: 0,
                dream_runs: 0,
            };
        }
    }

    pub fn can_run_micro(&self, now: u64) -> bool {
        self.daily_budget.utc_day != utc_day(now)
            || self.daily_budget.micro_runs < MAX_DAILY_MICRO_RUNS
    }

    pub fn can_run_dream(&self, now: u64) -> bool {
        self.daily_budget.utc_day != utc_day(now)
            || self.daily_budget.dream_runs < MAX_DAILY_DREAM_RUNS
    }

    fn pick_unprotected_save_eviction_candidate(&self, reference_now: u64) -> Option<String> {
        self.apps
            .iter()
            .filter(|(_, l)| {
                l.durable.is_empty()
                    && !l
                        .focus
                        .iter()
                        .any(|item| is_focus_fresh(item, reference_now))
                    && !l.has_correction_signal()
                    && l.in_flight_signals.is_empty()
            })
            .min_by_key(|(k, l)| (l.last_used_at, k.as_str()))
            .map(|(k, _)| k.clone())
    }

    fn pick_eviction_candidate(&self, protect_bundle: Option<&str>) -> Option<String> {
        self.apps
            .iter()
            .filter(|(k, _)| protect_bundle != Some(k.as_str()))
            .min_by_key(|(k, l)| {
                (
                    !l.in_flight_signals.is_empty(),
                    l.has_correction_signal(),
                    !l.durable.is_empty(),
                    !l.focus.is_empty(),
                    l.last_used_at,
                    k.as_str(),
                )
            })
            .map(|(k, _)| k.clone())
    }

    fn enforce_app_ledger_cap(&mut self, protect_bundle: Option<&str>) -> bool {
        let mut evicted = false;
        while self.apps.len() > MAX_APP_LEDGERS {
            let Some(victim) = self.pick_eviction_candidate(protect_bundle) else {
                break;
            };
            self.apps.remove(&victim);
            evicted = true;
        }
        evicted
    }

    pub fn prune_stale(&mut self, now: u64) -> bool {
        let mut changed = false;
        for ledger in self.apps.values_mut() {
            let before = ledger.focus.len();
            ledger.focus.retain(|item| is_focus_fresh(item, now));
            if ledger.focus.len() != before {
                changed = true;
            }
        }
        let before_apps = self.apps.len();
        self.apps.retain(|_, ledger| {
            let is_cold = now.saturating_sub(ledger.last_used_at) > COLD_LEDGER_PRUNE_SECS;
            let is_empty_value = ledger.durable.is_empty()
                && ledger.focus.is_empty()
                && !ledger.has_correction_signal()
                && ledger.in_flight_signals.is_empty();
            !(is_cold && is_empty_value)
        });
        if self.apps.len() != before_apps {
            changed = true;
        }
        if self.enforce_app_ledger_cap(None) {
            changed = true;
        }
        let before_thread = self.working_thread.len();
        self.working_thread
            .retain(|entry| now.saturating_sub(entry.timestamp) <= WORKING_THREAD_TTL_SECS);
        if self.working_thread.len() != before_thread {
            changed = true;
        }
        changed
    }

    pub fn record_dictation(&mut self, signal: PendingSignal, now: u64) -> bool {
        if signal.kind == SignalKind::Correction {
            return self.record_correction(signal, now);
        }
        let Some(bundle_id) = normalize_bundle_id(&signal.app_bundle_id) else {
            return false;
        };
        let mut signal = sanitize_signal(signal, bundle_id.clone(), now);
        signal.kind = SignalKind::Dictation;
        let primary = if !signal.final_text.is_empty() {
            signal.final_text.as_str()
        } else {
            signal.raw_text.as_str()
        };
        if primary.chars().count() < MIN_DICTATION_CHARS {
            return false;
        }
        let utterance_text = clean_inline_tail(primary, MAX_RECENT_UTTERANCE_CHARS);
        let thread_text = clean_inline_tail(primary, 120);
        let app_name = signal.app_name.clone();
        let window_title = signal.window_title.clone();
        let recording_id = signal.recording_id.clone();
        let signal_ts = signal.timestamp;

        let ledger = self
            .apps
            .entry(bundle_id.clone())
            .or_insert_with(|| AppLedger::new(bundle_id.clone(), app_name.clone(), now));
        if !app_name.is_empty() {
            ledger.app_name = app_name.clone();
        }
        ledger.last_used_at = ledger.last_used_at.max(now);

        if !recording_id.is_empty()
            && let Some(existing) = ledger
                .recent_turns
                .iter_mut()
                .find(|u| u.recording_id == recording_id)
        {
            existing.text = utterance_text;
            existing.timestamp = signal_ts;
        } else {
            ledger.recent_turns.push_back(RecentUtterance {
                recording_id: recording_id.clone(),
                text: utterance_text,
                timestamp: signal_ts,
            });
            while ledger.recent_turns.len() > MAX_RECENT_UTTERANCES_PER_APP {
                ledger.recent_turns.pop_front();
            }
        }

        ledger.push_pending_signal(signal);
        self.record_working_thread_entry(
            WorkingThreadEntry {
                recording_id,
                app_bundle_id: bundle_id.clone(),
                app_name,
                window_title,
                text: thread_text,
                timestamp: now,
            },
            now,
        );
        self.enforce_app_ledger_cap(Some(&bundle_id));
        true
    }

    pub fn record_correction(&mut self, signal: PendingSignal, now: u64) -> bool {
        let Some(bundle_id) = normalize_bundle_id(&signal.app_bundle_id) else {
            return false;
        };
        let mut signal = sanitize_signal(signal, bundle_id.clone(), now);
        signal.kind = SignalKind::Correction;
        if signal.raw_text.is_empty()
            || signal.final_text.is_empty()
            || signal.raw_text == signal.final_text
        {
            return false;
        }
        let app_name = signal.app_name.clone();
        let recording_id = signal.recording_id.clone();
        let replacement = clean_inline_tail(&signal.final_text, MAX_RECENT_UTTERANCE_CHARS);

        let ledger = self
            .apps
            .entry(bundle_id.clone())
            .or_insert_with(|| AppLedger::new(bundle_id.clone(), app_name.clone(), now));
        if !app_name.is_empty() {
            ledger.app_name = app_name;
        }
        ledger.last_used_at = ledger.last_used_at.max(now);

        if !recording_id.is_empty()
            && let Some(existing) = ledger
                .recent_turns
                .iter_mut()
                .find(|u| u.recording_id == recording_id)
        {
            existing.text = replacement.clone();
            existing.timestamp = now;
        }

        ledger.push_pending_signal(signal);
        if !recording_id.is_empty()
            && let Some(existing) = self
                .working_thread
                .iter_mut()
                .find(|entry| entry.recording_id == recording_id)
        {
            existing.text = clean_inline_tail(&replacement, 120);
            existing.timestamp = now;
        }
        self.enforce_app_ledger_cap(Some(&bundle_id));
        true
    }

    fn record_working_thread_entry(&mut self, entry: WorkingThreadEntry, now: u64) {
        self.working_thread
            .retain(|item| now.saturating_sub(item.timestamp) <= WORKING_THREAD_TTL_SECS);
        if !entry.recording_id.is_empty()
            && let Some(existing) = self
                .working_thread
                .iter_mut()
                .find(|item| item.recording_id == entry.recording_id)
        {
            *existing = entry;
            return;
        }
        self.working_thread.push_back(entry);
        while self.working_thread.len() > MAX_WORKING_THREAD_ITEMS {
            self.working_thread.pop_front();
        }
    }

    pub fn recent_turns_for(&self, bundle_id: &str) -> Vec<String> {
        let Some(key) = normalize_bundle_id(bundle_id) else {
            return Vec::new();
        };
        self.apps
            .get(&key)
            .map(|ledger| ledger.recent_turns.iter().map(|u| u.text.clone()).collect())
            .unwrap_or_default()
    }

    fn retract_long_term_sources(
        &mut self,
        mut is_removed: impl FnMut(&str) -> bool,
    ) -> (bool, Vec<String>, Vec<LongTermItem>) {
        let mut changed = false;
        let mut deleted_ids = Vec::new();
        let mut updated_items = Vec::new();
        self.long_term.retain_mut(|item| {
            if item.manual || item.source_apps.is_empty() {
                return true;
            }
            let before = item.source_apps.len();
            item.source_apps.retain(|bundle| !is_removed(bundle));
            if item.source_apps.len() != before {
                changed = true;
                if item.source_apps.is_empty() {
                    deleted_ids.push(item.id.clone());
                    return false;
                }
                updated_items.push(item.clone());
            }
            !item.source_apps.is_empty()
        });
        (changed, deleted_ids, updated_items)
    }

    pub fn purge_excluded(&mut self, excluded_bundle_ids: &[String]) -> bool {
        if excluded_bundle_ids.is_empty() {
            return false;
        }
        let before_apps = self.apps.len();
        self.apps.retain(|bundle, _| {
            !crate::context::bundle_id_is_excluded(bundle, excluded_bundle_ids)
        });
        let apps_changed = self.apps.len() != before_apps;
        let mut signals_changed = false;
        for ledger in self.apps.values_mut() {
            let before_pending = ledger.pending_signals.len();
            ledger.pending_signals.retain(|signal| {
                !crate::context::bundle_id_is_excluded(&signal.app_bundle_id, excluded_bundle_ids)
            });
            let before_in_flight = ledger.in_flight_signals.len();
            ledger.in_flight_signals.retain(|signal| {
                !crate::context::bundle_id_is_excluded(&signal.app_bundle_id, excluded_bundle_ids)
            });
            if ledger.pending_signals.len() != before_pending
                || ledger.in_flight_signals.len() != before_in_flight
            {
                signals_changed = true;
            }
        }
        let before_thread = self.working_thread.len();
        self.working_thread.retain(|entry| {
            !crate::context::bundle_id_is_excluded(&entry.app_bundle_id, excluded_bundle_ids)
        });
        let thread_changed = self.working_thread.len() != before_thread;
        let (retracted, _, _) = self.retract_long_term_sources(|bundle| {
            crate::context::bundle_id_is_excluded(bundle, excluded_bundle_ids)
        });
        if apps_changed || signals_changed || thread_changed || retracted {
            self.profile_revision = self.profile_revision.wrapping_add(1);
            if (apps_changed || retracted)
                && !self.read_only_future_schema
                && !self.loaded_from_corrupt
            {
                self.bump_sync_revision();
            }
            true
        } else {
            false
        }
    }

    pub fn restore_in_flight_for_app(
        &mut self,
        bundle_id: &str,
        incarnation: &str,
        excluded_bundle_ids: &[String],
    ) {
        let Some(key) = normalize_bundle_id(bundle_id) else {
            return;
        };
        if crate::context::bundle_id_is_excluded(&key, excluded_bundle_ids) {
            self.apps.remove(&key);
            return;
        }
        if let Some(ledger) = self.apps.get_mut(&key)
            && ledger.incarnation == incarnation
        {
            ledger.restore_in_flight();
        }
    }

    pub fn restore_all_in_flight(&mut self, excluded_bundle_ids: &[String]) {
        self.apps.retain(|bundle, _| {
            !crate::context::bundle_id_is_excluded(bundle, excluded_bundle_ids)
        });
        for ledger in self.apps.values_mut() {
            ledger.restore_in_flight();
        }
    }

    pub fn needs_deep_dream(&self, now: u64) -> bool {
        if self.compacted_since_dream < DREAM_COMPACTED_THRESHOLD {
            return false;
        }
        if self
            .last_dream_at
            .is_some_and(|t| now.saturating_sub(t) < DREAM_MIN_INTERVAL_SECS)
        {
            return false;
        }
        !self.long_term.is_empty()
            || self.apps.values().any(|ledger| {
                ledger
                    .focus
                    .iter()
                    .any(|item| item.confidence == Confidence::High && is_focus_fresh(item, now))
                    || ledger
                        .durable
                        .iter()
                        .any(|item| item.confidence == Confidence::High)
            })
    }

    pub fn should_schedule_digest(&self, now: u64) -> bool {
        let micro_ready = self.can_run_micro(now)
            && self.apps.values().any(|ledger| {
                ledger.in_flight_signals.is_empty()
                    && (ledger.pending_signals.len() >= MICRO_COMPACTION_THRESHOLD
                        || ledger
                            .pending_signals
                            .iter()
                            .any(|s| s.kind == SignalKind::Correction))
            });
        micro_ready || (self.can_run_dream(now) && self.needs_deep_dream(now))
    }

    pub fn prepare_micro_compaction(
        &mut self,
        dictionary_terms: Vec<String>,
        now: u64,
        force: bool,
    ) -> Vec<AppCompactionSnapshot> {
        self.rollover_daily_budget(now);
        if !force && !self.can_run_micro(now) {
            return Vec::new();
        }
        let max_apps = if force {
            MAX_MICRO_APPS_PER_PASS
        } else {
            MAX_MICRO_APPS_PER_PASS
                .min(MAX_DAILY_MICRO_RUNS.saturating_sub(self.daily_budget.micro_runs) as usize)
        };
        if max_apps == 0 {
            return Vec::new();
        }

        let mut candidates: Vec<(bool, bool, u64, String)> = self
            .apps
            .iter()
            .filter_map(|(bundle_id, ledger)| {
                if !ledger.in_flight_signals.is_empty() || ledger.pending_signals.is_empty() {
                    return None;
                }
                let has_corr = ledger
                    .pending_signals
                    .iter()
                    .any(|s| s.kind == SignalKind::Correction);
                let threshold_met = ledger.pending_signals.len() >= MICRO_COMPACTION_THRESHOLD;
                if !force && !has_corr && !threshold_met {
                    return None;
                }
                Some((
                    has_corr,
                    threshold_met,
                    ledger.last_used_at,
                    bundle_id.clone(),
                ))
            })
            .collect();

        if candidates.is_empty() {
            return Vec::new();
        }

        candidates.sort_by(|a, b| {
            b.0.cmp(&a.0)
                .then_with(|| b.1.cmp(&a.1))
                .then_with(|| b.2.cmp(&a.2))
                .then_with(|| a.3.cmp(&b.3))
        });
        candidates.truncate(max_apps);

        let cleaned_terms = clean_dictionary_terms(dictionary_terms);
        let folded_terms: Vec<String> = cleaned_terms.iter().map(|t| normalize_key(t)).collect();
        let global_profile = self.long_term.clone();

        let mut snapshots = Vec::with_capacity(candidates.len());
        for (_, _, _, bundle_id) in candidates {
            let Some(ledger) = self.apps.get_mut(&bundle_id) else {
                continue;
            };
            let take_count = ledger.pending_signals.len().min(MAX_MICRO_BATCH_SIGNALS);
            let mut claimed = Vec::with_capacity(take_count);
            for _ in 0..take_count {
                if let Some(sig) = ledger.pending_signals.pop_front() {
                    claimed.push(sig);
                }
            }
            if claimed.is_empty() {
                continue;
            }
            let has_strong_anchor = claimed.iter().any(|s| {
                s.kind == SignalKind::Correction
                    || !s.window_title.is_empty()
                    || !s.cursor_snippet.is_empty()
                    || signal_overlaps_dictionary(s, &folded_terms)
            });
            let signal_ids = claimed.iter().map(|s| s.id.clone()).collect();
            ledger.in_flight_signals = claimed.clone();

            let existing_focus = ledger
                .focus
                .iter()
                .filter(|item| is_focus_fresh(item, now))
                .cloned()
                .collect();
            let existing_durable = ledger.durable.clone();

            self.daily_budget.micro_runs = self.daily_budget.micro_runs.saturating_add(1);
            snapshots.push(AppCompactionSnapshot {
                meta: AppCompactionMeta {
                    app_bundle_id: bundle_id,
                    incarnation: ledger.incarnation.clone(),
                    ledger_revision: ledger.revision,
                    profile_revision: self.profile_revision,
                    signal_ids,
                    has_strong_anchor,
                    dictionary_terms: cleaned_terms.clone(),
                },
                app_name: ledger.app_name.clone(),
                signals: claimed,
                existing_focus,
                existing_durable,
                global_profile: global_profile.clone(),
                dictionary_terms: cleaned_terms.clone(),
            });
        }

        snapshots
    }

    pub fn apply_app_compaction(
        &mut self,
        meta: &AppCompactionMeta,
        output: AppCompactionOutput,
        cost_cny: f64,
        now: u64,
    ) -> bool {
        self.record_digest_cost(cost_cny);
        if self.profile_revision != meta.profile_revision {
            return false;
        }
        let Some(ledger) = self.apps.get_mut(&meta.app_bundle_id) else {
            return false;
        };
        if ledger.incarnation != meta.incarnation || ledger.revision != meta.ledger_revision {
            return false;
        }

        let consumed: HashSet<&str> = meta.signal_ids.iter().map(String::as_str).collect();
        let consumed_signals: Vec<PendingSignal> = ledger
            .in_flight_signals
            .iter()
            .filter(|s| consumed.contains(s.id.as_str()))
            .cloned()
            .collect();
        let signal_corpus = collect_signal_corpus(&consumed_signals);
        let anchor_corpus = collect_anchor_corpus(&consumed_signals, &meta.dictionary_terms);
        let consumed_by_id: HashMap<&str, &PendingSignal> = consumed_signals
            .iter()
            .map(|s| (s.id.as_str(), s))
            .collect();
        ledger
            .in_flight_signals
            .retain(|s| !consumed.contains(s.id.as_str()));
        ledger
            .pending_signals
            .retain(|s| !consumed.contains(s.id.as_str()));

        // Merge focus items with ID-preserving lookup and item-level Evidence Gate.
        let app_bundle_id = ledger.app_bundle_id.clone();
        let app_name = ledger.app_name.clone();
        let prev_focus_raw = ledger.focus.clone();
        let prev_focus_items: Vec<AppMemoryItem> = ledger
            .focus
            .drain(..)
            .filter(|item| is_focus_fresh(item, now))
            .collect();
        let prev_focus_by_id: HashMap<String, &AppMemoryItem> = prev_focus_items
            .iter()
            .map(|item| (item.id.clone(), item))
            .collect();
        let prev_focus_by_key: HashMap<String, &AppMemoryItem> = prev_focus_items
            .iter()
            .map(|item| (normalize_key(&item.text), item))
            .collect();
        let mut next_focus: Vec<AppMemoryItem> = Vec::new();
        let mut focus_index: HashMap<String, usize> = HashMap::new();
        for candidate in output.focus {
            let text = clean_inline(&candidate.text, MAX_DIGEST_ITEM_CHARS);
            if text.is_empty() {
                continue;
            }
            let key = normalize_key(&text);
            let prev = candidate
                .source_id
                .as_deref()
                .and_then(|id| prev_focus_by_id.get(id.trim()).copied())
                .or_else(|| prev_focus_by_key.get(&key).copied());
            let (supported, anchor_supports) = evaluate_item_provenance(
                &key,
                candidate.anchor,
                &candidate.evidence_signal_ids,
                &consumed_by_id,
                &signal_corpus,
                &anchor_corpus,
                meta,
            );
            let mentions = match prev {
                Some(p) if supported => p.mentions.saturating_add(1),
                Some(p) => p.mentions,
                None => 1,
            };
            let prev_high = prev.is_some_and(|p| p.confidence == Confidence::High);
            let gated_confidence = if candidate.confidence == Confidence::High
                && (anchor_supports || prev_high || mentions >= 2)
            {
                Confidence::High
            } else {
                Confidence::Medium
            };
            let scope_hint = candidate
                .scope_hint
                .as_deref()
                .map(|s| clean_inline(s, MAX_SCOPE_HINT_CHARS))
                .filter(|s| !s.is_empty())
                .or_else(|| prev.and_then(|p| p.scope_hint.clone()));
            if let Some(&idx) = focus_index.get(&key) {
                if gated_confidence == Confidence::High {
                    next_focus[idx].confidence = Confidence::High;
                    next_focus[idx].text = text;
                }
                if next_focus[idx].scope_hint.is_none() {
                    next_focus[idx].scope_hint = scope_hint;
                }
                continue;
            }
            let id = prev
                .map(|p| p.id.clone())
                .unwrap_or_else(|| Uuid::new_v4().to_string());
            let updated_at = match prev {
                Some(p) if !supported => p.updated_at,
                _ => now,
            };
            focus_index.insert(key, next_focus.len());
            next_focus.push(AppMemoryItem {
                id,
                kind: AppMemoryKind::Focus,
                text,
                confidence: gated_confidence,
                updated_at,
                mentions,
                scope_hint,
            });
        }
        let uncapped_focus_ids: HashSet<String> =
            next_focus.iter().map(|item| item.id.clone()).collect();
        cap_app_items(&mut next_focus, MAX_APP_FOCUS_ITEMS);

        let mut emitted_ops: Vec<SemanticMemorySyncOp> = Vec::new();
        for prev in &prev_focus_items {
            if !uncapped_focus_ids.contains(&prev.id) {
                emitted_ops.push(SemanticMemorySyncOp::DeleteAppItem {
                    app_bundle_id: app_bundle_id.clone(),
                    is_focus: true,
                    id: prev.id.clone(),
                });
            }
        }
        for item in &next_focus {
            if prev_focus_by_id.get(&item.id).copied() != Some(item) {
                emitted_ops.push(SemanticMemorySyncOp::UpsertAppItem {
                    app_bundle_id: app_bundle_id.clone(),
                    app_name: app_name.clone(),
                    is_focus: true,
                    item: item.clone(),
                });
            }
        }
        let focus_changed = prev_focus_raw != next_focus;
        ledger.focus = next_focus;

        // Merge durable items with ID-preserving lookup and item-level Evidence Gate.
        let prev_durable_items: Vec<AppMemoryItem> = std::mem::take(&mut ledger.durable);
        let prev_durable_by_id: HashMap<String, &AppMemoryItem> = prev_durable_items
            .iter()
            .map(|item| (item.id.clone(), item))
            .collect();
        let prev_durable_by_key: HashMap<String, &AppMemoryItem> = prev_durable_items
            .iter()
            .map(|item| (normalize_key(&item.text), item))
            .collect();
        let mut next_durable: Vec<AppMemoryItem> = Vec::new();
        let mut durable_index: HashMap<String, usize> = HashMap::new();
        for candidate in output.durable {
            let text = clean_inline(&candidate.text, MAX_DIGEST_ITEM_CHARS);
            if text.is_empty() {
                continue;
            }
            let kind = match candidate.kind {
                AppMemoryKind::Focus => AppMemoryKind::Entity,
                other => other,
            };
            let key = normalize_key(&text);
            let prev = candidate
                .source_id
                .as_deref()
                .and_then(|id| prev_durable_by_id.get(id.trim()).copied())
                .or_else(|| prev_durable_by_key.get(&key).copied());
            let (supported, anchor_supports) = evaluate_item_provenance(
                &key,
                candidate.anchor,
                &candidate.evidence_signal_ids,
                &consumed_by_id,
                &signal_corpus,
                &anchor_corpus,
                meta,
            );
            let mentions = match prev {
                Some(p) if supported => p.mentions.saturating_add(1),
                Some(p) => p.mentions,
                None => 1,
            };
            let prev_high = prev.is_some_and(|p| p.confidence == Confidence::High);
            let gated_confidence = if candidate.confidence == Confidence::High
                && (anchor_supports || prev_high || mentions >= 2)
            {
                Confidence::High
            } else {
                Confidence::Medium
            };
            let scope_hint = candidate
                .scope_hint
                .as_deref()
                .map(|s| clean_inline(s, MAX_SCOPE_HINT_CHARS))
                .filter(|s| !s.is_empty())
                .or_else(|| prev.and_then(|p| p.scope_hint.clone()));
            if let Some(&idx) = durable_index.get(&key) {
                if gated_confidence == Confidence::High {
                    next_durable[idx].confidence = Confidence::High;
                    next_durable[idx].kind = kind;
                    next_durable[idx].text = text;
                }
                if next_durable[idx].scope_hint.is_none() {
                    next_durable[idx].scope_hint = scope_hint;
                }
                continue;
            }
            let id = prev
                .map(|p| p.id.clone())
                .unwrap_or_else(|| Uuid::new_v4().to_string());
            let updated_at = match prev {
                Some(p) if !supported => p.updated_at,
                _ => now,
            };
            durable_index.insert(key, next_durable.len());
            next_durable.push(AppMemoryItem {
                id,
                kind,
                text,
                confidence: gated_confidence,
                updated_at,
                mentions,
                scope_hint,
            });
        }
        let uncapped_durable_ids: HashSet<String> =
            next_durable.iter().map(|item| item.id.clone()).collect();
        cap_app_items(&mut next_durable, MAX_APP_DURABLE_ITEMS);

        for prev in &prev_durable_items {
            if !uncapped_durable_ids.contains(&prev.id) {
                emitted_ops.push(SemanticMemorySyncOp::DeleteAppItem {
                    app_bundle_id: app_bundle_id.clone(),
                    is_focus: false,
                    id: prev.id.clone(),
                });
            }
        }
        for item in &next_durable {
            if prev_durable_by_id.get(&item.id).copied() != Some(item) {
                emitted_ops.push(SemanticMemorySyncOp::UpsertAppItem {
                    app_bundle_id: app_bundle_id.clone(),
                    app_name: app_name.clone(),
                    is_focus: false,
                    item: item.clone(),
                });
            }
        }
        let durable_changed = prev_durable_items != next_durable;
        ledger.durable = next_durable;
        if focus_changed || durable_changed {
            ledger.revision = ledger.revision.wrapping_add(1);
        }

        ledger.last_compacted_at = Some(now);
        let mut recorded_any_sync_op = false;
        for op in emitted_ops {
            recorded_any_sync_op |= self.push_sync_op(op);
        }
        if recorded_any_sync_op {
            self.bump_sync_revision();
        }
        self.last_compacted_at = Some(now);
        self.compacted_since_dream = self
            .compacted_since_dream
            .saturating_add(consumed.len() as u32);
        self.total_digest_runs = self.total_digest_runs.saturating_add(1);
        self.last_error = None;
        true
    }

    pub fn prepare_deep_dream(
        &mut self,
        dictionary_terms: Vec<String>,
        now: u64,
        force: bool,
    ) -> Option<DeepDreamSnapshot> {
        self.prune_stale(now);
        self.rollover_daily_budget(now);
        if !force && !self.needs_deep_dream(now) {
            return None;
        }
        if !force && !self.can_run_dream(now) {
            return None;
        }

        let mut app_inputs: Vec<DeepDreamAppInput> = self
            .apps
            .values()
            .filter_map(|ledger| {
                let fresh_focus: Vec<AppMemoryItem> = ledger
                    .focus
                    .iter()
                    .filter(|item| item.confidence == Confidence::High && is_focus_fresh(item, now))
                    .cloned()
                    .collect();
                let high_durable: Vec<AppMemoryItem> = ledger
                    .durable
                    .iter()
                    .filter(|item| item.confidence == Confidence::High)
                    .cloned()
                    .collect();
                if fresh_focus.is_empty() && high_durable.is_empty() {
                    return None;
                }
                Some(DeepDreamAppInput {
                    app_bundle_id: ledger.app_bundle_id.clone(),
                    app_name: ledger.app_name.clone(),
                    incarnation: ledger.incarnation.clone(),
                    revision: ledger.revision,
                    last_used_at: ledger.last_used_at,
                    focus: fresh_focus,
                    durable: high_durable,
                })
            })
            .collect();

        if app_inputs.is_empty() && self.long_term.is_empty() {
            return None;
        }

        app_inputs.sort_by(|a, b| {
            b.last_used_at
                .cmp(&a.last_used_at)
                .then_with(|| a.app_bundle_id.cmp(&b.app_bundle_id))
        });
        app_inputs.truncate(MAX_DREAM_APPS);

        let participating_apps = app_inputs
            .iter()
            .map(|a| (a.app_bundle_id.clone(), a.incarnation.clone(), a.revision))
            .collect();

        self.daily_budget.dream_runs = self.daily_budget.dream_runs.saturating_add(1);
        Some(DeepDreamSnapshot {
            meta: DeepDreamMeta {
                profile_revision: self.profile_revision,
                participating_apps,
            },
            apps: app_inputs,
            existing_long_term: self.long_term.clone(),
            dictionary_terms: clean_dictionary_terms(dictionary_terms),
        })
    }

    pub fn apply_deep_dream(
        &mut self,
        meta: &DeepDreamMeta,
        output: DeepDreamOutput,
        excluded_bundle_ids: &[String],
        cost_cny: f64,
        now: u64,
    ) -> bool {
        self.record_digest_cost(cost_cny);
        self.total_digest_runs = self.total_digest_runs.saturating_add(1);
        if self.profile_revision != meta.profile_revision {
            return false;
        }
        let all_participants_intact = meta.participating_apps.iter().all(|(bundle, inc, rev)| {
            !crate::context::bundle_id_is_excluded(bundle, excluded_bundle_ids)
                && self
                    .apps
                    .get(bundle)
                    .is_some_and(|ledger| ledger.incarnation == *inc && ledger.revision == *rev)
        });
        if !all_participants_intact {
            return false;
        }

        let participating_map: HashMap<&str, (&str, u64)> = meta
            .participating_apps
            .iter()
            .map(|(bundle, inc, rev)| (bundle.as_str(), (inc.as_str(), *rev)))
            .collect();

        let valid_source_bundles: HashSet<&str> = meta
            .participating_apps
            .iter()
            .map(|(bundle, _, _)| bundle.as_str())
            .collect();

        let mut manual_items = Vec::new();
        let mut prev_auto_items: Vec<LongTermItem> = Vec::new();
        let mut existing_auto: HashMap<String, LongTermItem> = HashMap::new();
        for item in self.long_term.drain(..) {
            if item.manual {
                manual_items.push(item);
            } else {
                prev_auto_items.push(item.clone());
                existing_auto.insert(normalize_key(&item.text), item);
            }
        }
        let existing_auto_by_id: HashMap<&str, &LongTermItem> = prev_auto_items
            .iter()
            .map(|item| (item.id.as_str(), item))
            .collect();

        let mut seen: HashSet<String> = manual_items
            .iter()
            .map(|item| normalize_key(&item.text))
            .collect();

        let auto_cap = MAX_LONG_TERM_ITEMS
            .saturating_sub(manual_items.len())
            .min(MAX_AUTO_LONG_TERM_ITEMS);
        let mut auto_items = Vec::new();
        let mut llm_kept_auto_ids: HashSet<String> = HashSet::new();
        for candidate in output.global_profile {
            let text = clean_inline(&candidate.text, MAX_DIGEST_ITEM_CHARS);
            if text.is_empty() {
                continue;
            }
            let key = normalize_key(&text);
            if seen.contains(&key) {
                continue;
            }
            let kind = match candidate.kind {
                LongTermKind::UserNote => LongTermKind::Domain,
                other => other,
            };
            let prev = existing_auto.get(&key);
            let mut source_seen = HashSet::new();
            let mut source_apps: Vec<String> = Vec::new();
            if let Some(prev_item) = prev {
                for raw in &prev_item.source_apps {
                    if let Some(bundle) = normalize_bundle_id(raw)
                        && !crate::context::bundle_id_is_excluded(&bundle, excluded_bundle_ids)
                        && source_seen.insert(bundle.clone())
                    {
                        source_apps.push(bundle);
                    }
                }
            }
            for raw in candidate.source_apps {
                if let Some(bundle) = normalize_bundle_id(&raw)
                    && valid_source_bundles.contains(bundle.as_str())
                    && source_seen.insert(bundle.clone())
                {
                    source_apps.push(bundle);
                }
            }
            let is_legacy_v1 = prev.is_some_and(|p| p.source_apps.is_empty());
            if !is_legacy_v1 && source_apps.is_empty() {
                continue;
            }
            seen.insert(key);
            if let Some(p) = prev {
                llm_kept_auto_ids.insert(p.id.clone());
            }
            if auto_items.len() >= auto_cap {
                continue;
            }
            let id = prev
                .map(|p| p.id.clone())
                .unwrap_or_else(|| Uuid::new_v4().to_string());
            auto_items.push(LongTermItem {
                id,
                kind,
                text,
                updated_at: now,
                manual: false,
                source_apps,
            });
        }

        let mut emitted_ops: Vec<SemanticMemorySyncOp> = Vec::new();
        for prev in &prev_auto_items {
            if !llm_kept_auto_ids.contains(&prev.id) {
                emitted_ops.push(SemanticMemorySyncOp::DeleteLongTerm {
                    id: prev.id.clone(),
                });
            }
        }
        for item in &auto_items {
            if existing_auto_by_id.get(item.id.as_str()).copied() != Some(item) {
                emitted_ops.push(SemanticMemorySyncOp::UpsertLongTerm(item.clone()));
            }
        }

        manual_items.extend(auto_items);
        self.long_term = manual_items;

        let mut retired_bundles: HashSet<String> = HashSet::new();
        for retire in output.retire_focus {
            let Some(bundle_id) = normalize_bundle_id(&retire.app_bundle_id) else {
                continue;
            };
            let Some(&(inc, rev)) = participating_map.get(bundle_id.as_str()) else {
                continue;
            };
            if let Some(ledger) = self.apps.get_mut(&bundle_id)
                && ledger.incarnation == inc
                && ledger.revision == rev
            {
                let before = ledger.focus.len();
                ledger.focus.retain(|item| item.id != retire.id);
                if ledger.focus.len() != before {
                    retired_bundles.insert(bundle_id.clone());
                    emitted_ops.push(SemanticMemorySyncOp::DeleteAppItem {
                        app_bundle_id: bundle_id,
                        is_focus: true,
                        id: retire.id,
                    });
                }
            }
        }
        for bundle_id in retired_bundles {
            if let Some(ledger) = self.apps.get_mut(&bundle_id) {
                ledger.revision = ledger.revision.wrapping_add(1);
            }
        }

        let mut recorded_any_sync_op = false;
        for op in emitted_ops {
            recorded_any_sync_op |= self.push_sync_op(op);
        }
        if recorded_any_sync_op {
            self.bump_sync_revision();
        }

        self.compacted_since_dream = 0;
        self.last_dream_at = Some(now);
        self.last_error = None;
        true
    }

    pub fn add_manual_note(&mut self, text: &str, now: u64) -> Result<LongTermItem> {
        let cleaned = clean_inline(text, usize::MAX);
        ensure!(!cleaned.is_empty(), "semantic memory note cannot be empty");
        ensure!(
            cleaned.chars().count() <= MAX_MANUAL_NOTE_CHARS,
            "semantic memory note exceeds {MAX_MANUAL_NOTE_CHARS} characters"
        );
        let key = normalize_key(&cleaned);
        if let Some(existing) = self
            .long_term
            .iter_mut()
            .find(|item| normalize_key(&item.text) == key)
        {
            existing.text = cleaned;
            existing.kind = LongTermKind::UserNote;
            existing.manual = true;
            existing.updated_at = now;
            existing.source_apps.clear();
            let updated = existing.clone();
            self.profile_revision = self.profile_revision.wrapping_add(1);
            if self.push_sync_op(SemanticMemorySyncOp::UpsertLongTerm(updated.clone())) {
                self.bump_sync_revision();
            }
            return Ok(updated);
        }
        if self.long_term.len() >= MAX_LONG_TERM_ITEMS {
            let oldest_auto = self
                .long_term
                .iter()
                .enumerate()
                .filter(|(_, item)| !item.manual)
                .min_by_key(|(_, item)| item.updated_at)
                .map(|(idx, _)| idx);
            if let Some(idx) = oldest_auto {
                self.long_term.remove(idx);
            } else {
                bail!("long-term semantic memory is full");
            }
        }
        let item = LongTermItem {
            id: Uuid::new_v4().to_string(),
            kind: LongTermKind::UserNote,
            text: cleaned,
            updated_at: now,
            manual: true,
            source_apps: Vec::new(),
        };
        self.long_term.push(item.clone());
        self.profile_revision = self.profile_revision.wrapping_add(1);
        if self.push_sync_op(SemanticMemorySyncOp::UpsertLongTerm(item.clone())) {
            self.bump_sync_revision();
        }
        Ok(item)
    }

    pub fn delete_item(&mut self, layer: &str, id: &str, app_bundle_id: Option<&str>) -> bool {
        match layer {
            "long_term" | "global_profile" => {
                let before = self.long_term.len();
                self.long_term.retain(|item| item.id != id);
                if self.long_term.len() != before {
                    self.profile_revision = self.profile_revision.wrapping_add(1);
                    if self.push_sync_op(SemanticMemorySyncOp::DeleteLongTerm { id: id.to_owned() })
                    {
                        self.bump_sync_revision();
                    }
                    true
                } else {
                    false
                }
            }
            "focus" => {
                let Some(bundle) = app_bundle_id.and_then(normalize_bundle_id) else {
                    return false;
                };
                let Some(ledger) = self.apps.get_mut(&bundle) else {
                    return false;
                };
                let before = ledger.focus.len();
                ledger.focus.retain(|item| item.id != id);
                if ledger.focus.len() != before {
                    ledger.revision = ledger.revision.wrapping_add(1);
                    if self.push_sync_op(SemanticMemorySyncOp::DeleteAppItem {
                        app_bundle_id: bundle,
                        is_focus: true,
                        id: id.to_owned(),
                    }) {
                        self.bump_sync_revision();
                    }
                    true
                } else {
                    false
                }
            }
            "durable" => {
                let Some(bundle) = app_bundle_id.and_then(normalize_bundle_id) else {
                    return false;
                };
                let Some(ledger) = self.apps.get_mut(&bundle) else {
                    return false;
                };
                let before = ledger.durable.len();
                ledger.durable.retain(|item| item.id != id);
                if ledger.durable.len() != before {
                    ledger.revision = ledger.revision.wrapping_add(1);
                    if self.push_sync_op(SemanticMemorySyncOp::DeleteAppItem {
                        app_bundle_id: bundle,
                        is_focus: false,
                        id: id.to_owned(),
                    }) {
                        self.bump_sync_revision();
                    }
                    true
                } else {
                    false
                }
            }
            _ => false,
        }
    }

    pub fn clear(&mut self, scope: &str, app_bundle_id: Option<&str>) -> Result<()> {
        let was_read_only = self.read_only_future_schema;
        match scope {
            "all" => {
                self.long_term.clear();
                self.apps.clear();
                self.working_thread.clear();
                self.compacted_since_dream = 0;
                self.last_error = None;
                self.read_only_future_schema = false;
                self.profile_revision = self.profile_revision.wrapping_add(1);
                if !was_read_only && self.push_sync_op(SemanticMemorySyncOp::ClearAll) {
                    self.bump_sync_revision();
                }
                Ok(())
            }
            "long_term" | "global_profile" => {
                self.long_term.clear();
                self.compacted_since_dream = 0;
                self.profile_revision = self.profile_revision.wrapping_add(1);
                if !was_read_only && self.push_sync_op(SemanticMemorySyncOp::ClearLongTerm) {
                    self.bump_sync_revision();
                }
                Ok(())
            }
            "app" => {
                let bundle = app_bundle_id
                    .and_then(normalize_bundle_id)
                    .context("valid app_bundle_id is required for scope=app")?;
                let removed = self.apps.remove(&bundle).is_some();
                let before_thread = self.working_thread.len();
                self.working_thread
                    .retain(|entry| entry.app_bundle_id != bundle);
                let thread_removed = self.working_thread.len() != before_thread;
                let (retracted, deleted_ids, updated_items) =
                    self.retract_long_term_sources(|b| b == bundle);
                if removed || thread_removed || retracted {
                    self.profile_revision = self.profile_revision.wrapping_add(1);
                }
                if !was_read_only {
                    let mut recorded = self.push_sync_op(SemanticMemorySyncOp::ClearApp {
                        app_bundle_id: bundle,
                    });
                    for id in deleted_ids {
                        recorded |= self.push_sync_op(SemanticMemorySyncOp::DeleteLongTerm { id });
                    }
                    for item in updated_items {
                        recorded |= self.push_sync_op(SemanticMemorySyncOp::UpsertLongTerm(item));
                    }
                    if recorded {
                        self.bump_sync_revision();
                    }
                }
                Ok(())
            }
            "apps" => {
                self.apps.clear();
                self.working_thread.clear();
                let (_, deleted_ids, _) = self.retract_long_term_sources(|_| true);
                self.profile_revision = self.profile_revision.wrapping_add(1);
                if !was_read_only {
                    let mut recorded = self.push_sync_op(SemanticMemorySyncOp::ClearApps);
                    for id in deleted_ids {
                        recorded |= self.push_sync_op(SemanticMemorySyncOp::DeleteLongTerm { id });
                    }
                    if recorded {
                        self.bump_sync_revision();
                    }
                }
                Ok(())
            }
            _ => bail!("invalid semantic memory scope"),
        }
    }

    pub fn render_prompt_block(&self, bundle_id: Option<&str>, now: u64) -> String {
        self.render_prompt_block_ranked(bundle_id, None, None, now)
    }

    pub fn render_prompt_block_ranked(
        &self,
        bundle_id: Option<&str>,
        query: Option<&str>,
        embeddings: Option<&crate::embedding::EmbeddingIndex>,
        now: u64,
    ) -> String {
        let mut long_refs: Vec<(usize, &LongTermItem)> =
            self.long_term.iter().enumerate().collect();
        let long_scores: Vec<Option<f32>> = match (query, embeddings) {
            (Some(q), Some(idx)) if !long_refs.is_empty() => {
                let texts: Vec<String> = long_refs.iter().map(|(_, i)| i.text.clone()).collect();
                idx.score_candidates_cached(q, &texts)
            }
            _ => vec![None; long_refs.len()],
        };
        if long_scores.iter().any(Option::is_some) {
            long_refs.sort_by(|&(ai, a), &(bi, b)| {
                let score_a = blended_long_term_score(a, long_scores[ai], now);
                let score_b = blended_long_term_score(b, long_scores[bi], now);
                score_b
                    .total_cmp(&score_a)
                    .then_with(|| b.updated_at.cmp(&a.updated_at))
            });
        } else {
            long_refs.sort_by_key(|(_, item)| {
                let priority = if item.manual {
                    0
                } else {
                    match item.kind {
                        LongTermKind::UserNote => 0,
                        LongTermKind::Term => 1,
                        LongTermKind::Identity => 2,
                        LongTermKind::Domain => 3,
                        LongTermKind::StylePreference => 4,
                    }
                };
                (priority, std::cmp::Reverse(item.updated_at))
            });
        }

        let long_line = format_budgeted_line(
            "- 全局画像：",
            long_refs.into_iter().map(|(_, i)| i.text.as_str()),
            MAX_LONG_TERM_PROMPT_CHARS,
        );

        let mut focus_line = String::new();
        let mut durable_line = String::new();
        let norm_bundle = bundle_id.and_then(normalize_bundle_id);

        if let Some(ledger) = norm_bundle.as_deref().and_then(|key| self.apps.get(key)) {
            let label = if ledger.app_name.is_empty() {
                ledger.app_bundle_id.as_str()
            } else {
                ledger.app_name.as_str()
            };

            let mut focus_refs: Vec<(usize, &AppMemoryItem)> = ledger
                .focus
                .iter()
                .filter(|item| item.confidence == Confidence::High && is_focus_fresh(item, now))
                .enumerate()
                .collect();
            let focus_scores: Vec<Option<f32>> = match (query, embeddings) {
                (Some(q), Some(idx)) if !focus_refs.is_empty() => {
                    let texts: Vec<String> = focus_refs
                        .iter()
                        .map(|(_, i)| embed_text_for_app_item(i))
                        .collect();
                    idx.score_candidates_cached(q, &texts)
                }
                _ => vec![None; focus_refs.len()],
            };
            if focus_scores.iter().any(Option::is_some) {
                focus_refs.sort_by(|&(ai, a), &(bi, b)| {
                    let sa = blended_app_item_score(a, focus_scores[ai], now);
                    let sb = blended_app_item_score(b, focus_scores[bi], now);
                    sb.total_cmp(&sa)
                        .then_with(|| b.updated_at.cmp(&a.updated_at))
                });
            } else {
                focus_refs.sort_by_key(|(_, item)| {
                    (
                        std::cmp::Reverse(item.updated_at),
                        std::cmp::Reverse(item.mentions),
                    )
                });
            }

            let mut durable_refs: Vec<(usize, &AppMemoryItem)> = ledger
                .durable
                .iter()
                .filter(|item| item.confidence == Confidence::High)
                .enumerate()
                .collect();
            let durable_scores: Vec<Option<f32>> = match (query, embeddings) {
                (Some(q), Some(idx)) if !durable_refs.is_empty() => {
                    let texts: Vec<String> = durable_refs
                        .iter()
                        .map(|(_, i)| embed_text_for_app_item(i))
                        .collect();
                    idx.score_candidates_cached(q, &texts)
                }
                _ => vec![None; durable_refs.len()],
            };
            if durable_scores.iter().any(Option::is_some) {
                durable_refs.sort_by(|&(ai, a), &(bi, b)| {
                    let sa = blended_app_item_score(a, durable_scores[ai], now);
                    let sb = blended_app_item_score(b, durable_scores[bi], now);
                    sb.total_cmp(&sa)
                        .then_with(|| b.updated_at.cmp(&a.updated_at))
                });
            } else {
                durable_refs.sort_by_key(|(_, item)| {
                    let priority = match item.kind {
                        AppMemoryKind::CorrectionHint => 0,
                        AppMemoryKind::Term => 1,
                        AppMemoryKind::Entity => 2,
                        AppMemoryKind::StylePreference => 3,
                        AppMemoryKind::Focus => 4,
                    };
                    (
                        priority,
                        std::cmp::Reverse(item.updated_at),
                        std::cmp::Reverse(item.mentions),
                    )
                });
            }

            let focus_prefix = format!("- 当前应用（{label}）焦点：");
            let durable_prefix = format!("- 当前应用（{label}）记忆：");

            let focus_budget = if durable_refs.is_empty() {
                MAX_APP_LEDGER_PROMPT_CHARS
            } else {
                70.min(MAX_APP_LEDGER_PROMPT_CHARS)
            };
            focus_line = format_budgeted_line(
                &focus_prefix,
                focus_refs.into_iter().map(|(_, i)| i.text.as_str()),
                focus_budget,
            );
            let remaining = MAX_APP_LEDGER_PROMPT_CHARS.saturating_sub(focus_line.chars().count());
            durable_line = format_budgeted_line(
                &durable_prefix,
                durable_refs.into_iter().map(|(_, i)| i.text.as_str()),
                remaining,
            );
        }

        // Short-TTL cross-app working thread bridge: connects active workflow switches
        // (e.g. Cursor -> Slack) strictly when semantically matched by Embedding similarity,
        // preventing unrelated cross-app context leakage.
        let mut cross_app_line = String::new();
        if let Some(current_bundle) = norm_bundle.as_deref()
            && let (Some(q), Some(idx)) = (query, embeddings)
        {
            let candidates: Vec<&WorkingThreadEntry> = self
                .working_thread
                .iter()
                .rev()
                .filter(|entry| {
                    entry.app_bundle_id != current_bundle
                        && now.saturating_sub(entry.timestamp) <= WORKING_THREAD_TTL_SECS
                        && !entry.text.trim().is_empty()
                })
                .collect();
            if !candidates.is_empty() {
                let texts: Vec<String> = candidates
                    .iter()
                    .map(|e| embed_text_for_working_entry(e))
                    .collect();
                let embed_scores = idx.score_candidates_cached(q, &texts);
                let mut selected: Vec<(f32, &WorkingThreadEntry)> = candidates
                    .into_iter()
                    .enumerate()
                    .filter_map(|(i, entry)| {
                        embed_scores[i]
                            .filter(|&sim| sim >= CROSS_APP_EMBED_MIN_SIM)
                            .map(|sim| (sim, entry))
                    })
                    .collect();
                selected.sort_by(|a, b| {
                    b.0.total_cmp(&a.0)
                        .then_with(|| b.1.timestamp.cmp(&a.1.timestamp))
                });
                if !selected.is_empty() {
                    cross_app_line = format_budgeted_line(
                        "- 跨应用近期衔接：",
                        selected.into_iter().take(2).map(|(_, e)| e.text.as_str()),
                        MAX_CROSS_APP_PROMPT_CHARS,
                    );
                }
            }
        }

        if long_line.is_empty()
            && focus_line.is_empty()
            && durable_line.is_empty()
            && cross_app_line.is_empty()
        {
            return String::new();
        }

        let mut block = String::from(PROMPT_HEADER);
        for line in [&long_line, &focus_line, &durable_line, &cross_app_line] {
            if !line.is_empty() {
                block.push('\n');
                block.push_str(line);
            }
        }
        block
    }

    /// Extract high-confidence term/entity hotwords from active app memory and global
    /// profile for ASR vocabulary boosting, ranked by Embedding relevance when available.
    pub fn hotword_candidates(
        &self,
        bundle_id: Option<&str>,
        query: Option<&str>,
        embeddings: Option<&crate::embedding::EmbeddingIndex>,
        now: u64,
        limit: usize,
    ) -> Vec<String> {
        if limit == 0 {
            return Vec::new();
        }
        let mut raw_items: Vec<(String, String, u64, u32)> = Vec::new();
        if let Some(ledger) = bundle_id
            .and_then(normalize_bundle_id)
            .and_then(|key| self.apps.get(&key))
        {
            for item in &ledger.durable {
                if item.confidence != Confidence::High {
                    continue;
                }
                if !matches!(
                    item.kind,
                    AppMemoryKind::Term | AppMemoryKind::Entity | AppMemoryKind::CorrectionHint
                ) {
                    continue;
                }
                let canonical = extract_canonical_hotword(&item.text);
                if crate::context::is_valid_hotword(&canonical) {
                    raw_items.push((
                        canonical,
                        embed_text_for_app_item(item),
                        item.updated_at,
                        item.mentions.saturating_add(2),
                    ));
                }
            }
        }
        for item in &self.long_term {
            if !matches!(item.kind, LongTermKind::Term | LongTermKind::UserNote) {
                continue;
            }
            let canonical = extract_canonical_hotword(&item.text);
            if crate::context::is_valid_hotword(&canonical) {
                raw_items.push((
                    canonical,
                    item.text.clone(),
                    item.updated_at,
                    if item.manual { 5 } else { 2 },
                ));
            }
        }
        if raw_items.is_empty() {
            return Vec::new();
        }

        let scores: Vec<Option<f32>> = match (query, embeddings) {
            (Some(q), Some(idx)) => {
                let texts: Vec<String> = raw_items
                    .iter()
                    .map(|(_, embed, _, _)| embed.clone())
                    .collect();
                idx.score_candidates_cached(q, &texts)
            }
            _ => vec![None; raw_items.len()],
        };
        let mut order: Vec<usize> = (0..raw_items.len()).collect();
        order.sort_by(|&a, &b| {
            let sa = scores[a].unwrap_or(0.5) * 0.65
                + recency_score(raw_items[a].2, now) * 0.20
                + (raw_items[a].3.min(10) as f32 / 10.0) * 0.15;
            let sb = scores[b].unwrap_or(0.5) * 0.65
                + recency_score(raw_items[b].2, now) * 0.20
                + (raw_items[b].3.min(10) as f32 / 10.0) * 0.15;
            sb.total_cmp(&sa)
        });

        let mut seen = HashSet::new();
        let mut out = Vec::new();
        for idx in order {
            if out.len() >= limit {
                break;
            }
            let term = &raw_items[idx].0;
            if seen.insert(term.to_ascii_lowercase()) {
                out.push(term.clone());
            }
        }
        out
    }

    /// Collect all memory item texts that should be pre-embedded asynchronously in background.
    pub fn embeddable_texts(&self, now: u64) -> Vec<String> {
        let mut texts = Vec::new();
        for item in &self.long_term {
            if !item.text.trim().is_empty() {
                texts.push(item.text.clone());
            }
        }
        for ledger in self.apps.values() {
            for item in &ledger.focus {
                if item.confidence == Confidence::High && is_focus_fresh(item, now) {
                    texts.push(embed_text_for_app_item(item));
                }
            }
            for item in &ledger.durable {
                if item.confidence == Confidence::High {
                    texts.push(embed_text_for_app_item(item));
                }
            }
        }
        for entry in &self.working_thread {
            if now.saturating_sub(entry.timestamp) <= WORKING_THREAD_TTL_SECS {
                texts.push(embed_text_for_working_entry(entry));
            }
        }
        texts
    }

    pub fn public_view(
        &self,
        enabled: bool,
        model: &str,
        digesting: bool,
        view_rev: u64,
        now: u64,
    ) -> Value {
        let model = model.trim();
        let resolved_model = if model.is_empty() {
            DEFAULT_SEMANTIC_MEMORY_MODEL.to_string()
        } else {
            model.to_string()
        };
        let mut pending_count = 0usize;
        let mut apps: Vec<PublicAppLedger> = self
            .apps
            .values()
            .map(|ledger| {
                let app_pending = ledger.pending_total();
                pending_count += app_pending;
                let fresh_focus: Vec<AppMemoryItem> = ledger
                    .focus
                    .iter()
                    .filter(|item| is_focus_fresh(item, now))
                    .cloned()
                    .collect();
                PublicAppLedger {
                    app_bundle_id: ledger.app_bundle_id.clone(),
                    app_name: ledger.app_name.clone(),
                    last_used_at: ledger.last_used_at,
                    last_compacted_at: ledger.last_compacted_at,
                    pending_count: app_pending,
                    recent_count: ledger.recent_turns.len(),
                    focus: fresh_focus,
                    durable: ledger.durable.clone(),
                }
            })
            .collect();
        apps.sort_by(|a, b| {
            b.last_used_at
                .cmp(&a.last_used_at)
                .then_with(|| a.app_bundle_id.cmp(&b.app_bundle_id))
        });

        let view = PublicSemanticMemory {
            schema_version: SEMANTIC_MEMORY_SCHEMA_VERSION,
            view_rev,
            enabled,
            model: resolved_model,
            digesting,
            pending_count,
            last_compacted_at: self.last_compacted_at,
            last_dream_at: self.last_dream_at,
            last_error: self.last_error.clone(),
            total_digest_cost_cny: sanitize_cost(self.total_digest_cost_cny),
            total_digest_runs: self.total_digest_runs,
            long_term: self.long_term.clone(),
            apps,
        };
        serde_json::to_value(view).unwrap_or_else(|_| json!({}))
    }
}

pub fn apply_ops_to_crdt(
    ops: &[SemanticMemorySyncOp],
    crdt: &mut SemanticMemoryCrdt,
    clock: &mut HlcClock,
    now_ms: u64,
) -> bool {
    let mut changed = false;
    for op in ops {
        let stamp = clock.tick(now_ms);
        match op {
            SemanticMemorySyncOp::UpsertLongTerm(item) => {
                changed |= crdt.record_upsert_long_term(item, stamp);
            }
            SemanticMemorySyncOp::DeleteLongTerm { id } => {
                changed |= crdt.record_delete_long_term(id, stamp);
            }
            SemanticMemorySyncOp::UpsertAppItem {
                app_bundle_id,
                app_name,
                is_focus,
                item,
            } => {
                changed |=
                    crdt.record_upsert_app_item(app_bundle_id, app_name, *is_focus, item, stamp);
            }
            SemanticMemorySyncOp::DeleteAppItem {
                app_bundle_id,
                is_focus,
                id,
            } => {
                changed |= crdt.record_delete_app_item(app_bundle_id, *is_focus, id, stamp);
            }
            SemanticMemorySyncOp::ClearAll => {
                changed |= crdt.record_clear_all(stamp);
            }
            SemanticMemorySyncOp::ClearLongTerm => {
                changed |= crdt.record_clear_long_term(stamp);
            }
            SemanticMemorySyncOp::ClearApps => {
                changed |= crdt.record_clear_apps(stamp);
            }
            SemanticMemorySyncOp::ClearApp { app_bundle_id } => {
                changed |= crdt.record_clear_app(app_bundle_id, stamp);
            }
        }
    }
    changed
}

fn embed_text_for_app_item(item: &AppMemoryItem) -> String {
    match item.scope_hint.as_deref() {
        Some(scope) if !scope.trim().is_empty() => format!("{}: {}", scope.trim(), item.text),
        _ => item.text.clone(),
    }
}

fn embed_text_for_working_entry(entry: &WorkingThreadEntry) -> String {
    if entry.window_title.trim().is_empty() {
        entry.text.clone()
    } else {
        format!("{} {}", entry.window_title.trim(), entry.text)
    }
}

fn recency_score(updated_at: u64, now: u64) -> f32 {
    let age_hours = now.saturating_sub(updated_at) as f32 / 3600.0;
    1.0 / (1.0 + age_hours / 24.0)
}

fn blended_long_term_score(item: &LongTermItem, sim: Option<f32>, now: u64) -> f32 {
    let semantic = sim.unwrap_or(0.5);
    let recency = recency_score(item.updated_at, now);
    let importance = if item.manual {
        1.0
    } else {
        match item.kind {
            LongTermKind::UserNote => 1.0,
            LongTermKind::Term => 0.85,
            LongTermKind::Identity => 0.7,
            LongTermKind::Domain => 0.6,
            LongTermKind::StylePreference => 0.5,
        }
    };
    semantic * 0.65 + recency * 0.20 + importance * 0.15
}

fn blended_app_item_score(item: &AppMemoryItem, sim: Option<f32>, now: u64) -> f32 {
    let semantic = sim.unwrap_or(0.5);
    let recency = recency_score(item.updated_at, now);
    let kind_boost = match item.kind {
        AppMemoryKind::CorrectionHint => 0.95,
        AppMemoryKind::Term => 0.85,
        AppMemoryKind::Entity => 0.80,
        AppMemoryKind::Focus => 0.75,
        AppMemoryKind::StylePreference => 0.55,
    };
    let mention_boost = (item.mentions.min(8) as f32 / 8.0) * 0.25;
    let importance = (kind_boost * 0.75 + mention_boost).min(1.0);
    semantic * 0.65 + recency * 0.20 + importance * 0.15
}

fn extract_canonical_hotword(text: &str) -> String {
    let trimmed = text.trim();
    // Strip explanatory parenthetical notes such as "Omni（易误听为欧米）" -> "Omni".
    let head = trimmed
        .split(['（', '(', '：', ':'])
        .next()
        .unwrap_or(trimmed)
        .trim();
    head.to_owned()
}

fn cap_app_items(items: &mut Vec<AppMemoryItem>, limit: usize) {
    if items.len() <= limit {
        return;
    }
    let mut high = Vec::new();
    let mut medium = Vec::new();
    for item in items.drain(..) {
        match item.confidence {
            Confidence::High => high.push(item),
            Confidence::Medium => medium.push(item),
        }
    }
    let rank = |a: &AppMemoryItem, b: &AppMemoryItem| {
        b.mentions
            .cmp(&a.mentions)
            .then_with(|| b.updated_at.cmp(&a.updated_at))
    };
    high.sort_by(rank);
    medium.sort_by(rank);
    high.extend(medium);
    high.truncate(limit);
    *items = high;
}

fn format_budgeted_line<'a>(
    prefix: &str,
    items: impl Iterator<Item = &'a str>,
    max_chars: usize,
) -> String {
    let prefix_chars = prefix.chars().count();
    if max_chars <= prefix_chars {
        return String::new();
    }
    let mut line = String::from(prefix);
    let mut used = prefix_chars;
    let mut added = 0usize;
    for raw in items {
        let item = clean_inline(raw, max_chars.saturating_sub(prefix_chars));
        if item.is_empty() {
            continue;
        }
        let sep = if added == 0 { "" } else { "；" };
        let sep_chars = sep.chars().count();
        let item_chars = item.chars().count();
        if used + sep_chars + item_chars > max_chars {
            if added == 0 {
                let avail = max_chars.saturating_sub(used);
                let truncated: String = item.chars().take(avail).collect();
                if !truncated.is_empty() {
                    line.push_str(&truncated);
                    added += 1;
                }
            }
            break;
        }
        line.push_str(sep);
        line.push_str(&item);
        used += sep_chars + item_chars;
        added += 1;
    }
    if added == 0 { String::new() } else { line }
}

pub fn build_app_compaction_messages(snapshot: &AppCompactionSnapshot) -> Vec<Value> {
    let payload = json!({
        "app_bundle_id": snapshot.meta.app_bundle_id,
        "app_name": snapshot.app_name,
        "dictionary_terms": snapshot.dictionary_terms,
        "global_profile": snapshot.global_profile.iter().map(|i| json!({
            "kind": i.kind,
            "text": i.text,
            "manual": i.manual,
        })).collect::<Vec<_>>(),
        "existing_focus": snapshot.existing_focus.iter().map(|i| json!({
            "id": i.id,
            "scope": i.scope_hint,
            "text": i.text,
            "confidence": i.confidence,
            "mentions": i.mentions,
        })).collect::<Vec<_>>(),
        "existing_durable": snapshot.existing_durable.iter().map(|i| json!({
            "id": i.id,
            "scope": i.scope_hint,
            "kind": i.kind,
            "text": i.text,
            "confidence": i.confidence,
            "mentions": i.mentions,
        })).collect::<Vec<_>>(),
        "signals": snapshot.signals.iter().map(|s| json!({
            "id": s.id,
            "kind": s.kind,
            "window_title": s.window_title,
            "cursor_snippet": s.cursor_snippet,
            "raw_text": s.raw_text,
            "final_text": s.final_text,
        })).collect::<Vec<_>>(),
    });
    let user_text = format!(
        "请基于以下单应用近期信号与已有台账，整理并更新该应用的 focus 与 durable 记忆，仅输出严格 JSON：\n{}",
        serde_json::to_string_pretty(&payload).unwrap_or_else(|_| "{}".to_string())
    );
    vec![
        json!({
            "role": "system",
            "content": [{"text": APP_COMPACTION_SYSTEM_PROMPT}],
        }),
        json!({
            "role": "user",
            "content": [{"text": user_text}],
        }),
    ]
}

pub fn build_deep_dream_messages(snapshot: &DeepDreamSnapshot) -> Vec<Value> {
    let manual_notes: Vec<&str> = snapshot
        .existing_long_term
        .iter()
        .filter(|i| i.manual)
        .map(|i| i.text.as_str())
        .collect();
    let existing_auto: Vec<Value> = snapshot
        .existing_long_term
        .iter()
        .filter(|i| !i.manual)
        .map(|i| {
            json!({
                "kind": i.kind,
                "text": i.text,
                "source_apps": i.source_apps,
            })
        })
        .collect();
    let apps: Vec<Value> = snapshot
        .apps
        .iter()
        .map(|app| {
            json!({
                "app_bundle_id": app.app_bundle_id,
                "app_name": app.app_name,
                "focus": app.focus.iter().map(|f| json!({
                    "id": f.id,
                    "text": f.text,
                    "confidence": f.confidence,
                    "mentions": f.mentions,
                })).collect::<Vec<_>>(),
                "durable": app.durable.iter().map(|d| json!({
                    "kind": d.kind,
                    "text": d.text,
                    "mentions": d.mentions,
                })).collect::<Vec<_>>(),
            })
        })
        .collect();
    let payload = json!({
        "manual_notes": manual_notes,
        "existing_global_profile": existing_auto,
        "apps": apps,
        "dictionary_terms": snapshot.dictionary_terms,
    });
    let user_text = format!(
        "请基于以下多应用台账与已有画像，整理跨应用全局画像并识别过时焦点，仅输出严格 JSON：\n{}",
        serde_json::to_string_pretty(&payload).unwrap_or_else(|_| "{}".to_string())
    );
    vec![
        json!({
            "role": "system",
            "content": [{"text": DEEP_DREAM_SYSTEM_PROMPT}],
        }),
        json!({
            "role": "user",
            "content": [{"text": user_text}],
        }),
    ]
}

fn extract_json_object(raw: &str) -> Result<Value> {
    let trimmed = raw.trim();
    ensure!(!trimmed.is_empty(), "empty semantic memory LLM response");

    let unfenced = strip_code_fence(trimmed);
    if let Ok(value) = serde_json::from_str::<Value>(unfenced) {
        ensure!(
            value.is_object(),
            "semantic memory response must be a JSON object"
        );
        return Ok(value);
    }

    if let (Some(start), Some(end)) = (unfenced.find('{'), unfenced.rfind('}'))
        && start < end
    {
        let slice = &unfenced[start..=end];
        if let Ok(value) = serde_json::from_str::<Value>(slice) {
            ensure!(
                value.is_object(),
                "semantic memory response must be a JSON object"
            );
            return Ok(value);
        }
    }

    bail!("invalid JSON in semantic memory response")
}

fn strip_code_fence(text: &str) -> &str {
    let trimmed = text.trim();
    if let Some(rest) = trimmed.strip_prefix("```") {
        let after_lang = rest.find('\n').map(|idx| &rest[idx + 1..]).unwrap_or(rest);
        if let Some(inner) = after_lang.rfind("```").map(|idx| &after_lang[..idx]) {
            return inner.trim();
        }
        return after_lang.trim();
    }
    trimmed
}

fn parse_durable_kind(raw: Option<&str>) -> AppMemoryKind {
    match raw.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
        Some("term") => AppMemoryKind::Term,
        Some("entity") => AppMemoryKind::Entity,
        Some("correction_hint" | "correction" | "hint") => AppMemoryKind::CorrectionHint,
        Some("style_preference" | "style") => AppMemoryKind::StylePreference,
        _ => AppMemoryKind::Term,
    }
}

fn parse_confidence(raw: Option<&str>) -> Confidence {
    match raw.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
        Some("high") => Confidence::High,
        _ => Confidence::Medium,
    }
}

fn parse_anchor_kind(raw: Option<&str>) -> Option<AnchorKind> {
    match raw.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
        Some("correction") => Some(AnchorKind::Correction),
        Some("window_title" | "window") => Some(AnchorKind::WindowTitle),
        Some("cursor_snippet" | "cursor") => Some(AnchorKind::CursorSnippet),
        Some("dictionary") => Some(AnchorKind::Dictionary),
        Some("dictation_only" | "dictation" | "none") => Some(AnchorKind::DictationOnly),
        _ => None,
    }
}

fn parse_optional_id(raw: Option<&str>) -> Option<String> {
    raw.map(str::trim)
        .filter(|s| !s.is_empty() && s.len() <= 128)
        .map(ToOwned::to_owned)
}

fn parse_evidence_signal_ids(raw: Option<&Value>) -> Vec<String> {
    raw.and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty() && s.len() <= 128)
                .take(MAX_MICRO_BATCH_SIGNALS)
                .map(ToOwned::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

fn parse_long_term_kind(raw: Option<&str>) -> LongTermKind {
    match raw.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
        Some("identity") => LongTermKind::Identity,
        Some("domain") => LongTermKind::Domain,
        Some("term") => LongTermKind::Term,
        Some("style_preference" | "style") => LongTermKind::StylePreference,
        _ => LongTermKind::Domain,
    }
}

pub fn parse_app_compaction_response(raw: &str) -> Result<AppCompactionOutput> {
    let root = extract_json_object(raw)?;
    let focus_arr = root
        .get("focus")
        .and_then(Value::as_array)
        .context("app compaction response missing focus array")?;
    let durable_arr = root
        .get("durable")
        .and_then(Value::as_array)
        .context("app compaction response missing durable array")?;

    let mut focus: Vec<FocusDigestItem> = Vec::new();
    let mut focus_index: HashMap<String, usize> = HashMap::new();
    for entry in focus_arr {
        let Some(obj) = entry.as_object() else {
            continue;
        };
        let Some(raw_text) = obj.get("text").and_then(Value::as_str) else {
            continue;
        };
        let text = clean_inline(raw_text, MAX_DIGEST_ITEM_CHARS);
        if text.is_empty() {
            continue;
        }
        let confidence = parse_confidence(obj.get("confidence").and_then(Value::as_str));
        let source_id = parse_optional_id(obj.get("source_id").and_then(Value::as_str));
        let scope_hint = obj
            .get("scope")
            .or_else(|| obj.get("scope_hint"))
            .and_then(Value::as_str)
            .map(|s| clean_inline(s, MAX_SCOPE_HINT_CHARS))
            .filter(|s| !s.is_empty());
        let anchor = parse_anchor_kind(obj.get("anchor").and_then(Value::as_str));
        let evidence_signal_ids = parse_evidence_signal_ids(obj.get("evidence_signal_ids"));
        let key = normalize_key(&text);
        if let Some(&idx) = focus_index.get(&key) {
            if confidence == Confidence::High {
                focus[idx].confidence = Confidence::High;
                focus[idx].text = text;
            }
            if focus[idx].source_id.is_none() {
                focus[idx].source_id = source_id;
            }
            if focus[idx].scope_hint.is_none() {
                focus[idx].scope_hint = scope_hint;
            }
            if focus[idx].anchor.is_none() {
                focus[idx].anchor = anchor;
            }
            if focus[idx].evidence_signal_ids.is_empty() {
                focus[idx].evidence_signal_ids = evidence_signal_ids;
            }
            continue;
        }
        focus_index.insert(key, focus.len());
        focus.push(FocusDigestItem {
            source_id,
            scope_hint,
            text,
            confidence,
            anchor,
            evidence_signal_ids,
        });
        if focus.len() >= MAX_APP_FOCUS_ITEMS {
            break;
        }
    }

    let mut durable: Vec<DurableDigestItem> = Vec::new();
    let mut durable_index: HashMap<String, usize> = HashMap::new();
    for entry in durable_arr {
        let Some(obj) = entry.as_object() else {
            continue;
        };
        let Some(raw_text) = obj.get("text").and_then(Value::as_str) else {
            continue;
        };
        let text = clean_inline(raw_text, MAX_DIGEST_ITEM_CHARS);
        if text.is_empty() {
            continue;
        }
        let kind = parse_durable_kind(obj.get("kind").and_then(Value::as_str));
        let confidence = parse_confidence(obj.get("confidence").and_then(Value::as_str));
        let source_id = parse_optional_id(obj.get("source_id").and_then(Value::as_str));
        let scope_hint = obj
            .get("scope")
            .or_else(|| obj.get("scope_hint"))
            .and_then(Value::as_str)
            .map(|s| clean_inline(s, MAX_SCOPE_HINT_CHARS))
            .filter(|s| !s.is_empty());
        let anchor = parse_anchor_kind(obj.get("anchor").and_then(Value::as_str));
        let evidence_signal_ids = parse_evidence_signal_ids(obj.get("evidence_signal_ids"));
        let key = normalize_key(&text);
        if let Some(&idx) = durable_index.get(&key) {
            if confidence == Confidence::High {
                durable[idx].confidence = Confidence::High;
                durable[idx].kind = kind;
                durable[idx].text = text;
            }
            if durable[idx].source_id.is_none() {
                durable[idx].source_id = source_id;
            }
            if durable[idx].scope_hint.is_none() {
                durable[idx].scope_hint = scope_hint;
            }
            if durable[idx].anchor.is_none() {
                durable[idx].anchor = anchor;
            }
            if durable[idx].evidence_signal_ids.is_empty() {
                durable[idx].evidence_signal_ids = evidence_signal_ids;
            }
            continue;
        }
        durable_index.insert(key, durable.len());
        durable.push(DurableDigestItem {
            source_id,
            scope_hint,
            kind,
            text,
            confidence,
            anchor,
            evidence_signal_ids,
        });
        if durable.len() >= MAX_APP_DURABLE_ITEMS {
            break;
        }
    }

    Ok(AppCompactionOutput { focus, durable })
}

pub fn parse_deep_dream_response(raw: &str) -> Result<DeepDreamOutput> {
    let root = extract_json_object(raw)?;
    let profile_arr = root
        .get("global_profile")
        .and_then(Value::as_array)
        .context("deep dream response missing global_profile array")?;

    let mut global_profile: Vec<GlobalProfileDigestItem> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for entry in profile_arr {
        let Some(obj) = entry.as_object() else {
            continue;
        };
        let Some(raw_text) = obj.get("text").and_then(Value::as_str) else {
            continue;
        };
        let text = clean_inline(raw_text, MAX_DIGEST_ITEM_CHARS);
        if text.is_empty() {
            continue;
        }
        let key = normalize_key(&text);
        if !seen.insert(key) {
            continue;
        }
        let kind = parse_long_term_kind(obj.get("kind").and_then(Value::as_str));
        let mut source_seen = HashSet::new();
        let source_apps = obj
            .get("source_apps")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .filter_map(normalize_bundle_id)
            .filter(|b| source_seen.insert(b.clone()))
            .collect();
        global_profile.push(GlobalProfileDigestItem {
            kind,
            text,
            source_apps,
        });
        if global_profile.len() >= MAX_AUTO_LONG_TERM_ITEMS {
            break;
        }
    }

    let mut retire_focus = Vec::new();
    if let Some(retire_arr) = root.get("retire_focus").and_then(Value::as_array) {
        for entry in retire_arr {
            let Some(obj) = entry.as_object() else {
                continue;
            };
            let Some(bundle) = obj
                .get("app_bundle_id")
                .and_then(Value::as_str)
                .and_then(normalize_bundle_id)
            else {
                continue;
            };
            let Some(id) = obj
                .get("id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                continue;
            };
            retire_focus.push(RetireFocusRef {
                app_bundle_id: bundle,
                id: id.to_owned(),
            });
        }
    }

    Ok(DeepDreamOutput {
        global_profile,
        retire_focus,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn make_signal(
        id: &str,
        bundle: &str,
        kind: SignalKind,
        raw: &str,
        final_text: &str,
    ) -> PendingSignal {
        PendingSignal {
            id: id.to_string(),
            recording_id: format!("rec-{id}"),
            timestamp: 1_000,
            kind,
            app_bundle_id: bundle.to_string(),
            app_name: "Xcode".to_string(),
            window_title: "vocal-more — semantic_memory.rs".to_string(),
            raw_text: raw.to_string(),
            final_text: final_text.to_string(),
            cursor_snippet: "pub struct SemanticMemoryState".to_string(),
        }
    }

    #[test]
    fn normalize_bundle_id_validates_and_never_truncates() {
        assert_eq!(
            normalize_bundle_id("  Com.Apple.dt.Xcode  "),
            Some("com.apple.dt.xcode".into())
        );
        assert_eq!(normalize_bundle_id(""), None);
        assert_eq!(normalize_bundle_id("   "), None);
        assert_eq!(normalize_bundle_id("com.app\n.bad"), None);
        assert_eq!(normalize_bundle_id("com.app\0.bad"), None);
        let exact = "a".repeat(MAX_BUNDLE_ID_CHARS);
        assert_eq!(normalize_bundle_id(&exact), Some(exact));
        let over = "a".repeat(MAX_BUNDLE_ID_CHARS + 1);
        assert_eq!(normalize_bundle_id(&over), None);
    }

    #[test]
    fn schema_v1_migrates_to_v2_and_unknown_future_schema_is_read_only() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("semantic-memory.json");

        // Write a Schema v1 document with manual + auto long_term, global short_term, and pending signals.
        let v1_doc = json!({
            "schema_version": 1,
            "short_term": [
                {"id": "st-1", "kind": "topic", "text": "旧全局短期", "confidence": "high", "updated_at": 1000, "mentions": 2}
            ],
            "long_term": [
                {"id": "lt-manual-1", "kind": "user_note", "text": "产品名写作 Vocal More", "updated_at": 100, "manual": true},
                {"id": "lt-auto-1", "kind": "domain", "text": "Rust 桌面语音输入法", "updated_at": 200, "manual": false}
            ],
            "pending_signals": [
                {"id": "p-1", "timestamp": 1000, "kind": "dictation", "app_bundle_id": "", "app_name": "", "window_title": "", "raw_text": "未归属文本", "final_text": "未归属文本", "cursor_snippet": ""}
            ],
            "last_long_term_at": 500,
            "total_digest_cost_cny": 0.042,
            "total_digest_runs": 7
        });
        fs::write(&path, serde_json::to_vec_pretty(&v1_doc).unwrap()).unwrap();

        let migrated = SemanticMemoryState::load(&path, 10_000);
        assert_eq!(migrated.schema_version, SEMANTIC_MEMORY_SCHEMA_VERSION);
        assert!(!migrated.read_only_future_schema);
        assert!(migrated.apps.is_empty());
        assert_eq!(migrated.last_dream_at, Some(500));
        assert_eq!(migrated.total_digest_runs, 7);
        assert!((migrated.total_digest_cost_cny - 0.042).abs() < 1e-9);
        assert_eq!(migrated.long_term.len(), 2);
        assert_eq!(migrated.long_term[0].id, "lt-manual-1");
        assert!(migrated.long_term[0].manual);
        assert!(migrated.long_term[0].source_apps.is_empty());
        assert_eq!(migrated.long_term[1].id, "lt-auto-1");
        assert_eq!(migrated.long_term[1].kind, LongTermKind::Domain);
        assert!(!migrated.long_term[1].manual);

        // Save and reload idempotently.
        migrated.save(&path).unwrap();
        let reloaded = SemanticMemoryState::load(&path, 10_000);
        assert_eq!(reloaded.schema_version, 2);
        assert_eq!(reloaded.long_term, migrated.long_term);

        // Unknown future schema (> 2) returns safe read-only fallback and refuses to clobber disk.
        let future_path = dir.path().join("future.json");
        let future_payload = r#"{"schema_version":99,"future_field":"preserve me"}"#;
        fs::write(&future_path, future_payload).unwrap();
        let future_loaded = SemanticMemoryState::load(&future_path, 10_000);
        assert!(future_loaded.read_only_future_schema);
        assert!(future_loaded.last_error.is_some());
        assert!(future_loaded.save(&future_path).is_err());
        assert_eq!(fs::read_to_string(&future_path).unwrap(), future_payload);
    }

    #[test]
    fn load_falls_back_on_missing_or_corrupt_and_prunes_stale_focus_and_cold_ledgers() {
        let dir = TempDir::new().unwrap();
        let missing = dir.path().join("missing.json");
        let fresh = SemanticMemoryState::load(&missing, 100_000);
        assert_eq!(fresh.schema_version, SEMANTIC_MEMORY_SCHEMA_VERSION);
        assert!(fresh.apps.is_empty());

        let corrupt = dir.path().join("corrupt.json");
        fs::write(&corrupt, "{not valid json").unwrap();
        let recovered = SemanticMemoryState::load(&corrupt, 100_000);
        assert!(recovered.apps.is_empty());

        let path = dir.path().join("memory.json");
        let now = 10_000_000;
        let mut state = SemanticMemoryState::default();

        // Active app with one expired focus and one fresh focus.
        let mut active = AppLedger::new("com.apple.notes".into(), "Notes".into(), now - 60);
        active.focus.push(AppMemoryItem {
            id: "old-focus".into(),
            kind: AppMemoryKind::Focus,
            text: "过期焦点".into(),
            confidence: Confidence::High,
            updated_at: now - FOCUS_STALE_SECS - 10,
            mentions: 1,
            scope_hint: None,
        });
        active.focus.push(AppMemoryItem {
            id: "fresh-focus".into(),
            kind: AppMemoryKind::Focus,
            text: "活跃焦点".into(),
            confidence: Confidence::High,
            updated_at: now - 60,
            mentions: 2,
            scope_hint: None,
        });
        state.apps.insert("com.apple.notes".into(), active);

        // Cold empty ledger (> 60d idle) should be pruned.
        let cold_empty = AppLedger::new(
            "com.cold.empty".into(),
            "ColdEmpty".into(),
            now - COLD_LEDGER_PRUNE_SECS - 10,
        );
        state.apps.insert("com.cold.empty".into(), cold_empty);

        // Cold ledger WITH durable memory should be preserved.
        let mut cold_durable = AppLedger::new(
            "com.cold.durable".into(),
            "ColdDurable".into(),
            now - COLD_LEDGER_PRUNE_SECS - 10,
        );
        cold_durable.durable.push(AppMemoryItem {
            id: "d-1".into(),
            kind: AppMemoryKind::Term,
            text: "GPUI Kit".into(),
            confidence: Confidence::High,
            updated_at: now - COLD_LEDGER_PRUNE_SECS - 10,
            mentions: 3,
            scope_hint: None,
        });
        state.apps.insert("com.cold.durable".into(), cold_durable);

        state.save(&path).unwrap();
        let loaded = SemanticMemoryState::load(&path, now);
        assert!(!loaded.apps.contains_key("com.cold.empty"));
        assert!(loaded.apps.contains_key("com.cold.durable"));
        let notes = loaded.apps.get("com.apple.notes").unwrap();
        assert_eq!(notes.focus.len(), 1);
        assert_eq!(notes.focus[0].id, "fresh-focus");
    }

    #[test]
    fn record_dictation_and_correction_update_recent_turns_and_bound_per_app_queues() {
        let mut state = SemanticMemoryState::default();
        let bundle = "Com.Apple.dt.Xcode";

        // Rejects empty/invalid bundle or too-short dictation.
        assert!(!state.record_dictation(
            make_signal(
                "s0",
                "",
                SignalKind::Dictation,
                "测试语音内容",
                "测试语音内容"
            ),
            1_000
        ));
        assert!(!state.record_dictation(
            make_signal("s1", bundle, SignalKind::Dictation, "嗯。", "嗯。"),
            1_000
        ));

        let mut d1 = make_signal("s2", bundle, SignalKind::Dictation, "欧米语音", "欧米语音");
        d1.recording_id = "rec-1".into();
        assert!(state.record_dictation(d1, 1_000));
        assert_eq!(
            state.recent_turns_for("com.apple.dt.xcode"),
            vec!["欧米语音"]
        );

        // Correction with matching recording_id replaces recent_turns text in-place!
        let mut corr = make_signal(
            "c1",
            bundle,
            SignalKind::Correction,
            "欧米语音",
            "Omni 语音",
        );
        corr.recording_id = "rec-1".into();
        assert!(state.record_correction(corr, 1_002));
        assert_eq!(
            state.recent_turns_for("COM.APPLE.DT.XCODE"),
            vec!["Omni 语音"]
        );

        // Exceed per-app pending queue bound: correction is preserved while oldest dictations evict.
        for i in 0..25 {
            assert!(state.record_dictation(
                make_signal(
                    &format!("d{i}"),
                    bundle,
                    SignalKind::Dictation,
                    "测试语音内容",
                    "测试语音内容"
                ),
                1_100 + i
            ));
        }
        let ledger = state.apps.get("com.apple.dt.xcode").unwrap();
        assert_eq!(ledger.pending_signals.len(), MAX_PENDING_SIGNALS_PER_APP);
        assert!(ledger.pending_signals.iter().any(|s| s.id == "c1"));
        assert_eq!(ledger.recent_turns.len(), MAX_RECENT_UTTERANCES_PER_APP);
    }

    #[test]
    fn evidence_gate_blocks_unanchored_single_candidate_and_promotes_anchored_or_corroborated() {
        let mut state = SemanticMemoryState::default();
        let bundle = "com.example.chat";

        // Unanchored dictation (no window title, no cursor snippet, no correction, no dictionary match).
        let unanchored = PendingSignal {
            id: "u1".into(),
            recording_id: "r1".into(),
            timestamp: 100,
            kind: SignalKind::Dictation,
            app_bundle_id: bundle.into(),
            app_name: "Chat".into(),
            window_title: String::new(),
            raw_text: "随便聊聊新名词".into(),
            final_text: "随便聊聊新名词".into(),
            cursor_snippet: String::new(),
        };
        assert!(state.record_dictation(unanchored, 100));

        let snaps = state.prepare_micro_compaction(vec![], 200, true);
        assert_eq!(snaps.len(), 1);
        assert!(!snaps[0].meta.has_strong_anchor);

        // Even if the LLM claims confidence="high", unanchored single mention is downgraded to Medium!
        let output = AppCompactionOutput {
            focus: vec![FocusDigestItem {
                scope_hint: None,
                source_id: None,
                text: "猜测焦点".into(),
                confidence: Confidence::High,
                anchor: None,
                evidence_signal_ids: vec![],
            }],
            durable: vec![DurableDigestItem {
                scope_hint: None,
                source_id: None,
                kind: AppMemoryKind::Term,
                text: "猜测术语".into(),
                confidence: Confidence::High,
                anchor: None,
                evidence_signal_ids: vec![],
            }],
        };
        assert!(state.apply_app_compaction(&snaps[0].meta, output.clone(), 0.01, 210));

        let ledger = state.apps.get(bundle).unwrap();
        assert_eq!(ledger.focus[0].confidence, Confidence::Medium);
        assert_eq!(ledger.durable[0].confidence, Confidence::Medium);
        // Medium items must NOT inject into prompts.
        assert_eq!(state.render_prompt_block(Some(bundle), 220), "");

        // Second corroborating unanchored batch (mentions >= 2) promotes to High!
        let unanchored2 = PendingSignal {
            id: "u2".into(),
            recording_id: "r2".into(),
            timestamp: 300,
            kind: SignalKind::Dictation,
            app_bundle_id: bundle.into(),
            app_name: "Chat".into(),
            window_title: String::new(),
            raw_text: "再次提到猜测术语".into(),
            final_text: "再次提到猜测术语".into(),
            cursor_snippet: String::new(),
        };
        assert!(state.record_dictation(unanchored2, 300));
        let snaps2 = state.prepare_micro_compaction(vec![], 310, true);
        assert!(!snaps2[0].meta.has_strong_anchor);
        assert!(state.apply_app_compaction(&snaps2[0].meta, output, 0.01, 320));

        let ledger2 = state.apps.get(bundle).unwrap();
        assert_eq!(ledger2.focus[0].confidence, Confidence::High);
        assert_eq!(ledger2.focus[0].mentions, 2);
        assert_eq!(ledger2.durable[0].confidence, Confidence::High);
        assert_eq!(ledger2.durable[0].mentions, 2);
        let prompt = state.render_prompt_block(Some(bundle), 330);
        assert!(prompt.contains("猜测焦点"));
        assert!(prompt.contains("猜测术语"));

        // Anchored batch: an ungrounded guess stays Medium even when window_title exists,
        // while an item genuinely supported by the anchor promotes to High immediately.
        let mut anchored = make_signal(
            "a1",
            "com.example.ide",
            SignalKind::Dictation,
            "开发架构",
            "开发架构",
        );
        anchored.window_title = "语义记忆台账 — Cursor".into();
        assert!(state.record_dictation(anchored, 400));
        let snaps3 = state.prepare_micro_compaction(vec![], 410, true);
        assert!(snaps3[0].meta.has_strong_anchor);
        assert!(state.apply_app_compaction(
            &snaps3[0].meta,
            AppCompactionOutput {
                focus: vec![
                    FocusDigestItem {
                        scope_hint: None,
                        source_id: None,
                        text: "语义记忆台账".into(),
                        confidence: Confidence::High,
                        anchor: Some(AnchorKind::WindowTitle),
                        evidence_signal_ids: vec!["a1".into()],
                    },
                    FocusDigestItem {
                        scope_hint: None,
                        source_id: None,
                        text: "清河智算误听猜测".into(),
                        confidence: Confidence::High,
                        anchor: None,
                        evidence_signal_ids: vec![],
                    },
                ],
                durable: vec![
                    DurableDigestItem {
                        scope_hint: None,
                        source_id: None,
                        kind: AppMemoryKind::Term,
                        text: "仅口述无锚点词".into(),
                        confidence: Confidence::High,
                        anchor: Some(AnchorKind::DictationOnly),
                        evidence_signal_ids: vec!["a1".into()],
                    },
                    DurableDigestItem {
                        scope_hint: None,
                        source_id: None,
                        kind: AppMemoryKind::Term,
                        text: "PhantomProject".into(),
                        confidence: Confidence::High,
                        anchor: Some(AnchorKind::WindowTitle),
                        evidence_signal_ids: vec!["a1".into()],
                    },
                ],
            },
            0.01,
            420
        ));
        let ide = state.apps.get("com.example.ide").unwrap();
        assert_eq!(ide.focus[0].text, "语义记忆台账");
        assert_eq!(ide.focus[0].confidence, Confidence::High);
        assert_eq!(ide.focus[1].text, "清河智算误听猜测");
        assert_eq!(ide.focus[1].confidence, Confidence::Medium);
        assert_eq!(ide.durable[0].confidence, Confidence::Medium);
        // Fabricated term claiming a real signal's window_title anchor must stay Medium
        // and never enter high-confidence ASR hotwords.
        assert_eq!(ide.durable[1].text, "PhantomProject");
        assert_eq!(ide.durable[1].confidence, Confidence::Medium);
        assert!(
            state
                .hotword_candidates(Some("com.example.ide"), None, None, 430, 10)
                .is_empty()
        );

        // Rephrasing an existing item while preserving source_id keeps id, mentions, and High confidence.
        let existing_focus_id = ide.focus[0].id.clone();
        let anchored2 = make_signal(
            "a2",
            "com.example.ide",
            SignalKind::Dictation,
            "继续优化语义记忆台账",
            "继续优化语义记忆台账",
        );
        assert!(state.record_dictation(anchored2, 430));
        let snaps4 = state.prepare_micro_compaction(vec![], 440, true);
        assert!(state.apply_app_compaction(
            &snaps4[0].meta,
            AppCompactionOutput {
                focus: vec![FocusDigestItem {
                    scope_hint: None,
                    source_id: Some(existing_focus_id.clone()),
                    text: "语义记忆台账迭代优化".into(),
                    confidence: Confidence::High,
                    anchor: Some(AnchorKind::DictationOnly),
                    evidence_signal_ids: vec!["a2".into()],
                }],
                durable: vec![],
            },
            0.01,
            450
        ));
        let ide2 = state.apps.get("com.example.ide").unwrap();
        assert_eq!(ide2.focus[0].id, existing_focus_id);
        assert_eq!(ide2.focus[0].mentions, 2);
        assert_eq!(ide2.focus[0].confidence, Confidence::High);
    }

    #[test]
    fn purge_excluded_and_clear_app_retract_sole_source_auto_promotions_but_keep_manual() {
        let mut state = SemanticMemoryState::default();
        let manual = state.add_manual_note("永久手工备注", 100).unwrap();
        state.record_dictation(
            make_signal(
                "s1",
                "com.secret.app",
                SignalKind::Dictation,
                "秘密内容",
                "秘密内容",
            ),
            100,
        );
        state.record_dictation(
            make_signal(
                "s2",
                "com.public.app",
                SignalKind::Dictation,
                "公开内容",
                "公开内容",
            ),
            101,
        );
        // Simulate promoted global items: one sole-source from secret, one shared, one v1/manual.
        state.long_term.push(LongTermItem {
            id: "auto-secret-only".into(),
            kind: LongTermKind::Term,
            text: "秘密专词".into(),
            updated_at: 200,
            manual: false,
            source_apps: vec!["com.secret.app".into()],
        });
        state.long_term.push(LongTermItem {
            id: "auto-shared".into(),
            kind: LongTermKind::Domain,
            text: "跨应用共享领域".into(),
            updated_at: 200,
            manual: false,
            source_apps: vec!["com.secret.app".into(), "com.public.app".into()],
        });

        assert!(state.purge_excluded(&["COM.SECRET.APP".into()]));
        assert!(!state.apps.contains_key("com.secret.app"));
        assert!(state.apps.contains_key("com.public.app"));
        assert!(
            state
                .long_term
                .iter()
                .any(|i| i.id == manual.id && i.manual)
        );
        assert!(!state.long_term.iter().any(|i| i.id == "auto-secret-only"));
        let shared = state
            .long_term
            .iter()
            .find(|i| i.id == "auto-shared")
            .unwrap();
        assert_eq!(shared.source_apps, vec!["com.public.app"]);

        // Clearing com.public.app now retracts auto-shared too, while manual survives.
        state.clear("app", Some("COM.PUBLIC.APP")).unwrap();
        assert!(!state.apps.contains_key("com.public.app"));
        assert!(!state.long_term.iter().any(|i| i.id == "auto-shared"));
        assert!(state.long_term.iter().any(|i| i.id == manual.id));
    }

    #[test]
    fn concurrent_revision_and_incarnation_checks_prevent_stale_patch_resurrection() {
        let mut state = SemanticMemoryState::default();
        let bundle = "com.apple.notes";
        state.record_dictation(
            make_signal("s1", bundle, SignalKind::Dictation, "第一条", "第一条"),
            100,
        );
        let snaps = state.prepare_micro_compaction(vec![], 110, true);
        assert_eq!(snaps.len(), 1);
        assert!(state.apply_app_compaction(
            &snaps[0].meta,
            AppCompactionOutput {
                focus: vec![FocusDigestItem {
                    scope_hint: None,
                    source_id: None,
                    text: "原有焦点".into(),
                    confidence: Confidence::High,
                    anchor: None,
                    evidence_signal_ids: vec![],
                }],
                durable: vec![],
            },
            0.01,
            120
        ));
        let focus_id = state.apps.get(bundle).unwrap().focus[0].id.clone();

        // Start a second compaction, then delete the focus item while in flight.
        state.record_dictation(
            make_signal("s2", bundle, SignalKind::Dictation, "第二条", "第二条"),
            130,
        );
        let snaps2 = state.prepare_micro_compaction(vec![], 140, true);
        assert!(state.delete_item("focus", &focus_id, Some(bundle)));

        // Stale patch trying to re-introduce "原有焦点" must be rejected!
        let applied = state.apply_app_compaction(
            &snaps2[0].meta,
            AppCompactionOutput {
                focus: vec![FocusDigestItem {
                    scope_hint: None,
                    source_id: None,
                    text: "原有焦点".into(),
                    confidence: Confidence::High,
                    anchor: None,
                    evidence_signal_ids: vec![],
                }],
                durable: vec![],
            },
            0.01,
            150,
        );
        assert!(!applied);
        assert!(state.apps.get(bundle).unwrap().focus.is_empty());

        // Deep dream stale profile_revision check.
        let note = state.add_manual_note("临时手工备注", 200).unwrap();
        let dream = state.prepare_deep_dream(vec![], 210, true).unwrap();
        assert!(state.delete_item("long_term", &note.id, None));
        let dream_applied = state.apply_deep_dream(
            &dream.meta,
            DeepDreamOutput {
                global_profile: vec![GlobalProfileDigestItem {
                    kind: LongTermKind::Domain,
                    text: "过时画像".into(),
                    source_apps: vec![bundle.into()],
                }],
                retire_focus: vec![],
            },
            &[],
            0.02,
            220,
        );
        assert!(!dream_applied);
        assert!(state.long_term.is_empty());
    }

    #[test]
    fn parsers_and_prompt_budgets_enforce_caps_and_filter_invented_bundles() {
        let raw_comp = r#"```json
{
  "focus": [
    {"text": "  焦点 A  ", "confidence": "high"},
    {"text": "焦点 a", "confidence": "medium"},
    {"text": "焦点 B", "confidence": "medium"}
  ],
  "durable": [
    {"kind": "correction_hint", "text": "Omni（易误听为欧米）", "confidence": "high"},
    {"kind": "entity", "text": "GPUI Kit", "confidence": "high"},
    {"kind": "focus", "text": "不应作为focus进入durable", "confidence": "high"}
  ]
}
```"#;
        let parsed = parse_app_compaction_response(raw_comp).unwrap();
        assert_eq!(parsed.focus.len(), 2);
        assert_eq!(parsed.focus[0].confidence, Confidence::High);
        assert_eq!(parsed.durable.len(), 3);
        assert_eq!(parsed.durable[0].kind, AppMemoryKind::CorrectionHint);
        assert_eq!(parsed.durable[1].kind, AppMemoryKind::Entity);
        assert!(parse_app_compaction_response("{}").is_err());

        let raw_dream = r#"{"global_profile":[
            {"kind":"identity","text":"Rust 工程师","source_apps":["com.apple.notes","com.invented.fake"]},
            {"kind":"user_note","text":"伪造手工备注","source_apps":["com.apple.notes"]}
        ],"retire_focus":[{"app_bundle_id":"com.apple.notes","id":"f1"}]}"#;
        let dream_out = parse_deep_dream_response(raw_dream).unwrap();
        assert_eq!(dream_out.global_profile.len(), 2);
        assert_eq!(dream_out.global_profile[0].kind, LongTermKind::Identity);
        assert_eq!(dream_out.global_profile[1].kind, LongTermKind::Domain);
        assert_eq!(dream_out.retire_focus.len(), 1);

        let mut state = SemanticMemoryState::default();
        let mut ledger = AppLedger::new("com.apple.notes".into(), "Notes".into(), 1_000);
        ledger.focus.push(AppMemoryItem {
            id: "f1".into(),
            kind: AppMemoryKind::Focus,
            text: "将被淘汰的焦点".into(),
            confidence: Confidence::High,
            updated_at: 900,
            mentions: 2,
            scope_hint: None,
        });
        state.apps.insert("com.apple.notes".into(), ledger);
        let dream_snap = state.prepare_deep_dream(vec![], 1_000, true).unwrap();
        assert!(state.apply_deep_dream(&dream_snap.meta, dream_out, &[], 0.02, 1_010));
        assert_eq!(
            state.long_term[0].source_apps,
            vec!["com.apple.notes".to_string()]
        );
        assert!(state.apps.get("com.apple.notes").unwrap().focus.is_empty());

        // Check prompt budgets.
        let now = 2_000;
        for i in 0..10 {
            state.long_term.push(LongTermItem {
                id: format!("lt-{i}"),
                kind: LongTermKind::Domain,
                text: format!("全局画像条目编号{i:02}用于测试字数预算截断"),
                updated_at: now - i as u64,
                manual: i == 0,
                source_apps: vec![],
            });
            state
                .apps
                .get_mut("com.apple.notes")
                .unwrap()
                .durable
                .push(AppMemoryItem {
                    id: format!("d-{i}"),
                    kind: AppMemoryKind::Term,
                    text: format!("应用耐久术语编号{i:02}用于测试应用预算截断"),
                    confidence: Confidence::High,
                    updated_at: now - i as u64,
                    mentions: 2,
                    scope_hint: None,
                });
        }
        state
            .apps
            .get_mut("com.apple.notes")
            .unwrap()
            .focus
            .push(AppMemoryItem {
                id: "f-live".into(),
                kind: AppMemoryKind::Focus,
                text: "当前活跃主题测试".into(),
                confidence: Confidence::High,
                updated_at: now,
                mentions: 2,
                scope_hint: None,
            });
        let block = state.render_prompt_block(Some("com.apple.notes"), now);
        let lines: Vec<&str> = block.lines().collect();
        assert_eq!(lines.len(), 4);
        assert!(lines[1].starts_with("- 全局画像："));
        assert!(lines[1].chars().count() <= MAX_LONG_TERM_PROMPT_CHARS);
        assert!(lines[2].starts_with("- 当前应用（Notes）焦点："));
        assert!(lines[3].starts_with("- 当前应用（Notes）记忆："));
        assert!(lines[2].chars().count() + lines[3].chars().count() <= MAX_APP_LEDGER_PROMPT_CHARS);
    }

    #[test]
    fn daily_budget_caps_automatic_runs_and_rolls_over_next_utc_day() {
        let mut state = SemanticMemoryState::default();
        let day1 = 86_400 * 100 + 10;
        state.daily_budget = DailyBudget {
            utc_day: utc_day(day1),
            micro_runs: MAX_DAILY_MICRO_RUNS,
            dream_runs: MAX_DAILY_DREAM_RUNS,
        };
        state.record_correction(
            make_signal(
                "c1",
                "com.apple.notes",
                SignalKind::Correction,
                "欧米",
                "Omni",
            ),
            day1,
        );
        assert!(!state.should_schedule_digest(day1));
        assert!(
            state
                .prepare_micro_compaction(vec![], day1, false)
                .is_empty()
        );

        // Next UTC day rolls over automatically.
        let day2 = day1 + 86_400;
        assert!(state.should_schedule_digest(day2));
        let snaps = state.prepare_micro_compaction(vec![], day2, false);
        assert_eq!(snaps.len(), 1);
        assert_eq!(state.daily_budget.micro_runs, 1);
    }

    #[test]
    fn deep_dream_rejects_if_participating_app_item_deleted_or_app_cleared() {
        let mut state = SemanticMemoryState::default();
        let mut ledger = AppLedger::new("com.apple.notes".into(), "Notes".into(), 1_000);
        ledger.durable.push(AppMemoryItem {
            id: "d-1".into(),
            kind: AppMemoryKind::Term,
            text: "秘密术语".into(),
            confidence: Confidence::High,
            updated_at: 1_000,
            mentions: 2,
            scope_hint: None,
        });
        state.apps.insert("com.apple.notes".into(), ledger);

        // 1. Deleting an item from a participating app while dream is in flight rejects promotion
        //    but still accounts billed cost and digest run count.
        let dream1 = state.prepare_deep_dream(vec![], 1_010, true).unwrap();
        assert!(state.delete_item("durable", "d-1", Some("com.apple.notes")));
        let applied1 = state.apply_deep_dream(
            &dream1.meta,
            DeepDreamOutput {
                global_profile: vec![GlobalProfileDigestItem {
                    kind: LongTermKind::Term,
                    text: "秘密术语".into(),
                    source_apps: vec!["com.apple.notes".into()],
                }],
                retire_focus: vec![],
            },
            &[],
            0.03,
            1_020,
        );
        assert!(!applied1);
        assert!(state.long_term.is_empty());
        assert!((state.total_digest_cost_cny - 0.03).abs() < 1e-9);
        assert_eq!(state.total_digest_runs, 1);

        // 2. Clearing a participating app while dream is in flight also rejects promotion.
        state
            .apps
            .get_mut("com.apple.notes")
            .unwrap()
            .durable
            .push(AppMemoryItem {
                id: "d-2".into(),
                kind: AppMemoryKind::Term,
                text: "另一术语".into(),
                confidence: Confidence::High,
                updated_at: 1_030,
                mentions: 2,
                scope_hint: None,
            });
        let dream2 = state.prepare_deep_dream(vec![], 1_040, true).unwrap();
        state.clear("app", Some("com.apple.notes")).unwrap();
        let applied2 = state.apply_deep_dream(
            &dream2.meta,
            DeepDreamOutput {
                global_profile: vec![GlobalProfileDigestItem {
                    kind: LongTermKind::Term,
                    text: "另一术语".into(),
                    source_apps: vec!["com.apple.notes".into()],
                }],
                retire_focus: vec![],
            },
            &[],
            0.04,
            1_050,
        );
        assert!(!applied2);
        assert!(state.long_term.is_empty());
        assert!((state.total_digest_cost_cny - 0.07).abs() < 1e-9);
        assert_eq!(state.total_digest_runs, 2);
    }

    #[test]
    fn app_compaction_rejects_stale_profile_revision_and_restore_skips_excluded() {
        let mut state = SemanticMemoryState::default();
        state.long_term.push(LongTermItem {
            id: "lt-secret".into(),
            kind: LongTermKind::Term,
            text: "机密全局词".into(),
            updated_at: 100,
            manual: false,
            source_apps: vec!["com.secret.app".into()],
        });
        state.record_dictation(
            make_signal(
                "s1",
                "com.public.app",
                SignalKind::Dictation,
                "公开内容",
                "公开内容",
            ),
            100,
        );
        state.record_dictation(
            make_signal(
                "s2",
                "com.secret.app",
                SignalKind::Dictation,
                "机密内容",
                "机密内容",
            ),
            101,
        );
        let snaps = state.prepare_micro_compaction(vec![], 200, true);
        assert_eq!(snaps.len(), 2);

        // Excluding com.secret.app retracts the global promotion and bumps profile_revision.
        assert!(state.purge_excluded(&["com.secret.app".into()]));
        assert!(state.long_term.is_empty());

        // Stale compaction for com.public.app (snapshotted with old profile_revision) must be rejected.
        let public_snap = snaps
            .iter()
            .find(|s| s.meta.app_bundle_id == "com.public.app")
            .unwrap();
        assert!(!state.apply_app_compaction(
            &public_snap.meta,
            AppCompactionOutput {
                focus: vec![FocusDigestItem {
                    scope_hint: None,
                    source_id: None,
                    text: "机密全局词".into(),
                    confidence: Confidence::High,
                    anchor: None,
                    evidence_signal_ids: vec![],
                }],
                durable: vec![],
            },
            0.01,
            210,
        ));
        assert!(state.apps.get("com.public.app").unwrap().focus.is_empty());

        // Restoring in-flight signals restores com.public.app and skips excluded com.secret.app.
        for snap in &snaps {
            state.restore_in_flight_for_app(
                &snap.meta.app_bundle_id,
                &snap.meta.incarnation,
                &["com.secret.app".into()],
            );
        }
        assert!(!state.apps.contains_key("com.secret.app"));
        assert_eq!(
            state
                .apps
                .get("com.public.app")
                .unwrap()
                .pending_signals
                .len(),
            1
        );
    }

    #[test]
    fn deep_dream_retains_source_apps_outside_top8_and_rejects_unattributed_new_items() {
        let mut state = SemanticMemoryState::default();
        // Legacy v1 migrated auto item (source_apps empty).
        state.long_term.push(LongTermItem {
            id: "legacy-v1-auto".into(),
            kind: LongTermKind::Identity,
            text: "旧版迁移画像".into(),
            updated_at: 100,
            manual: false,
            source_apps: vec![],
        });
        let mut origin = AppLedger::new("com.app.origin".into(), "Origin".into(), 1_000);
        origin.durable.push(AppMemoryItem {
            id: "orig-d1".into(),
            kind: AppMemoryKind::Term,
            text: "OriginProject".into(),
            confidence: Confidence::High,
            updated_at: 1_000,
            mentions: 2,
            scope_hint: None,
        });
        state.apps.insert("com.app.origin".into(), origin);

        // Dream 1 promotes OriginProject from com.app.origin and rejects unattributed new item.
        let dream1 = state.prepare_deep_dream(vec![], 1_010, true).unwrap();
        assert!(state.apply_deep_dream(
            &dream1.meta,
            DeepDreamOutput {
                global_profile: vec![
                    GlobalProfileDigestItem {
                        kind: LongTermKind::Identity,
                        text: "旧版迁移画像".into(),
                        source_apps: vec![],
                    },
                    GlobalProfileDigestItem {
                        kind: LongTermKind::Term,
                        text: "OriginProject".into(),
                        source_apps: vec!["com.app.origin".into()],
                    },
                    GlobalProfileDigestItem {
                        kind: LongTermKind::Domain,
                        text: "无来源编造条目".into(),
                        source_apps: vec![],
                    },
                    GlobalProfileDigestItem {
                        kind: LongTermKind::Domain,
                        text: "假来源编造条目".into(),
                        source_apps: vec!["com.invented.only".into()],
                    },
                ],
                retire_focus: vec![],
            },
            &[],
            0.01,
            1_020,
        ));
        assert_eq!(state.long_term.len(), 2);
        assert!(state.long_term.iter().any(|i| i.id == "legacy-v1-auto"));
        let origin_item = state
            .long_term
            .iter()
            .find(|i| i.text == "OriginProject")
            .unwrap();
        assert_eq!(origin_item.source_apps, vec!["com.app.origin"]);

        // Add 9 newer apps so com.app.origin falls outside the top-8 MAX_DREAM_APPS window.
        for i in 0..9 {
            let bundle = format!("com.app.newer{i}");
            let mut ledger = AppLedger::new(bundle.clone(), format!("Newer{i}"), 2_000 + i as u64);
            ledger.durable.push(AppMemoryItem {
                id: format!("nd-{i}"),
                kind: AppMemoryKind::Term,
                text: format!("NewerTerm{i}"),
                confidence: Confidence::High,
                updated_at: 2_000 + i as u64,
                mentions: 2,
                scope_hint: None,
            });
            state.apps.insert(bundle, ledger);
        }

        // Dream 2 runs without com.app.origin in participating_apps.
        let dream2 = state.prepare_deep_dream(vec![], 3_000, true).unwrap();
        assert_eq!(dream2.apps.len(), MAX_DREAM_APPS);
        assert!(
            !dream2
                .apps
                .iter()
                .any(|a| a.app_bundle_id == "com.app.origin")
        );
        assert!(state.apply_deep_dream(
            &dream2.meta,
            DeepDreamOutput {
                global_profile: vec![
                    GlobalProfileDigestItem {
                        kind: LongTermKind::Identity,
                        text: "旧版迁移画像".into(),
                        source_apps: vec![],
                    },
                    GlobalProfileDigestItem {
                        kind: LongTermKind::Term,
                        text: "OriginProject".into(),
                        source_apps: vec![],
                    },
                    GlobalProfileDigestItem {
                        kind: LongTermKind::Term,
                        text: "BrandNewNoSource".into(),
                        source_apps: vec![],
                    },
                ],
                retire_focus: vec![],
            },
            &[],
            0.01,
            3_010,
        ));
        let retained = state
            .long_term
            .iter()
            .find(|i| i.text == "OriginProject")
            .unwrap();
        assert_eq!(
            retained.source_apps,
            vec!["com.app.origin"],
            "source_apps must NOT be erased when app falls outside top-8 dream window"
        );
        assert!(!state.long_term.iter().any(|i| i.text == "BrandNewNoSource"));

        // Excluding com.app.origin STILL retracts OriginProject while preserving legacy v1 auto item.
        assert!(state.purge_excluded(&["com.app.origin".into()]));
        assert!(!state.long_term.iter().any(|i| i.text == "OriginProject"));
        assert!(state.long_term.iter().any(|i| i.id == "legacy-v1-auto"));
    }

    #[test]
    fn medium_focus_excluded_from_dream_and_unmentioned_guess_cannot_promote() {
        let mut state = SemanticMemoryState::default();
        let bundle = "com.example.chat";

        let s1 = PendingSignal {
            id: "u1".into(),
            recording_id: "r1".into(),
            timestamp: 100,
            kind: SignalKind::Dictation,
            app_bundle_id: bundle.into(),
            app_name: "Chat".into(),
            window_title: String::new(),
            raw_text: "随便聊聊天气不错".into(),
            final_text: "随便聊聊天气不错".into(),
            cursor_snippet: String::new(),
        };
        assert!(state.record_dictation(s1, 100));
        let snaps1 = state.prepare_micro_compaction(vec![], 110, true);
        assert!(state.apply_app_compaction(
            &snaps1[0].meta,
            AppCompactionOutput {
                focus: vec![FocusDigestItem {
                    scope_hint: None,
                    source_id: None,
                    text: "莫须有幻觉主题".into(),
                    confidence: Confidence::High,
                    anchor: None,
                    evidence_signal_ids: vec![],
                }],
                durable: vec![DurableDigestItem {
                    scope_hint: None,
                    source_id: None,
                    kind: AppMemoryKind::Term,
                    text: "幻觉专有名词".into(),
                    confidence: Confidence::High,
                    anchor: None,
                    evidence_signal_ids: vec![],
                }],
            },
            0.01,
            120,
        ));
        assert_eq!(state.apps[bundle].focus[0].confidence, Confidence::Medium);
        assert_eq!(state.apps[bundle].durable[0].confidence, Confidence::Medium);

        // Medium-only app MUST NOT be included in deep dreaming!
        assert!(state.prepare_deep_dream(vec![], 130, true).is_none());
        let _ = state.add_manual_note("仅作对比的手工备注", 131).unwrap();
        let dream = state.prepare_deep_dream(vec![], 132, true).unwrap();
        assert!(
            dream.apps.is_empty(),
            "medium focus must never enter deep dream input: {:?}",
            dream.apps
        );

        // Unrelated second unanchored batch echoing the old Medium guess must NOT increment mentions!
        let s2 = PendingSignal {
            id: "u2".into(),
            recording_id: "r2".into(),
            timestamp: 200,
            kind: SignalKind::Dictation,
            app_bundle_id: bundle.into(),
            app_name: "Chat".into(),
            window_title: String::new(),
            raw_text: "今天中午去楼下吃牛肉拉面".into(),
            final_text: "今天中午去楼下吃牛肉拉面".into(),
            cursor_snippet: String::new(),
        };
        assert!(state.record_dictation(s2, 200));
        let snaps2 = state.prepare_micro_compaction(vec![], 210, true);
        assert!(state.apply_app_compaction(
            &snaps2[0].meta,
            AppCompactionOutput {
                focus: vec![FocusDigestItem {
                    scope_hint: None,
                    source_id: None,
                    text: "莫须有幻觉主题".into(),
                    confidence: Confidence::High,
                    anchor: None,
                    evidence_signal_ids: vec![],
                }],
                durable: vec![DurableDigestItem {
                    scope_hint: None,
                    source_id: None,
                    kind: AppMemoryKind::Term,
                    text: "幻觉专有名词".into(),
                    confidence: Confidence::High,
                    anchor: None,
                    evidence_signal_ids: vec![],
                }],
            },
            0.01,
            220,
        ));
        assert_eq!(state.apps[bundle].focus[0].mentions, 1);
        assert_eq!(state.apps[bundle].focus[0].confidence, Confidence::Medium);
        assert_eq!(state.apps[bundle].durable[0].mentions, 1);
        assert_eq!(state.apps[bundle].durable[0].confidence, Confidence::Medium);
    }

    #[test]
    fn restore_in_flight_preserves_corrections_and_save_refuses_evicting_protected_ledgers() {
        let mut ledger = AppLedger::new("com.apple.notes".into(), "Notes".into(), 1_000);
        ledger.in_flight_signals.push(make_signal(
            "corr-1",
            "com.apple.notes",
            SignalKind::Correction,
            "欧米",
            "Omni",
        ));
        for i in 0..MAX_PENDING_SIGNALS_PER_APP {
            ledger.push_pending_signal(make_signal(
                &format!("new-d-{i}"),
                "com.apple.notes",
                SignalKind::Dictation,
                "普通语音内容",
                "普通语音内容",
            ));
        }
        assert_eq!(ledger.pending_signals.len(), MAX_PENDING_SIGNALS_PER_APP);

        ledger.restore_in_flight();
        assert_eq!(ledger.pending_signals.len(), MAX_PENDING_SIGNALS_PER_APP);
        assert!(
            ledger.pending_signals.iter().any(|s| s.id == "corr-1"),
            "in-flight correction must survive restoration even when pending queue is full of dictations"
        );

        // Save refuses to silently evict protected ledgers when document exceeds MAX_DOCUMENT_BYTES.
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("oversized.json");
        let mut state = SemanticMemoryState::default();
        let big_text = "x".repeat(300_000);
        for i in 0..10 {
            let bundle = format!("com.protected.app{i}");
            let mut protected =
                AppLedger::new(bundle.clone(), format!("App{i}"), 10_000 + i as u64);
            protected.durable.push(AppMemoryItem {
                id: format!("d-{i}"),
                kind: AppMemoryKind::Term,
                text: big_text.clone(),
                confidence: Confidence::High,
                updated_at: 10_000 + i as u64,
                mentions: 2,
                scope_hint: None,
            });
            state.apps.insert(bundle, protected);
        }
        assert!(state.save(&path).is_err());
        assert!(!path.exists());
    }

    #[test]
    fn oversized_disk_file_loads_read_only_until_explicit_clear_all() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("future-big.json");
        let mut payload = String::from(r#"{"schema_version":99,"blob":""#);
        payload.push_str(&"z".repeat(crate::persistence::MAX_DOCUMENT_BYTES as usize + 128));
        payload.push_str(r#""}"#);
        fs::write(&path, &payload).unwrap();

        let mut loaded = SemanticMemoryState::load(&path, 10_000);
        assert!(loaded.read_only_future_schema);
        assert!(loaded.last_error.is_some());
        assert!(loaded.save(&path).is_err());
        assert_eq!(fs::metadata(&path).unwrap().len(), payload.len() as u64);

        // Non-"all" clear does not lift the read-only guard.
        loaded.clear("long_term", None).unwrap();
        assert!(loaded.read_only_future_schema);
        assert!(loaded.save(&path).is_err());

        // Explicit clear("all") lifts the read-only guard and permits saving.
        loaded.clear("all", None).unwrap();
        assert!(!loaded.read_only_future_schema);
        loaded.save(&path).unwrap();
        let reloaded = SemanticMemoryState::load(&path, 10_001);
        assert!(!reloaded.read_only_future_schema);
        assert_eq!(reloaded.schema_version, SEMANTIC_MEMORY_SCHEMA_VERSION);
    }

    #[test]
    fn embedding_ranking_separates_multi_repo_items_and_bridges_cross_app_thread() {
        let mut state = SemanticMemoryState::default();
        let cursor_bundle = "com.todesktop.230313mzl4w4u92";
        let slack_bundle = "com.tinyspeck.slackmacgap";
        let now = 20_000;

        let mut cursor_ledger = AppLedger::new(cursor_bundle.into(), "Cursor".into(), now);
        // Finance item is newer, but vocal-more item matches the active audio-DSP query via embeddings.
        cursor_ledger.durable.push(AppMemoryItem {
            id: "d-audio".into(),
            kind: AppMemoryKind::Term,
            text: "ButterworthHighpass4（高通滤波）".into(),
            confidence: Confidence::High,
            updated_at: now - 3600,
            mentions: 2,
            scope_hint: Some("vocal-more".into()),
        });
        cursor_ledger.durable.push(AppMemoryItem {
            id: "d-finance".into(),
            kind: AppMemoryKind::Term,
            text: "LedgerReconciler（对账系统）".into(),
            confidence: Confidence::High,
            updated_at: now - 10,
            mentions: 2,
            scope_hint: Some("finance-app".into()),
        });
        state.apps.insert(cursor_bundle.into(), cursor_ledger);

        // Record a recent Cursor dictation to populate cross-app working thread.
        let mut sig = make_signal(
            "s-audio",
            cursor_bundle,
            SignalKind::Dictation,
            "把 ButterworthHighpass4 截止频率调低",
            "把 ButterworthHighpass4 截止频率调低",
        );
        sig.window_title = "dsp.rs — vocal-more".into();
        state.record_dictation(sig, now - 60);

        let mut embeddings = crate::embedding::EmbeddingIndex::default();
        let space = crate::embedding::DASHSCOPE_SPACE;
        embeddings.insert(
            space,
            "dsp.rs vocal-more audio filter",
            &[1.0, 0.0, 0.0],
            now,
        );
        embeddings.insert(
            space,
            "vocal-more: ButterworthHighpass4（高通滤波）",
            &[0.98, 0.19, 0.0],
            now,
        );
        embeddings.insert(
            space,
            "finance-app: LedgerReconciler（对账系统）",
            &[0.0, 1.0, 0.0],
            now,
        );
        embeddings.insert(
            space,
            "dsp.rs — vocal-more 把 ButterworthHighpass4 截止频率调低",
            &[0.96, 0.28, 0.0],
            now,
        );

        let prompt = state.render_prompt_block_ranked(
            Some(cursor_bundle),
            Some("dsp.rs vocal-more audio filter"),
            Some(&embeddings),
            now,
        );
        let audio_pos = prompt.find("ButterworthHighpass4").unwrap();
        let finance_pos = prompt.find("LedgerReconciler").unwrap();
        assert!(
            audio_pos < finance_pos,
            "embedding relevance must outrank newer unrelated repo item: {prompt}"
        );

        // Hotword candidates strip parenthetical notes and rank relevant term first.
        let hotwords = state.hotword_candidates(
            Some(cursor_bundle),
            Some("dsp.rs vocal-more audio filter"),
            Some(&embeddings),
            now,
            5,
        );
        assert_eq!(
            hotwords.first().map(String::as_str),
            Some("ButterworthHighpass4")
        );

        // Switching to Slack carries over the fresh/relevant Cursor working thread.
        let slack_prompt = state.render_prompt_block_ranked(
            Some(slack_bundle),
            Some("dsp.rs vocal-more audio filter"),
            Some(&embeddings),
            now,
        );
        assert!(
            slack_prompt.contains("跨应用近期衔接")
                && slack_prompt.contains("ButterworthHighpass4"),
            "cross-app working thread should bridge Cursor -> Slack: {slack_prompt}"
        );

        // Excluding Cursor purges its cross-app working thread entries too.
        assert!(state.purge_excluded(&[cursor_bundle.into()]));
        assert!(state.working_thread.is_empty());
    }

    #[test]
    fn sync_revision_tracks_all_durable_mutations_and_explicit_ops_feed_crdt() {
        let mut state = SemanticMemoryState::default();
        assert_eq!(state.sync_revision(), 0);

        // 1. Local runtime dictation / correction must NOT bump sync_revision or emit sync ops.
        let bundle = "com.apple.notes";
        assert!(state.record_dictation(
            make_signal(
                "s1",
                bundle,
                SignalKind::Dictation,
                "整理项目计划",
                "整理项目计划",
            ),
            1_000,
        ));
        assert_eq!(state.sync_revision(), 0);
        assert!(state.drain_sync_ops().is_empty());

        // 2. Manual note bumps sync_revision and emits UpsertLongTerm.
        let note = state
            .add_manual_note("产品名写作 Vocal More", 1_010)
            .unwrap();
        assert_eq!(state.sync_revision(), 1);
        assert_eq!(
            state.drain_sync_ops(),
            vec![SemanticMemorySyncOp::UpsertLongTerm(note.clone())]
        );

        // 3. App compaction bumps ledger.revision AND sync_revision and emits UpsertAppItem / DeleteAppItem.
        let rev_before_comp = state.apps[bundle].revision;
        let snaps = state.prepare_micro_compaction(vec![], 1_020, true);
        assert!(state.apply_app_compaction(
            &snaps[0].meta,
            AppCompactionOutput {
                focus: vec![FocusDigestItem {
                    source_id: None,
                    scope_hint: None,
                    text: "项目计划".into(),
                    confidence: Confidence::High,
                    anchor: Some(AnchorKind::WindowTitle),
                    evidence_signal_ids: vec!["s1".into()],
                }],
                durable: vec![DurableDigestItem {
                    source_id: None,
                    scope_hint: None,
                    kind: AppMemoryKind::Term,
                    text: "SemanticMemoryState".into(),
                    confidence: Confidence::High,
                    anchor: Some(AnchorKind::CursorSnippet),
                    evidence_signal_ids: vec!["s1".into()],
                }],
            },
            0.01,
            1_030,
        ));
        assert_eq!(state.apps[bundle].revision, rev_before_comp + 1);
        assert_eq!(state.sync_revision(), 2);
        let focus_id = state.apps[bundle].focus[0].id.clone();
        let durable_id = state.apps[bundle].durable[0].id.clone();
        let comp_ops = state.drain_sync_ops();
        assert_eq!(comp_ops.len(), 2);
        assert!(matches!(
            &comp_ops[0],
            SemanticMemorySyncOp::UpsertAppItem {
                is_focus: true,
                item,
                ..
            } if item.id == focus_id
        ));
        assert!(matches!(
            &comp_ops[1],
            SemanticMemorySyncOp::UpsertAppItem {
                is_focus: false,
                item,
                ..
            } if item.id == durable_id
        ));

        // Second compaction dropping focus item emits DeleteAppItem for it while preserving durable.
        assert!(state.record_dictation(
            make_signal(
                "s2",
                bundle,
                SignalKind::Dictation,
                "切换其他任务",
                "切换其他任务",
            ),
            1_040,
        ));
        let snaps2 = state.prepare_micro_compaction(vec![], 1_050, true);
        assert!(state.apply_app_compaction(
            &snaps2[0].meta,
            AppCompactionOutput {
                focus: vec![],
                durable: vec![DurableDigestItem {
                    source_id: Some(durable_id.clone()),
                    scope_hint: None,
                    kind: AppMemoryKind::Term,
                    text: "SemanticMemoryState".into(),
                    confidence: Confidence::High,
                    anchor: Some(AnchorKind::CursorSnippet),
                    evidence_signal_ids: vec!["s2".into()],
                }],
            },
            0.01,
            1_060,
        ));
        assert_eq!(state.sync_revision(), 3);
        let comp_ops2 = state.drain_sync_ops();
        assert!(comp_ops2.contains(&SemanticMemorySyncOp::DeleteAppItem {
            app_bundle_id: bundle.into(),
            is_focus: true,
            id: focus_id,
        }));

        // 4. Deep dream bumps sync_revision, promotes auto long_term, and emits DeleteLongTerm when dropped.
        let dream1 = state.prepare_deep_dream(vec![], 1_070, true).unwrap();
        assert!(state.apply_deep_dream(
            &dream1.meta,
            DeepDreamOutput {
                global_profile: vec![GlobalProfileDigestItem {
                    kind: LongTermKind::Term,
                    text: "Rust 后端".into(),
                    source_apps: vec![bundle.into()],
                }],
                retire_focus: vec![],
            },
            &[],
            0.02,
            1_080,
        ));
        assert_eq!(state.sync_revision(), 4);
        let auto_id = state
            .long_term
            .iter()
            .find(|i| !i.manual)
            .unwrap()
            .id
            .clone();
        let dream_ops1 = state.drain_sync_ops();
        assert!(dream_ops1.iter().any(|op| matches!(
            op,
            SemanticMemorySyncOp::UpsertLongTerm(item) if item.id == auto_id
        )));

        // Second deep dream drops auto item while never dropping manual note.
        let dream2 = state.prepare_deep_dream(vec![], 1_090, true).unwrap();
        assert!(state.apply_deep_dream(
            &dream2.meta,
            DeepDreamOutput {
                global_profile: vec![],
                retire_focus: vec![],
            },
            &[],
            0.02,
            1_100,
        ));
        assert_eq!(state.sync_revision(), 5);
        assert!(state.long_term.iter().any(|i| i.id == note.id && i.manual));
        assert_eq!(
            state.drain_sync_ops(),
            vec![SemanticMemorySyncOp::DeleteLongTerm { id: auto_id }]
        );

        // 5. Delete item bumps sync_revision and emits explicit Delete ops.
        assert!(state.delete_item("durable", &durable_id, Some(bundle)));
        assert_eq!(state.sync_revision(), 6);
        assert_eq!(
            state.drain_sync_ops(),
            vec![SemanticMemorySyncOp::DeleteAppItem {
                app_bundle_id: bundle.into(),
                is_focus: false,
                id: durable_id,
            }]
        );

        assert!(state.delete_item("long_term", &note.id, None));
        assert_eq!(state.sync_revision(), 7);
        assert_eq!(
            state.drain_sync_ops(),
            vec![SemanticMemorySyncOp::DeleteLongTerm { id: note.id }]
        );

        // 6. purge_excluded bumps sync_revision when an app ledger is removed.
        assert!(state.purge_excluded(&[bundle.into()]));
        assert_eq!(state.sync_revision(), 8);

        // 7. Seed bootstrap and apply_ops_to_crdt converge cleanly in CRDT.
        let note2 = state.add_manual_note("持久同步备注", 1_200).unwrap();
        let _ = state.drain_sync_ops();
        let mut crdt = SemanticMemoryCrdt::default();
        let mut clock = HlcClock::new("dev-a");
        assert!(state.seed_crdt_bootstrap(&mut crdt, &mut clock, 1_200_000));
        assert!(crdt.long_term.contains_key(&note2.id));

        assert!(state.delete_item("long_term", &note2.id, None));
        let ops = state.drain_sync_ops();
        assert!(SemanticMemoryState::apply_ops_to_crdt(
            &ops, &mut crdt, &mut clock, 1_201_000
        ));
        let excluded = crate::sync::crdt::ExcludedAppsCrdt::default();
        assert!(crdt.project_semantic_memory(&excluded).long_term.is_empty());
    }

    #[test]
    fn clear_empty_app_still_emits_clear_app_sync_op_and_suppresses_remote_items() {
        let mut state = SemanticMemoryState::default();
        assert!(!state.apps.contains_key("com.empty.app"));
        assert_eq!(state.sync_revision(), 0);

        state.clear("app", Some("COM.EMPTY.APP")).unwrap();
        assert_eq!(state.sync_revision(), 1);
        let ops = state.drain_sync_ops();
        assert_eq!(
            ops,
            vec![SemanticMemorySyncOp::ClearApp {
                app_bundle_id: "com.empty.app".into(),
            }]
        );

        // Applying that ClearApp op suppresses an older unseen remote item for com.empty.app.
        let mut crdt = SemanticMemoryCrdt::default();
        let mut remote_clock = HlcClock::new("dev-remote");
        let old_stamp = remote_clock.tick(10_000);
        crdt.record_upsert_app_item(
            "com.empty.app",
            "EmptyApp",
            false,
            &AppMemoryItem {
                id: "remote-d1".into(),
                kind: AppMemoryKind::Term,
                text: "RemoteSecret".into(),
                confidence: Confidence::High,
                updated_at: 10,
                mentions: 2,
                scope_hint: None,
            },
            old_stamp,
        );
        let mut local_clock = HlcClock::new("dev-local");
        assert!(apply_ops_to_crdt(&ops, &mut crdt, &mut local_clock, 20_000));
        let excluded = crate::sync::crdt::ExcludedAppsCrdt::default();
        let projected = crdt.project_semantic_memory(&excluded);
        assert!(!projected.apps.contains_key("com.empty.app"));
    }

    #[test]
    fn apply_synced_projection_preserves_local_runtime_state_and_rejects_stale_cas() {
        let mut state = SemanticMemoryState::default();
        let shared_bundle = "com.apple.notes";
        let obsolete_busy_bundle = "com.local.busy";
        let obsolete_empty_bundle = "com.local.empty";
        let new_remote_bundle = "com.remote.fresh";
        let excluded_bundle = "com.secret.excluded";

        // Populate local runtime state and in-flight snapshots.
        assert!(state.record_dictation(
            make_signal(
                "s-shared-1",
                shared_bundle,
                SignalKind::Dictation,
                "第一句本地语音",
                "第一句本地语音",
            ),
            1_000,
        ));
        assert!(state.record_dictation(
            make_signal(
                "s-shared-2",
                shared_bundle,
                SignalKind::Dictation,
                "第二句本地语音",
                "第二句本地语音",
            ),
            1_001,
        ));
        assert!(state.record_dictation(
            make_signal(
                "s-busy-1",
                obsolete_busy_bundle,
                SignalKind::Dictation,
                "本地排队信号",
                "本地排队信号",
            ),
            1_002,
        ));
        state
            .apps
            .get_mut(obsolete_busy_bundle)
            .unwrap()
            .durable
            .push(AppMemoryItem {
                id: "old-busy-d1".into(),
                kind: AppMemoryKind::Term,
                text: "旧耐久词".into(),
                confidence: Confidence::High,
                updated_at: 900,
                mentions: 2,
                scope_hint: None,
            });

        let mut empty_ledger = AppLedger::new(obsolete_empty_bundle.into(), "OldEmpty".into(), 500);
        empty_ledger.durable.push(AppMemoryItem {
            id: "old-empty-d1".into(),
            kind: AppMemoryKind::Term,
            text: "将被清空移除".into(),
            confidence: Confidence::High,
            updated_at: 500,
            mentions: 1,
            scope_hint: None,
        });
        state
            .apps
            .insert(obsolete_empty_bundle.into(), empty_ledger);

        // Give shared_bundle a high-confidence item so deep dream can snapshot it too.
        state
            .apps
            .get_mut(shared_bundle)
            .unwrap()
            .durable
            .push(AppMemoryItem {
                id: "local-d1".into(),
                kind: AppMemoryKind::Term,
                text: "本地已有词".into(),
                confidence: Confidence::High,
                updated_at: 1_000,
                mentions: 2,
                scope_hint: None,
            });
        state.apps.get_mut(shared_bundle).unwrap().last_compacted_at = Some(999);
        state.compacted_since_dream = 7;
        state.total_digest_cost_cny = 1.25;
        state.total_digest_runs = 9;
        state.last_error = Some("transient network error".into());
        state.daily_budget = DailyBudget {
            utc_day: 42,
            micro_runs: 5,
            dream_runs: 1,
        };

        let saved_incarnation = state.apps[shared_bundle].incarnation.clone();
        let saved_last_used_at = state.apps[shared_bundle].last_used_at;
        let saved_working_thread = state.working_thread.clone();

        // Snapshot both an in-flight micro-compaction and an in-flight deep dream BEFORE sync projection.
        let comp_snaps = state.prepare_micro_compaction(vec![], 1_010, true);
        let shared_comp_snap = comp_snaps
            .iter()
            .find(|s| s.meta.app_bundle_id == shared_bundle)
            .unwrap()
            .clone();
        let dream_snap = state.prepare_deep_dream(vec![], 1_011, true).unwrap();
        let saved_daily_budget = state.daily_budget.clone();

        // Now apply remote synced projection.
        let mut projected_apps = BTreeMap::new();
        projected_apps.insert(
            shared_bundle.to_string(),
            crate::sync::crdt::ProjectedAppMemory {
                app_bundle_id: shared_bundle.into(),
                app_name: "Notes Synced".into(),
                focus: vec![AppMemoryItem {
                    id: "sync-f1".into(),
                    kind: AppMemoryKind::Focus,
                    text: "远端同步焦点".into(),
                    confidence: Confidence::High,
                    updated_at: 2_000,
                    mentions: 3,
                    scope_hint: None,
                }],
                durable: vec![AppMemoryItem {
                    id: "sync-d1".into(),
                    kind: AppMemoryKind::Term,
                    text: "远端同步术语".into(),
                    confidence: Confidence::High,
                    updated_at: 2_000,
                    mentions: 4,
                    scope_hint: None,
                }],
            },
        );
        projected_apps.insert(
            new_remote_bundle.to_string(),
            crate::sync::crdt::ProjectedAppMemory {
                app_bundle_id: new_remote_bundle.into(),
                app_name: "RemoteApp".into(),
                focus: vec![],
                durable: vec![AppMemoryItem {
                    id: "remote-d1".into(),
                    kind: AppMemoryKind::Entity,
                    text: "新设备实体".into(),
                    confidence: Confidence::High,
                    updated_at: 2_000,
                    mentions: 2,
                    scope_hint: None,
                }],
            },
        );
        projected_apps.insert(
            excluded_bundle.to_string(),
            crate::sync::crdt::ProjectedAppMemory {
                app_bundle_id: excluded_bundle.into(),
                app_name: "ExcludedApp".into(),
                focus: vec![],
                durable: vec![AppMemoryItem {
                    id: "ex-d1".into(),
                    kind: AppMemoryKind::Term,
                    text: "不应落盘".into(),
                    confidence: Confidence::High,
                    updated_at: 2_000,
                    mentions: 2,
                    scope_hint: None,
                }],
            },
        );
        let projected = ProjectedSemanticMemory {
            long_term: vec![LongTermItem {
                id: "sync-lt-1".into(),
                kind: LongTermKind::UserNote,
                text: "远端手工备注".into(),
                updated_at: 2_000,
                manual: true,
                source_apps: vec![],
            }],
            apps: projected_apps,
        };
        let excluded_lower: HashSet<String> = [excluded_bundle.to_string()].into_iter().collect();

        let sync_rev_before = state.sync_revision();
        let profile_rev_before = state.profile_revision;
        assert!(state.apply_synced_projection(&projected, &excluded_lower, 2_500));
        assert_eq!(state.sync_revision(), sync_rev_before + 1);
        assert_eq!(state.profile_revision, profile_rev_before + 1);
        // Applying a remote projection must NOT echo sync ops back into pending_sync_ops.
        assert!(state.drain_sync_ops().is_empty());

        // Verify durable state updated + excluded defensively filtered.
        assert_eq!(state.long_term, projected.long_term);
        assert!(state.apps.contains_key(new_remote_bundle));
        assert_eq!(state.apps[new_remote_bundle].last_used_at, 2_500);
        assert!(!state.apps.contains_key(excluded_bundle));
        assert!(!state.apps.contains_key(obsolete_empty_bundle));

        // Existing busy obsolete app cleared focus/durable but preserved its ledger + local queues!
        let busy = state.apps.get(obsolete_busy_bundle).unwrap();
        assert!(busy.focus.is_empty());
        assert!(busy.durable.is_empty());
        assert!(!busy.recent_turns.is_empty());
        assert!(!busy.in_flight_signals.is_empty() || !busy.pending_signals.is_empty());

        // Existing shared app preserved incarnation, local queues, last_used_at, last_compacted_at.
        let shared = state.apps.get(shared_bundle).unwrap();
        assert_eq!(shared.incarnation, saved_incarnation);
        assert_eq!(shared.app_name, "Notes Synced");
        assert_eq!(shared.last_used_at, saved_last_used_at);
        assert_eq!(shared.last_compacted_at, Some(999));
        assert_eq!(shared.recent_turns.len(), 2);
        assert!(!shared.in_flight_signals.is_empty());
        assert_eq!(shared.focus[0].id, "sync-f1");
        assert_eq!(shared.durable[0].id, "sync-d1");

        // Device-local runtime fields are strictly untouched.
        assert_eq!(state.working_thread, saved_working_thread);
        assert_eq!(state.daily_budget, saved_daily_budget);
        assert_eq!(state.compacted_since_dream, 7);
        assert!((state.total_digest_cost_cny - 1.25).abs() < 1e-9);
        assert_eq!(state.total_digest_runs, 9);
        assert_eq!(state.last_error.as_deref(), Some("transient network error"));

        // Re-applying identical projection is idempotent (no-op).
        assert!(!state.apply_synced_projection(&projected, &excluded_lower, 2_600));
        assert_eq!(state.sync_revision(), sync_rev_before + 1);

        // Stale in-flight compaction & deep dream snapshots MUST fail CAS cleanly!
        assert!(!state.apply_app_compaction(
            &shared_comp_snap.meta,
            AppCompactionOutput {
                focus: vec![],
                durable: vec![],
            },
            0.01,
            2_700,
        ));
        assert_eq!(state.apps[shared_bundle].durable[0].id, "sync-d1");

        assert!(!state.apply_deep_dream(
            &dream_snap.meta,
            DeepDreamOutput {
                global_profile: vec![],
                retire_focus: vec![],
            },
            &[],
            0.02,
            2_701,
        ));
        assert_eq!(state.long_term[0].id, "sync-lt-1");
    }

    #[test]
    fn future_schema_and_corrupt_load_never_emit_deletions_and_skip_bootstrap() {
        let dir = TempDir::new().unwrap();
        let mut crdt = SemanticMemoryCrdt::default();
        let mut clock = HlcClock::new("dev-a");

        // 1. Future schema file: read-only, skips bootstrap, apply_synced_projection is no-op, never emits deletions.
        let future_path = dir.path().join("future.json");
        fs::write(&future_path, r#"{"schema_version":99,"future":true}"#).unwrap();
        let mut future_state = SemanticMemoryState::load(&future_path, 10_000);
        assert!(future_state.is_read_only_future_schema());
        assert!(!future_state.was_recovered_from_corrupt());
        assert!(!future_state.seed_crdt_bootstrap(&mut crdt, &mut clock, 10_000_000));

        let projected = ProjectedSemanticMemory {
            long_term: vec![LongTermItem {
                id: "remote-lt-1".into(),
                kind: LongTermKind::UserNote,
                text: "远端条目".into(),
                updated_at: 9_000,
                manual: true,
                source_apps: vec![],
            }],
            apps: BTreeMap::new(),
        };
        assert!(!future_state.apply_synced_projection(&projected, &HashSet::new(), 10_001));
        assert!(future_state.long_term.is_empty());
        assert_eq!(future_state.sync_revision(), 0);

        future_state.clear("long_term", None).unwrap();
        future_state.clear("app", Some("com.apple.notes")).unwrap();
        future_state.clear("all", None).unwrap();
        assert!(future_state.drain_sync_ops().is_empty());
        assert_eq!(future_state.sync_revision(), 0);

        // 2. Corrupt JSON file: flagged as corrupt recovery, skips bootstrap, never emits deletions,
        //    while still allowing remote projection recovery.
        let corrupt_path = dir.path().join("corrupt.json");
        fs::write(&corrupt_path, "{corrupt json").unwrap();
        let mut corrupt_state = SemanticMemoryState::load(&corrupt_path, 10_000);
        assert!(!corrupt_state.is_read_only_future_schema());
        assert!(corrupt_state.was_recovered_from_corrupt());
        assert!(!corrupt_state.seed_crdt_bootstrap(&mut crdt, &mut clock, 10_000_000));

        corrupt_state.clear("all", None).unwrap();
        corrupt_state.clear("long_term", None).unwrap();
        corrupt_state.clear("apps", None).unwrap();
        corrupt_state.clear("app", Some("com.apple.notes")).unwrap();
        assert!(corrupt_state.drain_sync_ops().is_empty());
        assert_eq!(corrupt_state.sync_revision(), 0);

        assert!(corrupt_state.apply_synced_projection(&projected, &HashSet::new(), 10_002));
        assert_eq!(corrupt_state.long_term, projected.long_term);
        assert!(corrupt_state.drain_sync_ops().is_empty());
    }

    #[test]
    fn merged_manual_notes_exceeding_20_are_all_preserved_visible_and_deletable() {
        use crate::sync::crdt::SyncState;

        let mut mac_a = SyncState::new("mac-a");
        let mut mac_b = SyncState::new("mac-b");

        for i in 0..15u64 {
            let st = mac_a.clock.tick(10_000 + i);
            mac_a.document.semantic_memory.record_upsert_long_term(
                &LongTermItem {
                    id: format!("man-a-{i:02}"),
                    kind: LongTermKind::UserNote,
                    text: format!("Mac A manual note {i:02}"),
                    updated_at: 100 + i,
                    manual: true,
                    source_apps: Vec::new(),
                },
                st,
            );
        }
        for i in 0..15u64 {
            let st = mac_b.clock.tick(20_000 + i);
            mac_b.document.semantic_memory.record_upsert_long_term(
                &LongTermItem {
                    id: format!("man-b-{i:02}"),
                    kind: LongTermKind::UserNote,
                    text: format!("Mac B manual note {i:02}"),
                    updated_at: 200 + i,
                    manual: true,
                    source_apps: Vec::new(),
                },
                st,
            );
        }
        // Also add auto notes that should yield to manual overflow (0 auto slots left).
        for i in 0..5u64 {
            let st = mac_b.clock.tick(30_000 + i);
            mac_b.document.semantic_memory.record_upsert_long_term(
                &LongTermItem {
                    id: format!("auto-{i:02}"),
                    kind: LongTermKind::Term,
                    text: format!("Auto term {i:02}"),
                    updated_at: 500 + i,
                    manual: false,
                    source_apps: vec!["com.zed.dev".into()],
                },
                st,
            );
        }

        mac_a.merge_remote(&mac_b.document, 40_000);
        let projected = mac_a
            .document
            .semantic_memory
            .project_semantic_memory(&mac_a.document.excluded);
        assert_eq!(projected.long_term.len(), 30);
        assert!(projected.long_term.iter().all(|item| item.manual));

        let dir = TempDir::new().unwrap();
        let path = dir.path().join("semantic_memory.json");
        let mut state = SemanticMemoryState::default();
        assert!(state.apply_synced_projection(&projected, &HashSet::new(), 50_000));
        assert_eq!(state.long_term.len(), 30);

        // Persisting and reloading MUST NOT truncate any manual notes.
        state.save(&path).unwrap();
        let mut reloaded = SemanticMemoryState::load(&path, 50_010);
        assert_eq!(reloaded.long_term.len(), 30);

        // Public UI view exposes ALL 30 manual notes.
        let view = reloaded.public_view(true, DEFAULT_SEMANTIC_MEMORY_MODEL, false, 1, 50_010);
        assert_eq!(view["long_term"].as_array().unwrap().len(), 30);

        // Local guard still prevents adding a 31st manual note when over limit,
        // while existing synced manual notes remain deletable.
        assert!(reloaded.add_manual_note("Extra note 31", 50_020).is_err());
        assert!(reloaded.delete_item("long_term", "man-a-00", None));
        assert_eq!(reloaded.long_term.len(), 29);
    }
}
