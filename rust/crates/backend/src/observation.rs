// SPDX-License-Identifier: GPL-3.0-only
//! The frontend supplies bounded AX snapshots. Timing, target admission,
//! pasted-span projection and edit eligibility remain in the Rust backend.
use crate::learning::{self, DiffCache, length, slice, string};
use serde_json::{Value, json};
use std::{
    ops::Range,
    sync::{LazyLock, OnceLock},
    time::Duration,
};

fn normalized(value: &str) -> String {
    normalize_with_boundaries(value, |_| {})
}

fn normalize_with_boundaries(value: &str, mut boundary: impl FnMut(usize)) -> String {
    let mut text = String::new();
    let mut previous_cr = false;
    let mut scalars = 0usize;
    boundary(0);
    for ch in value.chars() {
        let output = match ch {
            '\r' => Some('\n'),
            '\n' if previous_cr => None,
            '\u{200b}' | '\u{200c}' | '\u{200d}' | '\u{feff}' => None,
            ch => Some(ch),
        };
        if let Some(ch) = output {
            text.push(ch);
            scalars = scalars.saturating_add(1);
        }
        previous_cr = ch == '\r';
        boundary(scalars);
    }
    text
}

fn bounded_raw(value: &Value) -> Option<&str> {
    let raw = string(value, "value");
    (!value.is_null() && value["is_secure"] != true && raw.len() <= MAX_AX_SCALARS * 4)
        .then_some(raw)
}

fn bounded(value: &Value) -> Option<String> {
    let text = normalized(bounded_raw(value)?);
    (length(&text) <= MAX_AX_SCALARS).then_some(text)
}
fn same(a: &Value, b: &Value) -> bool {
    !a.is_null() && !b.is_null() && a["pid"] == b["pid"] && a["target_id"] == b["target_id"]
}
fn changed_bounds(a: &[char], b: &[char]) -> (usize, usize, usize) {
    let prefix = a.iter().zip(b).take_while(|(a, b)| a == b).count();
    let suffix = a[prefix..]
        .iter()
        .rev()
        .zip(b[prefix..].iter().rev())
        .take_while(|(a, b)| a == b)
        .count();
    (
        prefix,
        a.len().saturating_sub(suffix),
        b.len().saturating_sub(suffix),
    )
}

fn bounds(before: &str, after: &str) -> (usize, usize, usize) {
    changed_bounds(
        &before.chars().collect::<Vec<_>>(),
        &after.chars().collect::<Vec<_>>(),
    )
}

const MAX_AX_SCALARS: usize = 8_000;
const MAX_PROJECTION_OPS: usize = 250_000;

enum UniqueOccurrence {
    None,
    One(usize),
    Multiple,
}

fn find_unique_overlapping_occurrence(haystack: &str, needle: &str) -> UniqueOccurrence {
    if needle.is_empty() {
        return UniqueOccurrence::None;
    }
    let mut found: Option<usize> = None;
    let mut scalar_offset = 0usize;
    let mut byte_offset = 0usize;
    while let Some(rel_byte) = haystack[byte_offset..].find(needle) {
        let match_byte = byte_offset + rel_byte;
        scalar_offset += haystack[byte_offset..match_byte].chars().count();
        if found.is_some() {
            return UniqueOccurrence::Multiple;
        }
        found = Some(scalar_offset);
        let Some(first_ch) = haystack[match_byte..].chars().next() else {
            break;
        };
        byte_offset = match_byte + first_ch.len_utf8();
        scalar_offset += 1;
    }
    match found {
        Some(pos) => UniqueOccurrence::One(pos),
        None => UniqueOccurrence::None,
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum ProjectionOutcome {
    Projected(String),
    Uncertain,
}

fn within_diff_budget(a: usize, b: usize, max_ops: usize) -> bool {
    // At each depth the matcher searches disjoint subrectangles of the
    // changed middle. Each split consumes at least one row and column.
    a.saturating_mul(b).saturating_mul(a.min(b)) <= max_ops
}

/// Project a pasted range in Unicode scalar offsets. Equal surrounding
/// context anchors the local window before the recursive matcher runs.
pub fn project_bounded(
    before: &str,
    after: &str,
    pasted_hint: Option<Range<usize>>,
    max_ops: usize,
) -> ProjectionOutcome {
    let before: Vec<_> = before.chars().take(MAX_AX_SCALARS + 1).collect();
    let after: Vec<_> = after.chars().take(MAX_AX_SCALARS + 1).collect();
    let hint = pasted_hint.unwrap_or(0..before.len());
    if before.len() > MAX_AX_SCALARS
        || after.len() > MAX_AX_SCALARS
        || hint.start > hint.end
        || hint.end > before.len()
    {
        return ProjectionOutcome::Uncertain;
    }
    let (prefix, a_end, b_end) = changed_bounds(&before, &after);
    if !within_diff_budget(
        a_end.saturating_sub(prefix),
        b_end.saturating_sub(prefix),
        max_ops.min(MAX_PROJECTION_OPS),
    ) {
        return ProjectionOutcome::Uncertain;
    }
    // Keep the whole hinted span and exclude verified matching context.
    // Insertions at either edge of the span remain visible to the matcher.
    let start = prefix.min(hint.start);
    let suffix = before
        .len()
        .saturating_sub(a_end)
        .min(before.len().saturating_sub(hint.end));
    let before = &before[start..before.len().saturating_sub(suffix)];
    let after = &after[start..after.len().saturating_sub(suffix)];
    let (start, end) = (
        hint.start.saturating_sub(start),
        hint.end.saturating_sub(start),
    );
    let mut result = String::new();
    for (tag, [a, b, c, d]) in learning::opcodes(before, after) {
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
            let first = c.saturating_add(overlap_start.saturating_sub(a));
            let last = c.saturating_add(overlap_end.saturating_sub(a));
            let Some(matching) = after.get(first..last) else {
                return ProjectionOutcome::Uncertain;
            };
            result.extend(matching);
        } else if tag == "replace" {
            result.extend(&after[c..d]);
        }
    }
    ProjectionOutcome::Projected(result)
}

pub fn project(baseline: &str, edited: &str, start: usize, end: usize) -> String {
    match project_bounded(baseline, edited, Some(start..end), MAX_PROJECTION_OPS) {
        ProjectionOutcome::Projected(text) => text,
        ProjectionOutcome::Uncertain => String::new(),
    }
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
        let adjacent_cjk = c
            .checked_sub(1)
            .and_then(|i| after_chars.get(i))
            .copied()
            .is_some_and(is_cjk)
            || after_chars.get(d).copied().is_some_and(is_cjk);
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
            unchanged_alnum = unchanged_alnum.saturating_add(
                diff.before_chars[a..b]
                    .iter()
                    .filter(|ch| ch.is_alphanumeric())
                    .count(),
            );
        } else {
            removed = removed.saturating_add(b.saturating_sub(a));
            added = added.saturating_add(d.saturating_sub(c));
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
        && removed.saturating_mul(4) <= before_len.saturating_mul(3)
        && after_len <= before_len.saturating_mul(3).saturating_add(12);
    (short
        || short_sentence_fix
        || (removed as f64 <= before_len as f64 * 0.5
            && removed.saturating_add(added) <= 4.max(before_len.saturating_mul(2))))
        && removed.max(added) <= 8000
}
pub enum Progress {
    Pending,
    Finished(Option<Value>),
}
#[cfg(feature = "perf-test")]
pub(crate) type ProjectionHook = std::sync::Arc<dyn Fn() + Send + Sync>;

pub struct Observation {
    pub id: String,
    post_paste: bool,
    original: Value,
    observed_target_id: String,
    observed_bundle_id: String,
    raw: String,
    pasted: String,
    recording: Value,
    mode: String,
    original_text: String,
    selection: Option<Range<usize>>,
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
    #[cfg(feature = "perf-test")]
    before_projection: Option<ProjectionHook>,
}
impl Observation {
    pub fn prepare(id: String, original: Value, paste: &Value, now: f64) -> Option<Self> {
        let raw = bounded_raw(&original)?;
        let pasted_raw = string(paste, "text");
        if pasted_raw.len() > MAX_AX_SCALARS * 4 {
            return None;
        }
        let mut boundaries = Vec::new();
        let original_text = normalize_with_boundaries(raw, |offset| boundaries.push(offset));
        let selection = match (
            original["selection_start"].as_u64(),
            original["selection_length"].as_u64(),
        ) {
            (Some(start), Some(count)) => {
                let start = usize::try_from(start).ok()?;
                let count = usize::try_from(count).ok()?;
                Some(*boundaries.get(start)?..*boundaries.get(start.checked_add(count)?)?)
            }
            _ => None,
        };
        let pasted = normalized(pasted_raw);
        if pasted.is_empty() || length(&pasted) > MAX_AX_SCALARS {
            return None;
        }
        let original_len = length(&original_text);
        let replaced = selection.as_ref().map_or(0, Range::len);
        if original_len > MAX_AX_SCALARS
            || original_len
                .saturating_sub(replaced)
                .saturating_add(length(&pasted))
                > MAX_AX_SCALARS
        {
            return None;
        }
        Some(Self {
            id,
            post_paste: false,
            original,
            observed_target_id: String::new(),
            observed_bundle_id: String::new(),
            raw: string(paste, "raw_text").chars().take(8000).collect(),
            pasted,
            recording: paste["recording_id"].clone(),
            mode: string(paste, "mode").into(),
            original_text,
            selection,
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
            #[cfg(feature = "perf-test")]
            before_projection: None,
        })
    }
    pub fn prepare_post_paste(id: String, paste: &Value, now: f64) -> Option<Self> {
        let pasted_raw = string(paste, "text");
        if pasted_raw.len() > MAX_AX_SCALARS * 4 {
            return None;
        }
        let pasted = normalized(pasted_raw);
        if pasted.is_empty() || length(&pasted) > MAX_AX_SCALARS {
            return None;
        }
        Some(Self {
            id,
            post_paste: true,
            original: Value::Null,
            observed_target_id: String::new(),
            observed_bundle_id: String::new(),
            raw: string(paste, "raw_text").chars().take(8000).collect(),
            pasted,
            recording: paste["recording_id"].clone(),
            mode: string(paste, "mode").into(),
            original_text: String::new(),
            selection: None,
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
            #[cfg(feature = "perf-test")]
            before_projection: None,
        })
    }
    #[cfg(feature = "perf-test")]
    pub(crate) fn with_projection_hook(mut self, hook: Option<ProjectionHook>) -> Self {
        self.before_projection = hook;
        self
    }
    pub fn has_baseline(&self) -> bool {
        self.baseline.is_some()
    }
    pub fn target_id(&self) -> &str {
        let id = string(&self.original, "target_id");
        if id.is_empty() {
            &self.observed_target_id
        } else {
            id
        }
    }
    pub fn app_bundle_id(&self) -> &str {
        let bundle = string(&self.original, "app_bundle_id");
        if bundle.is_empty() {
            &self.observed_bundle_id
        } else {
            bundle
        }
    }
    pub fn expired(&self, now: f64) -> bool {
        now >= self.deadline_at()
    }
    pub(crate) fn deadline_at(&self) -> f64 {
        if self.baseline.is_some() {
            self.deadline
        } else {
            self.post_deadline
        }
    }
    fn expected(&self) -> Option<String> {
        let selection = self.selection.as_ref()?;
        Some(format!(
            "{}{}{}",
            slice(&self.original_text, 0, selection.start),
            self.pasted,
            slice(
                &self.original_text,
                selection.end,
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
        if length(&baseline) > MAX_AX_SCALARS {
            return false;
        }
        let (change, end, _) = bounds(&self.original_text, &baseline);
        let (mut previous_byte, mut scalar) = (0, 0usize);
        let preferred_start = self.selection.as_ref().map_or(change, |range| range.start);
        let pasted_len = length(&self.pasted);
        let start = if slice(
            &baseline,
            preferred_start,
            preferred_start.saturating_add(pasted_len),
        ) == self.pasted
        {
            Some(preferred_start)
        } else {
            baseline
                .match_indices(&self.pasted)
                .map(|(byte, _)| {
                    scalar = scalar.saturating_add(baseline[previous_byte..byte].chars().count());
                    previous_byte = byte;
                    scalar
                })
                .min_by_key(|p| p.abs_diff(preferred_start))
        };
        let Some(start) = start else {
            return false;
        };
        let Some(finish) = start.checked_add(pasted_len) else {
            return false;
        };
        self.span = Some((start, finish));
        self.original_replaced = slice(&self.original_text, change, end);
        self.latest = slice(&baseline, start, finish);
        if let Some(current) = current
            && self
                .apply_projection(&baseline, &current, start..finish, now)
                .is_none()
        {
            return false;
        }
        self.baseline = Some(baseline);
        self.baseline_set_at = Some(now);
        self.deadline = now + BASE_WINDOW_SECS;
        true
    }
    fn apply_projection(
        &mut self,
        baseline: &str,
        current: &str,
        span: Range<usize>,
        now: f64,
    ) -> Option<bool> {
        #[cfg(feature = "perf-test")]
        if let Some(hook) = &self.before_projection {
            hook();
        }
        let projected = {
            use vocal_more_core::diagnostics::{Span, Stage};
            let _timing = Span::new(Stage::AxProjection);
            project_bounded(baseline, current, Some(span.clone()), MAX_PROJECTION_OPS)
        };
        let ProjectionOutcome::Projected(text) = projected else {
            return None;
        };
        if text == self.latest {
            return Some(false);
        }
        let original = slice(baseline, span.start, span.end);
        let (prefix, a_end, b_end) = bounds(&original, &text);
        // The eligibility/IME diff also uses the recursive matcher.
        if !within_diff_budget(
            a_end.saturating_sub(prefix),
            b_end.saturating_sub(prefix),
            MAX_PROJECTION_OPS,
        ) {
            return None;
        }
        self.latest = text;
        self.diff.take();
        self.ime.take();
        self.last_change = Some(now);
        Some(true)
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
        Duration::from_millis(millis).min(Duration::from_secs_f64(
            (deadline - now).clamp(0.0, 0.5).max(0.0),
        ))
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
    pub fn flush(&self, now: f64) -> Progress {
        self.completed(now, true)
    }
    fn poll_post_paste_initial(
        &mut self,
        focused: &Value,
        now: f64,
        finishing: bool,
        focused_matches_target: bool,
    ) -> Progress {
        if !focused_matches_target || focused.is_null() || focused["is_secure"] == true {
            return Progress::Finished(None);
        }
        let target_id = string(focused, "target_id");
        if !target_id.is_empty() {
            self.observed_target_id = target_id.to_owned();
        }
        let bundle_id = string(focused, "app_bundle_id");
        if !bundle_id.is_empty() {
            self.observed_bundle_id = bundle_id.to_owned();
        }
        let Some(raw) = bounded_raw(focused) else {
            return Progress::Finished(None);
        };
        let mut boundaries = Vec::new();
        let value = normalize_with_boundaries(raw, |offset| boundaries.push(offset));
        if length(&value) > MAX_AX_SCALARS {
            return Progress::Finished(None);
        }
        let pasted_len = length(&self.pasted);
        let span = match focused["selection_start"].as_u64() {
            Some(raw_start) => {
                if focused["selection_length"].as_u64().unwrap_or(0) == 0
                    && let Some(caret) = usize::try_from(raw_start)
                        .ok()
                        .and_then(|offset| boundaries.get(offset).copied())
                    && caret >= pasted_len
                    && slice(&value, caret - pasted_len, caret) == self.pasted
                {
                    Some((caret - pasted_len, caret))
                } else {
                    None
                }
            }
            None => match find_unique_overlapping_occurrence(&value, &self.pasted) {
                UniqueOccurrence::One(start) => {
                    start.checked_add(pasted_len).map(|end| (start, end))
                }
                UniqueOccurrence::Multiple => return Progress::Finished(None),
                UniqueOccurrence::None => None,
            },
        };
        if let Some((start, end)) = span {
            self.original = focused.clone();
            self.baseline = Some(value);
            self.baseline_set_at = Some(now);
            self.span = Some((start, end));
            self.original_replaced.clear();
            self.latest = self.pasted.clone();
            self.last_observed_raw = Some(raw.to_owned());
            self.last_poll_readable = true;
            self.unchanged_polls = 0;
            self.deadline = now + BASE_WINDOW_SECS;
            return if finishing {
                self.completed(now, true)
            } else {
                Progress::Pending
            };
        }
        self.unchanged_polls = 0;
        if finishing || now >= self.post_deadline {
            Progress::Finished(None)
        } else {
            Progress::Pending
        }
    }
    pub fn poll(
        &mut self,
        focused: &Value,
        retained: &Value,
        now: f64,
        finishing: bool,
        focused_matches_target: bool,
    ) -> Progress {
        if self.post_paste && self.original.is_null() {
            return self.poll_post_paste_initial(focused, now, finishing, focused_matches_target);
        }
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
            let baseline = self.baseline.take().unwrap();
            let changed = self.apply_projection(&baseline, &value, start..end, now);
            self.baseline = Some(baseline);
            let Some(changed) = changed else {
                return Progress::Finished(None);
            };
            if changed
                && let (Some(before), Some(baseline_at)) =
                    (self.baseline_span(), self.baseline_set_at)
                && self.latest != before
            {
                let extended = (now + EDIT_GRACE_SECS).min(baseline_at + MAX_WINDOW_SECS);
                self.deadline = self.deadline.max(extended);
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

#[cfg(test)]
mod normalization_tests {
    use super::*;

    #[test]
    fn selection_is_remapped_before_building_the_paste_baseline() {
        let snapshot =
            json!({"value":"🦀\r\n\u{200b}中甲","selection_start":4,"selection_length":1});
        let paste = json!({"text":"字"});
        let observation =
            Observation::prepare("test".into(), snapshot.clone(), &paste, 0.0).unwrap();
        assert_eq!(observation.expected().as_deref(), Some("🦀\n字甲"));
        let mut invalid = snapshot;
        invalid["selection_length"] = json!(u64::MAX);
        assert!(Observation::prepare("test".into(), invalid, &paste, 0.0).is_none());
        assert_eq!(
            project_bounded("🦀", "中", Some(0..usize::MAX), 20),
            ProjectionOutcome::Uncertain
        );
    }
}
