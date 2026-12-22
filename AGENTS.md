## 非功能需求优先级（2026-12-09 用户已确定）

- **性能与易用性达到最高标准**：优先优化冷热启动、按键到首帧延迟、停麦到上屏延迟、零空闲唤醒与功耗、零摩擦自动粘贴、开箱即用的低声耳语体验以及精简直观的设置与引导。
- **可靠性与安全性保留个人应用平均水平**：
  - 保留低成本、高收益的个人应用基线：配置文件与索引采用原子写临时文件再 rename、显式密码框（`AXSecureTextField` / `AXPasswordField`）拦截自动粘贴与上下文读取、粘贴前核对前台应用 PID、API Key 脱敏、睡眠/锁屏停止录音、排除应用隐私隔离、网络请求超时与润色失败降级原样交付。
  - 禁止引入以牺牲延迟、空闲功耗或日常易用性为代价的企业级重防护：不保留独立音频子进程（`vocal-more-audio-helper`）、不在停麦/粘贴热路径做同步 `fsync` / `F_FULLFSYNC` 或 commit journal、不保留 24/7 常亮麦克风橙点的空闲轮询热待机、不用私有 AppKit method swizzling 阻塞应用退出、不用 `AXSubrole` 不可读 / `CFEqual` DOM 变动 / 悬浮窗层叠 / 剪贴板延迟承诺项等 fail-closed 启发式拦截正常自动粘贴。

## 下一阶段技术方向（2026-09-09 用户已确定）

- 采用 **Rust 全栈 + GPUI Kit**：Rust 承载共享业务核心，GPUI Kit 承载桌面前端，面向 macOS 和 Windows。
- GPUI Kit 已完成选型；后续任务按此方向推进，不再将 Slint、Tauri 或 SwiftUI 的选型对照作为迁移前置条件。只有用户重新要求评估时才重开选型。
- 保留并复用现有原生音频 C ABI、低声 DSP 和必要的平台集成；Rust 全栈不要求重写已经验证的 Objective-C++ 音频能力。
- macOS 桌面端已交付 Rust 全栈应用（`vocal-more-desktop` + `vocal-more-backend` + `vocal-more-core` + 进程内 `libvocal_more_audio.dylib`）；`src/vocal_more/` 保留作为回归对照与 Windows 参考实现。
- 决策与调研依据见 [Rust 技术路线记录](docs/rust-direction-research-2026-09-09.md)。

## 当前交付代码

- **Rust workspace**: `rust/crates/core/`, `rust/crates/backend/`, `rust/crates/host/`, `rust/crates/desktop/`
- **Native macOS audio**: `native/audio/` (`libvocal_more_audio.dylib`, loaded in-process)
- **Packaging & scripts**: `packaging/`
- **Legacy Python reference & tests**: `src/vocal_more/`, `tests/`, `resources/`

## Engineering Workflow

### Verification

- `rust/rust-toolchain.toml` pins `1.98.1` and `rust/.cargo/config.toml` sets `MACOSX_DEPLOYMENT_TARGET = "14.0"` so local runs, CI, and `packaging/macos/build_app.sh` share a single Cargo fingerprint cache; `[profile.dev]` sets `debug = 0` to prevent the macOS `split-debuginfo=unpacked` `.rcgu.o` leak (`rust-lang/rust#139453`/`#161824`).
- Fast inner loop for core/backend changes: `cargo test --manifest-path rust/Cargo.toml && cargo clippy --manifest-path rust/Cargo.toml --no-deps --tests -- -D warnings` (uses `default-members`, skipping `desktop`).
- Run full workspace Rust tests with `cargo test --manifest-path rust/Cargo.toml --workspace`.
- Run full workspace Rust lints with `cargo clippy --manifest-path rust/Cargo.toml --workspace --no-deps --all-targets -- -D warnings`.
- Local fast release build: `cargo build --release --manifest-path rust/Cargo.toml -p vocal-more-desktop --bin vocal-more-desktop` (`[profile.release]` uses `lto = "off"` + `strip = "symbols"` + `incremental = true`, user-approved 2026-12-21 for fast incremental release builds and smaller stripped binaries while preserving full `-O3` optimization).
- Install Python development dependencies with `uv sync --group dev` and run Python/packaging tests with `uv run python -m pytest -q`.
- Do not build a local DMG as part of routine development or feature verification; run the test suite locally instead. When publishing a version, build, sign, notarize, and verify the DMG on the local Apple Silicon Mac, then use GitHub Actions for Sparkle signing and publication.
- Treat `pyproject.toml` as the version source of truth. The macOS bundle metadata and artifact names derive from it (with `[tool.vocal-more].build`) through `packaging/release/model.py` and `packaging/macos/read_version.py`; keep the editable `vocal-more` entry in `uv.lock` aligned.
- A version-only change should not rewrite unrelated registry metadata in `uv.lock`. If it does, verify the local `uv` version before accepting the diff.
- Read `docs/concurrency-runtime-model.md` before changing worker ownership, queues, shutdown behavior, or background runtimes.

### Licensing

- The project is licensed under `GPL-3.0-only`. Preserve both the root `LICENSE` file and the SPDX expression in `pyproject.toml`; do not change this to `GPL-3.0-or-later` without explicit authorization.
- Every official macOS distribution must include the project license in both `Vocal More.app/Contents/Resources/LICENSE.txt` and the DMG root. Keep third-party notices, such as `Sparkle-LICENSE.txt`, separate.

### macOS Releases

- 改动发布工具或处理发布失败前，阅读 `docs/release-postmortem-0.5.0a1.md`。重试前核对实际脚本 SHA、草稿/资产摘要和 feed 状态；不要用重复 rerun 代替诊断。
- **默认本机单命令直发（用户已确定，2026-12-21 升级）**：在 Apple Silicon Mac 本机执行 `python3 packaging/release_cli.py local-release --verify-local` 一步完成 DMG 构建（`ULFO`/LZFSE + 缓存已签名 Sparkle）、Developer ID 签名、Apple 公证/stapling（并在公证等待窗口内并行跑完 `cargo test --workspace`、`cargo clippy -D warnings`、`pytest`、Sparkle Delta 校验、`.app` 负载核验与非 DMG 资产预传，全量测试作为最终发布硬门禁）、Ed25519 复签、GitHub Release 公开和 `sparkle-feed` 切换（全链路含测试约 55–65 秒）。`release.yml` 在本机发布触发 tag 后会核验已公开状态并 `noop` 跳过；无本机环境时仍可按 `docs/release.md` 手动触发 GitHub Actions 完整构建兜底。
- 后续版本为 `x.y.z Build yy.mmdd.buildno`（stable `0.9.7 Build 26.1211.21`，beta `0.9.7-beta.1 Build 26.1211.21`；兼容历史 `0.6–0.9.6` 的 `x.y.z+构建号`），alpha 已停用。`pyproject.toml` 的 `[project].version`（`X.Y.Z` / `X.Y.ZbN`）和 `[tool.vocal-more].build`（`"yy.mmdd.buildno"`）是来源；`buildno` 为 stable/beta 共用的全局累计递增正整数（接续 0.9.6 的 `20`），整段 `yy.mmdd.buildno` 写入 `CFBundleVersion` 供 Sparkle 比较（日期顺序与 `buildno` 均须严格递增）。tag 不含构建号：stable `vX.Y.Z`，beta `vX.Y.Z-beta.N`。兼容裸 tag 和 PEP 440 别名，但同一版本只能发布一个 tag。
- 所有版本共用 `sparkle-feed`，beta 条目带 `sparkle:channel=beta`：stable 只升 stable，beta 可升 beta 或 stable，旧 alpha 经镜像的 `sparkle-feed-alpha` 直接升 stable。beta 必须标记 GitHub prerelease 且不得替换 Latest stable；不得把 beta 产物改名作为正式版。
- Do not consider a release complete until tests, Developer ID signing, notarization and stapling, artifact verification, GitHub Release upload, and signed Sparkle appcast publication have all passed.
- Use `docs/release.md` for prerequisites and credential names. Never commit certificate material, notarization credentials, or the Sparkle private key.
- `VOCAL_MORE_ALLOW_UNSIGNED_DMG=1` is for local packaging checks only; never publish that unsigned artifact as an official release.

## Design Context

### Users
macOS power users — developers, writers, and bilingual (Chinese/English) professionals who need fast, accurate voice-to-text input. They use this app embedded in their daily workflow: writing code, drafting documents, or composing messages. The app should feel like a natural extension of macOS, always ready but never intrusive.

### Brand Personality
**Refined, Intelligent, Elegant** — The app exudes the quiet confidence of a premium tool. It doesn't shout for attention; it earns trust through polished details, smooth interactions, and thoughtful restraint.

### Aesthetic Direction
- **Visual tone**: Minimal, premium, Apple-native. The floating capsule UI draws directly from iPhone Dynamic Island — a dark pill shape hovering above content with subtle depth shadows and smooth animations.
- **References**: Apple Dynamic Island (interaction paradigm, shape language, dark-on-transparent), Raycast / Arc Browser (macOS-native polish, keyboard-first efficiency tools with refined aesthetics).
- **Anti-references**: Cluttered productivity apps, electron-style apps that feel foreign on macOS, overly colorful or playful UIs that break system coherence.
- **Theme**: Supports both light and dark mode, adapting to macOS system appearance. The floating capsule maintains its dark aesthetic regardless of system theme (like Dynamic Island), while any future settings UI or panels should respect system appearance.

### Color System
- **Capsule surface**: Solid black (`rgba(0,0,0,1)`) with subtle white border (`rgba(255,255,255,0.32)`)
- **Content on capsule**: White at varying opacities (0.4–0.9) for hierarchy
- **Semantic colors**: Apple system red (`rgb(255,59,48)`) for destructive/cancel, Apple system green (`rgb(52,199,89)`) for confirm/success
- **Depth**: Two-layer box shadow for floating effect — ambient glow + directional cast shadow
- **Future panels/settings**: Should use macOS system colors and adapt to light/dark mode

### Typography
System font stack only: `-apple-system, BlinkMacSystemFont, sans-serif`. No custom typefaces. This ensures the app feels like a native macOS component.

### Motion & Animation
- **Entrance/exit**: Cubic-bezier easing (`0.4, 0, 0.2, 1` — Material standard) with fade + scale + translate
- **Waveform**: 60fps requestAnimationFrame with Gaussian amplitude envelope, asymmetric smoothing (fast attack, slow decay)
- **Loading state**: Shimmer gradient animation on text
- **Progress**: Asymptotic approach (never false-promises completion)
- **Respect `prefers-reduced-motion`**: Reduce or disable animations for users who prefer reduced motion

### Design Principles
1. **Disappear into macOS** — The app should feel like a native system component, not a third-party tool. Use system conventions, system fonts, and system colors wherever possible.
2. **Quiet confidence** — Premium quality is expressed through restraint: precise spacing, smooth animations, and polished details rather than bold colors or flashy effects.
3. **Respect attention** — The floating capsule appears only when needed and communicates state changes through subtle, non-disruptive visual cues. Never interrupt the user's flow.
4. **Depth with purpose** — Use shadows, transparency, and layering to communicate spatial hierarchy. The capsule floats above content; interactive elements have clear affordances.
5. **Adaptive, not rigid** — Support system appearance preferences (light/dark mode, reduced motion) while maintaining a consistent brand identity. The capsule's dark aesthetic is a deliberate design choice that transcends system theme.

## Product Insights

### Low-Voice Input: The Core Usability Breakthrough

In open office environments, the biggest barrier to voice input is **social friction** — speaking at normal volume disturbs colleagues and exposes conversation content. This makes voice-to-text feel impractical despite its speed advantage.

The solution is a **high-gain + noise-control audio pipeline**:
- **Software gain up to +30dB** lets the user whisper (nearly inaudible to coworkers) while the app hears them clearly
- **High-pass filter (adjustable 50–500Hz)** removes low-frequency ambient noise (fans, AC, room rumble) that gets amplified along with the voice
- **Soft limiter (tanh)** prevents the high gain from producing harsh clipping distortion
- **Noise gate with hold time** silences true silence without chopping speech

This combination transforms voice input from a "quiet room only" tool into an everyday productivity tool usable in shared spaces. The insight: **gain is not about volume — it's about enabling a new, socially acceptable way to use voice input.**

When developing audio-related features, always consider the low-voice use case as the primary scenario, not an edge case.
