<div align="center">

<img src="assets/logo-256.png" width="92" height="92" alt="Vocal More Logo" />

# Vocal More

### Whisper at your desk. Paste crisp, context-aware text anywhere.

**Open-source, 17 MB native macOS AI voice input — built with Rust, GPUI, AppKit & Objective-C++ DSP.**
<br />
*Zero Electron bloat. Zero monthly subscription. Engineered for quiet offices and bilingual workflows.*

<p>
  <a href="README.md"><strong>English</strong></a> ·
  <a href="README.zh-CN.md"><strong>简体中文</strong></a>
</p>

<p>
  <a href="https://github.com/sm-yjr/vocal-more/releases/latest">
    <img src="https://img.shields.io/github/v/release/sm-yjr/vocal-more?style=for-the-badge&color=2563eb&label=Download" alt="Latest Release" />
  </a>
  <img src="https://img.shields.io/badge/macOS-14%2B%20Apple%20Silicon-000000?style=for-the-badge&logo=apple&logoColor=white" alt="macOS 14+ Apple Silicon" />
  <img src="https://img.shields.io/badge/DMG-17%20MB%20Notarized-16a34a?style=for-the-badge" alt="17 MB Notarized DMG" />
  <img src="https://img.shields.io/badge/Built%20with-Rust%20%2B%20GPUI-ea580c?style=for-the-badge&logo=rust&logoColor=white" alt="Rust + GPUI" />
  <a href="LICENSE">
    <img src="https://img.shields.io/badge/License-GPL--3.0--only-6b7280?style=for-the-badge" alt="GPL-3.0-only" />
  </a>
</p>

<p>
  <a href="https://github.com/sm-yjr/vocal-more/releases/latest"><strong>⬇️ Download macOS DMG (Signed &amp; Notarized)</strong></a>
  &nbsp;·&nbsp;
  <a href="#-why-vocal-more">Why Vocal More</a>
  &nbsp;·&nbsp;
  <a href="#-comparison">Comparison</a>
  &nbsp;·&nbsp;
  <a href="#-quick-start">Quick Start</a>
  &nbsp;·&nbsp;
  <a href="#%EF%B8%8F-roadmap">Roadmap</a>
</p>

<br />

<img src="assets/hero-showcase-en.png" alt="Vocal More — Dynamic Island Capsule, Dark Mode Low-Voice DSP, and Auto-Learning Dictionary" width="100%" />

</div>

---

## 💡 Why Vocal More?

Voice is 3× faster than typing — yet almost nobody uses voice input at work. Why?

1. **Social friction in open offices.** Speaking at normal volume disturbs coworkers and exposes what you're writing.
2. **Bloated apps & recurring subscriptions.** Most AI dictation apps wrap Electron (150–300 MB) and charge &#36;10–15/month.
3. **Deaf to your context.** Generic STT mangles variable names, internal jargon, and mixed Chinese/English technical terms.
4. **AI hijacks your words.** Dictate a question into Slack or Cursor, and an over-eager LLM starts *answering* it instead of transcribing it.

**Vocal More solves all four from first principles** — combining a native C++/vDSP low-voice audio pipeline, cursor & screen context awareness, an auto-learning personal dictionary, and a 17 MB Rust + GPUI native app that costs pennies via your own API key.

---

## ✨ Key Features

### 🤫 Low-Voice Office DSP — Built for Whispering
> *Gain isn't about loudness — it's about making voice input socially usable in open offices.*

- **Native Objective-C++ / CoreAudio + Accelerate `vDSP` pipeline** with zero Python runtime overhead during capture.
- **Up to +34 dB (50×) software gain** lets you speak barely above a whisper while your Mac hears every syllable clearly.
- **4th-order Butterworth high-pass filter** (`vDSP_biquadD`, -24 dB/oct) strips out laptop fans, AC hum, and desk rumble before amplification.
- **Dynamic compressor & soft-knee peak limiter** boosts quiet breathy speech while preventing harsh plosive clipping.
- **8-second Whisper Calibration** & one-click presets (**Quiet Office** / **Normal** / **Noisy**), plus configurable release tail padding (`0–500 ms`) so final syllables are never clipped.

### 👁️ Screen-Aware & Cursor Context — Knows What You're Working On
- **Cursor Context & Instant Hotwords**: On dictation start, Vocal More concurrently inspects the focused app, window title, selected text, and local text around your cursor — promoting code identifiers and domain terms into instant high-weight hotwords (`weight=50`) and keeping a 3-turn short memory per app (5-minute window).
- **Speak to Your Screen (Opt-In)**: Automatically detects the active display, crops the focused window (making IDE code & small labels **2–4× sharper** within the payload budget), and deduplicates static frames with a 16×16 perceptual luminance hash so nothing redundant is sent.
- **Strict Privacy Fail-Closed**: Password/secure fields and excluded apps are never read; screen frames live only in memory and are never written to history or diagnostic logs.

### 🧠 Self-Learning Personal Dictionary
- Correct a pasted word once — e.g. `千问三点八` → `Qwen3.8`, `K八s` → `K8s`, `dash scope` → `DashScope` — and Vocal More quietly observes your edit for a few seconds after paste.
- Smart local pre-filtering, IME composition protection (never reads uncommitted pinyin), and common typo rejection turn your real corrections into personal dictionary entries or one-click review suggestions.
- Includes **8 one-click sensitive app exclusions** (password managers, terminals, etc.) plus direct YAML editing.

### ⚡ Dual-Track Realtime Dictation & Anti-Hijack Guard
- **Walkie-Talkie & Hands-Free Modes**: Hold `Fn` (or up to 8 custom triggers) to talk and release to auto-paste; tap once for hands-free long dictation with automatic silence-boundary segmentation (510s+) and 1.5s overlap deduplication.
- **Dual-Track `hybrid_asr` Routing**: Everyday dictation takes a single-stage native disfluency-removal fast path (removes filler words with minimal latency); advanced styles (Structured Lists, Tech Docs, Casual Chat, **Agent Prompt**, Translation, Custom Scenes) automatically cascade to a second-stage LLM polisher.
- **Deterministic Anti-Hijack & Hallucination Guard**: Dictating a question stays a faithful transcript instead of triggering an unwanted AI answer, and brief accidental taps never paste phantom subtitle watermarks.

### 🪶 17 MB Pure Native Craftsmanship
- **Rust + GPUI Kit + AppKit + Objective-C++**: Fast startup, tiny idle footprint, **17 MB signed & Apple-notarized DMG** (41 MB `.app`), and **~3 MB Sparkle delta updates**.
- **Dynamic Island Floating Capsule**: Always-dark pill with 60fps Gaussian waveform animation, non-activating focus behavior, drag-to-place memory, and zero text echo for privacy.
- **macOS Tahoe 9-Page Settings UI**: Native Light & Dark themes, Liquid Glass window material, 4 selectable app icons, FLAC lossless recording archive, meeting summaries, and transparent per-utterance cost tracking.

<div align="center">
<img src="assets/feature-gallery-en.png" alt="Vocal More Settings Gallery — Low-Voice Audio, Realtime ASR, AI Polishing, Cost & FLAC History" width="100%" />
</div>

---

## 📊 Comparison

| Feature | **Vocal More** | Wispr Flow | Superwhisper | macOS Dictation |
| --- | :---: | :---: | :---: | :---: |
| **Open Source** | ✅ GPL-3.0 | ❌ Closed | ❌ Closed | ❌ Closed |
| **Pricing** | **Free + BYOK** (~pennies/day) | &#36;15 / month | &#36;8.49 / month | Free |
| **App Architecture & Size** | **Native Rust + GPUI (17 MB DMG)** | Electron (~200+ MB) | Native (~50 MB) | System built-in |
| **Low-Voice Office DSP (+34 dB + 4th-order HPF)** | ✅ Native `vDSP` + 8s Calibration | ❌ | ❌ | ❌ |
| **Screen-Aware + Cursor Code Hotwords** | ✅ Active-window crop + AX | ✅ | Partial | ❌ |
| **Auto-Learning Dictionary from Edits** | ✅ Post-paste edit observer | ✅ | Manual | ❌ |
| **Anti-AI-Hijack Guard** | ✅ Deterministic guard | ❌ | ❌ | N/A |
| **Bilingual CN/EN Code-Switching** | ✅ 74 langs · 39 CN dialects | Good | Good | Basic |
| **Signed & Notarized macOS Release** | ✅ + Sparkle Delta Updates | ✅ | ✅ | Built-in |

---

## 🚀 Quick Start

### macOS (Recommended — Apple Silicon, macOS 14+)

1. **Download** the latest signed & Apple-notarized DMG from [**GitHub Releases**](https://github.com/sm-yjr/vocal-more/releases/latest).
2. Drag **Vocal More.app** into `/Applications` and launch it.
3. Follow the 3-step onboarding:
   - Paste your **Alibaba Cloud Model Studio (DashScope)** API key ([get one here](https://dashscope.console.aliyun.com/apiKey)).
   - Grant **Microphone** and **Accessibility** permissions (for global `Fn` hotkey, auto-paste & cursor context).
   - Run the **8-second Whisper Calibration** for your desk environment.
4. **Hold `Fn` anywhere, whisper naturally, and release** — polished text appears right at your cursor.

> **Note on API Backend (v0.8.1):** Vocal More currently connects directly to Alibaba Cloud DashScope (`Qwen Audio 3.1 ASR Flash` & `Qwen3.8 Omni Flash Realtime` / `Qwen3.8 Flash`), which offers ultra-low latency for bilingual Chinese/English dictation and pay-as-you-go pricing (a few cents per day). Multi-provider support (OpenAI, Groq, international endpoints, and local offline Whisper/SenseVoice) is at the top of our [Roadmap](#%EF%B8%8F-roadmap) — **star & vote in Issues** to prioritize your preferred backend!

### Windows (Windows 10 / 11 x64)

Vocal More provides a Windows reference edition (floating capsule, tray app, settings window, portable ZIP, and per-user installer). See [docs/windows.md](docs/windows.md) for installation, behavior, and known limitations.

<details>
<summary><strong>🛠️ Build from Source (Developers)</strong></summary>

#### macOS (Rust + GPUI Kit Desktop)
Requires Rust toolchain, Xcode Command Line Tools, and Python 3.11+ (build-time):

```bash
git clone https://github.com/sm-yjr/vocal-more.git
cd vocal-more
bash script/build_and_run.sh run
```

See [rust/README.md](rust/README.md) for isolated dev data directories, tests, and architecture details.

#### Python Test Suite & Reference Runtime
```bash
uv sync --group dev
uv run python -m pytest -q
```

#### Windows (From Source / Packaging)
```powershell
uv sync --group dev
$env:PYTHONUTF8 = "1"
$env:DASHSCOPE_API_KEY = "your-api-key"
uv run vocal-more
```
See [docs/windows.md](docs/windows.md) for portable ZIP and Inno Setup packaging instructions.

</details>

---

## 🔒 Privacy & Security by Design

- **Direct-to-API (BYOK)**: Your audio and API key go straight from your Mac to your configured model provider — no middleman server, no telemetry accounts.
- **Fail-Closed Accessibility**: Password boxes, secure text inputs, and your excluded app list are strictly blocked before any text is read.
- **Ephemeral Screen Context**: Opt-in only (`Off` by default). Cropped frames are processed in memory and never saved to disk, recording history, or diagnostic bundles.
- **Silent Floating Capsule**: Displays live audio levels and state only — never renders dictated text on screen.
- **Local-First History**: Dictation history, personal dictionary, and optional FLAC lossless audio archives stay on your machine (`~/.vocal-more/rust-backend`).

---

## 🏗️ Architecture

```text
┌───────────────────────────────────────────────────────────────────────────┐
│                         Vocal More (macOS Native)                         │
├─────────────────────────────┬─────────────────────────────────────────────┤
│  AppKit Floating Capsule    │  GPUI Kit 9-Page Settings (macOS Tahoe UI)  │
│  • 60fps waveform pill      │  • Light / Dark / Liquid Glass              │
│  • Non-activating overlay   │  • Dictionary Workbench · FLAC History      │
├─────────────────────────────┴─────────────────────────────────────────────┤
│                    Rust Core & Backend Runtime                            │
│  • Dual-Track hybrid_asr    • Anti-Hijack & Silence Hallucination Guard   │
│  • Screen Crop & 16×16 Hash • Auto-Learning Dictionary SQLite Engine      │
│  • Global Hotkey Tap (Fn)   • Sparkle Lazy Auto-Updater                   │
├───────────────────────────────────────────────────────────────────────────┤
│               Native Objective-C++ Audio Engine (C ABI)                   │
│  CoreAudio / AVAudioEngine → 4th-Order Butterworth HPF (vDSP_biquadD)     │
│  → +34 dB Low-Voice Gain → Dynamic Compressor & Soft Limiter → 16kHz PCM  │
└───────────────────────────────────────────────────────────────────────────┘
```

---

## 🗺️ Roadmap

Vocal More is under active development. Help shape what ships next by **starring the repo** and voting on [Issues](https://github.com/sm-yjr/vocal-more/issues):

- [ ] **Multi-Provider Backends**: OpenAI Realtime / Whisper API, Groq, Deepgram, and DashScope international endpoints
- [ ] **Local Offline Engine**: On-device Whisper / SenseVoice / Apple Silicon CoreML transcription for 100% air-gapped dictation
- [ ] **Native Rust + GPUI Windows App**: Bringing the full v0.8+ Rust/GPUI architecture to Windows
- [ ] **Homebrew Cask Distribution**: `brew install --cask vocal-more`

---

## 🤝 Contributing

Contributions, bug reports, feature ideas, and new provider adapters are warmly welcome! Please check [CONTRIBUTING.md](CONTRIBUTING.md) before opening a pull request.

If Vocal More helps you type faster without disturbing your neighbors, consider giving it a **⭐ Star** — it genuinely helps other macOS users discover the project!

<div align="center">
  <a href="https://star-history.com/#sm-yjr/vocal-more&Date">
    <img src="https://api.star-history.com/svg?repos=sm-yjr/vocal-more&type=Date" alt="Star History Chart" width="680" />
  </a>
</div>

---

## 📄 License

Vocal More is licensed under [**GPL-3.0-only**](LICENSE). Third-party notices (such as Sparkle) are kept separate in their respective notice files.
