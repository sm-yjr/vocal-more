// SPDX-License-Identifier: GPL-3.0-only
//! Dual-layer semantic memory: ephemeral working memory + durable user profile.
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    fs,
    path::Path,
};
use unicode_casefold::UnicodeCaseFold;
use unicode_normalization::UnicodeNormalization;
use uuid::Uuid;

pub const DEFAULT_SEMANTIC_MEMORY_MODEL: &str = "qwen4-max";
pub const SEMANTIC_MEMORY_SCHEMA_VERSION: u32 = 1;
pub const SHORT_TERM_TTL_SECS: u64 = 12 * 3600;
pub const SHORT_TERM_BATCH_THRESHOLD: usize = 4;
pub const LONG_TERM_CONSOLIDATION_THRESHOLD: u32 = 15;
pub const LONG_TERM_MIN_INTERVAL_SECS: u64 = 12 * 3600;
pub const DEBOUNCE_SECS: u64 = 45;
pub const MAX_SHORT_TERM_ITEMS: usize = 12;
pub const MAX_LONG_TERM_ITEMS: usize = 16;
pub const MAX_PENDING_SIGNALS: usize = 30;
pub const MAX_SHORT_TERM_PROMPT_CHARS: usize = 260;
pub const MAX_LONG_TERM_PROMPT_CHARS: usize = 220;

const MIN_DICTATION_CHARS: usize = 3;
const MAX_SIGNAL_TEXT_CHARS: usize = 400;
const MAX_WINDOW_TITLE_CHARS: usize = 120;
const MAX_CURSOR_SNIPPET_CHARS: usize = 200;
const MAX_APP_NAME_CHARS: usize = 80;
const MAX_BUNDLE_ID_CHARS: usize = 160;
const MAX_MANUAL_NOTE_CHARS: usize = 120;
const MAX_DIGEST_ITEM_CHARS: usize = 80;
const MAX_SNAPSHOT_DICTIONARY_TERMS: usize = 120;

const PROMPT_HEADER: &str = "个人语义记忆（仅用于消歧同音词、人名、专有名词和贴合表达习惯；严禁复述或把记忆中未说出的内容脑补进本次输出）：";

const SHORT_TERM_SYSTEM_PROMPT: &str = r#"你是语音输入法 Vocal More 的语义记忆提炼器。你的职责是从用户近期语音转写、人工纠错以及高可信上下文锚点中，提炼当前正在进行的工作上下文与专有名词消歧线索，供后续语音润色消歧使用。

核心判断原则：
1. 严格区分信号可信度：
   - 高可信锚点：用户人工纠错（kind="correction" 的 final_text 相对 raw_text 的改动）、当前窗口标题（window_title）、光标附近原文片段（cursor_snippet）、用户词典（dictionary_terms）。
   - 低可信噪声源：普通语音转写文本（kind="dictation" 的 raw_text/final_text），其中可能包含同音词误听、中英混说误识别或口语断句噪声。
2. 推断真实主题与还原误听专有名词：
   - 结合窗口标题、光标片段、词典和连续多轮对话，判断用户当前正在处理的真实主题（kind="topic"）、确认的专有名词/项目名/人名（kind="term"），以及易误听消歧提示（kind="correction_hint"，格式如 "Omni（易误听为欧米）"）。
3. 严控置信度，防止脏记忆污染后续听写：
   - 只有被高可信锚点（纠错、窗口标题、光标原文、词典）印证，或在多轮上下文中反复一致出现的条目，才允许标记 confidence="high"。
   - 仅单次出现、缺乏锚点印证的猜测性推断，一律标记 confidence="medium"（系统不会把 medium 条目直接注入听写提示词）。
4. 保持增量维护与简洁克制：
   - 输出完整的当前有效短期记忆列表：保留现有短期记忆中仍然相关的条目，更新或合并重复项，淘汰已经结束或无关的旧话题。
   - 忽略寒暄、无信息量口语以及密码/密钥/验证码/Token 等敏感信息。
   - 不要照搬长期画像中已经稳定的条目，除非本次有新的误听消歧线索。

输出格式要求（严格遵守）：
- 只输出合法 JSON 对象，不要包含任何解释文字。
- 结构：{"items":[{"kind":"topic"|"term"|"correction_hint","text":"简短中文或中英双语表述","confidence":"high"|"medium"}]}
- 最多 10 条，每条 text 精炼准确（建议不超过 40 字）。如果没有值得记录的内容，输出 {"items":[]}。"#;

const LONG_TERM_SYSTEM_PROMPT: &str = r#"你是语音输入法 Vocal More 的长期语义画像整理器。你的职责是将已有的自动长期画像、当前高置信度短期记忆以及近期信号（尤其是用户纠错）沉淀为跨天有效的个人长期画像。

提炼原则：
1. 只保留长期稳定、跨天可复用的信息：
   - kind="domain"：用户长期从事的技术栈、行业领域或工作方向。
   - kind="term"：高频复现的专有名词、产品名、项目名、团队术语或中英混用词汇。
   - kind="style_preference"：稳定的表达偏好（如术语保留英文、偏好简洁书面语或结构化要点）。
2. 严禁把一次性临时任务、当天偶发细节、情绪话或敏感凭证写入长期画像。
3. 输入中的 manual_notes 为用户手工编写的备注，仅作去重与背景参考；不要在输出中重复已有 manual_notes 的内容。
4. 合并语义重复的旧条目，保持条目精炼、无矛盾。

输出格式要求（严格遵守）：
- 只输出合法 JSON 对象，不要包含任何解释文字。
- 结构：{"items":[{"kind":"domain"|"term"|"style_preference","text":"简短中文或中英双语表述"}]}
- 最多 12 条，每条 text 精炼准确（建议不超过 40 字）。如果没有可沉淀的内容，输出 {"items":[]}。"#;

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ShortTermKind {
    Topic,
    Term,
    CorrectionHint,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Confidence {
    High,
    Medium,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct ShortTermItem {
    pub id: String,
    pub kind: ShortTermKind,
    pub text: String,
    pub confidence: Confidence,
    pub updated_at: u64,
    pub mentions: u32,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum LongTermKind {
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
    pub timestamp: u64,
    pub kind: SignalKind,
    pub app_bundle_id: String,
    pub app_name: String,
    pub window_title: String,
    pub raw_text: String,
    pub final_text: String,
    pub cursor_snippet: String,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(default)]
pub struct SemanticMemoryState {
    pub schema_version: u32,
    pub short_term: Vec<ShortTermItem>,
    pub long_term: Vec<LongTermItem>,
    pub pending_signals: Vec<PendingSignal>,
    #[serde(skip)]
    pub in_flight_signals: Vec<PendingSignal>,
    pub turns_since_long_term: u32,
    pub last_short_term_at: Option<u64>,
    pub last_long_term_at: Option<u64>,
    pub last_error: Option<String>,
    pub total_digest_cost_cny: f64,
    pub total_digest_runs: u32,
}

impl Default for SemanticMemoryState {
    fn default() -> Self {
        Self {
            schema_version: SEMANTIC_MEMORY_SCHEMA_VERSION,
            short_term: Vec::new(),
            long_term: Vec::new(),
            pending_signals: Vec::new(),
            in_flight_signals: Vec::new(),
            turns_since_long_term: 0,
            last_short_term_at: None,
            last_long_term_at: None,
            last_error: None,
            total_digest_cost_cny: 0.0,
            total_digest_runs: 0,
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct DigestSnapshot {
    pub signal_ids: Vec<String>,
    pub signals: Vec<PendingSignal>,
    pub short_term: Vec<ShortTermItem>,
    pub long_term: Vec<LongTermItem>,
    pub dictionary_terms: Vec<String>,
    pub run_long_term: bool,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct ShortTermDigestItem {
    pub kind: ShortTermKind,
    pub text: String,
    pub confidence: Confidence,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
pub struct ShortTermDigestOutput {
    pub items: Vec<ShortTermDigestItem>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct LongTermDigestItem {
    pub kind: LongTermKind,
    pub text: String,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
pub struct LongTermDigestOutput {
    pub items: Vec<LongTermDigestItem>,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct PublicSemanticMemory {
    pub enabled: bool,
    pub model: String,
    pub digesting: bool,
    pub short_term: Vec<ShortTermItem>,
    pub long_term: Vec<LongTermItem>,
    pub pending_count: usize,
    pub last_short_term_at: Option<u64>,
    pub last_long_term_at: Option<u64>,
    pub last_error: Option<String>,
    pub total_digest_cost_cny: f64,
    pub total_digest_runs: u32,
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

fn normalize_key(text: &str) -> String {
    let collapsed = clean_inline(text, usize::MAX);
    collapsed.nfc().case_fold().collect()
}

fn is_short_term_fresh(item: &ShortTermItem, now: u64) -> bool {
    now.saturating_sub(item.updated_at) <= SHORT_TERM_TTL_SECS
}

fn sanitize_cost(cost: f64) -> f64 {
    if cost.is_finite() && cost > 0.0 {
        cost
    } else {
        0.0
    }
}

fn sanitize_signal(mut signal: PendingSignal, now: u64) -> PendingSignal {
    if signal.id.trim().is_empty() {
        signal.id = Uuid::new_v4().to_string();
    } else {
        signal.id = signal.id.trim().to_string();
    }
    if signal.timestamp == 0 {
        signal.timestamp = now;
    }
    signal.app_bundle_id = clean_inline(&signal.app_bundle_id, MAX_BUNDLE_ID_CHARS);
    signal.app_name = clean_inline(&signal.app_name, MAX_APP_NAME_CHARS);
    signal.window_title = clean_inline(&signal.window_title, MAX_WINDOW_TITLE_CHARS);
    signal.raw_text = clean_inline(&signal.raw_text, MAX_SIGNAL_TEXT_CHARS);
    signal.final_text = clean_inline(&signal.final_text, MAX_SIGNAL_TEXT_CHARS);
    signal.cursor_snippet = clean_inline(&signal.cursor_snippet, MAX_CURSOR_SNIPPET_CHARS);
    signal
}

impl SemanticMemoryState {
    pub fn load(path: &Path, now: u64) -> Self {
        let Ok(meta) = fs::metadata(path) else {
            return Self::default();
        };
        if meta.len() > crate::persistence::MAX_DOCUMENT_BYTES {
            return Self::default();
        }
        let Ok(text) = fs::read_to_string(path) else {
            return Self::default();
        };
        let Ok(mut state) = serde_json::from_str::<Self>(&text) else {
            return Self::default();
        };
        if state.schema_version == 0 {
            state.schema_version = SEMANTIC_MEMORY_SCHEMA_VERSION;
        } else if state.schema_version > SEMANTIC_MEMORY_SCHEMA_VERSION {
            return Self::default();
        }
        state.total_digest_cost_cny = sanitize_cost(state.total_digest_cost_cny);
        state.prune_expired(now);
        state
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        let bytes = if self.in_flight_signals.is_empty() {
            serde_json::to_vec_pretty(self).context("cannot serialize semantic memory state")?
        } else {
            let mut merged = self.clone();
            merged.restore_in_flight_signals(&[]);
            serde_json::to_vec_pretty(&merged).context("cannot serialize semantic memory state")?
        };
        crate::persistence::atomic_write(path, &bytes)
    }

    pub fn record_digest_cost(&mut self, cost_cny: f64) {
        self.total_digest_cost_cny += sanitize_cost(cost_cny);
    }

    pub fn record_dictation(&mut self, signal: PendingSignal, now: u64) -> bool {
        if signal.kind == SignalKind::Correction {
            return self.record_correction(signal, now);
        }
        let mut signal = sanitize_signal(signal, now);
        signal.kind = SignalKind::Dictation;
        let primary = if !signal.final_text.is_empty() {
            &signal.final_text
        } else {
            &signal.raw_text
        };
        if primary.chars().count() < MIN_DICTATION_CHARS {
            return false;
        }
        self.push_pending_signal(signal);
        true
    }

    pub fn record_correction(&mut self, signal: PendingSignal, now: u64) -> bool {
        let mut signal = sanitize_signal(signal, now);
        signal.kind = SignalKind::Correction;
        if signal.raw_text.is_empty()
            || signal.final_text.is_empty()
            || signal.raw_text == signal.final_text
        {
            return false;
        }
        self.push_pending_signal(signal);
        true
    }

    fn push_pending_signal(&mut self, signal: PendingSignal) {
        self.pending_signals.push(signal);
        while self.pending_signals.len() > MAX_PENDING_SIGNALS {
            if let Some(pos) = self
                .pending_signals
                .iter()
                .position(|s| s.kind == SignalKind::Dictation)
            {
                self.pending_signals.remove(pos);
            } else {
                self.pending_signals.remove(0);
            }
        }
    }

    pub fn purge_excluded(&mut self, excluded_bundle_ids: &[String]) -> bool {
        if excluded_bundle_ids.is_empty() {
            return false;
        }
        let before_pending = self.pending_signals.len();
        self.pending_signals.retain(|s| {
            !crate::context::bundle_id_is_excluded(&s.app_bundle_id, excluded_bundle_ids)
        });
        let before_in_flight = self.in_flight_signals.len();
        self.in_flight_signals.retain(|s| {
            !crate::context::bundle_id_is_excluded(&s.app_bundle_id, excluded_bundle_ids)
        });
        self.pending_signals.len() != before_pending
            || self.in_flight_signals.len() != before_in_flight
    }

    pub fn restore_in_flight_signals(&mut self, excluded_bundle_ids: &[String]) {
        if self.in_flight_signals.is_empty() {
            return;
        }
        let mut restored: Vec<PendingSignal> = std::mem::take(&mut self.in_flight_signals)
            .into_iter()
            .filter(|s| {
                !crate::context::bundle_id_is_excluded(&s.app_bundle_id, excluded_bundle_ids)
            })
            .collect();
        if restored.is_empty() {
            return;
        }
        let newer = std::mem::take(&mut self.pending_signals);
        let capacity_for_restored = MAX_PENDING_SIGNALS.saturating_sub(newer.len());
        while restored.len() > capacity_for_restored {
            if let Some(pos) = restored
                .iter()
                .position(|s| s.kind == SignalKind::Dictation)
            {
                restored.remove(pos);
            } else {
                restored.remove(0);
            }
        }
        restored.extend(newer);
        self.pending_signals = restored;
    }

    pub fn should_schedule_digest(&self) -> bool {
        self.pending_signals.len() >= SHORT_TERM_BATCH_THRESHOLD
            || self
                .pending_signals
                .iter()
                .any(|s| s.kind == SignalKind::Correction)
    }

    pub fn needs_long_term_consolidation(&self, now: u64) -> bool {
        self.turns_since_long_term
            .saturating_add(self.pending_signals.len() as u32)
            >= LONG_TERM_CONSOLIDATION_THRESHOLD
            && self
                .last_long_term_at
                .is_none_or(|t| now.saturating_sub(t) >= LONG_TERM_MIN_INTERVAL_SECS)
    }

    pub fn prepare_digest(
        &mut self,
        dictionary_terms: Vec<String>,
        now: u64,
        force_long_term: bool,
    ) -> Option<DigestSnapshot> {
        let fresh_short_term: Vec<ShortTermItem> = self
            .short_term
            .iter()
            .filter(|item| is_short_term_fresh(item, now))
            .cloned()
            .collect();
        if self.pending_signals.is_empty() && (!force_long_term || fresh_short_term.is_empty()) {
            return None;
        }
        let mut seen_terms = HashSet::new();
        let mut cleaned_terms = Vec::new();
        for term in dictionary_terms {
            let cleaned = clean_inline(&term, MAX_DIGEST_ITEM_CHARS);
            if cleaned.is_empty() {
                continue;
            }
            if seen_terms.insert(normalize_key(&cleaned)) {
                cleaned_terms.push(cleaned);
                if cleaned_terms.len() >= MAX_SNAPSHOT_DICTIONARY_TERMS {
                    break;
                }
            }
        }
        let run_long_term = force_long_term || self.needs_long_term_consolidation(now);
        let claimed = std::mem::take(&mut self.pending_signals);
        let signal_ids = claimed.iter().map(|s| s.id.clone()).collect();
        self.in_flight_signals = claimed.clone();
        Some(DigestSnapshot {
            signal_ids,
            signals: claimed,
            short_term: fresh_short_term,
            long_term: self.long_term.clone(),
            dictionary_terms: cleaned_terms,
            run_long_term,
        })
    }

    pub fn prune_expired(&mut self, now: u64) -> bool {
        let before = self.short_term.len();
        self.short_term
            .retain(|item| is_short_term_fresh(item, now));
        self.short_term.len() != before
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
            return Ok(existing.clone());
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
        };
        self.long_term.push(item.clone());
        Ok(item)
    }

    pub fn delete_item(&mut self, layer: &str, id: &str) -> bool {
        match layer {
            "short_term" => {
                let before = self.short_term.len();
                self.short_term.retain(|item| item.id != id);
                self.short_term.len() != before
            }
            "long_term" => {
                let before = self.long_term.len();
                self.long_term.retain(|item| item.id != id);
                self.long_term.len() != before
            }
            _ => false,
        }
    }

    pub fn clear(&mut self, scope: &str) {
        match scope {
            "short_term" => {
                self.short_term.clear();
                self.pending_signals.clear();
                self.in_flight_signals.clear();
            }
            "long_term" => {
                self.long_term.clear();
                self.turns_since_long_term = 0;
            }
            "all" => {
                self.short_term.clear();
                self.long_term.clear();
                self.pending_signals.clear();
                self.in_flight_signals.clear();
                self.turns_since_long_term = 0;
                self.last_error = None;
            }
            _ => {}
        }
    }

    pub fn apply_short_term_digest(
        &mut self,
        signal_ids: &[String],
        output: ShortTermDigestOutput,
        cost_cny: f64,
        now: u64,
    ) {
        let digested_ids: HashSet<&str> = signal_ids.iter().map(String::as_str).collect();
        self.in_flight_signals
            .retain(|s| !digested_ids.contains(s.id.as_str()));
        self.pending_signals
            .retain(|s| !digested_ids.contains(s.id.as_str()));
        self.turns_since_long_term = self
            .turns_since_long_term
            .saturating_add(digested_ids.len() as u32);
        self.last_short_term_at = Some(now);
        self.total_digest_cost_cny += sanitize_cost(cost_cny);
        self.total_digest_runs = self.total_digest_runs.saturating_add(1);
        self.last_error = None;

        self.prune_expired(now);
        if output.items.is_empty() {
            return;
        }

        let existing_by_key: HashMap<String, ShortTermItem> = self
            .short_term
            .drain(..)
            .map(|item| (normalize_key(&item.text), item))
            .collect();

        let mut deduped: Vec<ShortTermItem> = Vec::new();
        let mut index_by_key: HashMap<String, usize> = HashMap::new();
        for candidate in output.items {
            let text = clean_inline(&candidate.text, MAX_DIGEST_ITEM_CHARS);
            if text.is_empty() {
                continue;
            }
            let key = normalize_key(&text);
            if let Some(&idx) = index_by_key.get(&key) {
                if candidate.confidence == Confidence::High {
                    deduped[idx].confidence = Confidence::High;
                    deduped[idx].kind = candidate.kind;
                    deduped[idx].text = text;
                }
                continue;
            }
            let item = if let Some(prev) = existing_by_key.get(&key) {
                ShortTermItem {
                    id: prev.id.clone(),
                    kind: candidate.kind,
                    text,
                    confidence: candidate.confidence,
                    updated_at: now,
                    mentions: prev.mentions.saturating_add(1),
                }
            } else {
                ShortTermItem {
                    id: Uuid::new_v4().to_string(),
                    kind: candidate.kind,
                    text,
                    confidence: candidate.confidence,
                    updated_at: now,
                    mentions: 1,
                }
            };
            index_by_key.insert(key, deduped.len());
            deduped.push(item);
        }

        if deduped.len() > MAX_SHORT_TERM_ITEMS {
            let mut high = Vec::new();
            let mut medium = Vec::new();
            for item in deduped {
                match item.confidence {
                    Confidence::High => high.push(item),
                    Confidence::Medium => medium.push(item),
                }
            }
            high.extend(medium);
            high.truncate(MAX_SHORT_TERM_ITEMS);
            deduped = high;
        }

        self.short_term = deduped;
    }

    pub fn apply_long_term_digest(
        &mut self,
        output: LongTermDigestOutput,
        cost_cny: f64,
        now: u64,
    ) {
        let mut manual_items = Vec::new();
        let mut existing_auto: HashMap<String, LongTermItem> = HashMap::new();
        for item in self.long_term.drain(..) {
            if item.manual {
                manual_items.push(item);
            } else {
                existing_auto.insert(normalize_key(&item.text), item);
            }
        }

        let mut seen: HashSet<String> = manual_items
            .iter()
            .map(|item| normalize_key(&item.text))
            .collect();

        let auto_cap = MAX_LONG_TERM_ITEMS.saturating_sub(manual_items.len());
        let mut auto_items = Vec::new();
        for candidate in output.items {
            if auto_items.len() >= auto_cap {
                break;
            }
            let text = clean_inline(&candidate.text, MAX_DIGEST_ITEM_CHARS);
            if text.is_empty() {
                continue;
            }
            let key = normalize_key(&text);
            if !seen.insert(key.clone()) {
                continue;
            }
            let kind = match candidate.kind {
                LongTermKind::UserNote => LongTermKind::Domain,
                other => other,
            };
            let id = existing_auto
                .get(&key)
                .map(|prev| prev.id.clone())
                .unwrap_or_else(|| Uuid::new_v4().to_string());
            auto_items.push(LongTermItem {
                id,
                kind,
                text,
                updated_at: now,
                manual: false,
            });
        }

        manual_items.extend(auto_items);
        self.long_term = manual_items;
        self.turns_since_long_term = 0;
        self.last_long_term_at = Some(now);
        self.total_digest_cost_cny += sanitize_cost(cost_cny);
        self.total_digest_runs = self.total_digest_runs.saturating_add(1);
        self.last_error = None;
    }

    pub fn render_prompt_block(&self, now: u64) -> String {
        let mut long_refs: Vec<&LongTermItem> = self.long_term.iter().collect();
        long_refs.sort_by_key(|item| {
            let priority = if item.manual {
                0
            } else {
                match item.kind {
                    LongTermKind::UserNote => 0,
                    LongTermKind::Term => 1,
                    LongTermKind::Domain => 2,
                    LongTermKind::StylePreference => 3,
                }
            };
            (priority, std::cmp::Reverse(item.updated_at))
        });

        let mut short_refs: Vec<&ShortTermItem> = self
            .short_term
            .iter()
            .filter(|item| item.confidence == Confidence::High && is_short_term_fresh(item, now))
            .collect();
        short_refs.sort_by_key(|item| {
            let priority = match item.kind {
                ShortTermKind::CorrectionHint => 0,
                ShortTermKind::Term => 1,
                ShortTermKind::Topic => 2,
            };
            (
                priority,
                std::cmp::Reverse(item.updated_at),
                std::cmp::Reverse(item.mentions),
            )
        });

        let long_line = format_budgeted_line(
            "- 长期画像：",
            long_refs.into_iter().map(|i| i.text.as_str()),
            MAX_LONG_TERM_PROMPT_CHARS,
        );
        let short_line = format_budgeted_line(
            "- 近期上下文：",
            short_refs.into_iter().map(|i| i.text.as_str()),
            MAX_SHORT_TERM_PROMPT_CHARS,
        );

        if long_line.is_empty() && short_line.is_empty() {
            return String::new();
        }

        let mut block = String::from(PROMPT_HEADER);
        if !long_line.is_empty() {
            block.push('\n');
            block.push_str(&long_line);
        }
        if !short_line.is_empty() {
            block.push('\n');
            block.push_str(&short_line);
        }
        block
    }

    pub fn public_view(&self, enabled: bool, model: &str, digesting: bool, now: u64) -> Value {
        let model = model.trim();
        let resolved_model = if model.is_empty() {
            DEFAULT_SEMANTIC_MEMORY_MODEL.to_string()
        } else {
            model.to_string()
        };
        let fresh_short_term: Vec<ShortTermItem> = self
            .short_term
            .iter()
            .filter(|item| is_short_term_fresh(item, now))
            .cloned()
            .collect();
        let view = PublicSemanticMemory {
            enabled,
            model: resolved_model,
            digesting,
            short_term: fresh_short_term,
            long_term: self.long_term.clone(),
            pending_count: self.pending_signals.len() + self.in_flight_signals.len(),
            last_short_term_at: self.last_short_term_at,
            last_long_term_at: self.last_long_term_at,
            last_error: self.last_error.clone(),
            total_digest_cost_cny: sanitize_cost(self.total_digest_cost_cny),
            total_digest_runs: self.total_digest_runs,
        };
        serde_json::to_value(view).unwrap_or_else(|_| json!({}))
    }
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

pub fn build_short_term_messages(snapshot: &DigestSnapshot) -> Vec<Value> {
    let payload = json!({
        "dictionary_terms": snapshot.dictionary_terms,
        "existing_short_term": snapshot.short_term.iter().map(|i| json!({
            "kind": i.kind,
            "text": i.text,
            "confidence": i.confidence,
            "mentions": i.mentions,
        })).collect::<Vec<_>>(),
        "existing_long_term": snapshot.long_term.iter().map(|i| json!({
            "kind": i.kind,
            "text": i.text,
            "manual": i.manual,
        })).collect::<Vec<_>>(),
        "signals": snapshot.signals.iter().map(|s| json!({
            "kind": s.kind,
            "app_name": s.app_name,
            "window_title": s.window_title,
            "cursor_snippet": s.cursor_snippet,
            "raw_text": s.raw_text,
            "final_text": s.final_text,
        })).collect::<Vec<_>>(),
    });
    let user_text = format!(
        "请基于以下高可信锚点与近期信号，提炼或更新当前短期语义记忆，仅输出严格 JSON：\n{}",
        serde_json::to_string_pretty(&payload).unwrap_or_else(|_| "{}".to_string())
    );
    vec![
        json!({
            "role": "system",
            "content": [{"text": SHORT_TERM_SYSTEM_PROMPT}],
        }),
        json!({
            "role": "user",
            "content": [{"text": user_text}],
        }),
    ]
}

pub fn build_long_term_messages(snapshot: &DigestSnapshot) -> Vec<Value> {
    let manual_notes: Vec<&str> = snapshot
        .long_term
        .iter()
        .filter(|i| i.manual)
        .map(|i| i.text.as_str())
        .collect();
    let existing_auto: Vec<Value> = snapshot
        .long_term
        .iter()
        .filter(|i| !i.manual)
        .map(|i| {
            json!({
                "kind": i.kind,
                "text": i.text,
            })
        })
        .collect();
    let high_short_term: Vec<Value> = snapshot
        .short_term
        .iter()
        .filter(|i| i.confidence == Confidence::High)
        .map(|i| {
            json!({
                "kind": i.kind,
                "text": i.text,
                "mentions": i.mentions,
            })
        })
        .collect();
    let recent_signals: Vec<Value> = snapshot
        .signals
        .iter()
        .map(|s| {
            json!({
                "kind": s.kind,
                "app_name": s.app_name,
                "window_title": s.window_title,
                "raw_text": s.raw_text,
                "final_text": s.final_text,
            })
        })
        .collect();
    let payload = json!({
        "manual_notes": manual_notes,
        "existing_auto_long_term": existing_auto,
        "high_confidence_short_term": high_short_term,
        "recent_signals": recent_signals,
        "dictionary_terms": snapshot.dictionary_terms,
    });
    let user_text = format!(
        "请基于以下已有画像、高置信短期记忆与近期信号，整理跨天有效的长期语义画像，仅输出严格 JSON：\n{}",
        serde_json::to_string_pretty(&payload).unwrap_or_else(|_| "{}".to_string())
    );
    vec![
        json!({
            "role": "system",
            "content": [{"text": LONG_TERM_SYSTEM_PROMPT}],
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

fn parse_short_term_kind(raw: Option<&str>) -> ShortTermKind {
    match raw.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
        Some("topic") => ShortTermKind::Topic,
        Some("term") => ShortTermKind::Term,
        Some("correction_hint" | "correction" | "hint") => ShortTermKind::CorrectionHint,
        _ => ShortTermKind::Topic,
    }
}

fn parse_confidence(raw: Option<&str>) -> Confidence {
    match raw.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
        Some("high") => Confidence::High,
        _ => Confidence::Medium,
    }
}

fn parse_long_term_kind(raw: Option<&str>) -> LongTermKind {
    match raw.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
        Some("domain") => LongTermKind::Domain,
        Some("term") => LongTermKind::Term,
        Some("style_preference" | "style") => LongTermKind::StylePreference,
        _ => LongTermKind::Domain,
    }
}

pub fn parse_short_term_response(raw: &str) -> Result<ShortTermDigestOutput> {
    let root = extract_json_object(raw)?;
    let arr = root
        .get("items")
        .and_then(Value::as_array)
        .context("short-term digest response missing items array")?;

    let mut items: Vec<ShortTermDigestItem> = Vec::new();
    let mut index_by_key: HashMap<String, usize> = HashMap::new();
    for entry in arr {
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
        let kind = parse_short_term_kind(obj.get("kind").and_then(Value::as_str));
        let confidence = parse_confidence(obj.get("confidence").and_then(Value::as_str));
        let key = normalize_key(&text);
        if let Some(&idx) = index_by_key.get(&key) {
            if confidence == Confidence::High {
                items[idx].confidence = Confidence::High;
                items[idx].kind = kind;
                items[idx].text = text;
            }
            continue;
        }
        index_by_key.insert(key, items.len());
        items.push(ShortTermDigestItem {
            kind,
            text,
            confidence,
        });
        if items.len() >= MAX_SHORT_TERM_ITEMS {
            break;
        }
    }

    Ok(ShortTermDigestOutput { items })
}

pub fn parse_long_term_response(raw: &str) -> Result<LongTermDigestOutput> {
    let root = extract_json_object(raw)?;
    let arr = root
        .get("items")
        .and_then(Value::as_array)
        .context("long-term digest response missing items array")?;

    let mut items: Vec<LongTermDigestItem> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for entry in arr {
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
        items.push(LongTermDigestItem { kind, text });
        if items.len() >= MAX_LONG_TERM_ITEMS {
            break;
        }
    }

    Ok(LongTermDigestOutput { items })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn make_signal(id: &str, kind: SignalKind, raw: &str, final_text: &str) -> PendingSignal {
        PendingSignal {
            id: id.to_string(),
            timestamp: 1_000,
            kind,
            app_bundle_id: "com.apple.dt.Xcode".to_string(),
            app_name: "Xcode".to_string(),
            window_title: "vocal-more — semantic_memory.rs".to_string(),
            raw_text: raw.to_string(),
            final_text: final_text.to_string(),
            cursor_snippet: "pub struct SemanticMemoryState".to_string(),
        }
    }

    #[test]
    fn load_falls_back_on_missing_or_corrupt_and_prunes_expired() {
        let dir = TempDir::new().unwrap();
        let missing = dir.path().join("missing.json");
        let fresh = SemanticMemoryState::load(&missing, 100_000);
        assert_eq!(fresh.schema_version, SEMANTIC_MEMORY_SCHEMA_VERSION);
        assert!(fresh.short_term.is_empty());

        let corrupt = dir.path().join("corrupt.json");
        fs::write(&corrupt, "{not valid json").unwrap();
        let recovered = SemanticMemoryState::load(&corrupt, 100_000);
        assert!(recovered.short_term.is_empty());

        let path = dir.path().join("memory.json");
        let mut state = SemanticMemoryState::default();
        state.short_term.push(ShortTermItem {
            id: "old".into(),
            kind: ShortTermKind::Topic,
            text: "过期主题".into(),
            confidence: Confidence::High,
            updated_at: 1_000,
            mentions: 1,
        });
        state.short_term.push(ShortTermItem {
            id: "fresh".into(),
            kind: ShortTermKind::Term,
            text: "GPUI Kit".into(),
            confidence: Confidence::High,
            updated_at: 100_000 - 60,
            mentions: 2,
        });
        state.save(&path).unwrap();

        let loaded = SemanticMemoryState::load(&path, 100_000);
        assert_eq!(loaded.short_term.len(), 1);
        assert_eq!(loaded.short_term[0].id, "fresh");
    }

    #[test]
    fn record_dictation_filters_short_caps_fields_and_bounds_queue() {
        let mut state = SemanticMemoryState::default();

        assert!(!state.record_dictation(make_signal("s0", SignalKind::Dictation, "", ""), 1_000));
        assert!(!state.record_dictation(
            make_signal("s1", SignalKind::Dictation, "嗯。", "嗯。"),
            1_000
        ));
        assert!(state.record_dictation(
            make_signal("s2", SignalKind::Dictation, "好的呀", "好的呀"),
            1_000
        ));

        let long_raw = "测".repeat(500);
        let long_final = "试".repeat(500);
        let long_title = "标".repeat(200);
        let long_cursor = "光".repeat(300);
        let mut big = make_signal("big", SignalKind::Dictation, &long_raw, &long_final);
        big.window_title = long_title;
        big.cursor_snippet = long_cursor;
        assert!(state.record_dictation(big, 1_001));
        let last = state.pending_signals.last().unwrap();
        assert_eq!(last.raw_text.chars().count(), 400);
        assert_eq!(last.final_text.chars().count(), 400);
        assert_eq!(last.window_title.chars().count(), 120);
        assert_eq!(last.cursor_snippet.chars().count(), 200);

        // Corrections remain admitted even if text is short (< 3 chars), provided raw != final.
        assert!(state.record_correction(
            make_signal("c1", SignalKind::Correction, "欧米", "Omni"),
            1_002
        ));
        assert!(!state.record_correction(
            make_signal("c_same", SignalKind::Correction, "Omni", "Omni"),
            1_003
        ));

        // Exceed queue bound: corrections are preserved while oldest dictations evict first.
        for i in 0..40 {
            state.record_dictation(
                make_signal(
                    &format!("d{i}"),
                    SignalKind::Dictation,
                    "测试语音内容",
                    "测试语音内容",
                ),
                1_100 + i,
            );
        }
        assert_eq!(state.pending_signals.len(), MAX_PENDING_SIGNALS);
        assert!(state.pending_signals.iter().any(|s| s.id == "c1"));
    }

    #[test]
    fn purge_excluded_drops_matching_bundles_case_insensitively() {
        let mut state = SemanticMemoryState::default();
        let mut s1 = make_signal("s1", SignalKind::Dictation, "测试内容一", "测试内容一");
        s1.app_bundle_id = "com.1password.1password".into();
        let mut s2 = make_signal("s2", SignalKind::Dictation, "测试内容二", "测试内容二");
        s2.app_bundle_id = "com.apple.Notes".into();
        state.record_dictation(s1, 10);
        state.record_dictation(s2, 11);

        assert!(state.purge_excluded(&["COM.1PASSWORD.1PASSWORD".into()]));
        assert_eq!(state.pending_signals.len(), 1);
        assert_eq!(state.pending_signals[0].id, "s2");
        assert!(!state.purge_excluded(&["com.unknown.app".into()]));
    }

    #[test]
    fn scheduling_and_long_term_consolidation_thresholds() {
        let mut state = SemanticMemoryState::default();
        for i in 0..3 {
            state.record_dictation(
                make_signal(
                    &format!("d{i}"),
                    SignalKind::Dictation,
                    "这是一条语音",
                    "这是一条语音",
                ),
                100 + i,
            );
        }
        assert!(!state.should_schedule_digest());
        state.record_dictation(
            make_signal(
                "d3",
                SignalKind::Dictation,
                "第四条语音记录",
                "第四条语音记录",
            ),
            104,
        );
        assert!(state.should_schedule_digest());

        let mut corr_state = SemanticMemoryState::default();
        corr_state.record_correction(
            make_signal("c1", SignalKind::Correction, "欧米", "Omni"),
            200,
        );
        assert!(corr_state.should_schedule_digest());

        let mut lt = SemanticMemoryState {
            turns_since_long_term: LONG_TERM_CONSOLIDATION_THRESHOLD - 1,
            ..Default::default()
        };
        assert!(!lt.needs_long_term_consolidation(100_000));
        lt.turns_since_long_term = LONG_TERM_CONSOLIDATION_THRESHOLD;
        assert!(lt.needs_long_term_consolidation(100_000));
        lt.last_long_term_at = Some(100_000 - LONG_TERM_MIN_INTERVAL_SECS + 1);
        assert!(!lt.needs_long_term_consolidation(100_000));
        lt.last_long_term_at = Some(100_000 - LONG_TERM_MIN_INTERVAL_SECS);
        assert!(lt.needs_long_term_consolidation(100_000));
    }

    #[test]
    fn prepare_digest_guards_empty_and_clones_snapshot() {
        let mut state = SemanticMemoryState::default();
        assert!(state.prepare_digest(vec![], 1_000, false).is_none());
        assert!(state.prepare_digest(vec![], 1_000, true).is_none());

        state.short_term.push(ShortTermItem {
            id: "st1".into(),
            kind: ShortTermKind::Topic,
            text: "语义记忆架构".into(),
            confidence: Confidence::High,
            updated_at: 900,
            mentions: 2,
        });
        // Still none when not forcing long term and pending is empty.
        assert!(state.prepare_digest(vec![], 1_000, false).is_none());
        // Allowed when forcing long term with fresh short-term items.
        let forced = state
            .prepare_digest(vec!["GPUI".into(), "gpui".into()], 1_000, true)
            .unwrap();
        assert!(forced.run_long_term);
        assert_eq!(forced.dictionary_terms, vec!["GPUI"]);
        assert_eq!(forced.short_term.len(), 1);
    }

    #[test]
    fn apply_short_term_digest_preserves_in_flight_signals_and_updates_mentions() {
        let mut state = SemanticMemoryState::default();
        state.record_dictation(
            make_signal(
                "s1",
                SignalKind::Dictation,
                "准备发布新版本",
                "准备发布新版本",
            ),
            100,
        );
        state.record_dictation(
            make_signal("s2", SignalKind::Dictation, "检查语义记忆", "检查语义记忆"),
            101,
        );
        state.short_term.push(ShortTermItem {
            id: "keep-id".into(),
            kind: ShortTermKind::Term,
            text: "GPUI Kit".into(),
            confidence: Confidence::High,
            updated_at: 50,
            mentions: 2,
        });
        state.last_error = Some("previous network timeout".into());

        let snapshot = state.prepare_digest(vec![], 200, false).unwrap();

        // Simulate a new signal arriving while the digest LLM call is in flight.
        state.record_dictation(
            make_signal("s3", SignalKind::Dictation, "新到达的语音", "新到达的语音"),
            205,
        );

        let output = ShortTermDigestOutput {
            items: vec![
                ShortTermDigestItem {
                    kind: ShortTermKind::Term,
                    text: "gpui kit".into(),
                    confidence: Confidence::High,
                },
                ShortTermDigestItem {
                    kind: ShortTermKind::CorrectionHint,
                    text: "Omni（易误听为欧米）".into(),
                    confidence: Confidence::High,
                },
            ],
        };

        state.apply_short_term_digest(&snapshot.signal_ids, output, 0.012, 210);

        assert_eq!(state.pending_signals.len(), 1);
        assert_eq!(state.pending_signals[0].id, "s3");
        assert_eq!(state.turns_since_long_term, 2);
        assert_eq!(state.last_short_term_at, Some(210));
        assert_eq!(state.total_digest_runs, 1);
        assert!((state.total_digest_cost_cny - 0.012).abs() < 1e-9);
        assert!(state.last_error.is_none());
        assert_eq!(state.short_term.len(), 2);
        assert_eq!(state.short_term[0].id, "keep-id");
        assert_eq!(state.short_term[0].mentions, 3);
    }

    #[test]
    fn apply_long_term_digest_strictly_preserves_manual_notes() {
        let mut state = SemanticMemoryState::default();
        let note1 = state
            .add_manual_note("产品名统一写作 Vocal More", 100)
            .unwrap();
        let note2 = state
            .add_manual_note("常用技术栈为 Rust + GPUI", 101)
            .unwrap();
        // Case-insensitive dedup updates existing manual note instead of duplicating.
        let note1_dup = state
            .add_manual_note("产品名统一写作 vocal more", 105)
            .unwrap();
        assert_eq!(note1.id, note1_dup.id);
        assert_eq!(state.long_term.len(), 2);

        state.turns_since_long_term = 20;
        let output = LongTermDigestOutput {
            items: vec![
                LongTermDigestItem {
                    kind: LongTermKind::Term,
                    text: "产品名统一写作 VOCAL MORE".into(), // duplicates manual note
                },
                LongTermDigestItem {
                    kind: LongTermKind::Domain,
                    text: "macOS 桌面语音输入法开发".into(),
                },
                LongTermDigestItem {
                    kind: LongTermKind::StylePreference,
                    text: "专有名词保留英文，正文简洁书面语".into(),
                },
            ],
        };

        state.apply_long_term_digest(output, 0.025, 500);

        assert_eq!(state.turns_since_long_term, 0);
        assert_eq!(state.last_long_term_at, Some(500));
        assert_eq!(state.long_term.len(), 4);
        assert!(state.long_term.iter().any(|i| i.id == note1.id && i.manual));
        assert!(state.long_term.iter().any(|i| i.id == note2.id && i.manual));
        assert_eq!(state.long_term.iter().filter(|i| !i.manual).count(), 2);
    }

    #[test]
    fn manual_note_validation_delete_and_clear_scopes() {
        let mut state = SemanticMemoryState::default();
        assert!(state.add_manual_note("   ", 10).is_err());
        assert!(state.add_manual_note(&"长".repeat(121), 10).is_err());
        let note = state.add_manual_note("偏好简洁要点表达", 10).unwrap();

        state.short_term.push(ShortTermItem {
            id: "st1".into(),
            kind: ShortTermKind::Topic,
            text: "调试测试".into(),
            confidence: Confidence::High,
            updated_at: 10,
            mentions: 1,
        });
        assert!(state.delete_item("short_term", "st1"));
        assert!(!state.delete_item("short_term", "st1"));
        assert!(state.delete_item("long_term", &note.id));
        assert!(!state.delete_item("invalid_layer", &note.id));

        state.record_dictation(
            make_signal("s1", SignalKind::Dictation, "测试一下", "测试一下"),
            20,
        );
        state.short_term.push(ShortTermItem {
            id: "st2".into(),
            kind: ShortTermKind::Topic,
            text: "临时话题".into(),
            confidence: Confidence::High,
            updated_at: 20,
            mentions: 1,
        });
        state.add_manual_note("保留测试", 20).unwrap();
        state.turns_since_long_term = 8;
        state.last_error = Some("err".into());

        state.clear("short_term");
        assert!(state.short_term.is_empty());
        assert!(state.pending_signals.is_empty());
        assert_eq!(state.long_term.len(), 1);

        state.clear("long_term");
        assert!(state.long_term.is_empty());
        assert_eq!(state.turns_since_long_term, 0);

        state.record_dictation(
            make_signal("s2", SignalKind::Dictation, "再来一条", "再来一条"),
            30,
        );
        state.add_manual_note("再加一条", 30).unwrap();
        state.clear("all");
        assert!(state.short_term.is_empty());
        assert!(state.long_term.is_empty());
        assert!(state.pending_signals.is_empty());
        assert!(state.last_error.is_none());
    }

    #[test]
    fn parsers_handle_code_fences_defaults_caps_and_dedup() {
        let overlong = "超长条目测试".repeat(20);
        let raw_short = format!(
            r#"```json
{{
  "items": [
    {{"kind": "correction_hint", "text": "  Omni（易误听为欧米）  ", "confidence": "high"}},
    {{"kind": "topic", "text": "omni（易误听为欧米）", "confidence": "medium"}},
    {{"kind": "unknown_kind", "text": "默认降级为中置信主题", "confidence": "sure"}},
    {{"kind": "term", "text": "", "confidence": "high"}},
    {{"kind": "term", "text": "{overlong}", "confidence": "high"}}
  ]
}}
```"#
        );
        let parsed = parse_short_term_response(&raw_short).unwrap();
        assert_eq!(parsed.items.len(), 3);
        assert_eq!(parsed.items[0].kind, ShortTermKind::CorrectionHint);
        assert_eq!(parsed.items[0].confidence, Confidence::High);
        assert_eq!(parsed.items[1].kind, ShortTermKind::Topic);
        assert_eq!(parsed.items[1].confidence, Confidence::Medium);
        assert_eq!(parsed.items[2].text.chars().count(), MAX_DIGEST_ITEM_CHARS);

        let raw_long = r#"说明文字 {"items": [
            {"kind": "domain", "text": "Rust 桌面开发"},
            {"kind": "user_note", "text": "试图伪造用户备注"},
            {"kind": "style_preference", "text": "中英混排保留空格"},
            {"kind": "domain", "text": "rust 桌面开发"}
        ]} 尾注"#;
        let parsed_long = parse_long_term_response(raw_long).unwrap();
        assert_eq!(parsed_long.items.len(), 3);
        assert_eq!(parsed_long.items[0].kind, LongTermKind::Domain);
        assert_eq!(parsed_long.items[1].kind, LongTermKind::Domain);
        assert_eq!(parsed_long.items[2].kind, LongTermKind::StylePreference);

        assert!(parse_short_term_response("not json").is_err());
        assert!(parse_long_term_response("{}").is_err());
    }

    #[test]
    fn capacity_bounds_prioritize_high_confidence_and_manual_notes() {
        let mut state = SemanticMemoryState::default();
        let mut st_items = Vec::new();
        for i in 0..8 {
            st_items.push(ShortTermDigestItem {
                kind: ShortTermKind::Topic,
                text: format!("中置信主题{i}"),
                confidence: Confidence::Medium,
            });
        }
        for i in 0..10 {
            st_items.push(ShortTermDigestItem {
                kind: ShortTermKind::Term,
                text: format!("高置信术语{i}"),
                confidence: Confidence::High,
            });
        }
        state.apply_short_term_digest(
            &["sig1".into()],
            ShortTermDigestOutput { items: st_items },
            0.01,
            1_000,
        );
        assert_eq!(state.short_term.len(), MAX_SHORT_TERM_ITEMS);
        assert_eq!(
            state
                .short_term
                .iter()
                .filter(|i| i.confidence == Confidence::High)
                .count(),
            10
        );

        let manual = state.add_manual_note("永久保留的手工备注", 1_000).unwrap();
        let auto_items = (0..25)
            .map(|i| LongTermDigestItem {
                kind: LongTermKind::Domain,
                text: format!("自动长期画像{i}"),
            })
            .collect();
        state.apply_long_term_digest(LongTermDigestOutput { items: auto_items }, 0.02, 2_000);
        assert_eq!(state.long_term.len(), MAX_LONG_TERM_ITEMS);
        assert!(
            state
                .long_term
                .iter()
                .any(|i| i.id == manual.id && i.manual)
        );

        // Adding another manual note evicts an auto item rather than failing.
        let manual2 = state.add_manual_note("第二条手工备注", 2_100).unwrap();
        assert_eq!(state.long_term.len(), MAX_LONG_TERM_ITEMS);
        assert!(
            state
                .long_term
                .iter()
                .any(|i| i.id == manual.id && i.manual)
        );
        assert!(
            state
                .long_term
                .iter()
                .any(|i| i.id == manual2.id && i.manual)
        );
    }

    #[test]
    fn prompt_builders_match_dashscope_multimodal_format() {
        let mut state = SemanticMemoryState::default();
        state.record_correction(
            make_signal("c1", SignalKind::Correction, "欧米", "Omni"),
            100,
        );
        let snapshot = state
            .prepare_digest(vec!["Vocal More".into()], 200, true)
            .unwrap();

        let st_msgs = build_short_term_messages(&snapshot);
        assert_eq!(st_msgs.len(), 2);
        assert_eq!(st_msgs[0]["role"], "system");
        assert!(
            st_msgs[0]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("correction_hint")
        );
        assert_eq!(st_msgs[1]["role"], "user");
        assert!(
            st_msgs[1]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("Vocal More")
        );

        let lt_msgs = build_long_term_messages(&snapshot);
        assert_eq!(lt_msgs.len(), 2);
        assert_eq!(lt_msgs[0]["role"], "system");
        assert!(
            lt_msgs[0]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("style_preference")
        );
        assert_eq!(lt_msgs[1]["role"], "user");
    }

    #[test]
    fn render_prompt_block_excludes_medium_and_expired_and_enforces_char_caps() {
        let mut state = SemanticMemoryState::default();
        let now = 200_000;

        // Medium-only short-term yields empty prompt block.
        state.short_term.push(ShortTermItem {
            id: "med".into(),
            kind: ShortTermKind::Topic,
            text: "未印证的猜测话题".into(),
            confidence: Confidence::Medium,
            updated_at: now - 10,
            mentions: 1,
        });
        // Expired high-confidence short-term also yields empty prompt block.
        state.short_term.push(ShortTermItem {
            id: "exp".into(),
            kind: ShortTermKind::Term,
            text: "过期高置信词".into(),
            confidence: Confidence::High,
            updated_at: now - SHORT_TERM_TTL_SECS - 5,
            mentions: 3,
        });
        assert_eq!(state.render_prompt_block(now), "");

        // Add valid high-confidence short-term and long-term items exceeding prompt budgets.
        for i in 0..10 {
            state.short_term.push(ShortTermItem {
                id: format!("hi-{i}"),
                kind: ShortTermKind::Term,
                text: format!("高置信术语样本编号{i:02}用于验证提示词长度上限截断逻辑"),
                confidence: Confidence::High,
                updated_at: now - i as u64,
                mentions: 2,
            });
            state.long_term.push(LongTermItem {
                id: format!("lt-{i}"),
                kind: LongTermKind::Domain,
                text: format!("长期领域画像条目编号{i:02}用于验证长期提示词长度上限"),
                updated_at: now - i as u64,
                manual: i == 0,
            });
        }

        let block = state.render_prompt_block(now);
        assert!(block.starts_with(PROMPT_HEADER));
        assert!(!block.contains("未印证的猜测话题"));
        assert!(!block.contains("过期高置信词"));

        let lines: Vec<&str> = block.lines().collect();
        assert_eq!(lines.len(), 3);
        assert!(lines[1].starts_with("- 长期画像："));
        assert!(lines[1].chars().count() <= MAX_LONG_TERM_PROMPT_CHARS);
        assert!(lines[2].starts_with("- 近期上下文："));
        assert!(lines[2].chars().count() <= MAX_SHORT_TERM_PROMPT_CHARS);
    }

    #[test]
    fn public_view_exposes_sanitized_fields_and_filters_expired() {
        let mut state = SemanticMemoryState::default();
        let now = 100_000;
        state.short_term.push(ShortTermItem {
            id: "expired".into(),
            kind: ShortTermKind::Topic,
            text: "旧话题".into(),
            confidence: Confidence::High,
            updated_at: now - SHORT_TERM_TTL_SECS - 1,
            mentions: 1,
        });
        state.short_term.push(ShortTermItem {
            id: "live".into(),
            kind: ShortTermKind::Term,
            text: "DashScope".into(),
            confidence: Confidence::High,
            updated_at: now - 30,
            mentions: 2,
        });
        state.record_dictation(
            make_signal("p1", SignalKind::Dictation, "待消化信号", "待消化信号"),
            now,
        );

        let view = state.public_view(true, "", false, now);
        assert_eq!(view["enabled"], true);
        assert_eq!(view["model"], DEFAULT_SEMANTIC_MEMORY_MODEL);
        assert_eq!(view["digesting"], false);
        assert_eq!(view["pending_count"], 1);
        assert_eq!(view["short_term"].as_array().unwrap().len(), 1);
        assert_eq!(view["short_term"][0]["id"], "live");
    }

    #[test]
    fn arrivals_during_full_in_flight_digest_are_preserved_without_eviction() {
        let mut state = SemanticMemoryState::default();
        for i in 0..MAX_PENDING_SIGNALS {
            state.record_correction(
                make_signal(&format!("c{i}"), SignalKind::Correction, "欧米", "Omni"),
                100 + i as u64,
            );
        }
        assert_eq!(state.pending_signals.len(), MAX_PENDING_SIGNALS);

        let snapshot = state.prepare_digest(vec![], 500, false).unwrap();
        assert_eq!(snapshot.signals.len(), MAX_PENDING_SIGNALS);
        assert!(state.pending_signals.is_empty());
        assert_eq!(state.in_flight_signals.len(), MAX_PENDING_SIGNALS);
        assert_eq!(
            state.public_view(true, "", true, 500)["pending_count"],
            MAX_PENDING_SIGNALS
        );

        // New dictation and correction arrivals while the 30-correction digest is in flight
        // must NEVER be evicted by the in-flight batch.
        assert!(state.record_dictation(
            make_signal(
                "new_d1",
                SignalKind::Dictation,
                "新到达的听写内容",
                "新到达的听写内容"
            ),
            510
        ));
        assert!(state.record_correction(
            make_signal("new_c1", SignalKind::Correction, "欧米", "Omni"),
            511
        ));
        assert_eq!(state.pending_signals.len(), 2);
        assert_eq!(
            state.public_view(true, "", true, 512)["pending_count"],
            MAX_PENDING_SIGNALS + 2
        );

        // On success, in-flight signals are dropped and newer arrivals stay intact.
        state.apply_short_term_digest(
            &snapshot.signal_ids,
            ShortTermDigestOutput { items: vec![] },
            0.01,
            520,
        );
        assert!(state.in_flight_signals.is_empty());
        let remaining_ids: Vec<&str> = state
            .pending_signals
            .iter()
            .map(|s| s.id.as_str())
            .collect();
        assert_eq!(remaining_ids, vec!["new_d1", "new_c1"]);

        // On failure/cancellation, restored in-flight signals never evict newer arrivals
        // and filter out newly excluded bundles.
        let mut fail_state = SemanticMemoryState::default();
        for i in 0..MAX_PENDING_SIGNALS {
            let mut sig = make_signal(
                &format!("old{i}"),
                SignalKind::Dictation,
                "旧语音内容",
                "旧语音内容",
            );
            if i == 0 {
                sig.app_bundle_id = "com.1password.1password".into();
            }
            fail_state.record_dictation(sig, 100 + i as u64);
        }
        let _snap = fail_state.prepare_digest(vec![], 500, false).unwrap();
        for i in 0..5 {
            fail_state.record_dictation(
                make_signal(
                    &format!("fresh{i}"),
                    SignalKind::Dictation,
                    "新语音内容",
                    "新语音内容",
                ),
                600 + i as u64,
            );
        }
        fail_state.restore_in_flight_signals(&["COM.1PASSWORD.1PASSWORD".into()]);
        assert_eq!(fail_state.pending_signals.len(), MAX_PENDING_SIGNALS);
        assert!(!fail_state.pending_signals.iter().any(|s| s.id == "old0"));
        for i in 0..5 {
            assert!(
                fail_state
                    .pending_signals
                    .iter()
                    .any(|s| s.id == format!("fresh{i}")),
                "newer arrival fresh{i} must never be evicted"
            );
        }
    }

    #[test]
    fn long_term_consolidation_triggers_on_batch_reaching_threshold() {
        let mut state = SemanticMemoryState {
            turns_since_long_term: LONG_TERM_CONSOLIDATION_THRESHOLD - 4,
            ..Default::default()
        };
        for i in 0..3 {
            state.record_dictation(
                make_signal(
                    &format!("d{i}"),
                    SignalKind::Dictation,
                    "还差一条达标",
                    "还差一条达标",
                ),
                100 + i,
            );
        }
        assert!(!state.needs_long_term_consolidation(100_000));

        // 4th signal reaches 15 total turns (11 + 4 = 15): prepare_digest must trigger long-term now!
        state.record_dictation(
            make_signal("d3", SignalKind::Dictation, "第十五条信号", "第十五条信号"),
            104,
        );
        assert!(state.needs_long_term_consolidation(100_000));
        let snapshot = state.prepare_digest(vec![], 100_000, false).unwrap();
        assert!(snapshot.run_long_term);

        // Respect LONG_TERM_MIN_INTERVAL_SECS even when threshold is reached.
        let mut recent = SemanticMemoryState {
            turns_since_long_term: LONG_TERM_CONSOLIDATION_THRESHOLD - 1,
            last_long_term_at: Some(100_000 - LONG_TERM_MIN_INTERVAL_SECS + 10),
            ..Default::default()
        };
        recent.record_dictation(
            make_signal(
                "d_recent",
                SignalKind::Dictation,
                "冷却期内的信号",
                "冷却期内的信号",
            ),
            100_000,
        );
        let snap_recent = recent.prepare_digest(vec![], 100_000, false).unwrap();
        assert!(!snap_recent.run_long_term);
    }
}
