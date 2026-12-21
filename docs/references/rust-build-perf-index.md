# Rust Build & Test Performance — Domain Knowledge Map & Reference Index

> Problem-oriented reference index for Vocal More's Rust workspace compile, link, and test inner-loop performance on Apple Silicon macOS.
> Maintenance rules: link rather than copy; distinguish **External Sources**, **Local Observations**, **Live Measurements**, and **Inference**; never tune compiler backends or split crates without fresh `cargo --timings` evidence.

## Core Design Principle: Measure First, Fix Filesystem & Link Fan-Out Before Backends

- **Measure before tuning (`cargo --timings`)**: Diagnose where wall-clock time actually goes (filesystem/metadata starvation, duplicate fingerprint rebuilds, N-way test linking, vs. codegen) before changing linkers, codegen backends, or workspace topology.
- **Eliminate metadata & duplicate-cache waste first (Tier 0)**: On macOS, `split-debuginfo=unpacked` `.rcgu.o` leaks and mismatched `MACOSX_DEPLOYMENT_TARGET` / toolchain pins dominate build latency by orders of magnitude more than `rustc` codegen speed.
- **Cut redundant link fan-out before splitting crates (Tier 1 → Tier 2)**: Consolidating always-on integration test crates and removing cross-crate `include_str!` compile dependencies delivers large incremental wins with minimal architectural churn; crate splitting (`vocal-more-ui` / `vocal-more-contract`) stays gated behind Tier 0 + Tier 1 measurements.
- **Preserve Apple-platform & release fidelity**: Never compromise Objective-C++/Metal/Sparkle linking, `panic = "unwind"` (required by native termination/hotkey `catch_unwind`), or official `--release` (`lto = "thin"`) artifacts.

---

## 1. Retrieval Index (Read on Demand)

| Engineering problem | Read first (source & provenance) | Key assumptions & boundaries | Adopt vs. DO NOT import | Linked code / tests |
| --- | --- | --- | --- | --- |
| **macOS `split-debuginfo=unpacked` `.rcgu.o` leak** | • **[External]** `rust-lang/rust#139453`, `rust-lang/rust#161824` (stale `.rcgu.o` accumulation under macOS unpacked split-debuginfo)<br>• **[External]** Cargo 1.88+ automatic cache GC docs (covers `~/.cargo` only, never workspace `target/`)<br>• **[Local Forensics, 2026-12-21]** `rust/target/debug/deps/` held **679,314 files / 145.5 GB**; `os.listdir` took **800 ms** vs. **6.4 ms** in `release/deps` (~125× slower), stalling 7k-LOC `core` to **58.3 s** and 4 s-CPU `desktop` to **138.6 s** | • macOS default `split-debuginfo=unpacked` leaves orphaned `.rcgu.o` objects on every incremental rebuild.<br>• Once `target/debug/deps/` crosses hundreds of thousands of entries, APFS directory enumeration and `rustc`/`ld` stat loops dwarf actual compilation.<br>• Cargo's built-in GC never cleans `target/`. | **Adopt**: Set `debug = 0` in `[profile.dev]` and `[profile.dev.package."*"]` to stop `.rcgu.o` emission permanently; prune polluted `target/debug/deps/` once.<br>**Do NOT import**: `[profile.dev] debug = "line-tables-only"` as default (still emits `.rcgu.o` sidecars on macOS) or cron scripts fighting an active leak. | `rust/Cargo.toml`, `AGENTS.md` |
| **Cargo profile & cache hygiene** | • **[Local Forensics, 2026-12-21]** Debug rlib/link sizes before `debug = 0`: `libgpui` **192 MB**, `libobjc2_app_kit` **182 MB**, `libvocal_more_backend` **178 MB**; env/toolchain drift caused **8× duplicate `libgpui`** builds in `target/`<br>• **[Local Config]** `rust/.cargo/config.toml` (`MACOSX_DEPLOYMENT_TARGET = "14.0"`), `rust/rust-toolchain.toml` (`1.98.1`), `[profile.release-fast]` (`lto = "off"`) | • Any drift in `MACOSX_DEPLOYMENT_TARGET` or `rustc` version between local shells, CI, and `packaging/macos/build_app.sh` invalidates the entire dependency graph including `gpui` and `objc2`.<br>• `[profile.release]` must keep `panic = "unwind"` (native callbacks use `catch_unwind`) and `lto = "thin"` for official builds. | **Adopt**: Unified `MACOSX_DEPLOYMENT_TARGET = "14.0"` in `rust/.cargo/config.toml` + pinned `rust-toolchain.toml` (`1.98.1`); `debug = 0` in dev/test; `[profile.release-fast]` (`lto = "off"`) for local release checks only.<br>**Do NOT import**: Publishing `release-fast` artifacts or switching `[profile.release]` to `panic = "abort"`. | `rust/Cargo.toml`, `rust/.cargo/config.toml`, `rust/rust-toolchain.toml`, `packaging/macos/build_app.sh` |
| **Integration test consolidation & dependency hygiene** | • **[External]** Matklad, *Delete Cargo Integration Tests* (single integration test crate eliminates N× link/codegen fan-out)<br>• **[Local Observation]** 17 always-on integration test crates across `core`/`backend`/`desktop` each link separately; `desktop/src/settings/schema.rs` uses compile-time `include_str!("../../../../../rust/crates/backend/src/application.rs")` | • Every standalone `tests/*.rs` file compiles and links a separate Mach-O binary against `gpui`/`objc2`/backend.<br>• `include_str!` registers the target file in `rustc`'s dep-info, forcing `desktop` recompiles on unrelated `backend/src/application.rs` edits.<br>• `clippy` without `--no-deps` wastes time checking third-party crates. | **Adopt**: Collapse 17 always-on integration test crates into **3 `tests/integration/main.rs` binaries** (preserving feature-gated `ui-test` and `perf-test` targets); replace `include_str!(application.rs)` in `schema.rs` tests with runtime `fs::read_to_string`; use `default-members` + `clippy --no-deps` for inner loop.<br>**Do NOT import**: Deleting feature gates on `ui-test`/`perf-test` or dropping parity assertions. | `rust/Cargo.toml`, `rust/crates/desktop/Cargo.toml`, `rust/crates/desktop/src/settings/schema.rs`, `rust/crates/*/tests/` |
| **Adopt vs. Skip (falsified alternatives)** | • **[Local Measurement, 2026-12-21 `--timings`]** Codegen was only **10.7 s (4%) of 243.7 s** total build wall time<br>• **[External]** `zld` deprecated/archived; Apple Xcode 21 `ld-prime`; `sccache` vs. `CARGO_INCREMENTAL=1` incompatibility; `cargo-nextest` & `spctl developer-mode enable-terminal` | • Replacing LLVM codegen cannot recover >4% when directory starvation and linking dominate.<br>• macOS Gatekeeper/syspolicyd stalls first execution of freshly linked test binaries unless terminal developer mode is enabled.<br>• Local `sccache` requires disabling `CARGO_INCREMENTAL=1`, regressing incremental rebuilds. | **Adopt (Optional Tier 1)**: `cargo-nextest` + `spctl developer-mode enable-terminal`.<br>**Defer (Tier 2)**: Crate splitting (`vocal-more-ui` / `vocal-more-contract`) only if Tier 0+1 exceeds 60 s.<br>**Do NOT import**: `rustc_codegen_cranelift`, `zld`, `ld64.lld` (keep Xcode 21 `ld-prime` for ObjC/Metal/Sparkle fidelity), or local `sccache`. | `rust/Cargo.toml`, `AGENTS.md` |

---

## 2. Living Architecture Contract (Stability Tiers) & 4-Workload Benchmark Protocol

### Stability Tiers

| Layer / Mechanism | Stability | Protected Invariant / Change Boundary |
| --- | --- | --- |
| **Profile & Cache Foundation** (`rust/Cargo.toml`, `rust/.cargo/config.toml`, `rust/rust-toolchain.toml`) | **High (Foundation)** | Single shared fingerprint cache (`MACOSX_DEPLOYMENT_TARGET = "14.0"`, toolchain `1.98.1`) across local/CI/packaging; `[profile.dev]` + `[profile.dev.package."*"] debug = 0` permanently prevents `.rcgu.o` accumulation; `[profile.release]` retains `panic = "unwind"`, `lto = "thin"`, `strip = "debuginfo"`; never publish `release-fast`. |
| **Workspace Inner Loop & Test Layout** (`default-members`, `tests/integration/main.rs`, `schema.rs`, `clippy --no-deps`) | **Medium (Pluggable)** | Fast inner loop runs `default-members` (`core`, `backend`, `host`) without linking `desktop`; always-on integration tests consolidate into 3 binaries (`core`, `backend`, `desktop`) while keeping `ui-test` and `perf-test` feature-gated; parity tests read sibling sources at runtime (`fs::read_to_string`) instead of compile-time `include_str!`. |
| **Developer Ergonomics & Future Crate Splits** (`cargo-nextest`, `spctl`, Tier 2 crate split) | **Low (Flexible)** | Optional local speedups (`cargo-nextest`, `spctl developer-mode enable-terminal`); splitting `vocal-more-ui` / `vocal-more-contract` stays deferred until measured Tier 0+1 timings prove a >60 s bottleneck. |

### 4-Workload Benchmark Protocol

| Workload | Exact Command / Scope | Target Budget | Primary Bottleneck Guarded |
| --- | --- | --- | --- |
| **1. Backend inner loop** | `cargo test --manifest-path rust/Cargo.toml && cargo clippy --manifest-path rust/Cargo.toml --no-deps --tests -- -D warnings` (`default-members`, skips `desktop`) | **< 25 s** | Backend incremental compile, test link fan-out, `--no-deps` lint hygiene |
| **2. Desktop inner loop** | Incremental edit in `rust/crates/desktop/src/` + desktop check/test | **< 35 s** | `gpui`/`objc2` link input size, `schema.rs` cross-crate `include_str!` coupling |
| **3. Full workspace verification** | `cargo test --manifest-path rust/Cargo.toml --workspace` + `cargo clippy --manifest-path rust/Cargo.toml --workspace --no-deps --all-targets -- -D warnings` | **< 60 s** | Workspace-wide integration test binary count, APFS `target/debug/deps/` hygiene |
| **4. Incremental release build** | `--release` (`lto = "thin"`) vs. `--profile release-fast` (`lto = "off"`) for `vocal-more-desktop` | **< 60 s** official / **< 30 s** `release-fast` | LTO overhead vs. shared deployment-target cache preservation |

**Anti-Trap Rules (Required Before Reporting Any Speedup or Regression)**:
1. **Verify real work happened**: Edit an actual code line (not a comment-only or cached no-op) and confirm test counts > 0 (and note whether `ui-test`/`perf-test` were included).
2. **Capture `cargo --timings`**: Separate compile, codegen, link, and test execution wall time; never attribute a win without timing breakdown.
3. **Check `target/debug/deps/` file count**: Record entry count before and after (`find rust/target/debug/deps -maxdepth 1 | wc -l`) so a hidden `.rcgu.o` purge is not misattributed to a linker or codegen tweak.
4. **Match env & cold/warm state**: Confirm identical `MACOSX_DEPLOYMENT_TARGET` and `rustc --version` across runs; report cold and warm runs separately, with ≥3 warm repeats when comparing close deltas.

---

## 3. Decision & Counterexample Ledger (Active ADRs)

- **ADR-B01 (`debug = 0` over `line-tables-only` in `[profile.dev]`)**:
  - *Problem*: macOS `split-debuginfo=unpacked` leaks orphaned `.rcgu.o` files on incremental builds (`rust-lang/rust#139453`, `#161824`), and Cargo 1.88+ GC does not touch `target/`.
  - *Counterexample*: On 2026-12-21, `rust/target/debug/deps/` reached **679,314 files / 145.5 GB** (`os.listdir` **800 ms** vs. **6.4 ms** in `release/deps`), turning a 7k-LOC `core` build into **58.3 s** and a 4 s-CPU `desktop` build into **138.6 s**, while debug rlibs bloated link inputs (`libgpui` 192 MB, `libobjc2_app_kit` 182 MB, `libvocal_more_backend` 178 MB). Even `debug = "line-tables-only"` still emits `.rcgu.o` sidecars on macOS.
  - *Decision*: Set `debug = 0` in `[profile.dev]` and `[profile.dev.package."*"]`. Override ad-hoc (`CARGO_PROFILE_DEV_DEBUG=line-tables-only`) only for targeted `lldb`/Instruments profiling sessions.
  - *Reconsider when*: Upstream `rustc`/Cargo fixes `rust-lang/rust#139453` & `#161824` (or cleans stale `.rcgu.o` files in `target/`) and link input sizes remain within budget.
- **ADR-B02 (Consolidate Always-On Integration Tests into 3 Binaries)**:
  - *Problem*: 17 separate `tests/*.rs` crates force 17 independent link invocations on every workspace test run.
  - *Decision*: Consolidate always-on integration tests into 3 `tests/integration/main.rs` binaries (one each for `core`, `backend`, `desktop`) per Matklad's pattern, while preserving feature-gated `ui-test` (`settings_rendering`, `host_lifecycle`) and `perf-test` (`wave1_control_plane_gate`) targets in `rust/crates/desktop/Cargo.toml`. Pair with replacing compile-time `include_str!(application.rs)` in `desktop/src/settings/schema.rs` with runtime `fs::read_to_string`.
  - *Reconsider when*: A specific test requires a custom test harness (`harness = false`) or incompatible feature flags (keep those isolated as gated targets).
- **ADR-B03 (Unified `MACOSX_DEPLOYMENT_TARGET` & Toolchain Pin)**:
  - *Problem*: Different deployment targets across local shells, CI, and `packaging/macos/build_app.sh` fractured Cargo's fingerprint cache and produced **8× duplicate `libgpui`** artifacts.
  - *Decision*: Pin `MACOSX_DEPLOYMENT_TARGET = "14.0"` in `rust/.cargo/config.toml` and `channel = "1.98.1"` in `rust/rust-toolchain.toml` so every workflow shares one cache.
  - *Reconsider when*: Minimum supported macOS version or pinned Rust toolchain is intentionally bumped (update both files + `AGENTS.md` atomically).
- **ADR-B04 (Rejecting `rustc_codegen_cranelift`, `zld`, `ld64.lld`, and Local `sccache`)**:
  - *Problem*: Evaluate commonly cited Rust build speedups against measured workspace bottlenecks.
  - *Counterexamples*:
    - `rustc_codegen_cranelift`: 2026-12-21 `--timings` showed codegen was only **10.7 s (4%) of 243.7 s** total — wrong bottleneck, plus nightly/FFI risk.
    - `zld`: Deprecated/archived upstream.
    - `ld64.lld`: Unnecessary risk to Objective-C++ (`libvocal_more_audio.dylib`), Metal/GPUI, and Sparkle linking compared to Apple Xcode 21 `ld-prime`.
    - Local `sccache`: Requires disabling `CARGO_INCREMENTAL=1`, hurting local edit-compile-test loops.
  - *Decision*: Keep LLVM + Apple Xcode 21 `ld-prime` + `CARGO_INCREMENTAL=1`. Use optional Tier 1 `cargo-nextest` + `spctl developer-mode enable-terminal`; defer Tier 2 crate splitting (`vocal-more-ui` / `vocal-more-contract`) unless Tier 0 + Tier 1 still exceeds the 60 s full-workspace budget.
  - *Reconsider when*: Post-Tier-0+1 `--timings` show codegen or linking >50% of wall-clock time on the 4-workload suite.
