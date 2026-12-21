# Post-Transcription Polish Pipeline — Domain Knowledge Map & Reference Index

> Problem-oriented reference index for Vocal More's two-stage dictation & post-transcription polish pipeline (streaming faithful ASR, native multimodal text polish, KV prefix caching, connection pre-warm, and deterministic output guardrails).
> Maintenance rules: link rather than copy; distinguish **External Sources**, **Local Observations**, **Live Measurements**, and **Inference**; update when a real counterexample changes a contract, a probe confirms/refutes an assumption, or an open gap closes.

## Core Design Principle: Clean Two-Stage Role Separation

- **Stage 1 = O(1) streaming faithful acoustic ASR**: Stream audio during speech with low-voice DSP (`+30 dB` whisper gain, `near_meeting_16k` VAD, `-0.25` threshold, weight-50 super-hotwords) and pre-commit chunks before Stop-Mic so final acoustic tail latency stays O(1) (~213–438 ms) regardless of utterance duration. **Stage 1 never rewrites or polishes.**
- **Stage 2 = 100% always-on native multimodal text polish LLM**: A single global post-transcription pass (`deepseek-v4.1-flash-1214`) receives the complete Stage-1 transcript, cursor/window/memory context, and optional focused screen ROI (`image_url`) to perform filler cleanup, self-correction resolution, structured formatting, and context-grounded entity fixes.
- **Zero double-editing**: Eliminates the latency and degradation of running inline Speech-LLM editing *plus* a second text rewrite.
- **Zero idle power**: All network readiness (HTTP/2 + TLS pre-warm) runs **only while the microphone is active** — zero 24/7 keepalive timers, zero idle wakeups, zero persistent orange mic dot.
- **Deterministic guardrails & lossless fallback**: Structural safety (assistant-reply drift, context echo, minimal-retention check, dynamic `max_tokens`) is enforced deterministically in Rust; any Stage-2 error, timeout, truncation, or guard trip degrades losslessly to the raw faithful Stage-1 transcript.

---

## 1. Retrieval Index (Read on Demand)

| Engineering problem | Read first (source & provenance) | Key assumptions & boundaries | Adopt vs. DO NOT import | Linked code / tests |
| --- | --- | --- | --- | --- |
| **Speech-LLM long-audio instruction degradation vs. Cascaded ASR + LLM** | • **[External]** *SpeechLLM-XL*, *NIM4-ASR*, *Qwen3-Omni* & Interspeech 2025–2026 GER / real-time pipeline studies<br>• **[Local Observation, 2026-12-21 ablation]** `qwen3.8-omni-flash-realtime` loses filler cleanup & numbered-list formatting on 40–59 s speech and dropped the 4th sentence in 2/3 trials on 18 s audio | • End-to-end Speech-LLMs trade off instruction adherence against acoustic sequence length; multi-turn/long-utterance attention drifts away from formatting rules.<br>• Running inline Omni editing followed by a 2nd LLM pass doubles tail latency (~2.9 s on 59 s speech) and compounds over-editing risk. | **Adopt**: Strict role split — Stage 1 faithful acoustic ASR + Stage 2 dedicated text/multimodal polish LLM (~1.3 s total on 59 s speech).<br>**Do NOT import**: Inline Speech-LLM double-editing or relying on Omni Realtime alone for long-form (>15 s) formatting/cleanup. | `rust/crates/backend/src/workflow.rs`, `rust/crates/backend/src/provider.rs` |
| **O(1) Streaming ASR & Low-Voice Whisper Grounding** | • **[Live Measurement, 2026-12-21]** `qwen-audio-3.1-asr-flash-message`: 73% pre-commit before Stop-Mic, 246–438 ms tail; `qwen-audio-3.1-asr-flash-streaming`: 213 ms tail<br>• **[Local Code]** `near_meeting_16k` VAD + `-0.25` `speech_noise_threshold` (low-voice profile) + weight-50 super-hotwords<br>• **[External, DashScope Spec]** Omni sidecar `input_audio_transcription` ignores `input_image_buffer` & `session.instructions` | • Dedicated streaming ASR pre-commits speech incrementally during capture, keeping Stop→Final independent of utterance duration.<br>• Omni's sidecar transcription channel cannot consume screen images or prompt instructions, so it cannot replace multimodal grounding.<br>• Low-voice open-office whisper requires aggressive VAD sensitivity (`-0.25`) + super-hotwords rather than default `0.2` thresholds. | **Adopt**: `qwen-audio-3.1-asr-flash-message` (default Stage 1, with `near_meeting_16k` + `-0.25` low-voice threshold + Embedding-ranked weight-50 super-hotwords); track `qwen-audio-3.1-asr-flash-streaming` (213 ms tail) as a low-tail transport option.<br>**Do NOT import**: Omni sidecar `input_audio_transcription` as a multimodal-aware ASR path. | `rust/crates/backend/src/provider.rs`, `rust/crates/backend/src/dictionary.rs`, `rust/crates/backend/assets/product-contract.json` |
| **Multimodal Post-Polish & KV Prefix Caching** | • **[External, DashScope Spec]** DashScope Context Cache implicit & explicit prefix caching rules<br>• **[Live Measurement, 2026-12-21 probe]** `deepseek-v4.1-flash-1214`: implicit 64-tok block cache hits even on ~450-tok compact prompts, ~200–220 tok/s, native `image_url` vision<br>• **[Live Measurement, 2026-12-21]** DashScope `prediction` param returns HTTP 200 as a silent no-op<br>• **[Live Measurement, 2026-12-21]** Cold HTTP/2 + TLS penalty: +45–80 ms pure TLS + +143–795 ms scheduling jitter | • Any dynamic text (cursor, window title, timestamp, memory) inside `system` busts KV prefix caching on every dictation.<br>• Keeping `system` static & compact (~450 tok) and placing `<context>`, `<transcript>`, and `image_url` in `user` unlocks 64-tok implicit cache hits.<br>• `qwen3.6-flash` faces upcoming deprecation and is excluded as default despite competitive speed.<br>• Mic-active `HEAD /compatible-mode/v1/models` warms the HTTP/2+TLS pool during speech with 0 idle wakeups. | **Adopt**: Static compact `system` + dynamic `user` (`<context>` / `<transcript>` / `image_url`); `deepseek-v4.1-flash-1214` native multimodal polish; mic-active `HEAD /compatible-mode/v1/models` pre-warm.<br>**Do NOT import**: Dynamic variables in `system`, DashScope `prediction` parameter (verified no-op), 24/7 keepalive pings, or `qwen3.6-flash` as default. | `rust/crates/backend/src/http.rs`, `rust/crates/backend/src/workflow.rs`, `rust/crates/desktop/src/platform/screen.rs` |
| **Over-Correction & Reliability Guardrails** | • **[Local Observation]** ADR-002 `zh_feishu_bitable` (`docs/references/smart-context-index.md`): blind 2nd-stage polish deleted valid particles ("以", "里"), raising CER 0% → 9.52%<br>• **[Local Code]** `guard.rs` (`AssistantReplyPrefix`, `RunawayExpansion`, `ContextEcho`) + minimal-retention guard<br>• **[Local Observation]** Hardcoded `max_tokens: 1024` hits `finish_reason=length` truncation cliff on >3–4 min recordings | • Unconstrained rewrites silently drop valid function words or turn dictated questions into assistant answers.<br>• Fixed `max_tokens: 1024` truncates long dictations mid-sentence when output length scales with transcript duration.<br>• Every guardrail must be fast, deterministic, and fail-open to Stage-1 faithful text (never drop the user's speech). | **Adopt**: Deterministic `guard.rs` checks (drift + echo + minimal-retention floor) + transcript-proportional dynamic `max_tokens` + lossless Stage-1 fallback on any timeout/error/truncation/guard trip.<br>**Do NOT import**: Fixed 1,024-token output caps or silent partial-text paste when `finish_reason == "length"`. | `rust/crates/backend/src/guard.rs`, `rust/crates/backend/src/http.rs`, `rust/crates/backend/src/workflow.rs`, `rust/crates/backend/src/text.rs` |

---

## 2. Living Architecture Contract (Stability Tiers)

| Layer / Contract | Stability | Protected Invariant / Change Boundary |
| --- | --- | --- |
| **Stage 1 / Stage 2 role split, lossless Stage-1 degradation, zero-idle pre-warm, deterministic guards** | **High (Foundation)** | Stage 1 produces faithful acoustic text only (no inline double-editing); Stage 2 is the sole editorial pass; any Stage-2 failure, timeout, `finish_reason=length` truncation, or `guard.rs` trip falls back losslessly to Stage 1; pre-warm runs strictly while mic is active (0 Hz idle wakeups); `max_tokens` scales dynamically with input transcript length. |
| **Stage 1 streaming transport & Stage 2 compatible-mode multimodal payload / HTTP pool pre-warm** | **Medium (Pluggable)** | Stage 1 WebSocket transport (`qwen-audio-3.1-asr-flash-message` / `streaming`) carries `near_meeting_16k` VAD, low-voice `-0.25` threshold, and Embedding-ranked weight-50 super-hotwords; Stage 2 uses DashScope OpenAI-compatible multimodal chat payload with strict static `system` vs. dynamic `user` (`<context>`, `<transcript>`, `image_url`) split and mic-active `HEAD /compatible-mode/v1/models` pool warm-up. |
| **Default polish model ID, compact prompt wording & ROI `detail` policy** | **Low (Flexible)** | Swappable behind `INLINE_REFINE_MODEL` / contract config without structural rewrites (`deepseek-v4.1-flash-1214` currently selected); compact `system` prompt tuned to stay prefix-cache-friendly; screen ROI resolution/`detail` tunable per latency/legibility probes. |

---

## 3. Live Benchmark Snapshot (2026-12-21, DashScope Beijing Direct)

> Provenance: All figures below are **[Live Measurements]** or **[Local Observations]** recorded on 2026-12-21 against DashScope Beijing Direct; unrecorded per-model figures from the broader 7-model sweep are intentionally omitted rather than interpolated.

### Stage 1 Streaming ASR & End-to-End Baseline

| Model / Path | Measured Latency / Behavior | Notes & Verdict |
| --- | --- | --- |
| `qwen-audio-3.1-asr-flash-message` | **73%** pre-commit before Stop-Mic; **246–438 ms** tail | **Adopted Stage 1 default.** O(1) Stop→Final tail; supports `near_meeting_16k` VAD, `-0.25` low-voice threshold, and weight-50 super-hotwords. |
| `qwen-audio-3.1-asr-flash-streaming` | **213 ms** tail | Fastest measured ASR tail; kept as pluggable low-tail transport alternative. |
| `qwen3.8-omni-flash-realtime` (inline baseline) | **~2.9 s** on 59 s speech (vs. **~1.3 s** Option B) | **[Local Ablation]** Loses filler cleanup & numbered lists on 40–59 s speech; dropped 4th sentence **2/3 times** on 18 s audio. Sidecar `input_audio_transcription` ignores `input_image_buffer` & `session.instructions`. |

### Stage 2 Polish LLM 7-Model Sweep & API Probes

| Candidate / Probe | Measured Performance / Finding | Status & Rationale |
| --- | --- | --- |
| `deepseek-v4.1-flash-1214` | **~200–220 tok/s**; implicit **64-tok** KV prefix cache hits on ~450-tok compact `system`; native `image_url` vision | **Selected default.** Best combined latency, multimodal screen grounding, edit fidelity, and model lifecycle stability. |
| `qwen3.6-flash` | Strong speed/quality candidate in sweep | **Excluded.** Upcoming `qwen3.6-flash` deprecation rules it out as a durable default. |
| `qwen-flash` | Fact corruption observed during polish | **Disqualified (Fidelity).** Altered factual content in dictated utterances. |
| `qwen3.5-35b-a3b` | Missed mid-utterance self-corrections | **Disqualified (Quality).** Failed to resolve speaker self-repairs reliably. |
| *Remaining 3 models in 7-model matrix* | Evaluated in same 2026-12-21 Beijing Direct sweep | **Not selected.** Dominated by `deepseek-v4.1-flash-1214` on latency × multimodal × fidelity Pareto frontier. |
| HTTP/2 + TLS cold connection | **+45–80 ms** pure TLS; **+143–795 ms** scheduling jitter | **Mitigated.** Mic-active `HEAD /compatible-mode/v1/models` pre-warms connection during speech with 0 idle wakeups. |
| DashScope `prediction` parameter | Returns HTTP 200 with zero latency reduction | **Rejected (Verified No-Op).** Do not send `prediction` expecting speculative decoding speedup. |

---

## 4. Decision & Counterexample Ledger (Active ADRs)

- **ADR-P01 (Option B Cascaded Native Multimodal Polish over Omni Inline Double-Editing)**:
  - *Decision*: Adopt **Option B** — `qwen-audio-3.1-asr-flash-message` (Stage 1 faithful streaming ASR) + 100% always-on `deepseek-v4.1-flash-1214` (Stage 2 native multimodal polish). Exclude `qwen3.6-flash` due to upcoming deprecation.
  - *Counterexample **CE-1***: On 59 s speech, Omni inline + refinement took **~2.9 s** vs. **~1.3 s** for Option B; on 40–59 s speech, Omni inline lost filler cleanup and numbered-list formatting; on 18 s audio, Omni inline dropped the 4th sentence in **2/3** runs.
  - *Reconsider when*: A single-pass streaming Speech-LLM empirically matches Option B's 40–60 s instruction adherence, zero sentence drops, visual ROI grounding, and ≤1.3 s tail latency without deprecation risk.
- **ADR-P02 (Global Single-Shot Stage 2 over Incremental Mid-Utterance Chunk Polishing for 3–60 s Dictation)**:
  - *Decision*: Run Stage 2 once globally on the complete Stage-1 transcript at Stop-Mic for standard 3–60 s dictations instead of incrementally polishing mid-utterance ASR chunks.
  - *Counterexample **CE-2***: Late mid-utterance self-corrections (revising an earlier clause at the end of a sentence) and cross-sentence numbered lists cannot be resolved accurately per chunk; incremental polishing locks in contradictory earlier edits or forces re-polishing anyway.
  - *Reconsider when*: Utterances routinely exceed ~90 s where single-shot output decode time dominates user-perceived Stop→Paste latency (see Open Research Gaps).
- **ADR-P03 (Static Compact `system` + Dynamic `user` Split & Mic-Active HTTP/2 Pre-Warm)**:
  - *Decision*: Keep Stage-2 `system` strictly static and compact (~450 tok), place all per-utterance `<context>`, `<transcript>`, and `image_url` inside `user`, and issue a non-blocking `HEAD /compatible-mode/v1/models` on mic start to warm the shared HTTP/2 + TLS pool.
  - *Evidence*: Live 2026-12-21 probes confirmed 64-tok implicit KV cache hits on `deepseek-v4.1-flash-1214` with the static prefix and measured +45–80 ms TLS + +143–795 ms cold scheduling spikes without pre-warm. Triggering pre-warm only while mic is active preserves the 0 Hz idle power invariant (`AGENTS.md`).
  - *Reconsider when*: DashScope changes implicit prefix-cache minimum thresholds or persistent QUIC/HTTP3 zero-RTT becomes natively supported without idle wakeups.
- **ADR-P04 (Minimal-Retention Guard + Dynamic `max_tokens`)**:
  - *Decision*: Enforce a deterministic minimal-retention floor alongside drift/echo checks in `guard.rs`, and compute Stage-2 `max_tokens` dynamically from input transcript length (with lossless Stage-1 fallback on `finish_reason=length` or guard trip).
  - *Counterexample **CE-4***: ADR-002 (`zh_feishu_bitable`) showed unconstrained polish deleting valid particles ("以", "里"), turning 0% CER into 9.52% CER.
  - *Counterexample **CE-5***: Hardcoded `max_tokens: 1024` hits a `finish_reason=length` truncation cliff on >3–4 min recordings, cutting off the tail of the dictation.
  - *Reconsider when*: Never relax lossless fallback; tune retention ratios only against labeled real-user dictation corpora.

---

## 5. Open Research Gaps

1. **CE-3 — Real Human Whisper + Visual-Only ROI A/B** *(Inference / Unverified)*: Controlled head-to-head on real human open-office low-voice whisper recordings with visual-only screen ROI (`qwen-audio-3.1-asr-flash-message` + DeepSeek `image_url` ROI vs. `omni_native` + DeepSeek) to verify whether pure-ASR Stage 1 loses any multimodal acoustic-visual cues compared to Omni on whisper audio.
2. **Ultra-Long >90 s Monologue Rollover Polishing** *(Design Gap)*: Single-shot Stage 2 works well for 3–60 s dictation (~200–220 tok/s), but >90 s monologues will eventually hit noticeable end-of-speech decode latency; investigate paragraph-boundary rollover polishing that preserves cross-paragraph numbering and late self-corrections.
3. **Cached-Token Discount Accounting (`rust/crates/backend/src/billing.rs`)** *(Implementation Gap)*: Update local cost estimation snapshots to account for DashScope implicit/explicit KV-cache cached input token discounts so reported dictation costs stay accurate under ADR-P03.
