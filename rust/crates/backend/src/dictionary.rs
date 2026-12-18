// SPDX-License-Identifier: GPL-3.0-only
use crate::{
    config::py_string,
    persistence,
    sync::crdt::{DictionaryCrdt, HlcClock, canonical_dict_key},
};
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    borrow::Cow,
    collections::{BTreeMap, HashMap, HashSet},
    path::{Path, PathBuf},
    sync::Arc,
};
use uuid::Uuid;

const MAX_TERM_BYTES: usize = 1024;
const MAX_ENTRY_BYTES: usize = 16 * 1024;
const MAX_ALIASES: usize = 128;
const MAX_EXPANSION_BYTES: usize = 1024 * 1024;

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct Entry {
    pub term: String,
    #[serde(default)]
    pub aliases: Vec<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct RemovedEntry {
    pub term: String,
    #[serde(default)]
    pub aliases: Vec<String>,
    pub index: usize,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct BatchAddSummary {
    pub added_terms: usize,
    pub updated_terms: usize,
    pub added_aliases: usize,
    pub skipped: usize,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Mutation {
    pub term: String,
    pub term_created: bool,
    pub aliases_added: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DictionarySyncDelta {
    Upsert {
        term: String,
        aliases: Vec<String>,
    },
    EditAliases {
        term: String,
        added: Vec<String>,
        removed: Vec<String>,
    },
    Remove {
        term: String,
    },
    Rename {
        old_term: String,
        new_term: String,
        aliases: Vec<String>,
    },
    RemoveAliases {
        term: String,
        aliases: Vec<String>,
    },
    Reloaded,
}

pub fn apply_dictionary_sync_deltas(
    crdt: &mut DictionaryCrdt,
    deltas: &[DictionarySyncDelta],
    current_entries: &[Entry],
    clock: &mut HlcClock,
    now_ms: u64,
) -> bool {
    let mut changed = false;
    for delta in deltas {
        match delta {
            DictionarySyncDelta::Upsert { term, aliases } => {
                let stamp = clock.tick(now_ms);
                changed |= crdt.record_upsert_term(term, aliases, stamp);
            }
            DictionarySyncDelta::EditAliases {
                term,
                added,
                removed,
            } => {
                let stamp = clock.tick(now_ms);
                changed |= crdt.record_edit_aliases(term, added, removed, stamp);
            }
            DictionarySyncDelta::Remove { term } => {
                let stamp = clock.tick(now_ms);
                changed |= crdt.record_remove_term(term, stamp);
            }
            DictionarySyncDelta::Rename {
                old_term,
                new_term,
                aliases,
            } => {
                let stamp = clock.tick(now_ms);
                changed |= crdt.record_rename_term(old_term, new_term, aliases, stamp);
            }
            DictionarySyncDelta::RemoveAliases { term, aliases } => {
                for alias in aliases {
                    let stamp = clock.tick(now_ms);
                    changed |= crdt.record_remove_alias(term, alias, stamp);
                }
            }
            DictionarySyncDelta::Reloaded => {
                changed |= crdt.reconcile_local_entries(current_entries, false, clock, now_ms);
            }
        }
    }
    changed
}

pub fn normalize_term(value: &Value) -> String {
    if value.is_null() {
        String::new()
    } else {
        py_string(value).trim().into()
    }
}

pub fn aliases(value: &Value) -> Vec<String> {
    fn collect(value: &Value, result: &mut Vec<String>) {
        match value {
            Value::Null | Value::Object(_) => {}
            Value::Array(items) => {
                for item in items {
                    collect(item, result);
                }
            }
            Value::String(s) => {
                let s = s.trim();
                if s.starts_with('[')
                    && s.ends_with(']')
                    && let Ok(parsed) = serde_json::from_str::<Value>(s)
                {
                    collect(&parsed, result);
                    return;
                }
                for piece in s
                    .split([',', '，', '\n'])
                    .map(str::trim)
                    .filter(|p| !p.is_empty())
                {
                    if !result.iter().any(|a| a == piece) {
                        result.push(piece.into());
                    }
                }
            }
            _ => {
                let s = normalize_term(value);
                if !s.is_empty() && !result.contains(&s) {
                    result.push(s);
                }
            }
        }
    }
    let mut result = Vec::new();
    collect(value, &mut result);
    result
}

pub fn normalize_entries(value: &Value) -> Vec<Entry> {
    let Some(items) = value.as_array() else {
        return vec![];
    };
    items
        .iter()
        .filter_map(|item| {
            let term = normalize_term(&item["term"]);
            if term.is_empty() {
                return None;
            }
            let aliases = aliases(&item["aliases"])
                .into_iter()
                .filter(|a| a != &term)
                .collect();
            Some(Entry { term, aliases })
        })
        .collect()
}

struct Replacement {
    pattern: regex::Regex,
    canonical: String,
    left_boundary: bool,
    right_boundary: bool,
}

#[derive(Default)]
pub struct CompiledDictionary {
    replacements: Vec<Replacement>,
    prompt: String,
}

impl CompiledDictionary {
    pub fn new(entries: &[Entry]) -> Self {
        let mut replacements = entries
            .iter()
            .flat_map(|entry| entry.aliases.iter().map(move |alias| (alias, &entry.term)))
            .filter(|(alias, canonical)| {
                !alias.is_empty()
                    && alias != canonical
                    && alias.len() <= MAX_TERM_BYTES
                    && canonical.len() <= MAX_TERM_BYTES
            })
            .map(|(alias, canonical)| (alias.chars().count(), alias, canonical))
            .collect::<Vec<_>>();
        replacements.sort_by_key(|(length, _, _)| std::cmp::Reverse(*length));
        Self {
            prompt: format_prompt(entries),
            replacements: replacements
                .into_iter()
                .filter_map(|(_, alias, canonical)| {
                    let pattern = regex::RegexBuilder::new(&regex::escape(alias))
                        .case_insensitive(alias.is_ascii())
                        .build()
                        .ok()?;
                    Some(Replacement {
                        pattern,
                        canonical: canonical.clone(),
                        left_boundary: alias.as_bytes()[0].is_ascii_alphanumeric(),
                        right_boundary: alias.as_bytes()[alias.len() - 1].is_ascii_alphanumeric(),
                    })
                })
                .collect(),
        }
    }

    pub(crate) fn prompt(&self) -> &str {
        &self.prompt
    }

    pub fn normalize<'a>(&self, text: &'a str) -> Cow<'a, str> {
        let limit = text
            .len()
            .saturating_mul(8)
            .min(MAX_EXPANSION_BYTES)
            .max(text.len());
        let mut owned: Option<String> = None;
        for rule in &self.replacements {
            let input = owned.as_deref().unwrap_or(text);
            let mut cursor = 0;
            let mut replaced = None;
            for found in rule.pattern.find_iter(input) {
                if rule.left_boundary
                    && found.start() > 0
                    && input.as_bytes()[found.start() - 1].is_ascii_alphanumeric()
                    || rule.right_boundary
                        && input
                            .as_bytes()
                            .get(found.end())
                            .is_some_and(u8::is_ascii_alphanumeric)
                {
                    continue;
                }
                if found.as_str() == rule.canonical {
                    continue;
                }
                let output = replaced.get_or_insert_with(|| String::with_capacity(input.len()));
                if output
                    .len()
                    .saturating_add(found.start().saturating_sub(cursor))
                    .saturating_add(rule.canonical.len())
                    > limit
                {
                    return Cow::Borrowed(text);
                }
                output.push_str(&input[cursor..found.start()]);
                output.push_str(&rule.canonical);
                cursor = found.end();
            }
            if let Some(mut output) = replaced {
                if output
                    .len()
                    .saturating_add(input.len().saturating_sub(cursor))
                    > limit
                {
                    return Cow::Borrowed(text);
                }
                output.push_str(&input[cursor..]);
                owned = Some(output);
            }
        }
        owned.map_or(Cow::Borrowed(text), Cow::Owned)
    }
}

pub fn normalize_text(text: &str, entries: &[Entry]) -> String {
    CompiledDictionary::new(entries)
        .normalize(text)
        .into_owned()
}

pub const DICTIONARY_PROMPT_TOP_K: usize = 40;

pub fn entry_embed_text(entry: &Entry) -> String {
    if entry.aliases.is_empty() {
        entry.term.clone()
    } else {
        format!("{}（{}）", entry.term, entry.aliases.join("、"))
    }
}

/// Rank dictionary entry indices by cached Embedding cosine similarity to `query`.
/// Returns `None` when no cached embedding scores are available for this query.
pub fn rank_entry_indices_by_embedding(
    entries: &[Entry],
    query: &str,
    embeddings: &crate::embedding::EmbeddingIndex,
) -> Option<Vec<usize>> {
    if entries.is_empty() || query.trim().is_empty() {
        return None;
    }
    let texts: Vec<String> = entries.iter().map(entry_embed_text).collect();
    let scores = embeddings.score_candidates_cached(query, &texts);
    if !scores.iter().any(Option::is_some) {
        return None;
    }
    let mut order: Vec<usize> = (0..entries.len()).collect();
    order.sort_by(|&a, &b| {
        let sa = scores[a].unwrap_or(-1.0);
        let sb = scores[b].unwrap_or(-1.0);
        sb.total_cmp(&sa).then_with(|| a.cmp(&b))
    });
    Some(order)
}

/// Format a context-scoped top-K dictionary prompt when the user's dictionary
/// exceeds `limit` entries, preventing prompt bloat and attention dilution.
/// Returns `None` when `entries.len() <= limit` so callers reuse the cached full prompt.
pub fn format_prompt_for_context(
    entries: &[Entry],
    query: Option<&str>,
    embeddings: Option<&crate::embedding::EmbeddingIndex>,
    limit: usize,
) -> Option<String> {
    if entries.len() <= limit || limit == 0 {
        return None;
    }
    let selected: Vec<Entry> = match (query, embeddings) {
        (Some(q), Some(idx)) => match rank_entry_indices_by_embedding(entries, q, idx) {
            Some(order) => order
                .into_iter()
                .take(limit)
                .map(|i| entries[i].clone())
                .collect(),
            None => entries.iter().take(limit).cloned().collect(),
        },
        _ => entries.iter().take(limit).cloned().collect(),
    };
    Some(format_prompt(&selected))
}

pub fn format_prompt(entries: &[Entry]) -> String {
    if entries.is_empty() {
        return String::new();
    }
    let lines = entries
        .iter()
        .map(|e| {
            if e.aliases.is_empty() {
                format!("   - {}", e.term)
            } else {
                format!(
                    "   - {}（可能被误识别为：{}）",
                    e.term,
                    e.aliases.join("、")
                )
            }
        })
        .collect::<Vec<_>>();
    format!(
        "5. 专有名词修正：以下是用户定义的专有名词词典，语音转写中可能出现这些词的错误识别，请修正为正确的写法：\n{}",
        lines.join("\n")
    )
}

pub fn corpus(entries: &[Entry], extras: &[Value]) -> String {
    let mut seen = std::collections::HashSet::new();
    let terms: Vec<_> = entries
        .iter()
        .map(|e| e.term.trim())
        .filter(|t| !t.is_empty() && seen.insert(t.to_string()))
        .collect();
    let extras: Vec<_> = extras
        .iter()
        .map(|e| py_string(e).trim().to_string())
        .filter(|t| !t.is_empty() && seen.insert(t.clone()))
        .collect();
    [terms.join("\n"), extras.join("\n")]
        .into_iter()
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n")
}

fn validate_entry(entry: &Entry) -> Result<()> {
    ensure!(
        !entry.term.is_empty() && entry.term.len() <= MAX_TERM_BYTES,
        "dictionary term exceeds length limit or is empty"
    );
    ensure!(
        entry.aliases.len() <= MAX_ALIASES
            && entry
                .aliases
                .iter()
                .all(|alias| alias.len() <= MAX_TERM_BYTES)
            && entry
                .aliases
                .iter()
                .fold(entry.term.len(), |bytes, alias| bytes
                    .saturating_add(alias.len()))
                <= MAX_ENTRY_BYTES,
        "dictionary aliases exceed entry size limit"
    );
    Ok(())
}

fn checked_aliases(raw: &Value) -> Result<Vec<String>> {
    // Limit admission before parsing or deduplicating the alias list.
    fn bytes(value: &Value) -> usize {
        match value {
            Value::String(text) => text.len().saturating_add(1),
            Value::Array(items) => items
                .iter()
                .fold(1usize, |size, item| size.saturating_add(bytes(item))),
            _ => 32,
        }
    }
    ensure!(
        bytes(raw) <= MAX_ENTRY_BYTES,
        "dictionary aliases exceed entry size limit"
    );
    Ok(aliases(raw))
}

#[derive(Clone, Deserialize, Serialize, PartialEq, Eq)]
pub(crate) struct EntryIdentity {
    pub id: Uuid,
    aliases: BTreeMap<String, Uuid>,
}

impl EntryIdentity {
    fn fresh() -> Self {
        Self {
            id: Uuid::new_v4(),
            aliases: BTreeMap::new(),
        }
    }

    fn with_aliases(mut self, aliases: &[String]) -> Self {
        self.aliases.retain(|alias, _| aliases.contains(alias));
        for alias in aliases {
            self.aliases
                .entry(alias.clone())
                .or_insert_with(Uuid::new_v4);
        }
        self
    }
}

#[derive(Clone, Deserialize, Serialize, PartialEq, Eq)]
pub(crate) struct IdentifiedEntry {
    pub entry: Entry,
    pub identity: EntryIdentity,
}

#[derive(Deserialize, Serialize)]
pub(crate) struct DictionaryEdit {
    pub before: Option<IdentifiedEntry>,
    pub after: IdentifiedEntry,
}

#[derive(Deserialize, Serialize)]
pub(crate) struct UndoIdentity {
    pub entry: Uuid,
    created: bool,
    aliases: Vec<Uuid>,
}

impl UndoIdentity {
    pub(crate) fn capture(entry: &IdentifiedEntry, mutation: &Mutation) -> Self {
        Self {
            entry: entry.identity.id,
            created: mutation.term_created,
            aliases: mutation
                .aliases_added
                .iter()
                .filter_map(|alias| entry.identity.aliases.get(alias).copied())
                .collect(),
        }
    }
}

#[derive(Debug)]
pub(crate) struct InvalidDictionaryEdit(String);

impl std::fmt::Display for InvalidDictionaryEdit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for InvalidDictionaryEdit {}

impl InvalidDictionaryEdit {
    pub(crate) fn invalid_stage() -> Self {
        Self("invalid staged dictionary edit".into())
    }
}

pub struct Dictionary {
    pub entries: Arc<[Entry]>,
    pub(crate) folded: crate::learning::FoldedIndex,
    pub(crate) compiled: Arc<CompiledDictionary>,
    pub path: PathBuf,
    identities: Vec<EntryIdentity>,
    identities_persisted: bool,
    pending_sync_deltas: Vec<(u64, DictionarySyncDelta)>,
    sync_rev: u64,
}

impl Dictionary {
    pub fn open(path: &Path) -> Result<Self> {
        let raw = persistence::read_yaml(path)?.unwrap_or_else(|| json!({}));
        let entries = normalize_entries(&raw["entries"]);
        let (identities, identities_persisted) = Self::read_identities(&raw["entries"], &entries);
        Ok(Self {
            folded: crate::learning::folded_index(&entries),
            compiled: Arc::new(CompiledDictionary::new(&entries)),
            entries: entries.into(),
            path: path.into(),
            identities,
            identities_persisted,
            pending_sync_deltas: Vec::new(),
            sync_rev: 0,
        })
    }

    fn record_sync_delta(&mut self, delta: DictionarySyncDelta) {
        self.sync_rev = self.sync_rev.wrapping_add(1);
        self.pending_sync_deltas.push((self.sync_rev, delta));
    }

    fn record_edit_sync_deltas(&mut self, edit: &DictionaryEdit) {
        match &edit.before {
            None => {
                self.record_sync_delta(DictionarySyncDelta::Upsert {
                    term: edit.after.entry.term.clone(),
                    aliases: edit.after.entry.aliases.clone(),
                });
            }
            Some(before) => {
                if before.entry == edit.after.entry {
                    return;
                }
                let old_key = canonical_dict_key(&before.entry.term);
                let new_key = canonical_dict_key(&edit.after.entry.term);
                if old_key != new_key {
                    self.record_sync_delta(DictionarySyncDelta::Rename {
                        old_term: before.entry.term.clone(),
                        new_term: edit.after.entry.term.clone(),
                        aliases: edit.after.entry.aliases.clone(),
                    });
                } else {
                    let after_alias_keys: HashSet<String> = edit
                        .after
                        .entry
                        .aliases
                        .iter()
                        .map(|a| canonical_dict_key(a))
                        .collect();
                    let removed_aliases: Vec<String> = before
                        .entry
                        .aliases
                        .iter()
                        .filter(|a| !after_alias_keys.contains(&canonical_dict_key(a)))
                        .cloned()
                        .collect();
                    let added_aliases: Vec<String> = edit
                        .after
                        .entry
                        .aliases
                        .iter()
                        .filter(|a| !before.entry.aliases.contains(a))
                        .cloned()
                        .collect();
                    if before.entry.term == edit.after.entry.term {
                        if !added_aliases.is_empty() || !removed_aliases.is_empty() {
                            self.record_sync_delta(DictionarySyncDelta::EditAliases {
                                term: edit.after.entry.term.clone(),
                                added: added_aliases,
                                removed: removed_aliases,
                            });
                        }
                    } else {
                        if !removed_aliases.is_empty() {
                            self.record_sync_delta(DictionarySyncDelta::RemoveAliases {
                                term: edit.after.entry.term.clone(),
                                aliases: removed_aliases,
                            });
                        }
                        self.record_sync_delta(DictionarySyncDelta::Upsert {
                            term: edit.after.entry.term.clone(),
                            aliases: edit.after.entry.aliases.clone(),
                        });
                    }
                }
            }
        }
    }

    pub fn pending_sync_deltas(&self) -> Vec<DictionarySyncDelta> {
        self.pending_sync_deltas
            .iter()
            .map(|(_, delta)| delta.clone())
            .collect()
    }

    pub fn take_pending_sync_deltas(&mut self) -> Vec<DictionarySyncDelta> {
        self.pending_sync_deltas
            .drain(..)
            .map(|(_, delta)| delta)
            .collect()
    }

    pub(crate) fn pending_sync_deltas_after(
        &self,
        after_seq: u64,
    ) -> Vec<(u64, DictionarySyncDelta)> {
        self.pending_sync_deltas
            .iter()
            .filter(|(seq, _)| *seq > after_seq)
            .cloned()
            .collect()
    }

    pub(crate) fn prune_sync_deltas_through(&mut self, through_seq: u64) {
        self.pending_sync_deltas
            .retain(|(seq, _)| *seq > through_seq);
    }

    pub(crate) fn clear_pending_sync_deltas(&mut self) {
        self.pending_sync_deltas.clear();
    }

    pub fn sync_revision(&self) -> u64 {
        self.sync_rev
    }

    fn read_identities(raw: &Value, entries: &[Entry]) -> (Vec<EntryIdentity>, bool) {
        let mut seen = std::collections::HashSet::new();
        let mut persisted = true;
        let mut raw = raw
            .as_array()
            .into_iter()
            .flatten()
            .filter(|item| !normalize_term(&item["term"]).is_empty());
        let ids = entries
            .iter()
            .map(|entry| {
                let identity: Option<EntryIdentity> = raw
                    .next()
                    .and_then(|item| serde_json::from_value(item["_identity"].clone()).ok())
                    .filter(|id: &EntryIdentity| seen.insert(id.id));
                let stored = identity.is_some();
                let identity = identity.unwrap_or_else(EntryIdentity::fresh);
                let complete = entry
                    .aliases
                    .iter()
                    .all(|alias| identity.aliases.contains_key(alias));
                persisted &= stored && complete;
                identity.with_aliases(&entry.aliases)
            })
            .collect();
        (ids, persisted)
    }

    fn identified(&self, index: usize) -> IdentifiedEntry {
        IdentifiedEntry {
            entry: self.entries[index].clone(),
            identity: self.identities[index].clone(),
        }
    }

    pub(crate) fn ensure_identities(&mut self) -> Result<()> {
        if !self.identities_persisted {
            self.install(self.entries.to_vec(), self.identities.clone())?;
        }
        Ok(())
    }

    fn refresh(&mut self, entries: Vec<Entry>) {
        if self.entries.as_ref() != entries {
            self.folded = crate::learning::folded_index(&entries);
            self.compiled = Arc::new(CompiledDictionary::new(&entries));
            self.entries = entries.into();
        }
    }

    pub(crate) fn replace(&mut self, entries: Vec<Entry>) -> Result<()> {
        if self.entries.as_ref() == entries {
            return Ok(());
        }
        let mut old: std::collections::HashMap<_, std::collections::VecDeque<_>> =
            std::collections::HashMap::new();
        for (entry, identity) in self.entries.iter().zip(&self.identities) {
            old.entry(&entry.term)
                .or_default()
                .push_back(identity.clone());
        }
        let identities = entries
            .iter()
            .map(|entry| {
                old.get_mut(&entry.term)
                    .and_then(|ids| ids.pop_front())
                    .unwrap_or_else(EntryIdentity::fresh)
                    .with_aliases(&entry.aliases)
            })
            .collect();
        self.install(entries, identities)
    }

    fn encode_entries(entries: &[Entry], identities: &[EntryIdentity]) -> Result<String> {
        let encode = || {
            for entry in entries {
                validate_entry(entry)?;
            }
            let stored = entries
                .iter()
                .zip(identities)
                .map(|(entry, identity)| {
                    let mut row = json!({"term":entry.term,"_identity":identity});
                    if !entry.aliases.is_empty() {
                        row["aliases"] = json!(entry.aliases);
                    }
                    row
                })
                .collect::<Vec<_>>();
            persistence::encode_yaml(&json!({"entries":stored}))
        };
        encode().map_err(|error| InvalidDictionaryEdit(error.to_string()).into())
    }

    fn install(&mut self, entries: Vec<Entry>, identities: Vec<EntryIdentity>) -> Result<()> {
        if self.identities_persisted
            && self.entries.as_ref() == entries
            && self.identities == identities
        {
            return Ok(());
        }
        let yaml = Self::encode_entries(&entries, &identities)?;
        let durability = persistence::prepare_atomic_write_limited(
            &self.path,
            yaml.as_bytes(),
            persistence::MAX_DOCUMENT_BYTES,
        )?
        .commit_with_sync_hook(None)?;
        self.refresh(entries);
        self.identities = identities;
        self.identities_persisted = true;
        durability.require_sync()
    }

    pub fn add(&mut self, term: &str, raw_aliases: &Value) -> Result<Mutation> {
        self.add_journaled(term, raw_aliases, |_| Ok(()))
    }

    pub fn add_journaled(
        &mut self,
        term: &str,
        raw_aliases: &Value,
        before_apply: impl FnOnce(&Mutation) -> Result<()>,
    ) -> Result<Mutation> {
        let (mutation, edit) = self.plan_add(term, raw_aliases)?;
        self.validate_edit(&edit)?;
        before_apply(&mutation)?;
        self.apply_edit(&edit)?;
        Ok(mutation)
    }

    pub(crate) fn plan_add(
        &self,
        term: &str,
        raw_aliases: &Value,
    ) -> Result<(Mutation, DictionaryEdit)> {
        let term = term.trim();
        let before = self
            .entries
            .iter()
            .position(|e| e.term == term)
            .map(|i| self.identified(i));
        let normalized = checked_aliases(raw_aliases)?;
        let mut after = before.clone().unwrap_or_else(|| IdentifiedEntry {
            entry: Entry {
                term: term.into(),
                aliases: Vec::new(),
            },
            identity: EntryIdentity::fresh(),
        });
        let added: Vec<_> = normalized
            .into_iter()
            .filter(|a| a != term && !after.entry.aliases.contains(a))
            .collect();
        after.entry.aliases.extend(added.iter().cloned());
        validate_entry(&after.entry)?;
        after.identity = after.identity.with_aliases(&after.entry.aliases);
        Ok((
            Mutation {
                term: term.into(),
                term_created: before.is_none(),
                aliases_added: added,
            },
            DictionaryEdit { before, after },
        ))
    }

    /// Build the same candidate used during replay, including all IDs and
    /// YAML escaping, before making any durable transaction stage visible.
    pub(crate) fn validate_edit(&self, edit: &DictionaryEdit) -> Result<()> {
        if let Some((entries, identities)) = self.edited_entries(edit) {
            Self::encode_entries(&entries, &identities)?;
        }
        Ok(())
    }

    pub(crate) fn apply_edit(&mut self, edit: &DictionaryEdit) -> Result<bool> {
        if self
            .entries
            .iter()
            .zip(&self.identities)
            .any(|(entry, identity)| *entry == edit.after.entry && *identity == edit.after.identity)
        {
            self.record_edit_sync_deltas(edit);
            return Ok(true);
        }
        let Some((entries, identities)) = self.edited_entries(edit) else {
            return Ok(false);
        };
        self.install(entries, identities)?;
        self.record_edit_sync_deltas(edit);
        Ok(true)
    }

    fn edited_entries(&self, edit: &DictionaryEdit) -> Option<(Vec<Entry>, Vec<EntryIdentity>)> {
        let position = self
            .entries
            .iter()
            .position(|entry| entry.term == edit.after.entry.term);
        let index = if let Some(before) = &edit.before {
            let index = self
                .identities
                .iter()
                .position(|identity| identity.id == before.identity.id)?;
            if self.identified(index) != *before || position.is_some_and(|current| current != index)
            {
                return None;
            }
            Some(index)
        } else {
            if position.is_some() {
                return None;
            }
            None
        };
        let mut entries = self.entries.to_vec();
        let mut identities = self.identities.clone();
        if let Some(index) = index {
            entries[index] = edit.after.entry.clone();
            identities[index] = edit.after.identity.clone();
        } else {
            entries.push(edit.after.entry.clone());
            identities.push(edit.after.identity.clone());
        }
        Some((entries, identities))
    }

    pub(crate) fn undo_identified(&mut self, ownership: &UndoIdentity) -> Result<bool> {
        let Some(index) = self
            .identities
            .iter()
            .position(|identity| identity.id == ownership.entry)
        else {
            return Ok(false);
        };
        let term = self.entries[index].term.clone();
        let mut entries = self.entries.to_vec();
        let mut identities = self.identities.clone();
        let identity = &mut identities[index];
        let mut removed_aliases = Vec::new();
        entries[index].aliases.retain(|alias| {
            let owned = identity
                .aliases
                .get(alias)
                .is_some_and(|id| ownership.aliases.contains(id));
            if owned {
                removed_aliases.push(alias.clone());
            }
            !owned
        });
        let removed_term = ownership.created && entries[index].aliases.is_empty();
        if removed_term {
            entries.remove(index);
            identities.remove(index);
        } else {
            identity
                .aliases
                .retain(|alias, _| entries[index].aliases.contains(alias));
        }
        self.install(entries, identities)?;
        if removed_term {
            self.record_sync_delta(DictionarySyncDelta::Remove { term });
        } else if !removed_aliases.is_empty() {
            let surviving_keys: HashSet<String> = self.entries[index]
                .aliases
                .iter()
                .map(|a| canonical_dict_key(a))
                .collect();
            removed_aliases.retain(|a| !surviving_keys.contains(&canonical_dict_key(a)));
            if !removed_aliases.is_empty() {
                self.record_sync_delta(DictionarySyncDelta::RemoveAliases {
                    term,
                    aliases: removed_aliases,
                });
            }
        }
        Ok(true)
    }

    pub fn remove(&mut self, term: &str) -> Result<Vec<RemovedEntry>> {
        let mut removed = Vec::new();
        let mut kept = Vec::with_capacity(self.entries.len());
        for (index, entry) in self.entries.iter().enumerate() {
            if entry.term == term {
                removed.push(RemovedEntry {
                    term: entry.term.clone(),
                    aliases: entry.aliases.clone(),
                    index,
                });
            } else {
                kept.push(entry.clone());
            }
        }
        self.replace(kept)?;
        if let Some(first) = removed.first() {
            self.record_sync_delta(DictionarySyncDelta::Remove {
                term: first.term.clone(),
            });
        }
        Ok(removed)
    }
    pub fn restore(&mut self, items: &[RemovedEntry]) -> Result<usize> {
        let mut entries = self.entries.to_vec();
        let pre_existing: HashSet<String> =
            entries.iter().map(|entry| entry.term.clone()).collect();
        let mut sorted = items.to_vec();
        sorted.sort_by_key(|item| item.index);
        let mut restored = 0usize;
        let mut touched_terms = Vec::new();
        let mut touched_set = HashSet::new();
        for item in sorted {
            let term = item.term.trim();
            if term.is_empty() {
                continue;
            }
            let normalized: Vec<String> = checked_aliases(&json!(item.aliases))?
                .into_iter()
                .filter(|alias| alias != term)
                .collect();
            if pre_existing.contains(term)
                && let Some(existing) = entries.iter_mut().find(|entry| entry.term == term)
            {
                for alias in normalized {
                    if !existing.aliases.contains(&alias) {
                        existing.aliases.push(alias);
                    }
                }
            } else {
                let insert_at = item.index.min(entries.len());
                entries.insert(
                    insert_at,
                    Entry {
                        term: term.into(),
                        aliases: normalized,
                    },
                );
            }
            if touched_set.insert(term.to_owned()) {
                touched_terms.push(term.to_owned());
            }
            restored += 1;
        }
        if restored > 0 {
            self.replace(entries)?;
            for term in touched_terms {
                let mut merged_aliases = Vec::new();
                for entry in self.entries.iter().filter(|entry| entry.term == term) {
                    for alias in &entry.aliases {
                        if !merged_aliases.contains(alias) {
                            merged_aliases.push(alias.clone());
                        }
                    }
                }
                self.record_sync_delta(DictionarySyncDelta::Upsert {
                    term,
                    aliases: merged_aliases,
                });
            }
        }
        Ok(restored)
    }
    pub fn update(
        &mut self,
        old_term: &str,
        new_term: &str,
        raw_aliases: &Value,
        expected_aliases: Option<&[String]>,
    ) -> Result<()> {
        self.update_journaled(old_term, new_term, raw_aliases, expected_aliases, || Ok(()))
    }
    pub fn update_journaled(
        &mut self,
        old_term: &str,
        new_term: &str,
        raw_aliases: &Value,
        expected_aliases: Option<&[String]>,
        before_apply: impl FnOnce() -> Result<()>,
    ) -> Result<()> {
        let edit = self.plan_update(old_term, new_term, raw_aliases, expected_aliases)?;
        self.validate_edit(&edit)?;
        before_apply()?;
        self.apply_edit(&edit)?;
        Ok(())
    }

    pub(crate) fn plan_update(
        &self,
        old_term: &str,
        new_term: &str,
        raw_aliases: &Value,
        expected_aliases: Option<&[String]>,
    ) -> Result<DictionaryEdit> {
        let new_term = new_term.trim();
        let index = self
            .entries
            .iter()
            .position(|entry| entry.term == old_term)
            .ok_or_else(|| anyhow::anyhow!("term not found"))?;
        let before = self.identified(index);
        if let Some(expected) = expected_aliases {
            ensure!(
                before.entry.aliases == expected,
                "term was modified concurrently; refresh and try again"
            );
        }
        ensure!(
            old_term == new_term || !self.entries.iter().any(|entry| entry.term == new_term),
            "term already exists"
        );
        let aliases = checked_aliases(raw_aliases)?
            .into_iter()
            .filter(|alias| alias != new_term)
            .collect();
        let entry = Entry {
            term: new_term.into(),
            aliases,
        };
        validate_entry(&entry)?;
        // A user rename takes ownership of the new entry. Updates to an
        // unchanged term preserve surviving alias identities.
        let identity = if old_term == new_term {
            before.identity.clone()
        } else {
            EntryIdentity::fresh()
        };
        let identity = identity.with_aliases(&entry.aliases);
        Ok(DictionaryEdit {
            before: Some(before),
            after: IdentifiedEntry { entry, identity },
        })
    }
    pub fn batch_add(&mut self, items: &[(String, Value)]) -> Result<BatchAddSummary> {
        anyhow::ensure!(
            items.len() <= 10_000,
            "too many dictionary entries in one batch"
        );
        let mut entries = self.entries.to_vec();
        let mut positions = HashMap::with_capacity(entries.len() + items.len());
        for (index, entry) in self.entries.iter().enumerate() {
            positions.entry(entry.term.as_str()).or_insert(index);
        }
        let mut summary = BatchAddSummary {
            added_terms: 0,
            updated_terms: 0,
            added_aliases: 0,
            skipped: 0,
        };
        let initial_len = self.entries.len();
        let mut touched_indices = Vec::new();
        let mut touched_set = HashSet::new();
        let mut existing_added: HashMap<usize, Vec<String>> = HashMap::new();
        for (raw_term, raw_aliases) in items {
            let term = raw_term.trim();
            if term.is_empty() {
                summary.skipped += 1;
                continue;
            }
            let normalized: Vec<String> = checked_aliases(raw_aliases)?
                .into_iter()
                .filter(|alias| alias != term)
                .collect();
            if let Some(&index) = positions.get(term) {
                let entry = &mut entries[index];
                let added: Vec<String> = normalized
                    .into_iter()
                    .filter(|alias| !entry.aliases.contains(alias))
                    .collect();
                if added.is_empty() {
                    summary.skipped += 1;
                } else {
                    summary.updated_terms += 1;
                    summary.added_aliases += added.len();
                    if index < initial_len {
                        existing_added
                            .entry(index)
                            .or_default()
                            .extend(added.iter().cloned());
                    }
                    entry.aliases.extend(added);
                    if touched_set.insert(index) {
                        touched_indices.push(index);
                    }
                }
            } else {
                let index = entries.len();
                summary.added_terms += 1;
                summary.added_aliases += normalized.len();
                positions.insert(term, index);
                entries.push(Entry {
                    term: term.into(),
                    aliases: normalized,
                });
                if touched_set.insert(index) {
                    touched_indices.push(index);
                }
            }
        }
        if summary.added_terms > 0 || summary.updated_terms > 0 {
            self.replace(entries)?;
            for index in touched_indices {
                let entry = &self.entries[index];
                if index < initial_len {
                    if let Some(added) = existing_added.remove(&index)
                        && !added.is_empty()
                    {
                        self.record_sync_delta(DictionarySyncDelta::EditAliases {
                            term: entry.term.clone(),
                            added,
                            removed: Vec::new(),
                        });
                    }
                } else {
                    self.record_sync_delta(DictionarySyncDelta::Upsert {
                        term: entry.term.clone(),
                        aliases: entry.aliases.clone(),
                    });
                }
            }
        }
        Ok(summary)
    }
    pub fn reload(&mut self) -> Result<usize> {
        let Some(raw) = persistence::read_yaml(&self.path)? else {
            anyhow::bail!("dictionary file not found");
        };
        let Some(root) = raw.as_object() else {
            anyhow::bail!("dictionary root must be a YAML mapping");
        };
        let Some(items) = root.get("entries").and_then(Value::as_array) else {
            anyhow::bail!("dictionary file must contain an entries list");
        };
        let mut parsed = Vec::with_capacity(items.len());
        for (index, item) in items.iter().enumerate() {
            let Some(object) = item.as_object() else {
                anyhow::bail!("dictionary entry #{} must be a mapping", index + 1);
            };
            let raw_term = object.get("term").unwrap_or(&Value::Null);
            anyhow::ensure!(
                raw_term.is_string(),
                "dictionary entry #{} term must be a string",
                index + 1
            );
            let term = raw_term.as_str().unwrap_or_default().trim().to_owned();
            anyhow::ensure!(
                !term.is_empty(),
                "dictionary entry #{} is missing a non-empty term",
                index + 1
            );
            let raw_aliases = object.get("aliases").unwrap_or(&Value::Null);
            match raw_aliases {
                Value::Null | Value::String(_) => {}
                Value::Array(list) => {
                    anyhow::ensure!(
                        list.iter().all(Value::is_string),
                        "dictionary entry #{} aliases must be strings",
                        index + 1
                    );
                }
                _ => anyhow::bail!("dictionary entry #{} has invalid aliases", index + 1),
            }
            let normalized = checked_aliases(raw_aliases)?
                .into_iter()
                .filter(|alias| alias != &term)
                .collect();
            parsed.push(Entry {
                term,
                aliases: normalized,
            });
        }
        for entry in &parsed {
            validate_entry(entry)?;
        }
        let (identities, persisted) = Self::read_identities(&raw["entries"], &parsed);
        self.refresh(parsed);
        self.identities = identities;
        self.identities_persisted = persisted;
        self.record_sync_delta(DictionarySyncDelta::Reloaded);
        Ok(self.entries.len())
    }
    pub fn undo(&mut self, mutation: &Mutation) -> Result<bool> {
        let mut entries = self.entries.to_vec();
        let Some(index) = entries.iter().position(|e| e.term == mutation.term) else {
            return Ok(false);
        };
        let term = entries[index].term.clone();
        let mut removed_aliases = Vec::new();
        entries[index].aliases.retain(|a| {
            let remove = mutation.aliases_added.contains(a);
            if remove {
                removed_aliases.push(a.clone());
            }
            !remove
        });
        let removed_term = mutation.term_created && entries[index].aliases.is_empty();
        if removed_term {
            entries.remove(index);
        }
        self.replace(entries)?;
        if removed_term {
            self.record_sync_delta(DictionarySyncDelta::Remove { term });
        } else if !removed_aliases.is_empty() {
            let surviving_keys: HashSet<String> = self.entries[index]
                .aliases
                .iter()
                .map(|a| canonical_dict_key(a))
                .collect();
            removed_aliases.retain(|a| !surviving_keys.contains(&canonical_dict_key(a)));
            if !removed_aliases.is_empty() {
                self.record_sync_delta(DictionarySyncDelta::RemoveAliases {
                    term,
                    aliases: removed_aliases,
                });
            }
        }
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compiled_rules_preserve_longest_first_chaining_boundaries_and_literal_terms() {
        let entries = normalize_entries(&json!([
            {"term": "rust language", "aliases": ["RUST LONG NAME"]},
            {"term": "Ferris$1", "aliases": ["rust language", "rust"]},
            {"term": "版本", "aliases": ["v1版"]},
            {"term": "数据", "aliases": ["资料"]},
            {"term": "K", "aliases": ["kay", "k"]},
            {"term": "wrong", "aliases": ["kay"]},
        ]));
        let compiled = CompiledDictionary::new(&entries);
        assert_eq!(
            compiled.normalize(
                "RUST LONG NAME, rust! trust (rust_lang) 我用rust。2v1版 v1版 V1版 资料 KAY K"
            ),
            "Ferris$1, Ferris$1! trust (Ferris$1_lang) 我用Ferris$1。2v1版 版本 V1版 数据 K K"
        );
        assert!(matches!(compiled.normalize("trust α"), Cow::Borrowed(_)));
        assert!(matches!(compiled.normalize("K"), Cow::Borrowed(_)));
    }

    #[test]
    fn expansion_budget_aborts_the_entire_chain() -> Result<()> {
        let entries = vec![
            Entry {
                term: "乙乙".into(),
                aliases: vec!["甲甲".into()],
            },
            Entry {
                term: "丙".repeat(80),
                aliases: vec!["乙".into()],
            },
        ];
        let compiled = CompiledDictionary::new(&entries);
        assert!(matches!(compiled.normalize("甲甲"), Cow::Borrowed("甲甲")));
        let dir = tempfile::tempdir()?;
        let mut dictionary = Dictionary::open(&dir.path().join("dictionary.yaml"))?;
        assert!(
            dictionary
                .add(&"x".repeat(MAX_TERM_BYTES + 1), &Value::Null)
                .is_err()
        );
        assert!(dictionary.entries.is_empty());
        Ok(())
    }

    #[test]
    fn snapshots_change_only_when_entries_change() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut dict = Dictionary::open(&dir.path().join("dictionary.yaml"))?;
        dict.add("Rust", &json!(["拉斯特"]))?;
        let compiled = dict.compiled.clone();
        assert_eq!(dict.entries.len(), 1);
        assert!(!compiled.prompt().is_empty());

        // Embedding top-K selection returns None for small dictionaries and selects
        // the semantically closest entries when exceeding `limit`.
        let entries = vec![
            Entry {
                term: "BeefNoodle".into(),
                aliases: vec![],
            },
            Entry {
                term: "ButterworthHighpass4".into(),
                aliases: vec!["巴特沃斯".into()],
            },
            Entry {
                term: "TokyoStation".into(),
                aliases: vec![],
            },
        ];
        assert!(format_prompt_for_context(&entries, None, None, 40).is_none());
        let mut emb = crate::embedding::EmbeddingIndex::default();
        emb.insert(
            crate::embedding::DASHSCOPE_SPACE,
            "audio dsp filter",
            &[1.0, 0.0],
            10,
        );
        emb.insert(
            crate::embedding::DASHSCOPE_SPACE,
            &entry_embed_text(&entries[0]),
            &[0.0, 1.0],
            10,
        );
        emb.insert(
            crate::embedding::DASHSCOPE_SPACE,
            &entry_embed_text(&entries[1]),
            &[0.99, 0.14],
            10,
        );
        emb.insert(
            crate::embedding::DASHSCOPE_SPACE,
            &entry_embed_text(&entries[2]),
            &[0.1, 0.99],
            10,
        );
        let top1 = format_prompt_for_context(&entries, Some("audio dsp filter"), Some(&emb), 1)
            .expect("should trim dictionary above limit");
        assert!(top1.contains("ButterworthHighpass4"));
        assert!(!top1.contains("BeefNoodle"));
        dict.add("Rust", &json!(["拉斯特"]))?;
        dict.reload()?;
        assert!(Arc::ptr_eq(&compiled, &dict.compiled));
        dict.remove("Rust")?;
        assert_eq!(compiled.normalize("拉斯特"), "Rust");
        assert_eq!(dict.compiled.normalize("拉斯特"), "拉斯特");
        Ok(())
    }
}

#[cfg(test)]
mod cache_tests {
    use super::*;

    #[test]
    fn imports_600_entries_atomically_in_one_batch() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("dictionary.yaml");
        let mut dict = Dictionary::open(&path)?;
        let items: Vec<_> = (0..600)
            .map(|i| (format!("Entry {i}"), json!([])))
            .collect();
        let mut invalid = items.clone();
        invalid[599].0 = "x".repeat(MAX_TERM_BYTES + 1);
        assert!(dict.batch_add(&invalid).is_err());
        assert!(dict.entries.is_empty());
        assert!(!path.exists());
        assert_eq!(dict.batch_add(&items)?.added_terms, 600);
        assert_eq!(Dictionary::open(&path)?.entries.len(), 600);
        let summary = dict.batch_add(&[
            ("Entry 599".into(), json!(["alias one"])),
            ("Entry 599".into(), json!(["alias one", "alias two"])),
        ])?;
        assert_eq!(summary.updated_terms, 2);
        assert_eq!(dict.entries[599].aliases, ["alias one", "alias two"]);
        Ok(())
    }

    #[test]
    fn unchanged_entries_reuse_compiled_revision_and_skip_disk_write() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("dictionary.yaml");
        let mut dictionary = Dictionary::open(&path)?;
        dictionary.add("VoiceOver", &json!(["voice over"]))?;
        let compiled = dictionary.compiled.clone();
        let mut preserved = std::fs::read(&path)?;
        preserved.extend_from_slice(b"# hand-edited comment\n");
        std::fs::write(&path, &preserved)?;
        dictionary.replace(dictionary.entries.to_vec())?;
        dictionary.add("VoiceOver", &json!(["voice over"]))?;
        assert_eq!(std::fs::read(&path)?, preserved);
        assert!(Arc::ptr_eq(&compiled, &dictionary.compiled));
        assert_eq!(compiled.prompt(), format_prompt(&dictionary.entries));
        assert_eq!(compiled.normalize("voice over"), "VoiceOver");
        dictionary.add("AudioUnit", &json!(["audio unit"]))?;
        assert!(!Arc::ptr_eq(&compiled, &dictionary.compiled));
        assert!(dictionary.compiled.prompt().contains("AudioUnit"));
        Ok(())
    }

    #[test]
    fn explicit_sync_deltas_capture_all_mutations_and_skip_noops_and_errors() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("dictionary.yaml");
        let mut dict = Dictionary::open(&path)?;

        // Failed add emits no delta.
        assert!(
            dict.add(&"x".repeat(MAX_TERM_BYTES + 1), &Value::Null)
                .is_err()
        );
        assert!(dict.pending_sync_deltas().is_empty());

        // Add + duplicate no-op add.
        dict.add("Kubernetes", &json!(["k8s", "库伯"]))?;
        dict.add("Kubernetes", &json!(["k8s"]))?;
        assert_eq!(
            dict.take_pending_sync_deltas(),
            vec![DictionarySyncDelta::Upsert {
                term: "Kubernetes".into(),
                aliases: vec!["k8s".into(), "库伯".into()],
            }]
        );

        // In-place alias edit removing one alias and adding another emits EditAliases (never Upsert).
        dict.update("Kubernetes", "Kubernetes", &json!(["k8s", "K8S中文"]), None)?;
        assert_eq!(
            dict.take_pending_sync_deltas(),
            vec![DictionarySyncDelta::EditAliases {
                term: "Kubernetes".into(),
                added: vec!["K8S中文".into()],
                removed: vec!["库伯".into()],
            }]
        );

        // Adding a new alias to an existing term also emits EditAliases.
        dict.add("Kubernetes", &json!(["kube"]))?;
        assert_eq!(
            dict.take_pending_sync_deltas(),
            vec![DictionarySyncDelta::EditAliases {
                term: "Kubernetes".into(),
                added: vec!["kube".into()],
                removed: vec![],
            }]
        );

        // True rename emits explicit Rename delta.
        dict.update("Kubernetes", "KubeCluster", &json!(["k8s"]), None)?;
        assert_eq!(
            dict.take_pending_sync_deltas(),
            vec![DictionarySyncDelta::Rename {
                old_term: "Kubernetes".into(),
                new_term: "KubeCluster".into(),
                aliases: vec!["k8s".into()],
            }]
        );

        // Remove + Restore.
        let removed = dict.remove("KubeCluster")?;
        assert_eq!(
            dict.take_pending_sync_deltas(),
            vec![DictionarySyncDelta::Remove {
                term: "KubeCluster".into(),
            }]
        );
        assert_eq!(dict.restore(&removed)?, 1);
        assert_eq!(
            dict.take_pending_sync_deltas(),
            vec![DictionarySyncDelta::Upsert {
                term: "KubeCluster".into(),
                aliases: vec!["k8s".into()],
            }]
        );

        // Batch add deduplicates touched terms.
        dict.batch_add(&[
            ("Alpha".into(), json!(["a1"])),
            ("Alpha".into(), json!(["a2"])),
            ("".into(), json!(["ignored"])),
        ])?;
        assert_eq!(
            dict.take_pending_sync_deltas(),
            vec![DictionarySyncDelta::Upsert {
                term: "Alpha".into(),
                aliases: vec!["a1".into(), "a2".into()],
            }]
        );

        // Reload emits Reloaded.
        dict.reload()?;
        assert_eq!(
            dict.take_pending_sync_deltas(),
            vec![DictionarySyncDelta::Reloaded]
        );

        // Apply deltas to CRDT and verify tombstones & projections.
        let mut crdt = DictionaryCrdt::default();
        let mut clock = HlcClock::new("unit-dev");
        apply_dictionary_sync_deltas(
            &mut crdt,
            &[
                DictionarySyncDelta::Upsert {
                    term: "Kubernetes".into(),
                    aliases: vec!["k8s".into(), "库伯".into()],
                },
                DictionarySyncDelta::RemoveAliases {
                    term: "Kubernetes".into(),
                    aliases: vec!["库伯".into()],
                },
                DictionarySyncDelta::Rename {
                    old_term: "Kubernetes".into(),
                    new_term: "KubeCluster".into(),
                    aliases: vec!["k8s".into()],
                },
            ],
            &dict.entries,
            &mut clock,
            10_000,
        );
        assert!(!crdt.terms["kubernetes"].is_alive());
        assert!(
            crdt.terms["kubernetes"].aliases["库伯"]
                .deleted_at
                .is_some()
        );
        assert!(crdt.terms["kubecluster"].is_alive());
        assert_eq!(
            crdt.project_entries(),
            vec![Entry {
                term: "KubeCluster".into(),
                aliases: vec!["k8s".into()],
            }]
        );
        Ok(())
    }
}
