# Always-On Mode — Research Map, Trade-off Analysis & Living Architecture Contract

> Research Mode knowledge asset for Vocal More's opt-in **Always-On continuous recording mode** (`always_on`).
> Maintenance rules: link to code/tests/sources rather than copying prose; revise or mark superseded when real execution evidence or counterexamples change a contract.

---

## 1. Decision Framing & Real Cases

- **User goal**: Keep local audio capture running throughout the workday so the system accumulates rich acoustic/temporal context (and lays a foundation for future context-powered features) while eliminating per-dictation microphone open/close overhead. Existing push-to-talk / hands-free shortcuts become **time-window markers** that extract and transcribe only the marked interval.
- **Target cases**:
  1. **Interactive Mark-Window Dictation (Live-Tee + Pre-roll)**: Always-On is `Listening`; user triggers hotkey (`Fn` hold or tap) to mark `[t_start, t_end]`, gets 0 ms mic startup, live streaming preview, full Smart Context (cursor, screen ROI, semantic memory, dictionary, scene, inline polish), auto-paste, and a linked `dictation_mark` span on the timeline — while underlying continuous capture never stops.
  2. **Retroactive Time-Range Slice Transcription**: Caller specifies `[t_start, t_end]` spanning multiple 60 s chunks (including the currently open segment); store extracts sample-accurate 16 kHz mono PCM16 across segment boundaries and transcribes via configured ASR provider.
  3. **All-Day Operation & Recovery**: Multi-segment rollover, crash recovery of unsealed `.wav.part` files, time + byte-cap retention pruning, sleep/lock suspension (`audio_lifecycle`), and automatic backoff recovery after device disconnect / route change.
- **Neighboring cases to protect**:
  1. **Manual mode preservation**: When `always_on.enabled == false` (default), zero background capture thread, zero disk writes, zero idle wakeups (0 Hz), zero persistent macOS orange mic dot, and unchanged `walkie_talkie` / `realtime_long` / 90 s burst standby behavior (`AGENTS.md`).
  2. **Explicit privacy & resource bounds**: Continuous audio never leaves the Mac unless explicitly marked for transcription; sleep/lock immediately releases the hardware mic; user can pause/resume or wipe stored audio with one click.

---

## 2. Domain Knowledge Map & Retrieval Index

| Engineering problem | Stability | Primary sources & prior art | Key assumptions & boundaries | Adopt vs. DO NOT import | Linked code / tests |
| --- | --- | --- | --- | --- | --- |
| **Mark-Window Slicing vs. Continuous All-Day Cloud ASR** | **High** | • Local DashScope contract & pricing (`rust/crates/backend/assets/product-contract.json`, `docs/dictation-models.md`)<br>• ADR-002 & ADR-005 (`docs/references/smart-context-index.md`)<br>• Alibaba Cloud Model Studio Realtime limits (600 s / 100 turns per Omni Realtime session; 60 RPM) | • Vocal More's ASR is 100% cloud-backed (DashScope Qwen3.8 Omni / Qwen Audio 3.1); no bundled local ASR weights.<br>• Low-voice open-office whisper (+30 dB gain) amplifies ambient speech/noise.<br>• Smart Context (focused cursor/window/scene/Prompt mode) is known only at dictation time. | **Adopt**: Continuous local rolling audio capture + **Live-Tee on Mark** (zero mic open delay, ~430 ms stop→paste, full Smart Context) + **Sample-Accurate Range Slicing** for retroactive/offline transcription.<br>**Do NOT import**: 24/7 continuous cloud WebSocket streaming or unapproved multi-hundred-MB local ASR model downloads. | `rust/crates/backend/src/always_on/`, `rust/crates/backend/src/application.rs` |
| **Rolling Segmented Audio Storage & Timeline Index** | **High** | • *Screenpipe* (`screenpipe-audio` + SQLite metadata / decoupled media chunks)<br>• *Limitless* / *Rewind* / *Omi* circular pre-roll ring + segmented storage<br>• WAV RIFF 32-bit size limit (4 GiB) & crash-safe temp-file rename (`rust/crates/core/src/recording.rs`) | • 16 kHz mono PCM16 = `32,000 B/s` = `1.92 MB/min` = `115.2 MB/hr` (~922 MB per 8 h workday).<br>• Monolithic WAV hits 4 GiB limit and loses hours on crash; SQLite BLOBs bloat DB and stall WAL checkpoints.<br>• Contiguous segment timing must derive from exact PCM sample count (`pcm_bytes / 32` ms) to avoid NTP/clock-drift seams. | **Adopt**: Fixed-duration WAV segments (default 60 s, `.wav.part` → atomic header patch + rename) + decoupled `timeline.sqlite` (`segments`, `spans`, `events`, WAL mode) + bounded RAM pre-roll ring + dual TTL (`retention_hours`) and byte-cap (`max_storage_mb`) pruner.<br>**Do NOT import**: Monolithic single-file recording, audio BLOBs inside SQLite, or hot-path `F_FULLFSYNC` per chunk. | `rust/crates/backend/src/always_on/store.rs`, `rust/crates/backend/src/always_on/ring.rs` |
| **macOS CoreAudio Long-Running Capture, Bluetooth HFP/SCO & Sleep/Wake Recovery** | **High** | • Apple CoreAudio HAL (`AudioDeviceCreateIOProcID`, `kAudioDevicePropertyDeviceIsAlive`, `kAudioDevicePropertyNominalSampleRate`)<br>• Apple macOS Privacy Indicator (orange mic dot) & `AVAudioEngineConfigurationChange`<br>• Existing native ABI v2 (`native/audio/include/vocal_more_audio.h`, `docs/concurrency-runtime-model.md`) | • Any open macOS input IOProc keeps the macOS orange mic dot lit and prevents deep audio subsystem sleep.<br>• Holding a Bluetooth headset mic open locks macOS into HFP/SCO (16 kHz mono degraded output instead of A2DP stereo).<br>• Sleep/lock without explicit teardown leaves zombie streams / stuck orange dot. | **Adopt**: Reuse single-owner `NativeAudio` two-phase drain (`vm_audio_begin_drain`/`vm_audio_finish_drain`), immediate teardown on `audio_lifecycle { suspended: true }` and user Pause, bounded exponential backoff recovery on route change/disconnect, and explicit Bluetooth HFP advisory in status UI.<br>**Do NOT import**: Silent device hijacking away from user's chosen mic, or competing second native capture handle. | `rust/crates/core/src/audio.rs`, `rust/crates/backend/src/always_on/supervisor.rs` |
| **Future Context Extensibility Seam** | **High** | • *Screenpipe* unified timeline coordinate model<br>• Vocal More `SemanticMemoryState` (`docs/references/smart-context-index.md`) | • Future features (background VAD transcription, meeting summaries, ambient memory ingestion, local search) need clean read/subscribe access without coupling to capture internals. | **Adopt**: Versioned SQLite timeline schema (`segments`, `spans` with `metadata_json`, `events`), read-only query APIs, sample-accurate `extract_pcm_range`, and non-blocking `TimelineEvent` broadcast channel.<br>**Do NOT import**: Unrequested speculative features (background LLM summarizers, auto cloud uploaders, search UIs). | `rust/crates/backend/src/always_on/mod.rs`, `rust/crates/backend/src/always_on/store.rs` |

---

## 3. Architecture Trade-off Matrix: Segment-Slice/Live-Tee vs. Continuous Cloud ASR

| Dimension | **Option A (Adopted): Continuous Local Capture + Mark-Window Live-Tee & Range Slicing** | **Option B (Rejected): Continuous All-Day Cloud ASR + Mark-Window Text Slicing** |
| --- | --- | --- |
| **Context Collection** | Full-fidelity local 16 kHz low-voice-DSP audio timeline + speech-activity stats + lifecycle/mark metadata on disk; ready for any future local or opt-in cloud consumer. | Text-only unless audio is also stored locally; forces continuous cloud upload before any consumer even exists. |
| **Latency** | **Key→First Frame**: ~0 ms hardware open delay (mic already live + pre-roll ring). **Stop→Paste**: ~430 ms p50 via live-tee realtime WS (matches ADR-005); retroactive range slice ~0.5–2 s. | Depends on server VAD endpointing (500–1500 ms lag if sentence unfinished at key release); coarse timestamps risk chopping boundary words. |
| **Accuracy & Smart Context** | **100% Smart Context fidelity**: captures exact focused app's cursor context, window ROI screen frame, semantic memory, dictionary hotwords, scene, and Prompt/inline-polish instructions at Mark Start. Zero ambient office chatter mixed into dictated output. | **Degraded**: cannot retroactively inject cursor/screen/Prompt-mode context into background ASR; Omni Realtime hits hard 600 s / 100-turn rollover ~50×/day; office chatter leaks across boundaries. |
| **API Cost & Network** | Billed **only** for marked dictation segments (~¥0.05–¥0.50/day typical); zero idle network traffic. | Continuous `qwen3-asr-flash-realtime` = ¥0.00033/s ≈ **¥9.50 / 8 h day (~¥210/mo)**; continuous Omni Realtime + rollovers even higher and hits 60 RPM limits. |
| **Local Resources** | Native HAL IOProc + sequential 64 KiB buffered WAV writes; O(1) RAM (~1–4 MB pre-roll ring); bounded disk (default 1 GB ≈ ~8.8 h raw PCM16, configurable TTL + cap). | Same continuous mic/CPU cost **plus** all-day TLS/WS encryption, Wi-Fi/radio wakeups, and reconnect churn. |
| **Privacy** | **Local-first**: ambient audio stays strictly on-device unless explicitly marked; 1-click Pause / Clear Storage; auto-releases mic on sleep/lock. | **High risk**: continuously uploads coworkers' conversations and private room audio to cloud servers. |
| **Zero-Download Constraint** | Satisfied: 0 new crates or model downloads (reuses `libvocal_more_audio.dylib`, `rusqlite`, `hound`, existing DashScope transports). | Either incurs continuous cloud upload/cost or requires downloading ~0.5–1.5 GB local ASR weights. |

---

## 4. Living Architecture Contract

### Goals & Non-Goals
- **Goals**:
  - Opt-in all-day local continuous audio capture with explicit start/stop/pause/resume and unmistakable UI/menu status.
  - Mark-window dictation via existing shortcuts (both Push-to-Talk and Hands-Free gestures) with zero mic open delay and full Smart Context parity.
  - Sample-accurate time-range extraction across segment boundaries (`extract_pcm_range` + `always_on_transcribe_range`).
  - Long-running resilience: 60 s segment rollover, crash recovery of `.wav.part`, TTL + byte-cap retention pruning, sleep/lock suspension, and backoff recovery on device disconnect/route change.
  - Clean extensibility seam (`TimelineEvent` + `AlwaysOnStore` queries) for future context features.
  - 100% preservation of existing manual mode when disabled.
- **Non-Goals**:
  - No unrequested background cloud transcription, meeting summary UI, or ambient LLM ingestion.
  - No new external crate/model downloads.
  - No changes to the Objective-C++ C ABI unless required by an observed defect.

### Stability Tiers & Protected Invariants

| Layer / Module | Stability | Protected Invariant / Change Boundary |
| --- | --- | --- |
| `vocal-more-core::audio::ContinuousCapture` | **High (Foundation)** | Single-owner native lease (`NativeLease`); never allows concurrent manual + always-on native capture; verified two-phase drain cleanup on stop/suspend/route-change. |
| `vocal-more-backend::always_on::{store, ring, supervisor}` | **High (Foundation)** | Contiguous segments have exact sample-derived timestamps (`seg[i+1].start == seg[i].end`); crash recovery seals `.wav.part`; retention pruner never deletes active or mark-pinned segments; live tap uses bounded non-blocking delivery so network stalls never stall capture. |
| `vocal-more-backend::application` (Always-On RPCs & Mark-Window wiring) | **Medium (Pluggable)** | Manual mode path untouched when `always_on.enabled == false`; marking attaches live tap into `Host::start_with_acceptance(..., Source::Stream)` reusing all Smart Context/workflow/delivery invariants; mic test temporarily pauses and resumes Always-On cleanly. |
| `vocal-more-desktop` (Settings → Labs & Menu Bar active status/controls) | **Low (Flexible)** | Placed under a dedicated **实验室 / Labs** tab (off by default); menu bar stays clean while off and surfaces live status + Pause/Resume/Turn-Off once enabled; Bluetooth HFP advisory surfaced honestly; capsule stays hidden during passive `Listening` to respect attention. |

### Active ADRs

- **ADR-AO-001 (Choice of Capture + Transcription Architecture)**:
  - *Problem*: Choose between continuous local capture with mark-window audio slicing/live-tee vs. continuous all-day cloud ASR with mark-window text slicing.
  - *Real counterexample*: In an open office with +30 dB whisper gain and `qwen3.8-omni-flash-realtime`, continuous cloud ASR uploads ambient coworker speech, costs ~¥9.50+/day, hits 600 s session rollovers ~50×/day, and cannot retroactively apply the focused app's cursor/screen/Prompt-mode context to already-transcribed text.
  - *Decision*: Adopt **Continuous Local Rolling Capture + Mark-Window Live-Tee (with Pre-Roll) + Sample-Accurate Range Slicing**.
  - *Verified scope*: Synthetic multi-segment rollover, live-tee mark dictation, retroactive cross-segment range transcription, retention pruning, sleep/lock suspension, device disconnect recovery, and manual-mode non-regression tests. *Unverified*: Multi-hour live CoreAudio battery/thermal telemetry and real Bluetooth HFP handoff on physical Mac hardware (real mic not engaged during automated verification).
  - *Reconsider when*: A lightweight bundled on-device streaming ASR with CJK/English/code accuracy matching cloud models becomes viable without major download/battery penalties, AND the user explicitly opts into continuous background transcription.
- **ADR-AO-002 (Orthogonal Toggle vs. Third `default_mode`)**:
  - *Problem*: Should Always-On replace `default_mode` (`walkie_talkie` / `realtime_long`) or be an orthogonal config section (`always_on.*`)?
  - *Real counterexample*: Users still want their chosen hotkey gesture (hold-to-mark vs. tap-to-mark hands-free) inside Always-On mode, and existing config parity fixtures (`config-migrations.json`) assert `default_mode ∈ {walkie_talkie, realtime_long}`.
  - *Decision*: Make `always_on` an opt-in config section (`always_on.enabled = false` by default, alongside `retention_hours`, `max_storage_mb`, `segment_seconds`, `preroll_ms`), preserving `default_mode` gesture semantics for both manual and Always-On modes.
  - *Reconsider when*: Product UX introduces a unified capture-mode selector that subsumes gesture and mic lifecycle together.
- **ADR-AO-003 (Sample-Derived Contiguous Timestamps + Active `.wav.part` Slicing)**:
  - *Problem*: Wall-clock jitter (NTP / OS scheduler latency) across 60 s segment rollovers causes overlapping or gapped timestamps when slicing across chunk boundaries.
  - *Real counterexample*: Two consecutive 60 s segments stamped independently via `SystemTime::now()` can drift by ±15 ms, creating either silent holes or duplicated frames during cross-boundary range extraction.
  - *Decision*: Anchor `start_unix_ms` on stream start (or post-gap resume), compute `end_unix_ms = start_unix_ms + pcm_bytes / 32`, and set `next_segment.start_unix_ms = prev_segment.end_unix_ms` on contiguous rollovers. Flush active `.wav.part` before range reads so even the live open segment is sliceable bit-for-bit without duplicating 60 s of PCM in RAM.
  - *Reconsider when*: Audio sample rate ceases to be fixed at 16 kHz mono PCM16.
