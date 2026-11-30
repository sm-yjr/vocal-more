# Contributing to Vocal More

Thank you for your interest in contributing to **Vocal More**! Whether it's fixing a bug, adding a new ASR/LLM provider, improving low-voice DSP, or polishing the GPUI desktop UI, your help is warmly welcome.

## Development Setup

### macOS (Rust + GPUI Kit Desktop)

Requires Rust, Xcode Command Line Tools, and Python 3.11+ (build-time):

```bash
bash script/build_and_run.sh run
```

See [rust/README.md](rust/README.md) for isolated dev data directories, Rust tests, and Clippy checks.

### Python Test Suite

We manage Python dependencies with `uv`:

```bash
uv sync --group dev
uv run python -m pytest -q
```

## Pull Request Guidelines

1. **Keep changes focused**: One bug fix or feature per PR makes reviews fast.
2. **Test before submitting**:
   - Python suite: `uv run python -m pytest -q`
   - Rust workspace (if touching `rust/`): `cargo test` and `cargo clippy` in `rust/`
3. **Respect the license**: Vocal More is licensed under `GPL-3.0-only`. Do not change the license header or bundle incompatible proprietary code.
4. **Protect user privacy**: Any feature touching Accessibility, screen capture, or history must remain fail-closed on secure/password fields and excluded apps.

## High-Impact Areas Looking for Contributors

- **Multi-Provider Adapters**: OpenAI Realtime / Whisper API, Groq, Deepgram, DashScope international endpoints
- **Local Offline ASR**: Apple Silicon Whisper / SenseVoice / CoreML backends
- **Windows Native Migration**: Bringing the Rust + GPUI Kit experience to Windows
- **Localization & Documentation**: Improving multilingual UI strings and guides

Thank you for helping make quiet, native voice input accessible to everyone!
