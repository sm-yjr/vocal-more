# macOS 版本发布

当前覆盖 macOS arm64、macOS 14.0+ 的 Rust 桌面应用：GPUI Kit 设置页、原生 AppKit 胶囊和内嵌 Rust 业务后端。Windows 打包不在本流程范围内。

默认在 Apple Silicon Mac **本机单命令直发**：编译、Developer ID 签名、Apple 公证/stapling、DMG 校验、Sparkle 增量包与 Ed25519 签名、GitHub Release 公开和 `sparkle-feed` 切换全部在本地一步完成，不等待 GitHub Actions `macos-latest` 排队。GitHub Actions 仍保留为无本机环境时的完整构建兜底。

## 本机单命令直发（默认）

### 一次性前置准备

本机需要：
1. Keychain 中的 Developer ID Application 签名身份。
2. 已存入钥匙串的 `notarytool` 公证 profile（默认名 `vocal-more-notary`）。
3. 具备仓库写权限的 `gh` 登录（`gh auth status`）。
4. 将与 `Info.plist` 中 `SUPublicEDKey`（`rX4Sp1huP0v763afpuPlVkpDuXYoMj/+2fNqnFFMHsk=`）对应的 Sparkle Ed25519 私钥导入本机 macOS 登录钥匙串（或临时通过环境变量 `SPARKLE_PRIVATE_KEY` 提供）：

```bash
# 从密码管理器/另一台 Mac 导出私钥到临时文件后导入本机 Keychain，导入后立刻安全删除临时文件
./packaging/macos/.sparkle/Sparkle-2.9.4/bin/generate_keys --account com.sm-yjr.vocal-more -f /path/to/sparkle_ed_private_key
rm -P /path/to/sparkle_ed_private_key

# 核对公钥（必须输出 rX4Sp1huP0v763afpuPlVkpDuXYoMj/+2fNqnFFMHsk=）
./packaging/macos/.sparkle/Sparkle-2.9.4/bin/generate_keys --account com.sm-yjr.vocal-more -p
```

### 日常发版步骤

1. 更新 `pyproject.toml` 的版本和构建号，同步 `uv.lock`，新增非空发布说明 `docs/releases/<semver>.md`。完成本地测试后提交并推送到 `main`。
2. （可选）先做只读预检，确认工作区、凭据、基线与 Sparkle 公钥无误：

```bash
python3 packaging/release_cli.py local-release --dry-run
```

3. 执行单命令直发（推荐带 `--verify-local`，在 Apple 公证等待期间并发跑完 Rust 全工作区测试 + Clippy + Python 全量测试并作为公开前硬门禁，端到端约 55–65 秒）：

```bash
python3 packaging/release_cli.py local-release --verify-local
```

常用参数：
- `--verify-local`（推荐）：把全量本地测试（`cargo test --workspace` + `cargo clippy -D warnings` + `pytest`）重叠进 Apple 公证窗口执行并作为发布前硬门禁，不再先串行干等测试或远端 CI。
- `--skip-checks`：本地已跑完测试、不想等待远端 CI check runs 时直接放行。
- `--skip-build`：强制复用 `dist/` 下已通过公证与校验的同提交 DMG。
- `--notary-profile <name>` / `--sparkle-account <name>`：覆盖默认公证 profile 或 Sparkle 钥匙串账号。

执行特性：
- **零 Actions 排队**：全流程本机执行；公证等待期间自动后台预取并缓存上一版 DMG 到 `.build/release-cache/previous-dmgs/`（下一次发版直接 0 秒命中本地缓存）。
- **幂等断点续传**：若网络中断，直接重跑同一命令会自动复用同提交的已公证 DMG 与已封存本地候选（不重编、不重复公证、不重新生成导致 `<pubDate>` 冲突），只补传缺失资产并完成发布。
- **与 `release.yml` 零冲突**：本机公开 Release 时由 GitHub 原子创建对应 tag；即便因此触发 `.github/workflows/release.yml`，其 `resolve` 也会核验公开资产与 `sparkle-feed` 已一致并以 `route=noop` 秒级跳过。
- 发布完成后在 `dist/release-receipt-<tag>.json` 写入各阶段耗时与回执，并自动 `git fetch origin tag <tag>` 同步本地 tag。

## 备选：本机打包 + GitHub 签署更新（`prebuilt`）

如果本机未导入 Sparkle 私钥，仍可按旧流程在本机构建/公证 DMG 后交由 `release-prepare.yml` 的 `prebuilt` 路径使用仓库 Secret `SPARKLE_PRIVATE_KEY` 签署候选，再推 tag 触发 `release.yml`：

```bash
SOURCE_SHA="$(git rev-parse HEAD)"
RELEASE_TAG="v0.7.3"
export VOCAL_MORE_NOTARY_PROFILE="vocal-more-notary"
export GH_TOKEN="$(gh auth token)"

python3 packaging/release_cli.py preflight --source-sha "$SOURCE_SHA" --tag "$RELEASE_TAG"
VOCAL_MORE_SKIP_ADHOC_SIGN=1 VOCAL_MORE_TARGET_ARCH=arm64 ./packaging/macos/build_dmg.sh
DMG="dist/Vocal-More-$(python3 packaging/macos/read_version.py).dmg"
NOTARY_RESULT="$(mktemp -t vocal-more-notary)"
VOCAL_MORE_NOTARY_RESULT_PATH="$NOTARY_RESULT" ./packaging/macos/notarize_dmg.sh "$DMG"
python3 packaging/macos/verify_release_artifact.py "$DMG" \
  --report dist/verification.json --notary-result "$NOTARY_RESULT"

gh release create "$RELEASE_TAG" "$DMG" dist/verification.json --repo sm-yjr/vocal-more \
  --target "$SOURCE_SHA" --draft --title "Vocal More 0.7.3+9" \
  --notes-file "docs/releases/${RELEASE_TAG#v}.md"
gh workflow run release-prepare.yml --repo sm-yjr/vocal-more --ref main \
  -f source_sha="$SOURCE_SHA" -f release_tag="$RELEASE_TAG" \
  -f dmg_sha256="$(shasum -a 256 "$DMG" | cut -d ' ' -f 1)" \
  -f verification_sha256="$(shasum -a 256 dist/verification.json | cut -d ' ' -f 1)"
```

候选就绪后再推送 tag：

```bash
git tag -a "$RELEASE_TAG" "$SOURCE_SHA" -m "Vocal More $RELEASE_TAG"
git push origin "refs/tags/$RELEASE_TAG"
```

## GitHub Actions 完整构建兜底

本机无法打包时，手动运行 `release-prepare.yml`，提供目标 `source_sha` 和 `release_tag`。省略两个文件摘要即可走完整的 GitHub 构建、公证和候选准备流程。候选就绪后的 tag 发布流程相同。

## 版本与通道

产品版本采用 `x.y.z Build yy.mmdd.buildno`：稳定版如 `0.9.7 Build 26.1211.21`，beta 如 `0.9.7-beta.1 Build 26.1211.21`（历史 `0.6–0.9.6` 版本为 `x.y.z+构建号`，feed 与发布链路保持向后兼容）。alpha 已停用。

`pyproject.toml` 是唯一来源：`[project].version` 写 PEP 440 形式（`0.9.7` 或 `0.9.7b1`），`[tool.vocal-more].build` 写字符串 `"yy.mmdd.buildno"`（例如 `"26.1211.21"`）；`uv.lock` 中本项目版本必须与 `[project].version` 一致。其中 `yy.mmdd` 为有效公历日期，`buildno` 是 stable 和 beta 共用的全局累计递增正整数（接续 `0.9.6` 的 `20`）。每次发布的 `yy.mmdd.buildno` 与 `buildno` 都必须严格大于此前任何已发布版本，否则准备阶段以 `SUPERSEDED` 停止。

| 通道 | pyproject 版本 / 构建号 | 显示版本 | 发布说明 | tag | GitHub 标记 |
| --- | --- | --- | --- | --- | --- |
| stable | `0.9.7` / `"26.1211.21"` | `0.9.7 Build 26.1211.21` | `docs/releases/0.9.7.md` | `v0.9.7` | 正式版，更新 Latest |
| beta | `0.9.7b1` / `"26.1211.21"` | `0.9.7-beta.1 Build 26.1211.21` | `docs/releases/0.9.7-beta.1.md` | `v0.9.7-beta.1` | prerelease，不更新 Latest |

tag 和 DMG 名（`Vocal-More-0.9.7-beta.1.dmg`）不含构建号。beta 序号为 1～255。也接受裸 tag 和 PEP 440 别名，例如 `0.9.7`、`v0.9.7b1`；同一版本只能发布一次，推荐从准备到发布始终使用同一 tag 拼写，否则必须重新签署下载 URL。

Info.plist：`CFBundleShortVersionString` 为 `x.y.z`，`CFBundleVersion` 为 `yy.mmdd.buildno`（Sparkle 按它逐段数值比较新旧，可从历史整数构建号 `20` 无缝升级到 `26.1211.21`），`VocalMoreVersion` 为显示版本，`VocalMoreReleaseChannel` 为 `stable` 或 `beta`。

### 升级规则

所有版本共用一个签名 feed（`sparkle-feed`）。beta 条目带 `<sparkle:channel>beta</sparkle:channel>`：

- **稳定版**只接收稳定版。
- **Beta** 同时接收 beta 和稳定版，以构建号较新的为准。用户在“设置 → 通用 → 更新通道”选择 Stable / Beta；未选择时由安装包通道决定。
- **旧 alpha（0.6 之前）**直接升级到稳定版：每次发布都会把同一份签名 feed 复制到旧 `sparkle-feed-alpha` 和 `sparkle-feed-beta`，旧版本不识别 beta 条目，只会看到稳定版；旧版本号（如 `0.6.0a1`）在 Sparkle 中小于任何构建号。旧配置里的 `nightly` 选择会被丢弃，回落到稳定版。

delta 只从同通道的上一个版本生成：稳定版基于上一稳定版，beta 基于上一 beta；跨通道升级使用完整 DMG。正式版必须修改为非 beta 版本并生成新的正式候选，不能把 beta DMG 改名后发布。

## 日常发布步骤

1. 更新 `pyproject.toml` 的版本，并将 `[tool.vocal-more].build` 设为当日 `"yy.mmdd.buildno"`（`buildno` 在上一次发布基础上加一），同步 `uv.lock` 中 `vocal-more` 的版本，添加非空发布说明。仅改版本时不要接受无关的锁文件重写。完成常规测试后提交并推送到 `main`。
2. 等待 **Prepare Release** 成功。Summary 的“候选已就绪”会给出完整 source SHA、预计 tag 和 artifact ID。候选准备由手动触发。
3. 把 tag 指向该候选的完整 SHA。不要隐式使用本地 HEAD；候选准备后再改代码或说明需要新候选。
4. 等待 **Release DMG** 完成，确认 Summary 显示发布完成及回执。只有公开 DMG/delta 和签名 feed 读回验证成功才算完成。

例如发布 beta（以下版本和 SHA 均需替换为实际候选）：

```bash
candidate_sha='替换为候选 Summary 中的完整 SHA'
git tag -a v0.6.1-beta.1 "$candidate_sha" -m 'Vocal More 0.6.1 beta 1'
git push origin refs/tags/v0.6.1-beta.1
```

beta 和 stable 分别使用 `v0.6.1-beta.1`、`v0.6.1`，且各自 tag 必须匹配提交内的项目版本。推送 workflow 文件只会启用流程；不会自动修改项目版本或创建版本 tag。

候选也可以在 `main` 上手动准备，源码必须位于 `main` 历史中：

```bash
gh workflow run release-prepare.yml --ref main \
  -f source_sha="$candidate_sha" -f release_tag=v0.6.1-beta.1
```

## 自动回退与重试

先定位失败原因和已完成的远端写入，再重试。特别是 `Upload not visible`：先核对草稿列表、Release ID 和资产摘要，不能直接重复创建 Release。当前发布脚本从目标 source SHA 检出；只修改 main 后重跑旧 tag，不会自动使用修复后的脚本。历史故障、测试边界和恢复规则见 [0.5.0a1 发布复盘](release-postmortem-0.5.0a1.md)。

`.github/workflows/release.yml` 支持 tag push 和手动触发：

```bash
gh workflow run release.yml --ref main \
  -f release_tag=v0.6.1-beta.1 -f mode=auto
```

| mode | 行为 |
| --- | --- |
| `auto` | 优先复用候选；缺失/过期时完整准备；更新基线或 tag URL 改变时复用 DMG、重新准备签名元数据 |
| `require-ready` | 仅允许就绪候选或恢复已有快照；未就绪或元数据过期时停止，避免无意进入慢路径 |
| `rebuild` | 仅当目标 Release 没有资产时完整准备；已有资产则拒绝，改用 `auto` 恢复 |

Summary 中 `fast` 表示就绪候选，`full` 表示完整准备，`refresh` 表示仅刷新元数据，`resume` 表示读取已有版本 Release 的候选快照。身份、来源、摘要或策略异常直接停止，不会通过换候选或自动重建掩盖异常。

恢复使用同名同摘要检查，缺失资产可以补齐，不同字节不会覆盖。DMG/delta 及其 `manifest.json`、验证报告、说明、签名 appcast 和旧 feed 快照保存在版本 Release 内。已公开版本可在 Actions artifact 过期后从这些快照恢复；未公开 draft 仍受候选有效期限制。

更新 feed 前先上传新 XML 到临时资产名，核验后再删除旧 `appcast.xml` 并重命名新资产。这个操作不是原子替换，可能短暂不可用。失败时确认没有第三方新 feed 才恢复旧字节；runner 被终止后可用相同 tag 的 `auto` 重试继续。已经公开的版本资产不使用 `--clobber`。

以下情况需要先解决原因：

- `STALE_BASELINE`：前一版本或 feed 改变。没有占用版本资产时，`auto` 可刷新元数据。
- `PREVIOUS_RELEASE_INCOMPLETE`：上一版本 Release/feed 不一致。先恢复上一版本，再发新版本。
- `SUPERSEDED`：已有更新版本。不得重试旧版本覆盖 feed。
- 旧流程发布的版本没有候选快照：保留原资产，通过新版本使用此流程。
- 同名资产不同摘要、tag 被移动、候选来源异常：停止并检查，不能靠移动 tag 或替换同版本 DMG 解决。

所有通道的发布共用 `vocal-more-release-publication` 并发组，`cancel-in-progress: false` 保护正在执行的发布。当前配置采用 GitHub 默认的单 pending 行为：新的排队运行可能替换旧 pending，并不保证 FIFO；被替换的请求需要手动重试。候选准备不持有发布锁。

## 验证与依赖

完整准备由 `_release-candidate.yml` 统一执行：

- 前端 test/typecheck/lint、Python 全量测试、Rust fmt/test，以及 Python/Rust 集成测试所需的 debug 二进制构建。
- 产品采用锁定 Cargo workspace 构建；Python 仅用于构建脚本和旧行为基线测试，不随 app 分发。正式构建跳过重复 ad-hoc 签名。
- 嵌套 Mach-O 保持串行 Developer ID 签名。
- 最终 DMG 公证并 staple，保存 Accepted submission ID，验证完整 App 签名、原生 C ABI/动态库、Rust 后端、架构及最低系统版本。
- 校验 App Resources 和 DMG 根目录的 `LICENSE.txt` 与仓库 GPL-3.0-only 许可证完全一致。
- 校验 Rust 桌面入口、版本、架构及第三方许可证；拒绝 Python/PyObjC、WebView 前端文件及 WebKit 运行依赖。
- 使用锁定的 Sparkle 2.9.4 生成更新，验证 XML/DMG/delta 签名，并应用 delta、核对重建 App 的文件内容、权限和签名。旧版 DMG 必须保留；存在上一版本但工具未生成 delta 时失败。

候选记录完整 SHA、来源 workflow/run/attempt、工具版本、关键输入和所有文件 SHA-256。先验证 artifact archive digest，再安全解包和逐文件核对。只有允许的仓库 workflow 和成功候选 gate 可交接给 Linux 发布 job；发布 job 不需要签名私钥，也不执行 DMG 中的程序。

工具基线是 Node 22（旧前端基线测试）、Rust 1.98.1（包含 rustfmt）、uv 0.12.13、Homebrew Python 3.12（构建工具）和 macOS hosted runner。Python 的实际补丁版本及 runner 镜像版本写入 manifest；这不是可复现到完全相同字节的构建承诺。核心库仍保留 Rust 1.90 MSRV；macOS GPUI 桌面使用独立 1.98.1 构建任务。

日常验证只运行测试，不在本地构建 DMG：

```bash
uv sync --locked --group dev
uv run python -m pytest -q
python3 packaging/release_cli.py --help
bash -n packaging/macos/notarize_dmg.sh
# 安装 actionlint 后：
actionlint .github/workflows/release.yml \
  .github/workflows/release-prepare.yml .github/workflows/_release-candidate.yml
```

## GitHub Secrets

沿用以下仓库 secrets，不新增凭据。只在 macOS 候选准备阶段使用：

| Secret | 用途 |
| --- | --- |
| `MACOS_CERTIFICATE_P12_BASE64` | 包含私钥的 Developer ID Application `.p12`，Base64 编码 |
| `MACOS_CERTIFICATE_PASSWORD` | `.p12` 导出密码 |
| `APPLE_ID` | 公证 Apple ID |
| `APPLE_TEAM_ID` | Apple Developer Team ID |
| `APPLE_APP_SPECIFIC_PASSWORD` | Apple ID 专用密码 |
| `SPARKLE_PRIVATE_KEY` | 已内嵌公钥对应的 Ed25519 私钥 |

通过 GitHub Settings → Secrets and variables → Actions 设置。不要把证书、私钥、钥匙串或公证凭据放进源码、日志或 artifact。`VOCAL_MORE_ALLOW_UNSIGNED_DMG=1` 仅用于明确的本地打包检查，不能用于官方发布。

## 保留期与耗时回执

候选 artifact 保留 14 天；刷新元数据不会延长原 DMG 的有效期。feed 恢复检查点保留 30 天，`release-receipt.json` artifact 保留 90 天。首次通道的旧 feed 快照用 XML 注释标记“无前一 feed”，不会上传零字节资产。

回执包含通道、tag/SHA、候选 artifact/producer、路径及原因、文件摘要、公证 ID、发布时间，以及以下指标：

- `prepare_seconds`：原始候选从 macOS 首个步骤到封存；不包括该 job 之前的排队。
- `publish_execution_seconds`：Linux 发布 job 从首个步骤到公开内容读回成功；解析候选 job 单独耗时仍计入端到端指标。
- `run_to_published_seconds`：本次 Actions run 创建到公开内容验证完成。
- `tag_trigger_to_published_seconds`：仅 tag push 运行提供，与上述端到端值相同；无法测得 push 到 GitHub 创建 run 之前的延迟。
- `initial_queue_seconds`：run 创建到 run 开始；不等于各依赖 job 排队时间之和。
- `prepare_to_published_seconds`：原始候选准备开始到公开，包含人工等待 tag 的时间。

GitHub 计时元数据读取失败会记录 `metrics_error`；只有资产和 feed 验证通过才会生成成功回执。恢复运行的 `published_at` 是本次公开内容读回完成时间，不能当作 GitHub Release 的首次公开时间。

2026-09-12 的 `0.5.0a1` 已实测 Developer ID 签名、公证、stapling、候选复用、公开 DMG/签名 feed 读回及签名包启动。候选来自 [Prepare Release 34680004180](https://github.com/sm-yjr/vocal-more/actions/runs/34680004180)，源码为 `b7ec59155d23ebae9e2220e0d26ef219d0cbe06a`，artifact ID 为 `10293848025`。

首次发布暴露了草稿查询差异：GitHub 的按 tag 查询接口只返回已公开的 Release，草稿须从经过身份验证的 Release 列表查找。恢复时先核对候选来源及全部已上传文件摘要，再补齐 manifest、公开同一草稿和签名 feed，随后续跑 [Release DMG 34680414530](https://github.com/sm-yjr/vocal-more/actions/runs/34680414530)。不得因查询草稿失败而创建重复草稿；遇到同 tag 的多个草稿须先明确各自来源。

本轮包含人工恢复，不能作为一分钟发布达标证据。首个 alpha 没有同通道上一版，因此增量升级、完整包回退及稳定的快路径耗时仍需后续实测。
