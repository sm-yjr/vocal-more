// SPDX-License-Identifier: GPL-3.0-only
//! The frontend supplies bounded AX snapshots. Timing, target admission,
//! pasted-span projection and edit eligibility remain in the Rust backend.
use crate::learning::{self, DiffCache, length, slice, string};
use serde_json::{Value, json};
use std::{
    sync::{LazyLock, OnceLock},
    time::Duration,
};

fn normalized(value: &str) -> String {
    value
        .replace("\r\n", "\n")
        .replace('\r', "\n")
        .chars()
        .filter(|c| !['\u{200b}', '\u{200c}', '\u{200d}', '\u{feff}'].contains(c))
        .collect()
}
fn bounded(value: &Value) -> Option<String> {
    if value.is_null() || value["is_secure"] == true {
        return None;
    }
    let text = normalized(string(value, "value"));
    (length(&text) <= 8000).then_some(text)
}
fn same(a: &Value, b: &Value) -> bool {
    !a.is_null() && !b.is_null() && a["pid"] == b["pid"] && a["target_id"] == b["target_id"]
}
fn bounds(before: &str, after: &str) -> (usize, usize, usize) {
    let a: Vec<_> = before.chars().collect();
    let b: Vec<_> = after.chars().collect();
    let prefix = a.iter().zip(&b).take_while(|(a, b)| a == b).count();
    let mut suffix = 0;
    while suffix < a.len() - prefix
        && suffix < b.len() - prefix
        && a[a.len() - suffix - 1] == b[b.len() - suffix - 1]
    {
        suffix += 1;
    }
    (prefix, a.len() - suffix, b.len() - suffix)
}
pub fn project(baseline: &str, edited: &str, start: usize, end: usize) -> String {
    if length(baseline) > 8000 || length(edited) > 8000 {
        return String::new();
    }
    let mut result = String::new();
    let before: Vec<_> = baseline.chars().collect();
    let after: Vec<_> = edited.chars().collect();
    for (tag, [a, b, c, d]) in learning::opcodes(&before, &after) {
        if tag == "insert" {
            if start <= a && a <= end {
                result.extend(&after[c..d]);
            }
            continue;
        }
        let overlap_start = start.max(a);
        let overlap_end = end.min(b);
        if overlap_start >= overlap_end {
            continue;
        }
        if tag == "equal" {
            result.extend(&after[c + overlap_start - a..c + overlap_end - a]);
        } else if tag == "replace" {
            result.extend(&after[c..d]);
        }
    }
    result
}
static SHORT_TERM: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r"^[\w+#./@-]+(?: [\w+#./@-]+){0,3}$").unwrap());

const BASE_WINDOW_SECS: f64 = 15.0;
const EDIT_GRACE_SECS: f64 = 3.0;
const MAX_WINDOW_SECS: f64 = 30.0;
const IDLE_COMMIT_SECS: f64 = 2.5;
const UNSETTLED_GUARD_SECS: f64 = 0.5;

fn is_cjk(ch: char) -> bool {
    ('\u{3400}'..='\u{9fff}').contains(&ch)
}

/// Detect obvious unfinished Chinese IME pinyin composition fragments (such as
/// `阿里云bai'lian`, `阿里云b l`, or a trailing isolated single Latin letter
/// immediately replacing CJK text). Used across all completion paths so
/// in-progress typing is never submitted as a dictionary candidate.
pub fn looks_like_unsettled_ime(before: &str, after: &str) -> bool {
    if before.is_empty() || after.is_empty() || before == after {
        return false;
    }
    unsettled_ime(&DiffCache::new(before, after))
}

fn unsettled_ime(diff: &DiffCache) -> bool {
    let has_cjk_context = diff
        .before_chars
        .iter()
        .chain(&diff.after_chars)
        .copied()
        .any(is_cjk);
    if !has_cjk_context {
        return false;
    }
    for &[a, b, c, d] in &diff.groups {
        let removed = &diff.before_chars[a..b];
        let added: String = diff.after_chars[c..d].iter().collect();
        let trimmed = added.trim();
        if trimmed.is_empty() {
            continue;
        }
        // Pinyin syllable separator apostrophe (e.g. "bai'lian", "a'li").
        if trimmed.contains('\'')
            && trimmed
                .chars()
                .all(|ch| ch.is_ascii_lowercase() || ch == '\'' || ch == ' ')
            && trimmed.split('\'').filter(|part| !part.is_empty()).count() >= 2
        {
            return true;
        }
        // Multi-segment lowercase space-separated fragments containing a 1-letter
        // pinyin stub (e.g. "b l", "bai l", "a li yun").
        let tokens: Vec<&str> = trimmed.split_whitespace().collect();
        if tokens.len() >= 2
            && tokens
                .iter()
                .all(|tok| !tok.is_empty() && tok.chars().all(|ch| ch.is_ascii_lowercase()))
            && tokens.iter().any(|tok| tok.len() == 1)
        {
            return true;
        }
        // CJK characters deleted and replaced by a single isolated lowercase
        // Latin letter directly adjacent to CJK (e.g. "阿里云白练" -> "阿里云b").
        if removed.iter().copied().any(is_cjk)
            && trimmed.len() == 1
            && trimmed.chars().all(|ch| ch.is_ascii_lowercase())
        {
            return true;
        }
    }
    false
}

/// Additional early-commit deferral: when the user just replaced CJK text
/// directly adjacent to CJK with an unspaced all-lowercase Latin string (e.g.
/// `阿里云白练` -> `阿里云bailian`), defer the 2.5s early idle commit so Chinese
/// IME composition has time to commit before classification.
fn looks_like_pending_pinyin_typing(diff: &DiffCache) -> bool {
    if !diff.before_chars.iter().copied().any(is_cjk)
        || !diff.after_chars.iter().copied().any(is_cjk)
    {
        return false;
    }
    let after_chars = &diff.after_chars;
    for &[a, b, c, d] in &diff.groups {
        let removed = &diff.before_chars[a..b];
        let added: String = diff.after_chars[c..d].iter().collect();
        let trimmed = added.trim();
        let adjacent_cjk = (c > 0 && is_cjk(after_chars[c - 1]))
            || (d < after_chars.len() && is_cjk(after_chars[d]));
        if adjacent_cjk
            && removed.iter().copied().any(is_cjk)
            && !trimmed.is_empty()
            && trimmed.len() <= 20
            && trimmed.chars().all(|ch| ch.is_ascii_lowercase())
        {
            return true;
        }
    }
    false
}

pub fn plausible(before: &str, after: &str) -> bool {
    plausible_diff(&DiffCache::new(before, after))
}

fn plausible_diff(diff: &DiffCache) -> bool {
    let (before, after) = (&diff.before, &diff.after);
    let (before_len, after_len) = (diff.before_chars.len(), diff.after_chars.len());
    if before.is_empty()
        || after.is_empty()
        || before == after
        || (after_len as f64) < (before_len as f64 * 0.2)
    {
        return false;
    }
    let groups = &diff.groups;
    if groups.is_empty() || groups.len() > 5 {
        return false;
    }
    // Measure rewrite magnitude from raw non-equal opcodes so identifier-aware
    // group merging does not artificially inflate removed/added counts.
    let mut removed = 0usize;
    let mut added = 0usize;
    let mut unchanged_alnum = 0usize;
    for &(tag, [a, b, c, d]) in &diff.ops {
        if tag == "equal" {
            unchanged_alnum += diff.before_chars[a..b]
                .iter()
                .filter(|ch| ch.is_alphanumeric())
                .count();
        } else {
            removed += b - a;
            added += d - c;
        }
    }
    let trim_chars = [
        ' ', '。', '！', '？', '!', '?', '.', ',', '，', '、', '；', ';',
    ];
    let a = before.trim_matches(trim_chars);
    let b = after.trim_matches(trim_chars);
    let a_cjk = a.chars().filter(|&ch| is_cjk(ch)).count();
    let b_cjk = b.chars().filter(|&ch| is_cjk(ch)).count();
    let short = (2..=12).contains(&length(a))
        && (2..=32).contains(&length(b))
        && a_cjk <= 6
        && b_cjk <= 8
        && SHORT_TERM.is_match(a)
        && SHORT_TERM.is_match(b);
    let short_sentence_fix = before_len <= 30
        && groups.len() <= 2
        && unchanged_alnum >= 2
        && removed * 4 <= before_len * 3
        && after_len <= before_len * 3 + 12;
    (short
        || short_sentence_fix
        || (removed as f64 <= before_len as f64 * 0.5 && removed + added <= 4.max(before_len * 2)))
        && removed.max(added) <= 8000
}
pub enum Progress {
    Pending,
    Finished(Option<Value>),
}
pub struct Observation {
    pub id: String,
    original: Value,
    raw: String,
    pasted: String,
    recording: Value,
    mode: String,
    original_text: String,
    baseline: Option<String>,
    baseline_set_at: Option<f64>,
    original_replaced: String,
    span: Option<(usize, usize)>,
    latest: String,
    last_change: Option<f64>,
    last_poll_readable: bool,
    last_observed_raw: Option<String>,
    unchanged_polls: u8,
    diff: OnceLock<DiffCache>,
    ime: OnceLock<(bool, bool)>,
    post_deadline: f64,
    deadline: f64,
}
impl Observation {
    pub fn prepare(id: String, original: Value, paste: &Value, now: f64) -> Option<Self> {
        let original_text = bounded(&original)?;
        let pasted = normalized(string(paste, "text"));
        if pasted.is_empty() || length(&pasted) > 8000 {
            return None;
        }
        let selection = original["selection_length"].as_u64().unwrap_or(0) as usize;
        if length(&original_text) + length(&pasted) - length(&original_text).min(selection) > 8000 {
            return None;
        }
        Some(Self {
            id,
            original,
            raw: string(paste, "raw_text").chars().take(8000).collect(),
            pasted,
            recording: paste["recording_id"].clone(),
            mode: string(paste, "mode").into(),
            original_text,
            baseline: None,
            baseline_set_at: None,
            original_replaced: String::new(),
            span: None,
            latest: String::new(),
            last_change: None,
            last_poll_readable: true,
            last_observed_raw: None,
            unchanged_polls: 0,
            diff: OnceLock::new(),
            ime: OnceLock::new(),
            post_deadline: now + 1.0,
            deadline: now + BASE_WINDOW_SECS + 1.0,
        })
    }
    pub fn target_id(&self) -> &str {
        string(&self.original, "target_id")
    }
    pub fn app_bundle_id(&self) -> &str {
        string(&self.original, "app_bundle_id")
    }
    pub fn expired(&self, now: f64) -> bool {
        now >= if self.baseline.is_some() {
            self.deadline
        } else {
            self.post_deadline
        }
    }
    fn expected(&self) -> Option<String> {
        let start = self.original["selection_start"].as_u64()? as usize;
        let count = self.original["selection_length"].as_u64()? as usize;
        if start > length(&self.original_text) {
            return None;
        }
        Some(format!(
            "{}{}{}",
            slice(&self.original_text, 0, start),
            self.pasted,
            slice(
                &self.original_text,
                (start + count).min(length(&self.original_text)),
                length(&self.original_text)
            )
        ))
    }
    fn reconstruct(&self, current: &str) -> Option<String> {
        if let Some(expected) = self.expected() {
            return Some(expected);
        }
        if current.is_empty() || current == self.original_text {
            return None;
        }
        let (start, end, _) = bounds(&self.original_text, current);
        Some(format!(
            "{}{}{}",
            slice(&self.original_text, 0, start),
            self.pasted,
            slice(&self.original_text, end, length(&self.original_text))
        ))
    }
    fn set_baseline(&mut self, baseline: String, current: Option<String>, now: f64) -> bool {
        if length(&baseline) > 8000 {
            return false;
        }
        let (change, end, _) = bounds(&self.original_text, &baseline);
        let positions: Vec<_> = baseline
            .match_indices(&self.pasted)
            .map(|(byte, _)| baseline[..byte].chars().count())
            .collect();
        let Some(start) = positions.into_iter().min_by_key(|p| p.abs_diff(change)) else {
            return false;
        };
        let finish = start + length(&self.pasted);
        self.span = Some((start, finish));
        self.original_replaced = slice(&self.original_text, change, end);
        self.latest = slice(&baseline, start, finish);
        if let Some(current) = current {
            let projected = project(&baseline, &current, start, finish);
            if projected != self.latest {
                self.latest = projected;
                self.diff.take();
                self.ime.take();
                self.last_change = Some(now);
            }
        }
        self.baseline = Some(baseline);
        self.baseline_set_at = Some(now);
        self.deadline = now + BASE_WINDOW_SECS;
        true
    }
    fn baseline_span(&self) -> Option<String> {
        let baseline = self.baseline.as_ref()?;
        let (start, end) = self.span?;
        Some(slice(baseline, start, end))
    }
    fn diff(&self) -> &DiffCache {
        self.diff
            .get_or_init(|| DiffCache::new(&self.baseline_span().unwrap(), &self.latest))
    }

    fn ime(&self) -> (bool, bool) {
        *self.ime.get_or_init(|| {
            let diff = self.diff();
            (unsettled_ime(diff), looks_like_pending_pinyin_typing(diff))
        })
    }

    pub(crate) fn candidates(&self, evidence: &Value) -> Vec<Value> {
        learning::split_cached(evidence, &self.id, self.diff())
    }

    pub fn next_poll_delay(&self, now: f64) -> Duration {
        let millis = match self.unchanged_polls {
            0 => 100,
            1 => 250,
            _ => 500,
        };
        let deadline = if self.baseline.is_some() {
            self.deadline
        } else {
            self.post_deadline
        };
        Duration::from_millis(millis).min(Duration::from_secs_f64((deadline - now).max(0.0)))
    }

    fn completed(&self, now: f64, committed: bool) -> Progress {
        if !committed
            && (!self.last_poll_readable
                || self
                    .last_change
                    .is_some_and(|t| now - t < UNSETTLED_GUARD_SECS))
        {
            return Progress::Finished(None);
        }
        if self.baseline.is_none() || self.ime().0 || !plausible_diff(self.diff()) {
            return Progress::Finished(None);
        }
        Progress::Finished(learning::evidence(&json!({"raw_text":self.raw,"pasted_text":self.pasted,"original_text":self.original_replaced,
            "baseline_text":self.diff().before,"edited_text":self.latest,"app_bundle_id":self.original["app_bundle_id"],"app_name":self.original["app_name"],
            "mode_name":self.mode,"recording_id":self.recording,"observation_id":self.id})).ok())
    }
    pub fn deadline(&self, now: f64) -> Progress {
        self.completed(now, false)
    }
    pub fn poll(
        &mut self,
        focused: &Value,
        retained: &Value,
        now: f64,
        finishing: bool,
    ) -> Progress {
        let focused_same = same(&self.original, focused);
        let retained_same = same(&self.original, retained);
        let verified_focus_loss = !focused_same && (!focused.is_null() || retained_same);
        let unreadable_poll = !focused_same && focused.is_null() && retained.is_null();
        let committed = finishing || verified_focus_loss;
        let current = if focused_same { focused } else { retained };
        let same_target = same(&self.original, current);
        if same_target && current["is_secure"] == true {
            return Progress::Finished(None);
        }
        let raw = same_target.then(|| string(current, "value"));
        if raw.is_none() {
            self.last_observed_raw = None;
        }
        let unchanged = raw.is_some() && raw == self.last_observed_raw.as_deref();
        self.unchanged_polls = if unchanged {
            self.unchanged_polls.saturating_add(1)
        } else {
            0
        };
        if self.baseline.is_none() {
            if unchanged {
                return if committed || now >= self.post_deadline {
                    Progress::Finished(None)
                } else {
                    Progress::Pending
                };
            }
            if unreadable_poll && !finishing {
                return if now >= self.post_deadline {
                    Progress::Finished(None)
                } else {
                    Progress::Pending
                };
            }
            if !same_target {
                return Progress::Finished(None);
            }
            let Some(value) = bounded(current) else {
                return Progress::Finished(None);
            };
            self.last_observed_raw = raw.map(str::to_owned);
            let reconstruction = if committed {
                self.reconstruct(&value).map(|b| (b, Some(value.clone())))
            } else if let Some(expected) = self.expected()
                && value != self.original_text
            {
                Some((
                    expected.clone(),
                    (value != expected).then_some(value.clone()),
                ))
            } else if value.contains(&self.pasted) {
                Some((value.clone(), None))
            } else {
                self.reconstruct(&value).map(|b| (b, Some(value.clone())))
            };
            if let Some((baseline, observed)) = reconstruction {
                if !self.set_baseline(baseline, observed, now) {
                    return Progress::Finished(None);
                }
                return if committed {
                    self.completed(now, true)
                } else {
                    Progress::Pending
                };
            }
            return if now >= self.post_deadline {
                Progress::Finished(None)
            } else {
                Progress::Pending
            };
        }
        if unreadable_poll && !finishing {
            self.last_poll_readable = false;
            return if now >= self.deadline {
                self.completed(now, false)
            } else {
                Progress::Pending
            };
        }
        if !committed && now >= self.deadline {
            return self.completed(now, false);
        }
        if same_target {
            self.last_poll_readable = true;
        }
        if same_target && !unchanged {
            let Some(value) = bounded(current) else {
                return Progress::Finished(None);
            };
            // Clearing the entire field discards the observation rather than
            // committing an earlier intermediate sample.
            if value.is_empty() {
                return Progress::Finished(None);
            }
            self.last_observed_raw = raw.map(str::to_owned);
            let (start, end) = self.span.unwrap();
            let projected = project(self.baseline.as_ref().unwrap(), &value, start, end);
            if projected != self.latest {
                self.latest = projected;
                self.diff.take();
                self.ime.take();
                self.last_change = Some(now);
                if let (Some(before), Some(baseline_at)) =
                    (self.baseline_span(), self.baseline_set_at)
                    && self.latest != before
                {
                    let extended = (now + EDIT_GRACE_SECS).min(baseline_at + MAX_WINDOW_SECS);
                    if extended > self.deadline {
                        self.deadline = extended;
                    }
                }
            }
        }
        if committed
            || (focused_same
                && self
                    .last_change
                    .is_some_and(|t| now - t >= IDLE_COMMIT_SECS)
                && self.latest != self.diff().before
                && self.ime() == (false, false))
        {
            self.completed(now, true)
        } else {
            Progress::Pending
        }
    }
}
