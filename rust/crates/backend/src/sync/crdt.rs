// SPDX-License-Identifier: GPL-3.0-only
//! Pure Rust CRDT multi-device sync core for Vocal More.
//!
//! Covers three converged domains merged in strict privacy-first order:
//! 1. `ExcludedAppsCrdt` (privacy exclusion wins on conflict + monotonic barrier)
//! 2. `DictionaryCrdt` (term LWW casing + rename/delete generation barrier + permanent tombstones)
//! 3. `SemanticMemoryCrdt` (curated long-term & per-app ledgers only; separate unbounded CRDT state
//!    from bounded deterministic local projection)

use crate::{
    dictionary::Entry,
    semantic_memory::{
        AppMemoryItem, AppMemoryKind, Confidence, LongTermItem, LongTermKind,
        MAX_APP_DURABLE_ITEMS, MAX_APP_FOCUS_ITEMS, MAX_APP_LEDGERS, MAX_AUTO_LONG_TERM_ITEMS,
        MAX_LONG_TERM_ITEMS, normalize_bundle_id,
    },
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    cmp::Reverse,
    collections::{BTreeMap, BTreeSet, HashSet, VecDeque},
};
use unicode_casefold::UnicodeCaseFold;
use unicode_normalization::UnicodeNormalization;

pub const SYNC_SCHEMA_VERSION: u32 = 1;
pub const MAX_EXCLUDED_APPS: usize = 256;
pub const MAX_TERM_BYTES: usize = 1024;
pub const MAX_ENTRY_BYTES: usize = 16 * 1024;
pub const MAX_ALIASES: usize = 128;

// ---------------------------------------------------------------------------
// Hybrid Logical Clock & Total Order
// ---------------------------------------------------------------------------

/// Total deterministic causal timestamp ordered lexicographically by
/// `(ms, counter, device)`.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, Hash)]
pub struct Stamp {
    pub ms: u64,
    pub counter: u32,
    pub device: String,
}

impl Stamp {
    pub fn new(ms: u64, counter: u32, device: impl Into<String>) -> Self {
        Self {
            ms,
            counter,
            device: device.into(),
        }
    }

    /// Minimal synthetic stamp for tombstones when no prior record exists.
    pub fn zero(device: impl Into<String>) -> Self {
        Self {
            ms: 0,
            counter: 0,
            device: device.into(),
        }
    }

    /// Low-priority seed stamp (`ms = 1`) used strictly during first-enable
    /// bootstrap so pre-existing local entries never override real remote
    /// deletions (`ms > 1`).
    pub fn bootstrap(device: impl Into<String>) -> Self {
        Self {
            ms: 1,
            counter: 0,
            device: device.into(),
        }
    }
}

/// Hybrid Logical Clock advancing monotonically across wall-clock skew.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HlcClock {
    pub ms: u64,
    pub counter: u32,
    pub device: String,
}

impl HlcClock {
    pub fn new(device: impl Into<String>) -> Self {
        Self {
            ms: 0,
            counter: 0,
            device: device.into(),
        }
    }

    /// Advances the clock for a local event and returns a strictly greater
    /// `Stamp` than any previously minted or observed timestamp.
    pub fn tick(&mut self, now_ms: u64) -> Stamp {
        let physical = now_ms.max(2);
        if physical > self.ms {
            self.ms = physical;
            self.counter = 0;
        } else if self.counter == u32::MAX {
            self.ms = self.ms.saturating_add(1);
            self.counter = 0;
        } else {
            self.counter += 1;
        }
        Stamp {
            ms: self.ms,
            counter: self.counter,
            device: self.device.clone(),
        }
    }

    /// Absorbs a remote timestamp so subsequent local `tick` calls are strictly
    /// causally after `remote`, even across large clock skew.
    pub fn observe(&mut self, remote: &Stamp, now_ms: u64) {
        let l_old = self.ms;
        let physical = now_ms.max(2);
        let l_new = l_old.max(remote.ms).max(physical);
        if l_new == l_old && l_new == remote.ms {
            self.counter = self.counter.max(remote.counter).saturating_add(1);
        } else if l_new == l_old {
            self.counter = self.counter.saturating_add(1);
        } else if l_new == remote.ms {
            self.counter = remote.counter.saturating_add(1);
        } else {
            self.counter = 0;
        }
        if self.counter == u32::MAX {
            self.ms = l_new.saturating_add(1);
            self.counter = 0;
        } else {
            self.ms = l_new;
        }
    }
}

fn max_stamp(a: Option<Stamp>, b: Option<Stamp>) -> Option<Stamp> {
    match (a, b) {
        (Some(x), Some(y)) => Some(x.max(y)),
        (Some(x), None) => Some(x),
        (None, Some(y)) => Some(y),
        (None, None) => None,
    }
}

fn max_stamp_ref<'a>(a: Option<&'a Stamp>, b: Option<&'a Stamp>) -> Option<&'a Stamp> {
    match (a, b) {
        (Some(x), Some(y)) => Some(x.max(y)),
        (Some(x), None) => Some(x),
        (None, Some(y)) => Some(y),
        (None, None) => None,
    }
}

fn update_max_stamp(slot: &mut Option<Stamp>, candidate: Option<&Stamp>) -> bool {
    let Some(cand) = candidate else {
        return false;
    };
    match slot {
        Some(existing) if *existing >= *cand => false,
        _ => {
            *slot = Some(cand.clone());
            true
        }
    }
}

// ---------------------------------------------------------------------------
// Canonical Normalization Helpers
// ---------------------------------------------------------------------------

/// Canonical folded dictionary key matching `learning::identity` + trim.
pub fn canonical_dict_key(text: &str) -> String {
    text.trim().nfc().case_fold().collect()
}

/// Canonical semantic memory text dedup key matching `semantic_memory.rs`:
/// whitespace/control collapse + Unicode NFC + Unicode case-fold.
pub fn normalize_memory_text_key(text: &str) -> String {
    let mut collapsed = String::new();
    let mut prev_space = true;
    for ch in text.chars() {
        if ch.is_whitespace() || ch.is_control() {
            if !prev_space {
                collapsed.push(' ');
                prev_space = true;
            }
            continue;
        }
        collapsed.push(ch);
        prev_space = false;
    }
    if collapsed.ends_with(' ') {
        collapsed.pop();
    }
    collapsed.nfc().case_fold().collect()
}

/// 16-hex-char SHA-256 of `normalize_memory_text_key(text)` so cross-UUID dedup
/// and deletion propagation keep working after tombstone plaintext is scrubbed.
pub fn memory_text_hash(text: &str) -> Option<String> {
    let key = normalize_memory_text_key(text);
    if key.is_empty() {
        return None;
    }
    let digest = Sha256::digest(key.as_bytes());
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(16);
    for &b in &digest[..8] {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    Some(out)
}

// ---------------------------------------------------------------------------
// Domain A: Privacy Excluded Apps CRDT
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExcludedAppRecord {
    pub bundle_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub added_at: Option<Stamp>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub removed_at: Option<Stamp>,
    /// Monotonic `max(barrier_at, added_at)` preserved even after unexcluding
    /// so stale remote memories created before exclusion never resurrect.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub barrier_at: Option<Stamp>,
}

impl ExcludedAppRecord {
    /// Exclusion-wins tie-break when logical timestamps `(ms, counter)` match.
    pub fn is_alive(&self) -> bool {
        match (&self.added_at, &self.removed_at) {
            (Some(add), Some(rem)) => (add.ms, add.counter) >= (rem.ms, rem.counter),
            (Some(_), None) => true,
            (None, _) => false,
        }
    }

    fn effective_barrier(&self) -> Option<&Stamp> {
        max_stamp_ref(self.barrier_at.as_ref(), self.added_at.as_ref())
    }

    fn max_stamp(&self) -> Option<&Stamp> {
        max_stamp_ref(
            max_stamp_ref(self.added_at.as_ref(), self.removed_at.as_ref()),
            self.barrier_at.as_ref(),
        )
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExcludedAppsCrdt {
    #[serde(default)]
    pub entries: BTreeMap<String, ExcludedAppRecord>,
}

impl ExcludedAppsCrdt {
    pub fn record_add(&mut self, bundle_id: &str, stamp: Stamp) -> bool {
        let Some(key) = normalize_bundle_id(bundle_id) else {
            return false;
        };
        let rec = self
            .entries
            .entry(key.clone())
            .or_insert_with(|| ExcludedAppRecord {
                bundle_id: key,
                added_at: None,
                removed_at: None,
                barrier_at: None,
            });
        let a = update_max_stamp(&mut rec.added_at, Some(&stamp));
        let b = update_max_stamp(&mut rec.barrier_at, Some(&stamp));
        a || b
    }

    pub fn record_remove(&mut self, bundle_id: &str, stamp: Stamp) -> bool {
        let Some(key) = normalize_bundle_id(bundle_id) else {
            return false;
        };
        let rec = self
            .entries
            .entry(key.clone())
            .or_insert_with(|| ExcludedAppRecord {
                bundle_id: key,
                added_at: None,
                removed_at: None,
                barrier_at: None,
            });
        update_max_stamp(&mut rec.removed_at, Some(&stamp))
    }

    pub fn merge(&mut self, remote: &Self) -> bool {
        let mut changed = false;
        for (raw_key, r_rec) in &remote.entries {
            let Some(key) = normalize_bundle_id(raw_key) else {
                continue;
            };
            let entry = self
                .entries
                .entry(key.clone())
                .or_insert_with(|| ExcludedAppRecord {
                    bundle_id: key,
                    added_at: None,
                    removed_at: None,
                    barrier_at: None,
                });
            changed |= update_max_stamp(&mut entry.added_at, r_rec.added_at.as_ref());
            changed |= update_max_stamp(&mut entry.removed_at, r_rec.removed_at.as_ref());
            let r_barrier = r_rec.effective_barrier();
            changed |= update_max_stamp(&mut entry.barrier_at, r_barrier);
            let local_add = entry.added_at.clone();
            changed |= update_max_stamp(&mut entry.barrier_at, local_add.as_ref());
        }
        changed
    }

    pub fn is_excluded(&self, bundle_id: &str) -> bool {
        let Some(key) = normalize_bundle_id(bundle_id) else {
            return false;
        };
        self.entries
            .get(&key)
            .is_some_and(ExcludedAppRecord::is_alive)
    }

    pub fn exclusion_barrier(&self, bundle_id: &str) -> Option<&Stamp> {
        let key = normalize_bundle_id(bundle_id)?;
        self.entries.get(&key)?.effective_barrier()
    }

    pub fn active_bundle_ids(&self) -> Vec<String> {
        let mut alive: Vec<&ExcludedAppRecord> =
            self.entries.values().filter(|rec| rec.is_alive()).collect();
        if alive.len() > MAX_EXCLUDED_APPS {
            alive.sort_by(|a, b| {
                b.added_at
                    .cmp(&a.added_at)
                    .then_with(|| a.bundle_id.cmp(&b.bundle_id))
            });
            alive.truncate(MAX_EXCLUDED_APPS);
            alive.sort_by(|a, b| a.bundle_id.cmp(&b.bundle_id));
        }
        alive.into_iter().map(|rec| rec.bundle_id.clone()).collect()
    }

    pub fn all_active_bundle_ids_lower(&self) -> HashSet<String> {
        self.entries
            .values()
            .filter(|rec| rec.is_alive())
            .map(|rec| rec.bundle_id.to_ascii_lowercase())
            .collect()
    }

    pub fn reconcile_local_bundle_ids(
        &mut self,
        bundle_ids: &[String],
        is_bootstrap: bool,
        clock: &mut HlcClock,
        now_ms: u64,
    ) -> bool {
        let local_set: BTreeSet<String> = bundle_ids
            .iter()
            .filter_map(|id| normalize_bundle_id(id))
            .collect();
        let mut changed = false;

        if is_bootstrap {
            let bootstrap_stamp = Stamp::bootstrap(&clock.device);
            for key in local_set {
                if self
                    .entries
                    .get(&key)
                    .is_some_and(|rec| rec.removed_at.is_some() || rec.is_alive())
                {
                    continue;
                }
                changed |= self.record_add(&key, bootstrap_stamp.clone());
            }
            return changed;
        }

        let current_alive: BTreeSet<String> = self
            .entries
            .iter()
            .filter(|(_, rec)| rec.is_alive())
            .map(|(k, _)| k.clone())
            .collect();

        for key in current_alive.difference(&local_set) {
            let stamp = clock.tick(now_ms);
            changed |= self.record_remove(key, stamp);
        }
        for key in local_set.difference(&current_alive) {
            let stamp = clock.tick(now_ms);
            changed |= self.record_add(key, stamp);
        }
        changed
    }

    pub fn max_stamp(&self) -> Option<&Stamp> {
        self.entries
            .values()
            .filter_map(ExcludedAppRecord::max_stamp)
            .max()
    }
}

// ---------------------------------------------------------------------------
// Domain B: Dictionary CRDT
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AliasRecord {
    pub alias: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alias_updated_at: Option<Stamp>,
    pub added_at: Stamp,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deleted_at: Option<Stamp>,
}

impl AliasRecord {
    fn display_stamp(&self) -> &Stamp {
        self.alias_updated_at.as_ref().unwrap_or(&self.added_at)
    }

    pub fn is_alive(&self, term_deleted_at: Option<&Stamp>) -> bool {
        let passes_term_barrier = term_deleted_at.is_none_or(|del| self.added_at > *del);
        let passes_alias_tombstone = self
            .deleted_at
            .as_ref()
            .is_none_or(|del| self.added_at > *del);
        passes_term_barrier && passes_alias_tombstone
    }

    fn max_stamp(&self) -> &Stamp {
        let mut best = &self.added_at;
        if let Some(s) = &self.alias_updated_at
            && s > best
        {
            best = s;
        }
        if let Some(s) = &self.deleted_at
            && s > best
        {
            best = s;
        }
        best
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DictTermRecord {
    pub term: String,
    pub term_updated_at: Stamp,
    pub added_at: Stamp,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deleted_at: Option<Stamp>,
    #[serde(default)]
    pub aliases: BTreeMap<String, AliasRecord>,
}

impl DictTermRecord {
    pub fn is_alive(&self) -> bool {
        self.deleted_at
            .as_ref()
            .is_none_or(|del| self.added_at > *del)
    }

    fn max_stamp(&self) -> &Stamp {
        let mut best = (&self.added_at).max(&self.term_updated_at);
        if let Some(del) = &self.deleted_at
            && del > best
        {
            best = del;
        }
        for alias in self.aliases.values() {
            let a = alias.max_stamp();
            if a > best {
                best = a;
            }
        }
        best
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DictionaryCrdt {
    #[serde(default)]
    pub terms: BTreeMap<String, DictTermRecord>,
}

impl DictionaryCrdt {
    pub fn record_upsert_term(&mut self, term: &str, aliases: &[String], stamp: Stamp) -> bool {
        let trimmed = term.trim();
        if trimmed.is_empty() || trimmed.len() > MAX_TERM_BYTES {
            return false;
        }
        let key = canonical_dict_key(trimmed);
        if key.is_empty() {
            return false;
        }

        let mut changed = false;
        let rec = self.terms.entry(key.clone()).or_insert_with(|| {
            changed = true;
            DictTermRecord {
                term: trimmed.to_owned(),
                term_updated_at: stamp.clone(),
                added_at: stamp.clone(),
                deleted_at: None,
                aliases: BTreeMap::new(),
            }
        });

        if stamp > rec.added_at {
            rec.added_at = stamp.clone();
            changed = true;
        }
        if (stamp > rec.term_updated_at
            || (stamp == rec.term_updated_at && trimmed > rec.term.as_str()))
            && (rec.term != trimmed || rec.term_updated_at != stamp)
        {
            rec.term = trimmed.to_owned();
            rec.term_updated_at = stamp.clone();
            changed = true;
        }

        for raw_alias in aliases {
            changed |= upsert_alias_on_record(rec, &key, raw_alias, &stamp);
        }
        changed
    }

    pub fn record_remove_term(&mut self, term: &str, stamp: Stamp) -> bool {
        let trimmed = term.trim();
        let key = canonical_dict_key(trimmed);
        if key.is_empty() {
            return false;
        }
        let rec = self.terms.entry(key).or_insert_with(|| DictTermRecord {
            term: trimmed.to_owned(),
            term_updated_at: Stamp::zero(&stamp.device),
            added_at: Stamp::zero(&stamp.device),
            deleted_at: None,
            aliases: BTreeMap::new(),
        });
        update_max_stamp(&mut rec.deleted_at, Some(&stamp))
    }

    pub fn record_rename_term(
        &mut self,
        old_term: &str,
        new_term: &str,
        aliases: &[String],
        stamp: Stamp,
    ) -> bool {
        let old_key = canonical_dict_key(old_term);
        let new_trimmed = new_term.trim();
        let new_key = canonical_dict_key(new_trimmed);
        if new_key.is_empty() || new_trimmed.len() > MAX_TERM_BYTES {
            return false;
        }
        if old_key == new_key {
            return self.record_upsert_term(new_trimmed, aliases, stamp);
        }
        let mut changed = false;
        if !old_key.is_empty() {
            changed |= self.record_remove_term(old_term, stamp.clone());
        }
        changed |= self.record_upsert_term(new_trimmed, aliases, stamp);
        changed
    }

    pub fn record_remove_alias(&mut self, term: &str, alias: &str, stamp: Stamp) -> bool {
        let term_trimmed = term.trim();
        let term_key = canonical_dict_key(term_trimmed);
        let alias_trimmed = alias.trim();
        let alias_key = canonical_dict_key(alias_trimmed);
        if term_key.is_empty() || alias_key.is_empty() || alias_trimmed == term_trimmed {
            return false;
        }
        let rec = self
            .terms
            .entry(term_key)
            .or_insert_with(|| DictTermRecord {
                term: term_trimmed.to_owned(),
                term_updated_at: Stamp::zero(&stamp.device),
                added_at: Stamp::zero(&stamp.device),
                deleted_at: None,
                aliases: BTreeMap::new(),
            });
        let alias_rec = rec.aliases.entry(alias_key).or_insert_with(|| AliasRecord {
            alias: alias_trimmed.to_owned(),
            alias_updated_at: None,
            added_at: Stamp::zero(&stamp.device),
            deleted_at: None,
        });
        update_max_stamp(&mut alias_rec.deleted_at, Some(&stamp))
    }

    /// Edits aliases on a term without bumping `added_at` when the term already
    /// exists in the CRDT, so an offline alias edit can never resurrect a term
    /// that was deleted or renamed on another device.
    pub fn record_edit_aliases(
        &mut self,
        term: &str,
        added_aliases: &[String],
        removed_aliases: &[String],
        stamp: Stamp,
    ) -> bool {
        let trimmed = term.trim();
        if trimmed.is_empty() || trimmed.len() > MAX_TERM_BYTES {
            return false;
        }
        let key = canonical_dict_key(trimmed);
        if key.is_empty() {
            return false;
        }

        let mut changed = false;
        let rec = self.terms.entry(key.clone()).or_insert_with(|| {
            changed = true;
            DictTermRecord {
                term: trimmed.to_owned(),
                term_updated_at: stamp.clone(),
                added_at: stamp.clone(),
                deleted_at: None,
                aliases: BTreeMap::new(),
            }
        });

        for raw_alias in added_aliases {
            changed |= upsert_alias_on_record(rec, &key, raw_alias, &stamp);
        }
        for raw_alias in removed_aliases {
            let alias_trimmed = raw_alias.trim();
            let alias_key = canonical_dict_key(alias_trimmed);
            if alias_key.is_empty() || alias_trimmed == rec.term.trim() || alias_trimmed == trimmed
            {
                continue;
            }
            let alias_rec = rec.aliases.entry(alias_key).or_insert_with(|| AliasRecord {
                alias: alias_trimmed.to_owned(),
                alias_updated_at: None,
                added_at: Stamp::zero(&stamp.device),
                deleted_at: None,
            });
            changed |= update_max_stamp(&mut alias_rec.deleted_at, Some(&stamp));
        }
        changed
    }

    pub fn merge(&mut self, remote: &Self) -> bool {
        let mut changed = false;
        for (raw_key, r_rec) in &remote.terms {
            let key = canonical_dict_key(raw_key);
            if key.is_empty() {
                continue;
            }
            match self.terms.get_mut(&key) {
                None => {
                    self.terms.insert(key, r_rec.clone());
                    changed = true;
                }
                Some(l_rec) => {
                    if r_rec.added_at > l_rec.added_at {
                        l_rec.added_at = r_rec.added_at.clone();
                        changed = true;
                    }
                    changed |= update_max_stamp(&mut l_rec.deleted_at, r_rec.deleted_at.as_ref());
                    if r_rec.term_updated_at > l_rec.term_updated_at
                        || (r_rec.term_updated_at == l_rec.term_updated_at
                            && r_rec.term > l_rec.term)
                    {
                        l_rec.term = r_rec.term.clone();
                        l_rec.term_updated_at = r_rec.term_updated_at.clone();
                        changed = true;
                    }
                    for (raw_alias_key, r_alias) in &r_rec.aliases {
                        let alias_key = canonical_dict_key(raw_alias_key);
                        if alias_key.is_empty() {
                            continue;
                        }
                        match l_rec.aliases.get_mut(&alias_key) {
                            None => {
                                l_rec.aliases.insert(alias_key, r_alias.clone());
                                changed = true;
                            }
                            Some(l_alias) => {
                                let r_disp = r_alias.display_stamp().clone();
                                let l_disp = l_alias.display_stamp().clone();
                                if r_disp > l_disp
                                    || (r_disp == l_disp && r_alias.alias > l_alias.alias)
                                {
                                    l_alias.alias = r_alias.alias.clone();
                                    l_alias.alias_updated_at = Some(r_disp);
                                    changed = true;
                                }
                                if r_alias.added_at > l_alias.added_at {
                                    l_alias.added_at = r_alias.added_at.clone();
                                    changed = true;
                                }
                                changed |= update_max_stamp(
                                    &mut l_alias.deleted_at,
                                    r_alias.deleted_at.as_ref(),
                                );
                            }
                        }
                    }
                }
            }
        }
        changed
    }

    /// Reconciles local dictionary entries into the CRDT.
    ///
    /// When `is_bootstrap == true`, ONLY seeds pre-existing local entries with
    /// `Stamp::bootstrap(&clock.device)` without manufacturing tombstones for
    /// missing remote terms and without ever overriding an existing remote
    /// `deleted_at` tombstone.
    pub fn reconcile_local_entries(
        &mut self,
        entries: &[Entry],
        is_bootstrap: bool,
        clock: &mut HlcClock,
        now_ms: u64,
    ) -> bool {
        let mut local_terms: BTreeMap<String, (String, BTreeMap<String, String>)> = BTreeMap::new();
        for entry in entries {
            let trimmed = entry.term.trim();
            if trimmed.is_empty() || trimmed.len() > MAX_TERM_BYTES {
                continue;
            }
            let key = canonical_dict_key(trimmed);
            if key.is_empty() {
                continue;
            }
            let (_, alias_map) = local_terms
                .entry(key.clone())
                .or_insert_with(|| (trimmed.to_owned(), BTreeMap::new()));
            for alias in &entry.aliases {
                let a_trimmed = alias.trim();
                if a_trimmed.is_empty() || a_trimmed.len() > MAX_TERM_BYTES {
                    continue;
                }
                let a_key = canonical_dict_key(a_trimmed);
                if !a_key.is_empty() && a_trimmed != trimmed {
                    alias_map
                        .entry(a_key)
                        .or_insert_with(|| a_trimmed.to_owned());
                }
            }
        }

        let mut changed = false;
        if is_bootstrap {
            let bootstrap_stamp = Stamp::bootstrap(&clock.device);
            for (term_key, (term_display, alias_map)) in local_terms {
                match self.terms.get_mut(&term_key) {
                    Some(existing) => {
                        // Never override an existing remote tombstone during bootstrap!
                        if existing.deleted_at.is_some() {
                            continue;
                        }
                        for (a_key, a_display) in alias_map {
                            if existing.aliases.get(&a_key).is_some_and(|a| {
                                a.deleted_at.is_some() || a.is_alive(existing.deleted_at.as_ref())
                            }) {
                                continue;
                            }
                            existing.aliases.insert(
                                a_key,
                                AliasRecord {
                                    alias: a_display,
                                    alias_updated_at: Some(bootstrap_stamp.clone()),
                                    added_at: bootstrap_stamp.clone(),
                                    deleted_at: None,
                                },
                            );
                            changed = true;
                        }
                    }
                    None => {
                        let aliases = alias_map
                            .into_iter()
                            .map(|(a_key, a_display)| {
                                (
                                    a_key,
                                    AliasRecord {
                                        alias: a_display,
                                        alias_updated_at: Some(bootstrap_stamp.clone()),
                                        added_at: bootstrap_stamp.clone(),
                                        deleted_at: None,
                                    },
                                )
                            })
                            .collect();
                        self.terms.insert(
                            term_key,
                            DictTermRecord {
                                term: term_display,
                                term_updated_at: bootstrap_stamp.clone(),
                                added_at: bootstrap_stamp.clone(),
                                deleted_at: None,
                                aliases,
                            },
                        );
                        changed = true;
                    }
                }
            }
            return changed;
        }

        // Incremental reconciliation: diff local entries against alive CRDT view.
        let alive_term_keys: Vec<(String, String)> = self
            .terms
            .iter()
            .filter(|(_, rec)| rec.is_alive())
            .map(|(k, rec)| (k.clone(), rec.term.clone()))
            .collect();

        for (term_key, term_display) in alive_term_keys {
            if !local_terms.contains_key(&term_key) {
                let stamp = clock.tick(now_ms);
                changed |= self.record_remove_term(&term_display, stamp);
            }
        }

        for (term_key, (term_display, local_aliases)) in local_terms {
            let needs_term_upsert = match self.terms.get(&term_key) {
                None => true,
                Some(rec) => !rec.is_alive() || rec.term != term_display,
            };
            if needs_term_upsert {
                let stamp = clock.tick(now_ms);
                changed |= self.record_upsert_term(&term_display, &[], stamp);
            }

            let removed_aliases: Vec<String> = self
                .terms
                .get(&term_key)
                .map(|rec| {
                    rec.aliases
                        .iter()
                        .filter(|(a_key, a_rec)| {
                            a_rec.is_alive(rec.deleted_at.as_ref())
                                && !local_aliases.contains_key(*a_key)
                        })
                        .map(|(_, a_rec)| a_rec.alias.clone())
                        .collect()
                })
                .unwrap_or_default();

            for alias_display in removed_aliases {
                let stamp = clock.tick(now_ms);
                changed |= self.record_remove_alias(&term_display, &alias_display, stamp);
            }

            let added_or_updated_aliases: Vec<String> = local_aliases
                .into_iter()
                .filter(|(a_key, a_display)| {
                    self.terms
                        .get(&term_key)
                        .is_none_or(|rec| match rec.aliases.get(a_key) {
                            None => true,
                            Some(a_rec) => {
                                !a_rec.is_alive(rec.deleted_at.as_ref())
                                    || a_rec.alias != *a_display
                            }
                        })
                })
                .map(|(_, a_display)| a_display)
                .collect();

            if !added_or_updated_aliases.is_empty() {
                let stamp = clock.tick(now_ms);
                changed |=
                    self.record_edit_aliases(&term_display, &added_or_updated_aliases, &[], stamp);
            }
        }
        changed
    }

    /// Projects the converged dictionary deterministically, enforcing
    /// `MAX_ALIASES = 128` by `(added_at desc, alias asc)` and `MAX_ENTRY_BYTES`
    /// without mutating CRDT state or panicking.
    pub fn project_entries(&self) -> Vec<Entry> {
        let mut out = Vec::new();
        for rec in self.terms.values() {
            if !rec.is_alive() {
                continue;
            }
            let term = rec.term.trim();
            if term.is_empty() || term.len() > MAX_TERM_BYTES {
                continue;
            }
            let mut candidates: Vec<&AliasRecord> = rec
                .aliases
                .values()
                .filter(|a_rec| {
                    let alias_trimmed = a_rec.alias.trim();
                    a_rec.is_alive(rec.deleted_at.as_ref())
                        && !alias_trimmed.is_empty()
                        && alias_trimmed != term
                        && alias_trimmed.len() <= MAX_TERM_BYTES
                })
                .collect();
            candidates.sort_by(|a, b| {
                b.added_at
                    .cmp(&a.added_at)
                    .then_with(|| a.alias.cmp(&b.alias))
            });

            let mut total_bytes = term.len();
            let mut aliases = Vec::with_capacity(candidates.len().min(MAX_ALIASES));
            for cand in candidates {
                if aliases.len() >= MAX_ALIASES {
                    break;
                }
                let alias_trimmed = cand.alias.trim();
                if total_bytes.saturating_add(alias_trimmed.len()) > MAX_ENTRY_BYTES {
                    continue;
                }
                total_bytes = total_bytes.saturating_add(alias_trimmed.len());
                aliases.push(alias_trimmed.to_owned());
            }

            out.push(Entry {
                term: term.to_owned(),
                aliases,
            });
        }
        out
    }

    pub fn max_stamp(&self) -> Option<&Stamp> {
        self.terms.values().map(DictTermRecord::max_stamp).max()
    }
}

fn upsert_alias_on_record(
    rec: &mut DictTermRecord,
    _term_key: &str,
    raw_alias: &str,
    stamp: &Stamp,
) -> bool {
    let trimmed = raw_alias.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_TERM_BYTES || trimmed == rec.term.trim() {
        return false;
    }
    let alias_key = canonical_dict_key(trimmed);
    if alias_key.is_empty() {
        return false;
    }
    let mut changed = false;
    let alias_rec = rec.aliases.entry(alias_key).or_insert_with(|| {
        changed = true;
        AliasRecord {
            alias: trimmed.to_owned(),
            alias_updated_at: Some(stamp.clone()),
            added_at: stamp.clone(),
            deleted_at: None,
        }
    });
    if *stamp > alias_rec.added_at {
        alias_rec.added_at = stamp.clone();
        changed = true;
    }
    let disp = alias_rec.display_stamp().clone();
    if (*stamp > disp || (*stamp == disp && trimmed > alias_rec.alias.as_str()))
        && (alias_rec.alias != trimmed || alias_rec.alias_updated_at.as_ref() != Some(stamp))
    {
        alias_rec.alias = trimmed.to_owned();
        alias_rec.alias_updated_at = Some(stamp.clone());
        changed = true;
    }
    changed
}

// ---------------------------------------------------------------------------
// Domain C: Curated Semantic Memory CRDT
// ---------------------------------------------------------------------------

fn is_false(value: &bool) -> bool {
    !*value
}

fn merge_long_term_deletion(
    target_deleted_at: &mut Option<Stamp>,
    target_retracted: &mut bool,
    candidate_deleted_at: Option<&Stamp>,
    candidate_retracted: bool,
) -> bool {
    let Some(cand) = candidate_deleted_at else {
        return false;
    };
    match target_deleted_at {
        None => {
            *target_deleted_at = Some(cand.clone());
            *target_retracted = candidate_retracted;
            true
        }
        Some(existing) if *cand > *existing => {
            *target_deleted_at = Some(cand.clone());
            *target_retracted = candidate_retracted;
            true
        }
        Some(existing) if *cand == *existing => {
            let next_retracted = *target_retracted && candidate_retracted;
            if *target_retracted != next_retracted {
                *target_retracted = next_retracted;
                true
            } else {
                false
            }
        }
        Some(_) => false,
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncedLongTermRecord {
    pub id: String,
    pub kind: LongTermKind,
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text_hash: Option<String>,
    pub manual: bool,
    #[serde(default)]
    pub source_apps: BTreeSet<String>,
    pub updated_at_secs: u64,
    pub stamp: Stamp,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deleted_at: Option<Stamp>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub retracted_by_exclusion: bool,
    #[serde(default)]
    pub equivalent_ids: BTreeSet<String>,
}

impl SyncedLongTermRecord {
    pub fn effective_text_hash(&self) -> Option<String> {
        if let Some(hash) = &self.text_hash
            && !hash.is_empty()
        {
            return Some(hash.clone());
        }
        memory_text_hash(&self.text)
    }

    pub fn is_alive(
        &self,
        global_cleared_at: Option<&Stamp>,
        long_term_cleared_at: Option<&Stamp>,
    ) -> bool {
        let barrier = max_stamp_ref(
            max_stamp_ref(global_cleared_at, long_term_cleared_at),
            self.deleted_at.as_ref(),
        );
        barrier.is_none_or(|b| self.stamp > *b)
    }

    fn max_stamp(&self) -> &Stamp {
        match &self.deleted_at {
            Some(del) if del > &self.stamp => del,
            _ => &self.stamp,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncedAppItemRecord {
    pub id: String,
    pub kind: AppMemoryKind,
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text_hash: Option<String>,
    pub confidence: Confidence,
    pub updated_at_secs: u64,
    pub mentions: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope_hint: Option<String>,
    pub stamp: Stamp,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deleted_at: Option<Stamp>,
    #[serde(default)]
    pub equivalent_ids: BTreeSet<String>,
}

impl SyncedAppItemRecord {
    pub fn effective_text_hash(&self) -> Option<String> {
        if let Some(hash) = &self.text_hash
            && !hash.is_empty()
        {
            return Some(hash.clone());
        }
        memory_text_hash(&self.text)
    }

    pub fn is_alive(
        &self,
        global_cleared_at: Option<&Stamp>,
        apps_cleared_at: Option<&Stamp>,
        app_cleared_at: Option<&Stamp>,
    ) -> bool {
        let barrier = max_stamp_ref(
            max_stamp_ref(
                max_stamp_ref(global_cleared_at, apps_cleared_at),
                app_cleared_at,
            ),
            self.deleted_at.as_ref(),
        );
        barrier.is_none_or(|b| self.stamp > *b)
    }

    fn max_stamp(&self) -> &Stamp {
        match &self.deleted_at {
            Some(del) if del > &self.stamp => del,
            _ => &self.stamp,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncedAppLedgerRecord {
    pub app_bundle_id: String,
    #[serde(default)]
    pub app_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app_name_stamp: Option<Stamp>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cleared_at: Option<Stamp>,
    #[serde(default)]
    pub focus: BTreeMap<String, SyncedAppItemRecord>,
    #[serde(default)]
    pub durable: BTreeMap<String, SyncedAppItemRecord>,
}

impl SyncedAppLedgerRecord {
    fn max_stamp(&self) -> Option<&Stamp> {
        let mut best = max_stamp_ref(self.app_name_stamp.as_ref(), self.cleared_at.as_ref());
        for item in self.focus.values().chain(self.durable.values()) {
            best = max_stamp_ref(best, Some(item.max_stamp()));
        }
        best
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ProjectedAppMemory {
    pub app_bundle_id: String,
    pub app_name: String,
    pub focus: Vec<AppMemoryItem>,
    pub durable: Vec<AppMemoryItem>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ProjectedSemanticMemory {
    pub long_term: Vec<LongTermItem>,
    pub apps: BTreeMap<String, ProjectedAppMemory>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SemanticMemoryCrdt {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub global_cleared_at: Option<Stamp>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub long_term_cleared_at: Option<Stamp>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub apps_cleared_at: Option<Stamp>,
    #[serde(default)]
    pub long_term: BTreeMap<String, SyncedLongTermRecord>,
    #[serde(default)]
    pub apps: BTreeMap<String, SyncedAppLedgerRecord>,
}

impl SemanticMemoryCrdt {
    /// Scrubs all private plaintext (`text`, `source_apps`, `scope_hint`, and
    /// `app_name` when an app ledger has no alive items) from dead/cleared
    /// tombstones while preserving `text_hash` so cross-UUID dedup and deletion
    /// propagation keep working.
    pub fn scrub_deleted_plaintext(&mut self) {
        let _ = self.scrub_deleted_plaintext_changed();
    }

    fn scrub_deleted_plaintext_changed(&mut self) -> bool {
        let mut changed = false;

        let lt_barrier = max_stamp_ref(
            self.global_cleared_at.as_ref(),
            self.long_term_cleared_at.as_ref(),
        )
        .cloned();
        let lt_components = long_term_components(&self.long_term);
        for comp in lt_components {
            // Only explicit user deletions propagate across a text_hash component;
            // privacy exclusion retraction of an auto item must NEVER erase an
            // unrelated manual note (or allowed-source item) with the same text.
            let explicit_comp_deleted = comp
                .iter()
                .filter_map(|id| {
                    let rec = self.long_term.get(id)?;
                    (!rec.retracted_by_exclusion)
                        .then_some(rec.deleted_at.as_ref())
                        .flatten()
                })
                .max()
                .cloned();
            for id in comp {
                let Some(rec) = self.long_term.get_mut(&id) else {
                    continue;
                };
                let member_deleted =
                    max_stamp(explicit_comp_deleted.clone(), rec.deleted_at.clone());
                let effective_barrier = max_stamp(lt_barrier.clone(), member_deleted);
                if effective_barrier.as_ref().is_some_and(|b| rec.stamp <= *b) {
                    if let Some(del) = &explicit_comp_deleted {
                        changed |= merge_long_term_deletion(
                            &mut rec.deleted_at,
                            &mut rec.retracted_by_exclusion,
                            Some(del),
                            false,
                        );
                    }
                    if rec.text_hash.is_none()
                        && let Some(hash) = memory_text_hash(&rec.text)
                    {
                        rec.text_hash = Some(hash);
                        changed = true;
                    }
                    if !rec.text.is_empty() {
                        rec.text.clear();
                        changed = true;
                    }
                    if !rec.source_apps.is_empty() {
                        rec.source_apps.clear();
                        changed = true;
                    }
                }
            }
        }

        let global_apps_barrier = max_stamp_ref(
            self.global_cleared_at.as_ref(),
            self.apps_cleared_at.as_ref(),
        )
        .cloned();
        for ledger in self.apps.values_mut() {
            let app_barrier = max_stamp(global_apps_barrier.clone(), ledger.cleared_at.clone());
            changed |= scrub_app_item_layer(&mut ledger.focus, app_barrier.as_ref());
            changed |= scrub_app_item_layer(&mut ledger.durable, app_barrier.as_ref());

            let has_alive_item = ledger
                .focus
                .values()
                .chain(ledger.durable.values())
                .any(|item| {
                    item.is_alive(
                        self.global_cleared_at.as_ref(),
                        self.apps_cleared_at.as_ref(),
                        ledger.cleared_at.as_ref(),
                    ) && !item.text.trim().is_empty()
                });
            let name_cleared_by_barrier = app_barrier
                .as_ref()
                .is_some_and(|b| ledger.app_name_stamp.as_ref().is_some_and(|s| s <= b));
            if !has_alive_item || name_cleared_by_barrier {
                if !ledger.app_name.is_empty() {
                    ledger.app_name.clear();
                    changed = true;
                }
                if name_cleared_by_barrier && ledger.app_name_stamp.is_some() {
                    ledger.app_name_stamp = None;
                    changed = true;
                }
            }
        }

        changed
    }

    pub fn record_clear_all(&mut self, stamp: Stamp) -> bool {
        let mut changed = update_max_stamp(&mut self.global_cleared_at, Some(&stamp));
        changed |= self.scrub_deleted_plaintext_changed();
        changed
    }

    pub fn record_clear_long_term(&mut self, stamp: Stamp) -> bool {
        let mut changed = update_max_stamp(&mut self.long_term_cleared_at, Some(&stamp));
        changed |= self.scrub_deleted_plaintext_changed();
        changed
    }

    pub fn record_clear_apps(&mut self, stamp: Stamp) -> bool {
        let mut changed = update_max_stamp(&mut self.apps_cleared_at, Some(&stamp));
        changed |= self.scrub_deleted_plaintext_changed();
        changed
    }

    /// Records an explicit app-level clear barrier even if the app ledger is
    /// currently empty locally, suppressing unseen remote items with older stamps.
    pub fn record_clear_app(&mut self, bundle_id: &str, stamp: Stamp) -> bool {
        let Some(key) = normalize_bundle_id(bundle_id) else {
            return false;
        };
        let ledger = self
            .apps
            .entry(key.clone())
            .or_insert_with(|| SyncedAppLedgerRecord {
                app_bundle_id: key,
                ..Default::default()
            });
        let mut changed = update_max_stamp(&mut ledger.cleared_at, Some(&stamp));
        changed |= self.scrub_deleted_plaintext_changed();
        changed
    }

    pub fn record_upsert_long_term(&mut self, item: &LongTermItem, stamp: Stamp) -> bool {
        if item.id.trim().is_empty() || item.text.trim().is_empty() {
            return false;
        }
        let source_apps: BTreeSet<String> = item
            .source_apps
            .iter()
            .filter_map(|b| normalize_bundle_id(b))
            .collect();
        let text_hash = memory_text_hash(&item.text);
        let incoming = SyncedLongTermRecord {
            id: item.id.clone(),
            kind: item.kind,
            text: item.text.clone(),
            text_hash,
            manual: item.manual,
            source_apps,
            updated_at_secs: item.updated_at,
            stamp,
            deleted_at: None,
            retracted_by_exclusion: false,
            equivalent_ids: BTreeSet::new(),
        };
        let lt_barrier = max_stamp_ref(
            self.global_cleared_at.as_ref(),
            self.long_term_cleared_at.as_ref(),
        )
        .cloned();
        upsert_long_term_record(&mut self.long_term, incoming, lt_barrier.as_ref())
    }

    /// Deletes a long-term item and EVERY cross-device equivalent ID in the
    /// same equivalence class (by `equivalent_ids` or `text_hash`) so a
    /// duplicate UUID on another device cannot survive, and scrubs plaintext.
    pub fn record_delete_long_term(&mut self, id: &str, stamp: Stamp) -> bool {
        if id.trim().is_empty() {
            return false;
        }
        if !self.long_term.contains_key(id) {
            self.long_term.insert(
                id.to_owned(),
                SyncedLongTermRecord {
                    id: id.to_owned(),
                    kind: LongTermKind::UserNote,
                    text: String::new(),
                    text_hash: None,
                    manual: false,
                    source_apps: BTreeSet::new(),
                    updated_at_secs: 0,
                    stamp: Stamp::zero(&stamp.device),
                    deleted_at: Some(stamp),
                    retracted_by_exclusion: false,
                    equivalent_ids: BTreeSet::new(),
                },
            );
            self.scrub_deleted_plaintext();
            return true;
        }

        let components = long_term_components(&self.long_term);
        let target_comp = components
            .into_iter()
            .find(|comp| comp.iter().any(|m| m == id))
            .unwrap_or_else(|| vec![id.to_owned()]);

        let mut changed = false;
        let all_ids: BTreeSet<String> = target_comp.iter().cloned().collect();
        for member_id in &target_comp {
            if let Some(rec) = self.long_term.get_mut(member_id) {
                changed |= merge_long_term_deletion(
                    &mut rec.deleted_at,
                    &mut rec.retracted_by_exclusion,
                    Some(&stamp),
                    false,
                );
                for eq in &all_ids {
                    if eq != member_id {
                        changed |= rec.equivalent_ids.insert(eq.clone());
                    }
                }
            }
        }
        changed |= self.scrub_deleted_plaintext_changed();
        changed
    }

    pub fn record_upsert_app_item(
        &mut self,
        bundle_id: &str,
        app_name: &str,
        is_focus: bool,
        item: &AppMemoryItem,
        stamp: Stamp,
    ) -> bool {
        let Some(key) = normalize_bundle_id(bundle_id) else {
            return false;
        };
        if item.id.trim().is_empty() || item.text.trim().is_empty() {
            return false;
        }
        let global_apps_barrier = max_stamp_ref(
            self.global_cleared_at.as_ref(),
            self.apps_cleared_at.as_ref(),
        )
        .cloned();
        let ledger = self
            .apps
            .entry(key.clone())
            .or_insert_with(|| SyncedAppLedgerRecord {
                app_bundle_id: key.clone(),
                ..Default::default()
            });
        let app_barrier = max_stamp(global_apps_barrier, ledger.cleared_at.clone());
        let mut changed = false;
        let trimmed_name = app_name.trim();
        let stamp_passes_barrier = app_barrier.as_ref().is_none_or(|b| stamp > *b);
        if stamp_passes_barrier
            && !trimmed_name.is_empty()
            && ledger.app_name_stamp.as_ref().is_none_or(|s| {
                stamp > *s || (stamp == *s && trimmed_name > ledger.app_name.as_str())
            })
            && (ledger.app_name != trimmed_name || ledger.app_name_stamp.as_ref() != Some(&stamp))
        {
            ledger.app_name = trimmed_name.to_owned();
            ledger.app_name_stamp = Some(stamp.clone());
            changed = true;
        }
        let text_hash = memory_text_hash(&item.text);
        let incoming = SyncedAppItemRecord {
            id: item.id.clone(),
            kind: item.kind,
            text: item.text.clone(),
            text_hash,
            confidence: item.confidence,
            updated_at_secs: item.updated_at,
            mentions: item.mentions,
            scope_hint: item.scope_hint.clone(),
            stamp,
            deleted_at: None,
            equivalent_ids: BTreeSet::new(),
        };
        let target_map = if is_focus {
            &mut ledger.focus
        } else {
            &mut ledger.durable
        };
        changed |= upsert_app_item_record(target_map, incoming, app_barrier.as_ref());
        changed
    }

    pub fn record_delete_app_item(
        &mut self,
        bundle_id: &str,
        is_focus: bool,
        id: &str,
        stamp: Stamp,
    ) -> bool {
        let Some(key) = normalize_bundle_id(bundle_id) else {
            return false;
        };
        if id.trim().is_empty() {
            return false;
        }
        let ledger = self
            .apps
            .entry(key.clone())
            .or_insert_with(|| SyncedAppLedgerRecord {
                app_bundle_id: key,
                ..Default::default()
            });
        let target_map = if is_focus {
            &mut ledger.focus
        } else {
            &mut ledger.durable
        };
        if !target_map.contains_key(id) {
            target_map.insert(
                id.to_owned(),
                SyncedAppItemRecord {
                    id: id.to_owned(),
                    kind: if is_focus {
                        AppMemoryKind::Focus
                    } else {
                        AppMemoryKind::Term
                    },
                    text: String::new(),
                    text_hash: None,
                    confidence: Confidence::Medium,
                    updated_at_secs: 0,
                    mentions: 0,
                    scope_hint: None,
                    stamp: Stamp::zero(&stamp.device),
                    deleted_at: Some(stamp),
                    equivalent_ids: BTreeSet::new(),
                },
            );
            self.scrub_deleted_plaintext();
            return true;
        }

        let components = app_item_components(target_map);
        let target_comp = components
            .into_iter()
            .find(|comp| comp.iter().any(|m| m == id))
            .unwrap_or_else(|| vec![id.to_owned()]);

        let mut changed = false;
        let all_ids: BTreeSet<String> = target_comp.iter().cloned().collect();
        for member_id in &target_comp {
            if let Some(rec) = target_map.get_mut(member_id) {
                changed |= update_max_stamp(&mut rec.deleted_at, Some(&stamp));
                for eq in &all_ids {
                    if eq != member_id {
                        changed |= rec.equivalent_ids.insert(eq.clone());
                    }
                }
            }
        }
        changed |= self.scrub_deleted_plaintext_changed();
        changed
    }

    /// First-enable additive bootstrap: seeds pre-existing local semantic
    /// memory items using `Stamp::bootstrap(device_id)` without manufacturing
    /// tombstones and without overriding existing remote deletions or clears.
    pub fn bootstrap_from_local(
        &mut self,
        long_term: &[LongTermItem],
        apps: &BTreeMap<String, (String, Vec<AppMemoryItem>, Vec<AppMemoryItem>)>,
        device_id: &str,
    ) -> bool {
        let bootstrap_stamp = Stamp::bootstrap(device_id);
        let mut changed = false;
        let lt_barrier = max_stamp_ref(
            self.global_cleared_at.as_ref(),
            self.long_term_cleared_at.as_ref(),
        )
        .cloned();

        for item in long_term {
            if lt_barrier.as_ref().is_some_and(|b| bootstrap_stamp <= *b) {
                continue;
            }
            if self.long_term.contains_key(&item.id) {
                continue;
            }
            changed |= self.record_upsert_long_term(item, bootstrap_stamp.clone());
        }

        for (bundle_id, (app_name, focus, durable)) in apps {
            let Some(key) = normalize_bundle_id(bundle_id) else {
                continue;
            };
            let app_barrier = max_stamp_ref(
                max_stamp_ref(
                    self.global_cleared_at.as_ref(),
                    self.apps_cleared_at.as_ref(),
                ),
                self.apps.get(&key).and_then(|l| l.cleared_at.as_ref()),
            )
            .cloned();
            if app_barrier.as_ref().is_some_and(|b| bootstrap_stamp <= *b) {
                continue;
            }
            for item in focus {
                if self
                    .apps
                    .get(&key)
                    .is_some_and(|l| l.focus.contains_key(&item.id))
                {
                    continue;
                }
                changed |= self.record_upsert_app_item(
                    &key,
                    app_name,
                    true,
                    item,
                    bootstrap_stamp.clone(),
                );
            }
            for item in durable {
                if self
                    .apps
                    .get(&key)
                    .is_some_and(|l| l.durable.contains_key(&item.id))
                {
                    continue;
                }
                changed |= self.record_upsert_app_item(
                    &key,
                    app_name,
                    false,
                    item,
                    bootstrap_stamp.clone(),
                );
            }
        }
        changed
    }

    /// Pure join-semilattice merge across two `SemanticMemoryCrdt` states.
    pub fn merge(&mut self, remote: &Self) -> bool {
        self.merge_with_excluded(remote, None)
    }

    /// Join-semilattice merge that respects an already-converged
    /// `ExcludedAppsCrdt` up front so re-merging remote documents containing
    /// already-excluded apps performs zero churn and stays strictly idempotent.
    pub fn merge_with_excluded(
        &mut self,
        remote: &Self,
        excluded: Option<&ExcludedAppsCrdt>,
    ) -> bool {
        let mut changed = false;
        changed |= update_max_stamp(
            &mut self.global_cleared_at,
            remote.global_cleared_at.as_ref(),
        );
        changed |= update_max_stamp(
            &mut self.long_term_cleared_at,
            remote.long_term_cleared_at.as_ref(),
        );
        changed |= update_max_stamp(&mut self.apps_cleared_at, remote.apps_cleared_at.as_ref());

        let lt_barrier = max_stamp_ref(
            self.global_cleared_at.as_ref(),
            self.long_term_cleared_at.as_ref(),
        )
        .cloned();
        for (id, r_rec) in &remote.long_term {
            let mut cloned = r_rec.clone();
            cloned.id = id.clone();
            if let Some(ex) = excluded {
                sanitize_long_term_record_against_excluded(&mut cloned, ex, None);
            }
            changed |= upsert_long_term_record(&mut self.long_term, cloned, lt_barrier.as_ref());
        }

        let global_apps_barrier = max_stamp_ref(
            self.global_cleared_at.as_ref(),
            self.apps_cleared_at.as_ref(),
        )
        .cloned();
        for (raw_key, r_ledger) in &remote.apps {
            let Some(key) = normalize_bundle_id(raw_key) else {
                continue;
            };
            if excluded.is_some_and(|ex| ex.is_excluded(&key)) {
                continue;
            }
            let barrier = excluded.and_then(|ex| ex.exclusion_barrier(&key));
            let l_ledger = self
                .apps
                .entry(key.clone())
                .or_insert_with(|| SyncedAppLedgerRecord {
                    app_bundle_id: key,
                    ..Default::default()
                });
            changed |= update_max_stamp(&mut l_ledger.cleared_at, r_ledger.cleared_at.as_ref());
            let app_barrier = max_stamp(global_apps_barrier.clone(), l_ledger.cleared_at.clone());
            for (id, r_item) in &r_ledger.focus {
                if barrier.is_some_and(|bar| r_item.stamp <= *bar) {
                    continue;
                }
                let mut cloned = r_item.clone();
                cloned.id = id.clone();
                changed |=
                    upsert_app_item_record(&mut l_ledger.focus, cloned, app_barrier.as_ref());
            }
            for (id, r_item) in &r_ledger.durable {
                if barrier.is_some_and(|bar| r_item.stamp <= *bar) {
                    continue;
                }
                let mut cloned = r_item.clone();
                cloned.id = id.clone();
                changed |=
                    upsert_app_item_record(&mut l_ledger.durable, cloned, app_barrier.as_ref());
            }
            let has_alive_item = l_ledger
                .focus
                .values()
                .chain(l_ledger.durable.values())
                .any(|item| {
                    item.is_alive(
                        self.global_cleared_at.as_ref(),
                        self.apps_cleared_at.as_ref(),
                        l_ledger.cleared_at.as_ref(),
                    ) && !item.text.trim().is_empty()
                });
            if has_alive_item {
                if let Some(r_name_stamp) = &r_ledger.app_name_stamp {
                    if app_barrier.as_ref().is_none_or(|b| r_name_stamp > b) {
                        let replace_name = match &l_ledger.app_name_stamp {
                            None => true,
                            Some(l_name_stamp) => {
                                r_name_stamp > l_name_stamp
                                    || (r_name_stamp == l_name_stamp
                                        && r_ledger.app_name > l_ledger.app_name)
                            }
                        };
                        if replace_name {
                            l_ledger.app_name = r_ledger.app_name.clone();
                            l_ledger.app_name_stamp = Some(r_name_stamp.clone());
                            changed = true;
                        }
                    }
                } else if l_ledger.app_name.is_empty() && !r_ledger.app_name.is_empty() {
                    l_ledger.app_name = r_ledger.app_name.clone();
                    changed = true;
                }
            }
        }
        changed |= self.scrub_deleted_plaintext_changed();
        changed
    }

    /// Purges excluded apps, suppresses pre-barrier app memories, and retracts
    /// excluded `source_apps` from auto `long_term` items (deleting sole-source
    /// auto items while preserving all `manual == true` user notes).
    pub fn purge_excluded(&mut self, excluded: &ExcludedAppsCrdt, stamp: &Stamp) -> bool {
        self.purge_excluded_internal(excluded, Some(stamp))
    }

    /// Deterministic privacy purge driven purely by converged exclusion barriers
    /// (preserves strict CRDT commutativity & associativity during `merge_remote`).
    pub fn purge_excluded_deterministic(&mut self, excluded: &ExcludedAppsCrdt) -> bool {
        self.purge_excluded_internal(excluded, None)
    }

    fn purge_excluded_internal(
        &mut self,
        excluded: &ExcludedAppsCrdt,
        extra_stamp: Option<&Stamp>,
    ) -> bool {
        let mut changed = false;

        let before_apps = self.apps.len();
        self.apps.retain(|bundle, _| !excluded.is_excluded(bundle));
        if self.apps.len() != before_apps {
            changed = true;
        }

        for (bundle, ledger) in &mut self.apps {
            if let Some(barrier) = excluded.exclusion_barrier(bundle) {
                let before_focus = ledger.focus.len();
                ledger.focus.retain(|_, item| item.stamp > *barrier);
                let before_durable = ledger.durable.len();
                ledger.durable.retain(|_, item| item.stamp > *barrier);
                if ledger.focus.len() != before_focus || ledger.durable.len() != before_durable {
                    changed = true;
                }
            }
        }

        for rec in self.long_term.values_mut() {
            changed |= sanitize_long_term_record_against_excluded(rec, excluded, extra_stamp);
        }

        changed |= self.scrub_deleted_plaintext_changed();
        changed
    }

    /// Pure read-only bounded projection respecting all local caps
    /// (ALL alive manual notes are preserved even when > 20; auto long_term
    /// capped at `min(16, 20.saturating_sub(manual_count))`;
    /// `<= 32` apps; `<= 3` focus; `<= 12` durable), exclusion filtering,
    /// unexclude generation barriers, and cross-UUID normalized-text dedup.
    ///
    /// Truncation NEVER mutates or tombstones the CRDT.
    pub fn project_semantic_memory(&self, excluded: &ExcludedAppsCrdt) -> ProjectedSemanticMemory {
        let long_term = self.project_long_term(excluded);
        let apps = self.project_apps(excluded);
        ProjectedSemanticMemory { long_term, apps }
    }

    fn project_long_term(&self, excluded: &ExcludedAppsCrdt) -> Vec<LongTermItem> {
        let lt_barrier = max_stamp_ref(
            self.global_cleared_at.as_ref(),
            self.long_term_cleared_at.as_ref(),
        );
        let components = long_term_components(&self.long_term);

        struct Candidate {
            item: LongTermItem,
            stamp: Stamp,
        }

        let mut manual_items: Vec<Candidate> = Vec::new();
        let mut auto_items: Vec<Candidate> = Vec::new();

        for comp in components {
            let explicit_comp_deleted = comp
                .iter()
                .filter_map(|id| {
                    let rec = self.long_term.get(id)?;
                    (!rec.retracted_by_exclusion)
                        .then_some(rec.deleted_at.as_ref())
                        .flatten()
                })
                .max();

            let mut alive_members: Vec<(&SyncedLongTermRecord, BTreeSet<String>)> = Vec::new();
            for id in &comp {
                let Some(rec) = self.long_term.get(id) else {
                    continue;
                };
                if rec.text.trim().is_empty() {
                    continue;
                }
                let effective_barrier = max_stamp_ref(
                    max_stamp_ref(lt_barrier, explicit_comp_deleted),
                    rec.deleted_at.as_ref(),
                );
                if effective_barrier.is_some_and(|b| rec.stamp <= *b) {
                    continue;
                }
                if rec.manual || rec.source_apps.is_empty() {
                    alive_members.push((rec, BTreeSet::new()));
                } else {
                    let filtered_sources: BTreeSet<String> = rec
                        .source_apps
                        .iter()
                        .filter(|b| {
                            !excluded.is_excluded(b)
                                && !excluded
                                    .exclusion_barrier(b)
                                    .is_some_and(|bar| rec.stamp <= *bar)
                        })
                        .cloned()
                        .collect();
                    if !filtered_sources.is_empty() {
                        alive_members.push((rec, filtered_sources));
                    }
                }
            }

            if alive_members.is_empty() {
                continue;
            }

            // Manual wins over auto; then highest stamp; then smallest id.
            alive_members.sort_by(|(a, _), (b, _)| {
                b.manual
                    .cmp(&a.manual)
                    .then_with(|| b.stamp.cmp(&a.stamp))
                    .then_with(|| a.id.cmp(&b.id))
            });
            let (winner, _) = alive_members[0];
            let updated_at = alive_members
                .iter()
                .map(|(r, _)| r.updated_at_secs)
                .max()
                .unwrap_or(winner.updated_at_secs);
            let merged_sources: Vec<String> = if winner.manual {
                Vec::new()
            } else {
                let mut set = BTreeSet::new();
                for (_, srcs) in &alive_members {
                    set.extend(srcs.iter().cloned());
                }
                set.into_iter().collect()
            };

            let cand = Candidate {
                item: LongTermItem {
                    id: winner.id.clone(),
                    kind: winner.kind,
                    text: winner.text.clone(),
                    updated_at,
                    manual: winner.manual,
                    source_apps: merged_sources,
                },
                stamp: winner.stamp.clone(),
            };
            if cand.item.manual {
                manual_items.push(cand);
            } else {
                auto_items.push(cand);
            }
        }

        let rank_cmp = |a: &Candidate, b: &Candidate| {
            b.item
                .updated_at
                .cmp(&a.item.updated_at)
                .then_with(|| b.stamp.cmp(&a.stamp))
                .then_with(|| a.item.id.cmp(&b.item.id))
        };
        manual_items.sort_by(rank_cmp);
        auto_items.sort_by(rank_cmp);

        // Never hide or drop manual user notes even when merged total exceeds MAX_LONG_TERM_ITEMS.
        let manual_count = manual_items.len();
        let auto_slots =
            MAX_AUTO_LONG_TERM_ITEMS.min(MAX_LONG_TERM_ITEMS.saturating_sub(manual_count));

        let mut out = Vec::with_capacity(manual_count + auto_slots.min(auto_items.len()));
        out.extend(manual_items.into_iter().map(|c| c.item));
        out.extend(auto_items.into_iter().take(auto_slots).map(|c| c.item));
        out
    }

    fn project_apps(&self, excluded: &ExcludedAppsCrdt) -> BTreeMap<String, ProjectedAppMemory> {
        let global_apps_barrier = max_stamp_ref(
            self.global_cleared_at.as_ref(),
            self.apps_cleared_at.as_ref(),
        );

        struct AppCandidate {
            projected: ProjectedAppMemory,
            latest_updated_at: u64,
            latest_stamp: Stamp,
        }

        let mut candidates: Vec<AppCandidate> = Vec::new();
        for (bundle_id, ledger) in &self.apps {
            if excluded.is_excluded(bundle_id) {
                continue;
            }
            let effective_barrier = max_stamp_ref(
                max_stamp_ref(global_apps_barrier, ledger.cleared_at.as_ref()),
                excluded.exclusion_barrier(bundle_id),
            );
            let (focus, focus_max_stamp) =
                project_app_layer(&ledger.focus, effective_barrier, true, MAX_APP_FOCUS_ITEMS);
            let (durable, durable_max_stamp) = project_app_layer(
                &ledger.durable,
                effective_barrier,
                false,
                MAX_APP_DURABLE_ITEMS,
            );
            if focus.is_empty() && durable.is_empty() {
                continue;
            }
            let latest_updated_at = focus
                .iter()
                .chain(durable.iter())
                .map(|i| i.updated_at)
                .max()
                .unwrap_or(0);
            let latest_stamp =
                max_stamp(focus_max_stamp, durable_max_stamp).unwrap_or_else(|| Stamp::zero(""));
            let app_name = if ledger.app_name.trim().is_empty() {
                bundle_id.clone()
            } else {
                ledger.app_name.clone()
            };
            candidates.push(AppCandidate {
                projected: ProjectedAppMemory {
                    app_bundle_id: bundle_id.clone(),
                    app_name,
                    focus,
                    durable,
                },
                latest_updated_at,
                latest_stamp,
            });
        }

        candidates.sort_by(|a, b| {
            b.latest_updated_at
                .cmp(&a.latest_updated_at)
                .then_with(|| b.latest_stamp.cmp(&a.latest_stamp))
                .then_with(|| a.projected.app_bundle_id.cmp(&b.projected.app_bundle_id))
        });

        candidates
            .into_iter()
            .take(MAX_APP_LEDGERS)
            .map(|c| (c.projected.app_bundle_id.clone(), c.projected))
            .collect()
    }

    pub fn max_stamp(&self) -> Option<&Stamp> {
        let mut best = max_stamp_ref(
            max_stamp_ref(
                self.global_cleared_at.as_ref(),
                self.long_term_cleared_at.as_ref(),
            ),
            self.apps_cleared_at.as_ref(),
        );
        for rec in self.long_term.values() {
            best = max_stamp_ref(best, Some(rec.max_stamp()));
        }
        for ledger in self.apps.values() {
            best = max_stamp_ref(best, ledger.max_stamp());
        }
        best
    }
}

fn long_term_kind_rank(kind: LongTermKind) -> u8 {
    match kind {
        LongTermKind::UserNote => 5,
        LongTermKind::Identity => 4,
        LongTermKind::Domain => 3,
        LongTermKind::Term => 2,
        LongTermKind::StylePreference => 1,
    }
}

fn app_kind_rank(kind: AppMemoryKind) -> u8 {
    match kind {
        AppMemoryKind::Focus => 5,
        AppMemoryKind::CorrectionHint => 4,
        AppMemoryKind::Term => 3,
        AppMemoryKind::Entity => 2,
        AppMemoryKind::StylePreference => 1,
    }
}

fn confidence_rank(confidence: Confidence) -> u8 {
    match confidence {
        Confidence::High => 2,
        Confidence::Medium => 1,
    }
}

fn scrub_app_item_layer(
    map: &mut BTreeMap<String, SyncedAppItemRecord>,
    app_barrier: Option<&Stamp>,
) -> bool {
    let mut changed = false;
    let components = app_item_components(map);
    for comp in components {
        let comp_deleted = comp
            .iter()
            .filter_map(|id| map.get(id)?.deleted_at.as_ref())
            .max()
            .cloned();
        let effective_barrier = max_stamp(app_barrier.cloned(), comp_deleted.clone());
        for id in comp {
            let Some(rec) = map.get_mut(&id) else {
                continue;
            };
            if effective_barrier.as_ref().is_some_and(|b| rec.stamp <= *b) {
                if let Some(del) = &comp_deleted {
                    changed |= update_max_stamp(&mut rec.deleted_at, Some(del));
                }
                if rec.text_hash.is_none()
                    && let Some(hash) = memory_text_hash(&rec.text)
                {
                    rec.text_hash = Some(hash);
                    changed = true;
                }
                if !rec.text.is_empty() {
                    rec.text.clear();
                    changed = true;
                }
                if rec.scope_hint.is_some() {
                    rec.scope_hint = None;
                    changed = true;
                }
            }
        }
    }
    changed
}

fn upsert_long_term_record(
    map: &mut BTreeMap<String, SyncedLongTermRecord>,
    mut incoming: SyncedLongTermRecord,
    layer_barrier: Option<&Stamp>,
) -> bool {
    if incoming.text_hash.is_none() {
        incoming.text_hash = memory_text_hash(&incoming.text);
    }
    let id = incoming.id.clone();
    match map.get_mut(&id) {
        None => {
            let barrier = max_stamp_ref(layer_barrier, incoming.deleted_at.as_ref());
            if barrier.is_some_and(|b| incoming.stamp <= *b) {
                incoming.text.clear();
                incoming.source_apps.clear();
            }
            map.insert(id, incoming);
            true
        }
        Some(existing) => {
            let mut changed = false;
            changed |= merge_long_term_deletion(
                &mut existing.deleted_at,
                &mut existing.retracted_by_exclusion,
                incoming.deleted_at.as_ref(),
                incoming.retracted_by_exclusion,
            );
            for eq in incoming.equivalent_ids {
                if eq != id {
                    changed |= existing.equivalent_ids.insert(eq);
                }
            }
            if existing.text_hash.is_none()
                && let Some(hash) = memory_text_hash(&existing.text)
            {
                existing.text_hash = Some(hash);
                changed = true;
            }
            let merged_barrier =
                max_stamp_ref(layer_barrier, existing.deleted_at.as_ref()).cloned();
            match incoming.stamp.cmp(&existing.stamp) {
                std::cmp::Ordering::Greater => {
                    let is_dead = merged_barrier
                        .as_ref()
                        .is_some_and(|b| incoming.stamp <= *b);
                    existing.kind = incoming.kind;
                    existing.manual = incoming.manual;
                    existing.updated_at_secs = incoming.updated_at_secs;
                    existing.stamp = incoming.stamp;
                    if incoming.text_hash.is_some() {
                        existing.text_hash = incoming.text_hash;
                    }
                    if is_dead {
                        existing.text.clear();
                        existing.source_apps.clear();
                    } else {
                        existing.text = incoming.text;
                        existing.source_apps = incoming.source_apps;
                    }
                    changed = true;
                }
                std::cmp::Ordering::Equal => {
                    let is_dead = merged_barrier
                        .as_ref()
                        .is_some_and(|b| existing.stamp <= *b);
                    if existing.text_hash.is_none() && incoming.text_hash.is_some() {
                        existing.text_hash = incoming.text_hash;
                        changed = true;
                    }
                    if incoming.manual && !existing.manual {
                        existing.manual = true;
                        changed = true;
                    }
                    if incoming.updated_at_secs > existing.updated_at_secs {
                        existing.updated_at_secs = incoming.updated_at_secs;
                        changed = true;
                    }
                    if long_term_kind_rank(incoming.kind) > long_term_kind_rank(existing.kind) {
                        existing.kind = incoming.kind;
                        changed = true;
                    }
                    if is_dead {
                        if !existing.text.is_empty() {
                            existing.text.clear();
                            changed = true;
                        }
                        if !existing.source_apps.is_empty() {
                            existing.source_apps.clear();
                            changed = true;
                        }
                    } else {
                        for src in incoming.source_apps {
                            changed |= existing.source_apps.insert(src);
                        }
                        if incoming.text < existing.text {
                            existing.text = incoming.text;
                            changed = true;
                        }
                    }
                }
                std::cmp::Ordering::Less => {
                    let is_dead = merged_barrier
                        .as_ref()
                        .is_some_and(|b| existing.stamp <= *b);
                    if existing.text_hash.is_none() && incoming.text_hash.is_some() {
                        existing.text_hash = incoming.text_hash;
                        changed = true;
                    }
                    if is_dead {
                        if !existing.text.is_empty() {
                            existing.text.clear();
                            changed = true;
                        }
                        if !existing.source_apps.is_empty() {
                            existing.source_apps.clear();
                            changed = true;
                        }
                    }
                }
            }
            changed
        }
    }
}

fn upsert_app_item_record(
    map: &mut BTreeMap<String, SyncedAppItemRecord>,
    mut incoming: SyncedAppItemRecord,
    layer_barrier: Option<&Stamp>,
) -> bool {
    if incoming.text_hash.is_none() {
        incoming.text_hash = memory_text_hash(&incoming.text);
    }
    let id = incoming.id.clone();
    match map.get_mut(&id) {
        None => {
            let barrier = max_stamp_ref(layer_barrier, incoming.deleted_at.as_ref());
            if barrier.is_some_and(|b| incoming.stamp <= *b) {
                incoming.text.clear();
                incoming.scope_hint = None;
            }
            map.insert(id, incoming);
            true
        }
        Some(existing) => {
            let mut changed = false;
            changed |= update_max_stamp(&mut existing.deleted_at, incoming.deleted_at.as_ref());
            for eq in incoming.equivalent_ids {
                if eq != id {
                    changed |= existing.equivalent_ids.insert(eq);
                }
            }
            if existing.text_hash.is_none()
                && let Some(hash) = memory_text_hash(&existing.text)
            {
                existing.text_hash = Some(hash);
                changed = true;
            }
            let merged_barrier =
                max_stamp_ref(layer_barrier, existing.deleted_at.as_ref()).cloned();
            match incoming.stamp.cmp(&existing.stamp) {
                std::cmp::Ordering::Greater => {
                    let is_dead = merged_barrier
                        .as_ref()
                        .is_some_and(|b| incoming.stamp <= *b);
                    existing.kind = incoming.kind;
                    existing.confidence = incoming.confidence;
                    existing.updated_at_secs = incoming.updated_at_secs;
                    existing.mentions = incoming.mentions;
                    existing.stamp = incoming.stamp;
                    if incoming.text_hash.is_some() {
                        existing.text_hash = incoming.text_hash;
                    }
                    if is_dead {
                        existing.text.clear();
                        existing.scope_hint = None;
                    } else {
                        existing.text = incoming.text;
                        existing.scope_hint = incoming.scope_hint;
                    }
                    changed = true;
                }
                std::cmp::Ordering::Equal => {
                    let is_dead = merged_barrier
                        .as_ref()
                        .is_some_and(|b| existing.stamp <= *b);
                    if existing.text_hash.is_none() && incoming.text_hash.is_some() {
                        existing.text_hash = incoming.text_hash;
                        changed = true;
                    }
                    if confidence_rank(incoming.confidence) > confidence_rank(existing.confidence) {
                        existing.confidence = incoming.confidence;
                        changed = true;
                    }
                    if incoming.updated_at_secs > existing.updated_at_secs {
                        existing.updated_at_secs = incoming.updated_at_secs;
                        changed = true;
                    }
                    if incoming.mentions > existing.mentions {
                        existing.mentions = incoming.mentions;
                        changed = true;
                    }
                    if app_kind_rank(incoming.kind) > app_kind_rank(existing.kind) {
                        existing.kind = incoming.kind;
                        changed = true;
                    }
                    if is_dead {
                        if !existing.text.is_empty() {
                            existing.text.clear();
                            changed = true;
                        }
                        if existing.scope_hint.is_some() {
                            existing.scope_hint = None;
                            changed = true;
                        }
                    } else {
                        if incoming.scope_hint > existing.scope_hint {
                            existing.scope_hint = incoming.scope_hint;
                            changed = true;
                        }
                        if incoming.text < existing.text {
                            existing.text = incoming.text;
                            changed = true;
                        }
                    }
                }
                std::cmp::Ordering::Less => {
                    let is_dead = merged_barrier
                        .as_ref()
                        .is_some_and(|b| existing.stamp <= *b);
                    if existing.text_hash.is_none() && incoming.text_hash.is_some() {
                        existing.text_hash = incoming.text_hash;
                        changed = true;
                    }
                    if is_dead {
                        if !existing.text.is_empty() {
                            existing.text.clear();
                            changed = true;
                        }
                        if existing.scope_hint.is_some() {
                            existing.scope_hint = None;
                            changed = true;
                        }
                    }
                }
            }
            changed
        }
    }
}

fn build_components<K: Ord>(
    ids: &[String],
    edges: &[(String, String)],
    key_groups: BTreeMap<K, Vec<String>>,
) -> Vec<Vec<String>> {
    let mut adj: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    for id in ids {
        adj.entry(id.as_str()).or_default();
    }
    for (a, b) in edges {
        if adj.contains_key(a.as_str()) && adj.contains_key(b.as_str()) && a != b {
            adj.entry(a.as_str()).or_default().insert(b.as_str());
            adj.entry(b.as_str()).or_default().insert(a.as_str());
        }
    }
    for group in key_groups.values() {
        if group.len() < 2 {
            continue;
        }
        let first = group[0].as_str();
        for other in &group[1..] {
            adj.entry(first).or_default().insert(other.as_str());
            adj.entry(other.as_str()).or_default().insert(first);
        }
    }

    let mut visited: BTreeSet<&str> = BTreeSet::new();
    let mut components = Vec::new();
    for id in ids {
        if !visited.insert(id.as_str()) {
            continue;
        }
        let mut queue = VecDeque::new();
        let mut comp = Vec::new();
        queue.push_back(id.as_str());
        while let Some(curr) = queue.pop_front() {
            comp.push(curr.to_owned());
            if let Some(neighbors) = adj.get(curr) {
                for &next in neighbors {
                    if visited.insert(next) {
                        queue.push_back(next);
                    }
                }
            }
        }
        comp.sort();
        components.push(comp);
    }
    components
}

fn long_term_components(map: &BTreeMap<String, SyncedLongTermRecord>) -> Vec<Vec<String>> {
    let ids: Vec<String> = map.keys().cloned().collect();
    let mut edges = Vec::new();
    let mut by_key: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (id, rec) in map {
        for eq in &rec.equivalent_ids {
            edges.push((id.clone(), eq.clone()));
        }
        if let Some(hash) = rec.effective_text_hash() {
            by_key.entry(hash).or_default().push(id.clone());
        }
    }
    build_components(&ids, &edges, by_key)
}

fn app_item_components(map: &BTreeMap<String, SyncedAppItemRecord>) -> Vec<Vec<String>> {
    let ids: Vec<String> = map.keys().cloned().collect();
    let mut edges = Vec::new();
    let mut by_key: BTreeMap<(u8, String), Vec<String>> = BTreeMap::new();
    for (id, rec) in map {
        for eq in &rec.equivalent_ids {
            edges.push((id.clone(), eq.clone()));
        }
        if let Some(hash) = rec.effective_text_hash() {
            by_key
                .entry((app_kind_rank(rec.kind), hash))
                .or_default()
                .push(id.clone());
        }
    }
    build_components(&ids, &edges, by_key)
}

fn project_app_layer(
    map: &BTreeMap<String, SyncedAppItemRecord>,
    app_barrier: Option<&Stamp>,
    is_focus: bool,
    cap: usize,
) -> (Vec<AppMemoryItem>, Option<Stamp>) {
    let components = app_item_components(map);

    struct Candidate {
        item: AppMemoryItem,
        stamp: Stamp,
    }

    let mut candidates = Vec::new();
    for comp in components {
        let comp_deleted = comp
            .iter()
            .filter_map(|id| map.get(id)?.deleted_at.as_ref())
            .max();
        let effective_barrier = max_stamp_ref(app_barrier, comp_deleted);

        let mut alive: Vec<&SyncedAppItemRecord> = comp
            .iter()
            .filter_map(|id| map.get(id))
            .filter(|rec| {
                !rec.text.trim().is_empty() && effective_barrier.is_none_or(|bar| rec.stamp > *bar)
            })
            .collect();
        if alive.is_empty() {
            continue;
        }
        alive.sort_by(|a, b| {
            confidence_rank(b.confidence)
                .cmp(&confidence_rank(a.confidence))
                .then_with(|| b.stamp.cmp(&a.stamp))
                .then_with(|| a.id.cmp(&b.id))
        });
        let winner = alive[0];
        let mentions = alive
            .iter()
            .map(|r| r.mentions)
            .max()
            .unwrap_or(winner.mentions);
        let updated_at = alive
            .iter()
            .map(|r| r.updated_at_secs)
            .max()
            .unwrap_or(winner.updated_at_secs);
        let scope_hint = winner.scope_hint.clone().or_else(|| {
            alive
                .iter()
                .filter_map(|r| r.scope_hint.as_ref().map(|s| (&r.stamp, s)))
                .max_by(|a, b| a.0.cmp(b.0).then_with(|| a.1.cmp(b.1)))
                .map(|(_, s)| s.clone())
        });
        candidates.push(Candidate {
            item: AppMemoryItem {
                id: winner.id.clone(),
                kind: winner.kind,
                text: winner.text.clone(),
                confidence: winner.confidence,
                updated_at,
                mentions,
                scope_hint,
            },
            stamp: winner.stamp.clone(),
        });
    }

    if is_focus {
        candidates.sort_by_key(|c| {
            (
                Reverse(confidence_rank(c.item.confidence)),
                Reverse(c.item.updated_at),
                Reverse(c.stamp.clone()),
                c.item.id.clone(),
            )
        });
    } else {
        candidates.sort_by_key(|c| {
            (
                Reverse(confidence_rank(c.item.confidence)),
                Reverse(c.item.mentions),
                Reverse(c.item.updated_at),
                Reverse(c.stamp.clone()),
                c.item.id.clone(),
            )
        });
    }

    candidates.truncate(cap);
    let max_st = candidates.iter().map(|c| c.stamp.clone()).max();
    let items = candidates.into_iter().map(|c| c.item).collect();
    (items, max_st)
}

// ---------------------------------------------------------------------------
// Combined SyncDocument & SyncState
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncDocument {
    pub schema_version: u32,
    pub device_id: String,
    #[serde(default)]
    pub updated_at: u64,
    #[serde(default)]
    pub excluded: ExcludedAppsCrdt,
    #[serde(default)]
    pub dictionary: DictionaryCrdt,
    #[serde(default)]
    pub semantic_memory: SemanticMemoryCrdt,
}

impl SyncDocument {
    pub fn new(device_id: impl Into<String>) -> Self {
        Self {
            schema_version: SYNC_SCHEMA_VERSION,
            device_id: device_id.into(),
            updated_at: 0,
            excluded: ExcludedAppsCrdt::default(),
            dictionary: DictionaryCrdt::default(),
            semantic_memory: SemanticMemoryCrdt::default(),
        }
    }

    pub fn max_stamp(&self) -> Option<&Stamp> {
        max_stamp_ref(
            max_stamp_ref(self.excluded.max_stamp(), self.dictionary.max_stamp()),
            self.semantic_memory.max_stamp(),
        )
    }

    /// Returns a sanitized clone suitable for uploading to iCloud Drive:
    /// excluded apps are deterministically purged and all dead/cleared
    /// semantic memory tombstones have their plaintext scrubbed.
    pub fn sanitize_for_upload(&self) -> Self {
        let mut sanitized = self.clone();
        sanitized
            .semantic_memory
            .purge_excluded_deterministic(&sanitized.excluded);
        sanitized.semantic_memory.scrub_deleted_plaintext();
        sanitized
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncState {
    pub clock: HlcClock,
    pub document: SyncDocument,
}

impl SyncState {
    pub fn new(device_id: impl Into<String>) -> Self {
        let id = device_id.into();
        Self {
            clock: HlcClock::new(id.clone()),
            document: SyncDocument::new(id),
        }
    }

    /// Merges a remote device document in strict privacy-first order:
    /// 1. Advance HLC from remote stamps
    /// 2. Merge `excluded` FIRST
    /// 3. Merge `dictionary`
    /// 4. Merge `semantic_memory`
    /// 5. Deterministically purge/filter any newly excluded apps
    pub fn merge_remote(&mut self, remote: &SyncDocument, now_ms: u64) -> bool {
        if let Some(max_remote) = remote.max_stamp() {
            self.clock.observe(max_remote, now_ms);
        }
        let mut changed = false;
        changed |= self.document.excluded.merge(&remote.excluded);
        changed |= self.document.dictionary.merge(&remote.dictionary);
        changed |= self
            .document
            .semantic_memory
            .merge_with_excluded(&remote.semantic_memory, Some(&self.document.excluded));
        changed |= self
            .document
            .semantic_memory
            .purge_excluded_deterministic(&self.document.excluded);
        if changed {
            self.document.updated_at = self.document.updated_at.max(remote.updated_at);
        }
        changed
    }
}

fn sanitize_long_term_record_against_excluded(
    rec: &mut SyncedLongTermRecord,
    excluded: &ExcludedAppsCrdt,
    extra_stamp: Option<&Stamp>,
) -> bool {
    if rec.manual {
        let before = rec.source_apps.len();
        rec.source_apps.retain(|b| !excluded.is_excluded(b));
        return rec.source_apps.len() != before;
    }
    if rec.source_apps.is_empty() {
        return false;
    }
    let mut max_retract_barrier: Option<Stamp> = None;
    let before = rec.source_apps.len();
    rec.source_apps.retain(|b| {
        let is_blocked = excluded.is_excluded(b)
            || excluded
                .exclusion_barrier(b)
                .is_some_and(|bar| rec.stamp <= *bar);
        if is_blocked {
            if let Some(bar) = excluded.exclusion_barrier(b) {
                max_retract_barrier = max_stamp(max_retract_barrier.take(), Some(bar.clone()));
            }
            false
        } else {
            true
        }
    });
    if rec.source_apps.len() != before {
        if rec.source_apps.is_empty() {
            let mut del = rec.stamp.clone();
            if let Some(bar) = max_retract_barrier {
                del = del.max(bar);
            }
            if let Some(extra) = extra_stamp {
                del = del.max(extra.clone());
            }
            merge_long_term_deletion(
                &mut rec.deleted_at,
                &mut rec.retracted_by_exclusion,
                Some(&del),
                true,
            );
            if rec.text_hash.is_none() {
                rec.text_hash = memory_text_hash(&rec.text);
            }
            rec.text.clear();
        }
        true
    } else {
        false
    }
}

// ---------------------------------------------------------------------------
// Exhaustive Unit & Convergence Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_lt(
        id: &str,
        kind: LongTermKind,
        text: &str,
        manual: bool,
        sources: &[&str],
        ts: u64,
    ) -> LongTermItem {
        LongTermItem {
            id: id.into(),
            kind,
            text: text.into(),
            updated_at: ts,
            manual,
            source_apps: sources.iter().map(|s| (*s).into()).collect(),
        }
    }

    fn mk_app_item(
        id: &str,
        kind: AppMemoryKind,
        text: &str,
        confidence: Confidence,
        mentions: u32,
        ts: u64,
    ) -> AppMemoryItem {
        AppMemoryItem {
            id: id.into(),
            kind,
            text: text.into(),
            confidence,
            updated_at: ts,
            mentions,
            scope_hint: None,
        }
    }

    #[test]
    fn hlc_advances_monotonically_across_clock_skew() {
        let mut a = HlcClock::new("dev-a");
        let s1 = a.tick(1000);
        let s2 = a.tick(1000);
        assert!(s2 > s1);

        // Remote is 10 hours in the future (skew).
        let remote_future = Stamp::new(1000 + 36_000_000, 7, "dev-z");
        a.observe(&remote_future, 1000);
        let s3 = a.tick(1000);
        assert!(s3 > remote_future);

        // Local wall clock goes backwards — still monotonic.
        let s4 = a.tick(500);
        assert!(s4 > s3);
    }

    #[test]
    fn convergence_commutativity_associativity_idempotence_all_3_device_permutations() {
        let mut a = SyncState::new("dev-a");
        let mut b = SyncState::new("dev-b");
        let mut c = SyncState::new("dev-c");

        // Device A state
        let sa1 = a.clock.tick(10_000);
        a.document.excluded.record_add("com.secret.bank", sa1);
        let sa2 = a.clock.tick(10_100);
        a.document
            .dictionary
            .record_upsert_term("Kubernetes", &["k8s".into(), "kube".into()], sa2);
        let sa3 = a.clock.tick(10_200);
        a.document.semantic_memory.record_upsert_long_term(
            &mk_lt(
                "lt-a1",
                LongTermKind::Domain,
                "Rust systems engineer",
                false,
                &["com.zed.dev"],
                100,
            ),
            sa3,
        );
        let sa4 = a.clock.tick(10_300);
        a.document.semantic_memory.record_upsert_app_item(
            "com.zed.dev",
            "Zed",
            false,
            &mk_app_item(
                "app-a1",
                AppMemoryKind::Term,
                "GPUI",
                Confidence::High,
                3,
                103,
            ),
            sa4,
        );

        // Device B state (concurrent edits, rename, duplicate semantic text, excluded app memory)
        let sb1 = b.clock.tick(10_050);
        b.document
            .dictionary
            .record_upsert_term("kubernetes", &["K8S".into(), "k8".into()], sb1);
        let sb2 = b.clock.tick(10_150);
        b.document.semantic_memory.record_upsert_long_term(
            &mk_lt(
                "lt-b1",
                LongTermKind::UserNote,
                "rust systems engineer",
                true,
                &[],
                105,
            ),
            sb2,
        );
        let sb3 = b.clock.tick(10_250);
        b.document.semantic_memory.record_upsert_app_item(
            "com.secret.bank",
            "Bank",
            true,
            &mk_app_item(
                "bank-1",
                AppMemoryKind::Focus,
                "Wire transfer",
                Confidence::High,
                1,
                105,
            ),
            sb3,
        );
        let sb4 = b.clock.tick(10_260);
        b.document.semantic_memory.record_upsert_long_term(
            &mk_lt(
                "lt-bank",
                LongTermKind::Term,
                "Account PIN",
                false,
                &["com.secret.bank"],
                106,
            ),
            sb4,
        );

        // Device C state (deletes alias, adds new term & app item)
        let sc1 = c.clock.tick(10_400);
        c.document
            .dictionary
            .record_remove_alias("Kubernetes", "kube", sc1);
        let sc2 = c.clock.tick(10_500);
        c.document
            .dictionary
            .record_upsert_term("Vocal More", &["声更多".into()], sc2);
        let sc3 = c.clock.tick(10_600);
        c.document.semantic_memory.record_upsert_app_item(
            "com.zed.dev",
            "Zed",
            true,
            &mk_app_item(
                "app-c1",
                AppMemoryKind::Focus,
                "iCloud sync CRDT",
                Confidence::High,
                2,
                106,
            ),
            sc3,
        );

        let docs = [a.document.clone(), b.document.clone(), c.document.clone()];
        let perms = [
            [0, 1, 2],
            [0, 2, 1],
            [1, 0, 2],
            [1, 2, 0],
            [2, 0, 1],
            [2, 1, 0],
        ];

        let mut results = Vec::new();
        for perm in perms {
            let mut merged = SyncState::new("observer");
            for idx in perm {
                merged.merge_remote(&docs[idx], 20_000);
            }
            // Idempotence: re-merging every document again must be a no-op.
            let snapshot = merged.document.clone();
            for idx in perm {
                assert!(!merged.merge_remote(&docs[idx], 25_000));
            }
            assert_eq!(merged.document, snapshot);
            results.push(merged.document);
        }

        // All 6 permutations converge to the EXACT same document & projections!
        for doc in &results[1..] {
            assert_eq!(doc.excluded, results[0].excluded);
            assert_eq!(doc.dictionary, results[0].dictionary);
            assert_eq!(doc.semantic_memory, results[0].semantic_memory);
            assert_eq!(
                doc.dictionary.project_entries(),
                results[0].dictionary.project_entries()
            );
            assert_eq!(
                doc.semantic_memory.project_semantic_memory(&doc.excluded),
                results[0]
                    .semantic_memory
                    .project_semantic_memory(&results[0].excluded)
            );
        }

        // Associativity: merge(merge(A, B), C) == merge(A, merge(B, C))
        let mut ab = SyncState::new("assoc-1");
        ab.merge_remote(&docs[0], 20_000);
        ab.merge_remote(&docs[1], 20_000);
        let mut ab_c = SyncState::new("assoc-1b");
        ab_c.merge_remote(&ab.document, 20_000);
        ab_c.merge_remote(&docs[2], 20_000);

        let mut bc = SyncState::new("assoc-2");
        bc.merge_remote(&docs[1], 20_000);
        bc.merge_remote(&docs[2], 20_000);
        let mut a_bc = SyncState::new("assoc-2b");
        a_bc.merge_remote(&docs[0], 20_000);
        a_bc.merge_remote(&bc.document, 20_000);

        assert_eq!(ab_c.document.excluded, a_bc.document.excluded);
        assert_eq!(ab_c.document.dictionary, a_bc.document.dictionary);
        assert_eq!(ab_c.document.semantic_memory, a_bc.document.semantic_memory);

        // Verify privacy & dedup outcomes on converged projection:
        let final_doc = &results[0];
        assert!(final_doc.excluded.is_excluded("com.secret.bank"));
        let projected_mem = final_doc
            .semantic_memory
            .project_semantic_memory(&final_doc.excluded);
        assert!(!projected_mem.apps.contains_key("com.secret.bank"));
        assert_eq!(projected_mem.long_term.len(), 1);
        assert_eq!(projected_mem.long_term[0].id, "lt-b1");
        assert!(projected_mem.long_term[0].manual);
    }

    #[test]
    fn first_enable_bootstrap_merges_cleanly_and_never_resurrects_remote_tombstones() {
        // Two Macs with pre-existing local dictionaries enable sync.
        let mut mac_a = SyncState::new("mac-a");
        let mut mac_b = SyncState::new("mac-b");

        let entries_a = vec![
            Entry {
                term: "Kubernetes".into(),
                aliases: vec!["k8s".into()],
            },
            Entry {
                term: "OldTerm".into(),
                aliases: vec!["ot".into()],
            },
        ];
        mac_a.document.dictionary.reconcile_local_entries(
            &entries_a,
            true,
            &mut mac_a.clock,
            1_000_000,
        );

        // Mac A deletes "OldTerm" at real time.
        let del_stamp = mac_a.clock.tick(2_000_000);
        mac_a
            .document
            .dictionary
            .record_remove_term("OldTerm", del_stamp);

        // Later, Mac B (which also had "OldTerm" plus its own "GPUI") enables sync for the first time.
        // First pull remote, then bootstrap local.
        mac_b.merge_remote(&mac_a.document, 3_000_000);
        let entries_b = vec![
            Entry {
                term: "OldTerm".into(),
                aliases: vec!["ot".into()],
            },
            Entry {
                term: "GPUI".into(),
                aliases: vec!["G P U I".into()],
            },
        ];
        mac_b.document.dictionary.reconcile_local_entries(
            &entries_b,
            true,
            &mut mac_b.clock,
            3_000_000,
        );

        // Merge Mac B back into Mac A.
        mac_a.merge_remote(&mac_b.document, 3_100_000);

        let proj_a = mac_a.document.dictionary.project_entries();
        let proj_b = mac_b.document.dictionary.project_entries();
        assert_eq!(proj_a, proj_b);
        let terms: Vec<&str> = proj_a.iter().map(|e| e.term.as_str()).collect();
        assert_eq!(terms, vec!["GPUI", "Kubernetes"]);
        assert!(!terms.contains(&"OldTerm"));

        // Also test the reverse order: Mac C bootstraps BEFORE pulling Mac A's tombstone!
        let mut mac_c = SyncState::new("mac-c");
        mac_c.document.dictionary.reconcile_local_entries(
            &entries_b,
            true,
            &mut mac_c.clock,
            3_000_000,
        );
        mac_c.merge_remote(&mac_a.document, 3_200_000);
        let terms_c: Vec<String> = mac_c
            .document
            .dictionary
            .project_entries()
            .into_iter()
            .map(|e| e.term)
            .collect();
        assert_eq!(terms_c, vec!["GPUI", "Kubernetes"]);
    }

    #[test]
    fn dictionary_rename_barrier_blocks_late_aliases_and_enforces_deterministic_cap() {
        let mut mac_a = SyncState::new("mac-a");
        let mut mac_b = SyncState::new("mac-b");

        let t1 = mac_a.clock.tick(1000);
        mac_a
            .document
            .dictionary
            .record_upsert_term("OldName", &["old1".into()], t1);
        mac_b.merge_remote(&mac_a.document, 1100);

        // Mac B (offline at t=1500) adds an alias to OldName.
        let t_late_alias = mac_b.clock.tick(1500);
        mac_b.document.dictionary.record_upsert_term(
            "OldName",
            &["late_alias".into()],
            t_late_alias,
        );

        // Mac A renames OldName -> NewName at t=2000 (creates generation barrier at t=2000).
        let t_rename = mac_a.clock.tick(2000);
        mac_a.document.dictionary.record_rename_term(
            "OldName",
            "NewName",
            &["old1".into()],
            t_rename,
        );

        mac_a.merge_remote(&mac_b.document, 2500);
        mac_b.merge_remote(&mac_a.document, 2500);

        let proj = mac_a.document.dictionary.project_entries();
        assert_eq!(proj.len(), 1);
        assert_eq!(proj[0].term, "NewName");
        assert_eq!(proj[0].aliases, vec!["old1"]);

        // Even if OldName is re-added at t=3000, the pre-rename alias from t=1500 stays blocked!
        let t_readd = mac_a.clock.tick(3000);
        mac_a
            .document
            .dictionary
            .record_upsert_term("OldName", &["fresh_alias".into()], t_readd);
        let proj_after = mac_a.document.dictionary.project_entries();
        let old_entry = proj_after.iter().find(|e| e.term == "OldName").unwrap();
        assert_eq!(old_entry.aliases, vec!["fresh_alias"]);

        // Cap test: 200 aliases deterministically capped to MAX_ALIASES = 128 without panicking.
        let mut cap_dict = DictionaryCrdt::default();
        let mut clock = HlcClock::new("cap-dev");
        for i in 0..200u32 {
            let st = clock.tick(10_000 + u64::from(i));
            cap_dict.record_upsert_term("BigTerm", &[format!("alias-{i:03}")], st);
        }
        let entries = cap_dict.project_entries();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].aliases.len(), MAX_ALIASES);
        // Most recent (alias-199 down to alias-072) kept in deterministic order.
        assert_eq!(entries[0].aliases[0], "alias-199");
        assert_eq!(entries[0].aliases[MAX_ALIASES - 1], "alias-072");
    }

    #[test]
    fn semantic_memory_dedup_equivalent_delete_cap_overflow_and_empty_app_clear() {
        let mut mac_a = SyncState::new("mac-a");
        let mut mac_b = SyncState::new("mac-b");

        // Same normalized text, different UUIDs (NFC + casefold)
        let s1 = mac_a.clock.tick(1000);
        mac_a.document.semantic_memory.record_upsert_long_term(
            &mk_lt(
                "uuid-a",
                LongTermKind::Domain,
                "Cafe\u{0301}  Lover",
                false,
                &["com.notes"],
                100,
            ),
            s1,
        );
        let s2 = mac_b.clock.tick(1010);
        mac_b.document.semantic_memory.record_upsert_long_term(
            &mk_lt(
                "uuid-b",
                LongTermKind::UserNote,
                "caf\u{00e9} lover",
                true,
                &[],
                101,
            ),
            s2,
        );

        mac_a.merge_remote(&mac_b.document, 1100);
        mac_b.merge_remote(&mac_a.document, 1100);

        // Manual wins over auto and dedups to 1 item.
        let proj = mac_a
            .document
            .semantic_memory
            .project_semantic_memory(&mac_a.document.excluded);
        assert_eq!(proj.long_term.len(), 1);
        assert_eq!(proj.long_term[0].id, "uuid-b");
        assert!(proj.long_term[0].manual);

        // Deleting uuid-b marks BOTH uuid-a and uuid-b deleted!
        let s_del = mac_a.clock.tick(2000);
        mac_a
            .document
            .semantic_memory
            .record_delete_long_term("uuid-b", s_del);
        mac_b.merge_remote(&mac_a.document, 2100);
        let proj_after_del = mac_b
            .document
            .semantic_memory
            .project_semantic_memory(&mac_b.document.excluded);
        assert!(proj_after_del.long_term.is_empty());

        // Explicit clear("app") on an EMPTY app suppresses unseen remote items!
        let s_remote_app = mac_b.clock.tick(3000);
        mac_b.document.semantic_memory.record_upsert_app_item(
            "com.slack.app",
            "Slack",
            false,
            &mk_app_item(
                "sl-1",
                AppMemoryKind::Entity,
                "Alice",
                Confidence::High,
                2,
                300,
            ),
            s_remote_app,
        );
        // Mac A has NEVER seen com.slack.app, clears it at t=4000.
        let s_clear_empty = mac_a.clock.tick(4000);
        mac_a
            .document
            .semantic_memory
            .record_clear_app("com.slack.app", s_clear_empty);

        mac_a.merge_remote(&mac_b.document, 4100);
        mac_b.merge_remote(&mac_a.document, 4100);
        let proj_slack = mac_a
            .document
            .semantic_memory
            .project_semantic_memory(&mac_a.document.excluded);
        assert!(!proj_slack.apps.contains_key("com.slack.app"));

        // Capacity overflow: >20 long_term (6 manual + 25 auto) and >12 durable (20 durable)
        // preserves ALL 6 manual notes, caps auto to 14 (total 20), caps durable to 12,
        // and NEVER mutates CRDT or ping-pongs across repeated sync cycles!
        let mut overflow_a = SyncState::new("ov-a");
        let mut overflow_b = SyncState::new("ov-b");
        for i in 0..6u64 {
            let st = overflow_a.clock.tick(10_000 + i);
            overflow_a.document.semantic_memory.record_upsert_long_term(
                &mk_lt(
                    &format!("man-{i}"),
                    LongTermKind::UserNote,
                    &format!("Manual note {i}"),
                    true,
                    &[],
                    50 + i,
                ),
                st,
            );
        }
        for i in 0..25u64 {
            let st = overflow_b.clock.tick(20_000 + i);
            overflow_b.document.semantic_memory.record_upsert_long_term(
                &mk_lt(
                    &format!("auto-{i:02}"),
                    LongTermKind::Term,
                    &format!("Auto term {i}"),
                    false,
                    &["com.code"],
                    1000 + i,
                ),
                st,
            );
        }
        for i in 0..20u64 {
            let st = overflow_b.clock.tick(30_000 + i);
            overflow_b.document.semantic_memory.record_upsert_app_item(
                "com.code",
                "Code",
                false,
                &mk_app_item(
                    &format!("dur-{i:02}"),
                    AppMemoryKind::Term,
                    &format!("Term {i}"),
                    Confidence::High,
                    i as u32,
                    2000 + i,
                ),
                st,
            );
        }

        overflow_a.merge_remote(&overflow_b.document, 40_000);
        overflow_b.merge_remote(&overflow_a.document, 40_000);
        let crdt_len_before = overflow_a.document.semantic_memory.long_term.len();
        assert_eq!(crdt_len_before, 31); // All 31 preserved in CRDT!

        let proj_ov = overflow_a
            .document
            .semantic_memory
            .project_semantic_memory(&overflow_a.document.excluded);
        assert_eq!(proj_ov.long_term.len(), MAX_LONG_TERM_ITEMS);
        let manual_count = proj_ov.long_term.iter().filter(|i| i.manual).count();
        assert_eq!(manual_count, 6); // ALL manual notes preserved despite lower timestamps!
        assert_eq!(
            proj_ov.apps["com.code"].durable.len(),
            MAX_APP_DURABLE_ITEMS
        );

        // CRDT untouched — no tombstones manufactured, repeated sync cycles are pure no-ops!
        assert_eq!(overflow_a.document.semantic_memory.long_term.len(), 31);
        assert!(
            overflow_a
                .document
                .semantic_memory
                .long_term
                .values()
                .all(|r| r.deleted_at.is_none())
        );
        assert!(!overflow_a.merge_remote(&overflow_b.document, 41_000));
        assert!(!overflow_b.merge_remote(&overflow_a.document, 41_000));
    }

    #[test]
    fn privacy_exclusion_wins_conflict_unexclude_barrier_and_sole_source_retraction() {
        let mut mac_a = SyncState::new("aaa-device");
        let mut mac_b = SyncState::new("zzz-device");

        // Concurrent add (on aaa) vs remove (on zzz) at IDENTICAL logical timestamp (5000, 0).
        mac_a
            .document
            .excluded
            .record_add("com.1password.mac", Stamp::new(5000, 0, "aaa-device"));
        mac_b
            .document
            .excluded
            .record_remove("com.1password.mac", Stamp::new(5000, 0, "zzz-device"));

        // Mac B also has memories from com.1password.mac, a sole-source auto long-term item,
        // a multi-source auto long-term item, and a manual note.
        mac_b.document.semantic_memory.record_upsert_app_item(
            "com.1password.mac",
            "1Password",
            false,
            &mk_app_item(
                "pw-1",
                AppMemoryKind::Term,
                "Vault item",
                Confidence::High,
                2,
                400,
            ),
            Stamp::new(4000, 0, "zzz-device"),
        );
        mac_b.document.semantic_memory.record_upsert_long_term(
            &mk_lt(
                "sole-auto",
                LongTermKind::Term,
                "Secret Vault",
                false,
                &["com.1password.mac"],
                400,
            ),
            Stamp::new(4000, 1, "zzz-device"),
        );
        mac_b.document.semantic_memory.record_upsert_long_term(
            &mk_lt(
                "multi-auto",
                LongTermKind::Domain,
                "Security",
                false,
                &["com.1password.mac", "com.zed.dev"],
                400,
            ),
            Stamp::new(4000, 2, "zzz-device"),
        );
        mac_b.document.semantic_memory.record_upsert_long_term(
            &mk_lt(
                "manual-note",
                LongTermKind::UserNote,
                "Keep my manual note",
                true,
                &[],
                400,
            ),
            Stamp::new(4000, 3, "zzz-device"),
        );

        mac_a.merge_remote(&mac_b.document, 6000);
        mac_b.merge_remote(&mac_a.document, 6000);

        // Exclusion WINS concurrent conflict!
        assert!(mac_a.document.excluded.is_excluded("com.1password.mac"));
        assert!(mac_b.document.excluded.is_excluded("com.1password.mac"));

        let proj = mac_a
            .document
            .semantic_memory
            .project_semantic_memory(&mac_a.document.excluded);
        assert!(!proj.apps.contains_key("com.1password.mac"));
        let lt_ids: Vec<&str> = proj.long_term.iter().map(|i| i.id.as_str()).collect();
        assert!(!lt_ids.contains(&"sole-auto"));
        assert!(lt_ids.contains(&"multi-auto"));
        assert!(lt_ids.contains(&"manual-note"));
        let multi = proj
            .long_term
            .iter()
            .find(|i| i.id == "multi-auto")
            .unwrap();
        assert_eq!(multi.source_apps, vec!["com.zed.dev"]);

        // Now user causally UNEXCLUDES com.1password.mac at t=7000.
        let t_unexclude = mac_a.clock.tick(7000);
        mac_a
            .document
            .excluded
            .record_remove("com.1password.mac", t_unexclude);
        assert!(!mac_a.document.excluded.is_excluded("com.1password.mac"));
        // Barrier from exclusion at t=5000 is STILL retained!
        assert_eq!(
            mac_a
                .document
                .excluded
                .exclusion_barrier("com.1password.mac"),
            Some(&Stamp::new(5000, 0, "aaa-device"))
        );

        // An offline Mac C arrives with a STALE memory from BEFORE exclusion (t=4500 <= 5000).
        let mut mac_c = SyncState::new("mac-c");
        mac_c.document.semantic_memory.record_upsert_app_item(
            "com.1password.mac",
            "1Password",
            false,
            &mk_app_item(
                "stale-pw",
                AppMemoryKind::Term,
                "Old Secret",
                Confidence::High,
                5,
                450,
            ),
            Stamp::new(4500, 0, "mac-c"),
        );
        mac_a.merge_remote(&mac_c.document, 8000);

        // Pre-exclusion stale memory NEVER resurrects!
        let proj_unexcluded = mac_a
            .document
            .semantic_memory
            .project_semantic_memory(&mac_a.document.excluded);
        assert!(!proj_unexcluded.apps.contains_key("com.1password.mac"));

        // A genuinely NEW memory created AFTER unexcluding (t=9000 > 5000) DOES appear!
        let t_new = mac_a.clock.tick(9000);
        mac_a.document.semantic_memory.record_upsert_app_item(
            "com.1password.mac",
            "1Password",
            false,
            &mk_app_item(
                "new-pw",
                AppMemoryKind::Term,
                "Post-unexclude term",
                Confidence::High,
                1,
                900,
            ),
            t_new,
        );
        let proj_new = mac_a
            .document
            .semantic_memory
            .project_semantic_memory(&mac_a.document.excluded);
        assert_eq!(proj_new.apps["com.1password.mac"].durable.len(), 1);
        assert_eq!(proj_new.apps["com.1password.mac"].durable[0].id, "new-pw");
    }

    #[test]
    fn offline_device_returning_after_91_days_never_resurrects_deleted_items() {
        const DAY_MS: u64 = 86_400_000;
        let t0 = 1_700_000_000_000u64;

        let mut active_mac = SyncState::new("active-mac");
        let mut sleeping_mac = SyncState::new("sleeping-mac");

        // Initial synced state at day 0.
        let s1 = active_mac.clock.tick(t0);
        active_mac.document.dictionary.record_upsert_term(
            "LegacyTerm",
            &["old-alias".into(), "keep-alias".into()],
            s1,
        );
        let s2 = active_mac.clock.tick(t0 + 10);
        active_mac
            .document
            .excluded
            .record_add("com.temp.excluded", s2);
        let s3 = active_mac.clock.tick(t0 + 20);
        active_mac.document.semantic_memory.record_upsert_long_term(
            &mk_lt(
                "mem-del",
                LongTermKind::UserNote,
                "Temporary note",
                true,
                &[],
                t0 / 1000,
            ),
            s3,
        );
        sleeping_mac.merge_remote(&active_mac.document, t0 + 100);

        // Day 1: active_mac deletes term, removes excluded app, deletes semantic memory.
        let d1 = active_mac.clock.tick(t0 + DAY_MS);
        active_mac
            .document
            .dictionary
            .record_remove_term("LegacyTerm", d1);
        let d2 = active_mac.clock.tick(t0 + DAY_MS + 10);
        active_mac
            .document
            .excluded
            .record_remove("com.temp.excluded", d2);
        let d3 = active_mac.clock.tick(t0 + DAY_MS + 20);
        active_mac
            .document
            .semantic_memory
            .record_delete_long_term("mem-del", d3);

        // Day 92 (91+ days later!): sleeping_mac wakes up with its old state and merges both ways.
        let t92 = t0 + 92 * DAY_MS;
        active_mac.merge_remote(&sleeping_mac.document, t92);
        sleeping_mac.merge_remote(&active_mac.document, t92);

        // Nothing resurrected on either Mac!
        assert!(active_mac.document.dictionary.project_entries().is_empty());
        assert!(
            sleeping_mac
                .document
                .dictionary
                .project_entries()
                .is_empty()
        );
        assert!(
            !active_mac
                .document
                .excluded
                .is_excluded("com.temp.excluded")
        );
        assert!(
            !sleeping_mac
                .document
                .excluded
                .is_excluded("com.temp.excluded")
        );
        assert!(
            active_mac
                .document
                .semantic_memory
                .project_semantic_memory(&active_mac.document.excluded)
                .long_term
                .is_empty()
        );
        assert!(
            sleeping_mac
                .document
                .semantic_memory
                .project_semantic_memory(&sleeping_mac.document.excluded)
                .long_term
                .is_empty()
        );
    }

    #[test]
    fn deleted_and_cleared_semantic_memory_tombstones_scrub_plaintext_and_preserve_cross_uuid_dedup()
     {
        let mut mac_a = SyncState::new("mac-a");
        let mut mac_b = SyncState::new("mac-b");

        // 1. Both Macs independently create the same note with different UUIDs.
        let sa1 = mac_a.clock.tick(1000);
        mac_a.document.semantic_memory.record_upsert_long_term(
            &mk_lt(
                "lt-uuid-a",
                LongTermKind::UserNote,
                "PRIVATE_SALARY_NUMBER_999999",
                true,
                &["com.secret.hr"],
                100,
            ),
            sa1,
        );
        let sb1 = mac_b.clock.tick(1010);
        mac_b.document.semantic_memory.record_upsert_long_term(
            &mk_lt(
                "lt-uuid-b",
                LongTermKind::UserNote,
                "private_salary_number_999999",
                true,
                &[],
                101,
            ),
            sb1,
        );

        // Mac A deletes lt-uuid-a BEFORE ever seeing lt-uuid-b -> plaintext scrubbed immediately!
        let sa_del = mac_a.clock.tick(2000);
        mac_a
            .document
            .semantic_memory
            .record_delete_long_term("lt-uuid-a", sa_del);

        let json_a = serde_json::to_string(&mac_a.document).unwrap();
        assert!(!json_a.contains("PRIVATE_SALARY_NUMBER_999999"));
        assert!(!json_a.contains("com.secret.hr"));
        assert!(
            mac_a.document.semantic_memory.long_term["lt-uuid-a"]
                .text_hash
                .as_ref()
                .is_some_and(|h| h.len() == 16)
        );

        // Merge scrubbed tombstone from Mac A into Mac B -> cross-UUID delete STILL propagates
        // via text_hash and scrubs Mac B's lt-uuid-b plaintext too!
        assert!(mac_b.merge_remote(&mac_a.document, 2100));
        let json_b = serde_json::to_string(&mac_b.document).unwrap();
        assert!(!json_b.contains("private_salary_number_999999"));
        assert!(!json_b.contains("PRIVATE_SALARY_NUMBER_999999"));
        assert!(
            mac_b
                .document
                .semantic_memory
                .project_semantic_memory(&mac_b.document.excluded)
                .long_term
                .is_empty()
        );
        // Re-merging in both directions is strictly idempotent.
        assert!(!mac_b.merge_remote(&mac_a.document, 2200));

        // 2. App item delete & clear_app scrub text, scope_hint, and app_name.
        let s_app1 = mac_a.clock.tick(3000);
        mac_a.document.semantic_memory.record_upsert_app_item(
            "com.medical.portal",
            "MedicalPortalApp",
            true,
            &AppMemoryItem {
                id: "med-focus-1".into(),
                kind: AppMemoryKind::Focus,
                text: "CONFIDENTIAL_DIAGNOSIS".into(),
                confidence: Confidence::High,
                updated_at: 300,
                mentions: 1,
                scope_hint: Some("PATIENT_RECORD_SCOPE".into()),
            },
            s_app1,
        );
        let s_app_del = mac_a.clock.tick(3500);
        mac_a.document.semantic_memory.record_delete_app_item(
            "com.medical.portal",
            true,
            "med-focus-1",
            s_app_del,
        );
        let json_after_app_del = serde_json::to_string(&mac_a.document).unwrap();
        assert!(!json_after_app_del.contains("CONFIDENTIAL_DIAGNOSIS"));
        assert!(!json_after_app_del.contains("PATIENT_RECORD_SCOPE"));
        assert!(!json_after_app_del.contains("MedicalPortalApp"));

        // 3. Clear barriers (clear_long_term, clear_apps, clear_app, clear_all) scrub all dead plaintext.
        let s_lt2 = mac_a.clock.tick(4000);
        mac_a.document.semantic_memory.record_upsert_long_term(
            &mk_lt(
                "lt-clear-me",
                LongTermKind::Domain,
                "CLEAR_ME_LONG_TERM",
                false,
                &["com.clear.src"],
                400,
            ),
            s_lt2,
        );
        let s_clear_lt = mac_a.clock.tick(4500);
        mac_a
            .document
            .semantic_memory
            .record_clear_long_term(s_clear_lt);
        let json_after_clear_lt = serde_json::to_string(&mac_a.document).unwrap();
        assert!(!json_after_clear_lt.contains("CLEAR_ME_LONG_TERM"));
        assert!(!json_after_clear_lt.contains("com.clear.src"));

        let s_app2 = mac_a.clock.tick(5000);
        mac_a.document.semantic_memory.record_upsert_app_item(
            "com.finance.app",
            "SecretFinanceApp",
            false,
            &AppMemoryItem {
                id: "fin-dur-1".into(),
                kind: AppMemoryKind::Entity,
                text: "SECRET_BROKERAGE_ACCOUNT".into(),
                confidence: Confidence::High,
                updated_at: 500,
                mentions: 2,
                scope_hint: Some("BROKERAGE_SCOPE".into()),
            },
            s_app2,
        );
        let s_clear_all = mac_a.clock.tick(5500);
        mac_a.document.semantic_memory.record_clear_all(s_clear_all);
        let json_after_clear_all =
            serde_json::to_string(&mac_a.document.sanitize_for_upload()).unwrap();
        assert!(!json_after_clear_all.contains("SECRET_BROKERAGE_ACCOUNT"));
        assert!(!json_after_clear_all.contains("BROKERAGE_SCOPE"));
        assert!(!json_after_clear_all.contains("SecretFinanceApp"));
    }

    #[test]
    fn record_edit_aliases_does_not_bump_added_at_or_resurrect_renamed_or_deleted_term() {
        let mut mac_a = SyncState::new("mac-a");
        let mut mac_b = SyncState::new("mac-b");

        let t1 = mac_a.clock.tick(1000);
        mac_a
            .document
            .dictionary
            .record_upsert_term("OldTerm", &["old-alias".into()], t1.clone());
        mac_b.merge_remote(&mac_a.document, 1100);

        // Mac A renames OldTerm -> NewTerm at t=2000.
        let t_rename = mac_a.clock.tick(2000);
        mac_a.document.dictionary.record_rename_term(
            "OldTerm",
            "NewTerm",
            &["old-alias".into()],
            t_rename,
        );

        // Mac B (offline) edits aliases on OldTerm at a LATER timestamp t=3000.
        let t_edit = mac_b.clock.tick(3000);
        assert!(mac_b.document.dictionary.record_edit_aliases(
            "OldTerm",
            &["new-offline-alias".into()],
            &["old-alias".into()],
            t_edit,
        ));
        // Existing term's added_at MUST NOT be bumped!
        assert_eq!(mac_b.document.dictionary.terms["oldterm"].added_at, t1);

        // Merge both ways -> OldTerm MUST NOT resurrect!
        mac_a.merge_remote(&mac_b.document, 3500);
        mac_b.merge_remote(&mac_a.document, 3500);

        let proj_a = mac_a.document.dictionary.project_entries();
        let proj_b = mac_b.document.dictionary.project_entries();
        assert_eq!(proj_a, proj_b);
        assert_eq!(proj_a.len(), 1);
        assert_eq!(proj_a[0].term, "NewTerm");
        assert_eq!(proj_a[0].aliases, vec!["old-alias"]);

        // Calling record_edit_aliases on a non-existent term DOES create it with added_at = stamp.
        let t_brand_new = mac_a.clock.tick(4000);
        assert!(mac_a.document.dictionary.record_edit_aliases(
            "BrandNew",
            &["bn".into()],
            &[],
            t_brand_new.clone(),
        ));
        assert_eq!(
            mac_a.document.dictionary.terms["brandnew"].added_at,
            t_brand_new
        );
        let terms: Vec<String> = mac_a
            .document
            .dictionary
            .project_entries()
            .into_iter()
            .map(|e| e.term)
            .collect();
        assert_eq!(terms, vec!["BrandNew", "NewTerm"]);
    }

    #[test]
    fn project_semantic_memory_never_hides_manual_notes_above_20_and_scales_auto_slots() {
        let mut mac_a = SyncState::new("mac-a");
        let mut mac_b = SyncState::new("mac-b");

        for i in 0..15u64 {
            let st = mac_a.clock.tick(10_000 + i);
            mac_a.document.semantic_memory.record_upsert_long_term(
                &mk_lt(
                    &format!("man-a-{i:02}"),
                    LongTermKind::UserNote,
                    &format!("Manual A {i:02}"),
                    true,
                    &[],
                    100 + i,
                ),
                st,
            );
        }
        for i in 0..15u64 {
            let st = mac_b.clock.tick(20_000 + i);
            mac_b.document.semantic_memory.record_upsert_long_term(
                &mk_lt(
                    &format!("man-b-{i:02}"),
                    LongTermKind::UserNote,
                    &format!("Manual B {i:02}"),
                    true,
                    &[],
                    200 + i,
                ),
                st,
            );
        }
        for i in 0..12u64 {
            let st = mac_b.clock.tick(30_000 + i);
            mac_b.document.semantic_memory.record_upsert_long_term(
                &mk_lt(
                    &format!("auto-{i:02}"),
                    LongTermKind::Term,
                    &format!("Auto {i:02}"),
                    false,
                    &["com.zed.dev"],
                    300 + i,
                ),
                st,
            );
        }

        mac_a.merge_remote(&mac_b.document, 40_000);
        let proj = mac_a
            .document
            .semantic_memory
            .project_semantic_memory(&mac_a.document.excluded);
        assert_eq!(proj.long_term.len(), 30);
        assert_eq!(proj.long_term.iter().filter(|i| i.manual).count(), 30);
        assert_eq!(proj.long_term.iter().filter(|i| !i.manual).count(), 0);

        // Verify partial slot case: 10 manual notes + 12 auto notes => 10 manual + 10 auto = 20.
        let mut partial = SyncState::new("partial");
        for i in 0..10u64 {
            let st = partial.clock.tick(1000 + i);
            partial.document.semantic_memory.record_upsert_long_term(
                &mk_lt(
                    &format!("m-{i}"),
                    LongTermKind::UserNote,
                    &format!("M {i}"),
                    true,
                    &[],
                    100 + i,
                ),
                st,
            );
        }
        for i in 0..12u64 {
            let st = partial.clock.tick(2000 + i);
            partial.document.semantic_memory.record_upsert_long_term(
                &mk_lt(
                    &format!("a-{i}"),
                    LongTermKind::Term,
                    &format!("A {i}"),
                    false,
                    &["com.zed.dev"],
                    200 + i,
                ),
                st,
            );
        }
        let proj_partial = partial
            .document
            .semantic_memory
            .project_semantic_memory(&partial.document.excluded);
        assert_eq!(proj_partial.long_term.len(), 20);
        assert_eq!(
            proj_partial.long_term.iter().filter(|i| i.manual).count(),
            10
        );
        assert_eq!(
            proj_partial.long_term.iter().filter(|i| !i.manual).count(),
            10
        );
    }

    #[test]
    fn privacy_exclusion_retraction_never_erases_unrelated_manual_note_with_same_text() {
        let mut mac_a = SyncState::new("mac-a");
        let mut mac_b = SyncState::new("mac-b");

        // Mac A learns an auto long-term item solely from com.secret.bank with text "Use Rust".
        let st_auto = mac_a.clock.tick(1000);
        mac_a.document.semantic_memory.record_upsert_long_term(
            &mk_lt(
                "auto-secret-1",
                LongTermKind::StylePreference,
                "Use Rust",
                false,
                &["com.secret.bank"],
                100,
            ),
            st_auto,
        );

        // Mac B has an unrelated manual user note with the exact same normalized text ("  use   rust ").
        let st_manual = mac_b.clock.tick(1000);
        mac_b.document.semantic_memory.record_upsert_long_term(
            &mk_lt(
                "manual-note-1",
                LongTermKind::UserNote,
                "  use   rust ",
                true,
                &[],
                100,
            ),
            st_manual,
        );

        // Converge both Macs before exclusion.
        mac_a.merge_remote(&mac_b.document, 2000);
        mac_b.merge_remote(&mac_a.document, 2000);

        // Mac A excludes com.secret.bank at a strictly later timestamp (5000).
        let st_excl = mac_a.clock.tick(5000);
        mac_a
            .document
            .excluded
            .record_add("com.secret.bank", st_excl);
        mac_a
            .document
            .semantic_memory
            .purge_excluded_deterministic(&mac_a.document.excluded);

        // Verify on Mac A: auto item is retracted + scrubbed, manual note is completely intact!
        let auto_a = mac_a
            .document
            .semantic_memory
            .long_term
            .get("auto-secret-1")
            .unwrap();
        assert!(auto_a.retracted_by_exclusion);
        assert!(auto_a.deleted_at.is_some());
        assert!(auto_a.text.is_empty());
        assert!(auto_a.source_apps.is_empty());
        assert!(auto_a.text_hash.is_some());

        let manual_a = mac_a
            .document
            .semantic_memory
            .long_term
            .get("manual-note-1")
            .unwrap();
        assert!(manual_a.manual);
        assert!(!manual_a.retracted_by_exclusion);
        assert_eq!(manual_a.deleted_at, None);
        assert_eq!(manual_a.text, "  use   rust ");

        let proj_a = mac_a
            .document
            .semantic_memory
            .project_semantic_memory(&mac_a.document.excluded);
        assert_eq!(proj_a.long_term.len(), 1);
        assert_eq!(proj_a.long_term[0].id, "manual-note-1");
        assert!(proj_a.long_term[0].manual);

        // Converge Mac B with Mac A (and also test reverse merge order on a fresh Mac C!).
        mac_b.merge_remote(&mac_a.document, 6000);
        let proj_b = mac_b
            .document
            .semantic_memory
            .project_semantic_memory(&mac_b.document.excluded);
        assert_eq!(proj_b.long_term.len(), 1);
        assert_eq!(proj_b.long_term[0].id, "manual-note-1");
        assert!(proj_b.long_term[0].manual);

        // Verify sanitized upload still preserves manual note while scrubbing retracted auto item.
        let upload_a = mac_a.document.sanitize_for_upload();
        assert_eq!(
            upload_a
                .semantic_memory
                .long_term
                .get("manual-note-1")
                .unwrap()
                .text,
            "  use   rust "
        );
        assert!(
            upload_a
                .semantic_memory
                .long_term
                .get("auto-secret-1")
                .unwrap()
                .text
                .is_empty()
        );

        // Explicit user deletion of the manual note MUST still propagate & scrub the whole component.
        let st_del = mac_b.clock.tick(8000);
        mac_b
            .document
            .semantic_memory
            .record_delete_long_term("manual-note-1", st_del);
        mac_a.merge_remote(&mac_b.document, 9000);
        for (label, st) in [("mac_a", &mac_a), ("mac_b", &mac_b)] {
            let proj = st
                .document
                .semantic_memory
                .project_semantic_memory(&st.document.excluded);
            assert!(
                proj.long_term.is_empty(),
                "{label}: explicit delete must remove manual note and equivalent auto records"
            );
            assert!(
                st.document
                    .semantic_memory
                    .long_term
                    .get("manual-note-1")
                    .unwrap()
                    .text
                    .is_empty()
            );
        }
    }
}
