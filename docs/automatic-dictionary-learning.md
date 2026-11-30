# Automatic Dictionary Learning

## Problem

Manual dictionary entry works when users already know which terms are likely to
be misrecognized. It does not learn from the higher-quality signal produced
when a user immediately corrects pasted dictation.

Automatic dictionary learning turns that edit into a candidate mapping:

```text
阿里云白练 -> 阿里云百炼
```

The feature is opt-in because the classification request sends bounded
dictation and edit context to DashScope.

## Runtime Flow

1. `DictationWorkflow` captures the focused editable Accessibility element
   immediately before `Cmd+V`.
2. A dedicated observer polls that exact element (supporting standard text controls and editable `AXWebArea` editors while staying fail-closed on secure/password fields and AX timeouts) and scopes changes to the text span introduced by the current paste.
3. Intermediate edits are coalesced: the final state wins. The observation window uses a 15-second base window with early idle commit after 2.5 seconds of quiet stability once a real edit exists, and active-edit grace extensions up to a 30-second cap. Unsettled IME pinyin composition fragments are withheld until finalized. The final diff is split using identifier- and boundary-aware hunk merging into at most five independently classifiable candidates, which are queued atomically as sibling jobs. Returning to the pasted baseline or clearing the field creates no job.
4. Leaving the field (verified focus transfer) commits the latest state; transient AX read failures do not trigger false focus-loss commits. If the user switches apps before the observer's first post-paste poll, the baseline is reconstructed from the pre-paste selection and the retained Accessibility element. Starting another paste captures the previous edit before insertion, even if the previous observer has not begun polling. Accessibility UTF-16 ranges are converted before text slicing.
5. Secure fields, excluded bundle IDs, clears, and large rewrites stop or discard the observation. Edits to pre-existing text outside the pasted span are ignored.
6. Plausible edits are written to `~/.vocal-more/dictionary-learning.sqlite3` along with bounded non-sensitive metadata (`app_name`).
7. A single background worker runs cheap local pre-filters (spoken filler deletions, pure numeric/date/version changes, and already-present dictionary mappings on new jobs only) and calls `deepseek-v4.1-flash-1017` via DashScope's OpenAI-compatible endpoint with structured candidate context (explicit `changed_before`/`changed_after`, `raw_asr_text`, `app_name`, and up to 8 related existing dictionary terms).
8. Local validation requires a minimal reusable name, technical term, or abbreviation whose alias-to-term replacement explains the entire candidate edit (tolerating exterior whitespace/prose punctuation around the edit while preserving significant technical symbols such as `C++`/`C#`/`.NET`). Chinese-Arabic numeric equivalence (`千问三点八` → `Qwen3.8`, `K八s` → `K8s`) is allowed, while version/numeric identifier changes (`qwen3.5` → `qwen3.7`) and ordinary rewrites are rejected even when the model reports high confidence.
9. Model confidence is diagnostic only. Common Chinese homophone swaps (such as `登录`/`登陆`, `权利`/`权力`) are blocked from automatic activation even after repeated occurrences. Eligible non-conflicting `add` candidates with English case/separator normalization (`shadcn ui` → `Shadcn/ui`, `vocal more` → `Vocal More`), Chinese-Arabic numeric stem matches (`Qwen三点八` → `Qwen3.8`), exact romanization matches, or syllable-aligned Chinese fuzzy/near-homophone matches can activate immediately. Other eligible candidates (such as cross-language transliterations like `克劳德` → `Claude`) need the same mapping in two independent dictations. Pending review cards are deduplicated and automatically closed once the mapping is applied or rejected.
10. A macOS notification is shown for both single-candidate and multi-candidate observations when automatic learning actually creates a term or adds at least one alias. Duplicate results and manually approved review items do not report an automatic-learning success.

The model request is fixed:

```text
model: deepseek-v4.1-flash-1017
temperature: 0
max_tokens: 256
stream: false
enable_thinking: false
response_format: json_object
```

The client uses DashScope's OpenAI-compatible endpoint. It does not use the
Batch API.

## Model Contract

The model must return one JSON object:

```json
{
  "decision": "add",
  "term": "阿里云百炼",
  "aliases": ["阿里云白练"],
  "confidence": 0.98,
  "reason_code": "proper_noun_correction",
  "term_type": "proper_name"
}
```

The local validator rejects:

- missing or sentence-sized terms;
- aliases absent from the original dictation;
- terms absent from the edited text;
- number, date, or time changes;
- punctuation-only mappings;
- dictionary conflicts and alias cycles.

Model output never mutates the dictionary without passing these checks.

## Multiple Edits in One Observation Window

The observer treats the 15-second window as a final-state transaction, not as
an event stream. For example:

```text
paste:        阿里云白练
intermediate: 阿里云百练
final:        阿里云百炼
evidence:     阿里云白练 -> 阿里云百炼
```

This avoids learning transient typos. The following boundaries are covered by
tests:

- several corrections to the same text produce only the final mapping;
- correcting and then reverting to the pasted text produces no job;
- edits made only to text that existed before the paste are ignored;
- simultaneous edits inside and outside the pasted span retain only the pasted
  segment as model evidence;
- a relevant edit made less than 500 ms before the deadline is discarded as
  unsettled;
- a field that becomes secure invalidates the entire observation;
- focus leaving the original Accessibility target ends the window and commits
  the last observed state.

One paste may produce up to five sibling model decisions when it contains
distant dictionary-worthy corrections. Nearby edit hunks are merged, repeated
identical mappings are deduplicated, and punctuation-only changes are ignored.
If the final diff contains more than five candidates, the whole observation is
discarded instead of learning a truncated subset. Sibling jobs are enqueued
atomically, validated and retried independently, remain independently
reversible, and produce one grouped success notification after the group
finishes.

## Persistence and Retry

SQLite owns pending, processing, retry, applied, review, ignored, failed, and
reverted states. Network and rate-limit failures retry with exponential
backoff, up to five attempts. Invalid JSON and non-retryable request failures
are marked failed.

Settings exposes the opt-in switch, excluded apps, and editable dictionary.
Candidate collection runs quietly; the removed learning-activity panel is not
needed for promotion. The confirmation table keeps only mappings, hashed
source IDs, and timestamps, allowing confirmations to survive restart after
full evidence is redacted. Existing dictionary entries are preserved.

The macOS fast path uses Foundation romanization with case/whitespace folding,
while preserving punctuation. Polyphonic words can miss the fast path and use
repeated confirmation. Other platforms use case-only matching. These checks
reduce false additions; they cannot prove a user's intent or eliminate model
classification mistakes.

Jobs record the model and prompt version so a future prompt change remains
auditable. Dictionary entries stay in the existing YAML format; SQLite stores
the source, confidence, aliases added, and enough mutation metadata to undo only
the automatic change. Full before/after evidence is redacted as soon as a job
reaches a terminal or review state; only pending and retryable work retains the
text needed for a future request.

## Configuration

```yaml
dictionary_learning:
  enabled: false
  excluded_bundle_ids:
    - com.1password.1password
    - com.apple.Terminal
```

The default is disabled. Enabling requires both an Accessibility permission and
a user-supplied DashScope API key. Disabling the feature prevents queued jobs
from being sent until it is enabled again.

## Concurrency Ownership

The observer and model queue have separate single-worker executors:

- the observer may wait for the bounded edit window but never blocks the
  finish-time dictation worker;
- the queue worker performs only non-realtime network and persistence work;
- preparing a new paste captures and finishes the previous observation before
  the next insertion; cancellation is reserved for shutdown or disabled learning;
- both workers have explicit `close()` paths;
- UI notifications are marshaled back to the main thread.

This preserves the runtime ownership rules in
`docs/concurrency-runtime-model.md`.
