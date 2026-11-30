<div align="center">

<img src="assets/logo-256.png" width="92" height="92" alt="Vocal More Logo" />

# Vocal More

### 在工位轻声说，字字准上屏。

**开源、仅 17 MB 的纯原生 macOS AI 语音输入法 —— 基于 Rust、GPUI、AppKit 与 Objective-C++ 音频管线打造。**
<br />
*告别 Electron 臃肿，告别每月订阅费。专为开放式办公室与中英双语高效工作流而生。*

<p>
  <a href="README.md"><strong>English</strong></a> ·
  <a href="README.zh-CN.md"><strong>简体中文</strong></a>
</p>

<p>
  <a href="https://github.com/sm-yjr/vocal-more/releases/latest">
    <img src="https://img.shields.io/github/v/release/sm-yjr/vocal-more?style=for-the-badge&color=2563eb&label=立即下载" alt="Latest Release" />
  </a>
  <img src="https://img.shields.io/badge/macOS-14%2B%20Apple%20Silicon-000000?style=for-the-badge&logo=apple&logoColor=white" alt="macOS 14+ Apple Silicon" />
  <img src="https://img.shields.io/badge/DMG-17%20MB%20已签名公证-16a34a?style=for-the-badge" alt="17 MB 已签名公证 DMG" />
  <img src="https://img.shields.io/badge/技术栈-Rust%20%2B%20GPUI-ea580c?style=for-the-badge&logo=rust&logoColor=white" alt="Rust + GPUI" />
  <a href="LICENSE">
    <img src="https://img.shields.io/badge/License-GPL--3.0--only-6b7280?style=for-the-badge" alt="GPL-3.0-only" />
  </a>
</p>

<p>
  <a href="https://github.com/sm-yjr/vocal-more/releases/latest"><strong>⬇️ 下载 macOS 正式版 DMG（Apple 签名公证）</strong></a>
  &nbsp;·&nbsp;
  <a href="#-为什么做-vocal-more">为什么用它</a>
  &nbsp;·&nbsp;
  <a href="#-竞品对比">横向对比</a>
  &nbsp;·&nbsp;
  <a href="#-30-秒快速上手">快速上手</a>
  &nbsp;·&nbsp;
  <a href="#%EF%B8%8F-路线图">路线图</a>
</p>

<br />

<img src="assets/hero-showcase-zh.png" alt="Vocal More — 深邃黑灵动岛胶囊、深色模式低声 DSP 与自动学习个人词典" width="100%" />

</div>

---

## 💡 为什么做 Vocal More？

说话比打字快 3 倍，但绝大多数人在办公室依然只敢敲键盘。痛点其实就四个：

1. **开放式工位的社交焦虑**：正常音量说话既打扰同事，又暴露聊天和工作内容。
2. **订阅贵、体积胖**：主流商业 AI 语音输入动辄 &#36;10–15/月（约 ¥70–110/月），不少还是 200 MB+ 的 Electron 壳。
3. **听不懂你的代码和术语**：普通语音识别遇到中英混说、变量名、框架名、公司内部词频频翻车。
4. **AI 爱抢答**：你在聊天窗或代码工具里口述一个疑问句，润色模型却擅自替你“回答问题”。

**Vocal More 从底层重新设计了这套链路**：用原生 C++/vDSP 低声管线解决工位尴尬，用「看屏幕说话 + 光标上下文 + 自动词典学习」拉满准确率，用 **17 MB 纯原生 Rust + GPUI** 压低资源占用，自带 API Key 按量计费，**每天只要几分钱**。

---

## ✨ 核心特性

### 🤫 低声办公 DSP —— 旁边同事听不到，Mac 听得一清二楚
> *增益不是为了更大声，而是为了让你在工位上几乎耳语般自然使用语音输入。*

- **原生 Objective-C++ / CoreAudio + Accelerate `vDSP` 音频引擎**：零脚本运行时开销，开麦即录。
- **最高 +34 dB（50×）软件增益**：气声轻语也能清晰拾取。
- **4 阶 Butterworth 双二阶高通滤波**（`vDSP_biquadD`，-24 dB/oct 滚降）：在放大声音前彻底滤除电脑风扇、空调与桌面低频轰鸣。
- **低声动态压缩 & 软拐点峰值限幅**：放大微弱气声的同时有效抑制喷麦爆音。
- **8 秒「低语校准」**：自动测量你工位的底噪与轻声电平，一键推荐最佳参数；内置**轻声办公 / 普通说话 / 嘈杂环境**三套预设，并支持松键尾音宽限（`0–500 ms`），再也不吞句末尾字。

### 👁️ 看屏幕说话 + 光标语境 —— 懂你屏幕里的每一个词
- **光标上下文与动态超级热词**：按下热键瞬间并发读取当前焦点应用、窗口标题、选中文本及光标前后语境，自动把代码标识符和专业术语提升为即时超级热词（`weight=50`），并携带同应用 5 分钟内最近 3 轮听写记忆。
- **看屏幕说话（按需开启）**：自动识别焦点窗口所在显示器，优先精准裁剪活跃窗口区域（IDE 代码与小字号术语清晰度提升 **2–4 倍**），并通过 16×16 感知亮度指纹做帧差分去重，静态画面绝不重复上传。
- **严格隐私兜底（Fail-Closed）**：密码框、安全输入框和排除列表应用绝不读取；屏幕帧仅存内存，永不写入历史记录或诊断日志。

### 🧠 越用越懂你的自动词典学习
- 上屏后你顺手把 `千问三点八` 改成 `Qwen3.8`，或者把 `K八s` 改成 `K8s`？后台静默观察编辑，自动识别你的专有名词并入库或推送一键审核建议。
- 内置拼音输入法未落字保护、中文近音错别字拦截与中阿数字等价识别，不把你的随手错字学进词典。
- 提供 **8 个常见敏感应用快捷排除开关**（如密码管理器、终端等），支持本地 `dictionary.yaml` 随时校验重载。

### ⚡ 双轨极速听写 + 防 AI 抢答守卫
- **对讲机 & 免提长听写**：按住 `Fn`（支持自定义最多 8 个触发键）说话，松手极速自动粘贴并恢复剪贴板；轻按即可免提长录（510 秒起在静音停顿处自然切段，超长保留 1.5 秒重叠自动去重）。
- **双轨 `hybrid_asr` 路由**：日常听写默认走 `Qwen Audio 3.1 ASR Flash Message` 单级原生口语顺滑直出（自动去“呃/那个”，延迟极低）；切换技术文档、结构化列表、聊天、**Agent 提示词**或翻译时自动级联二阶段 `Qwen3.8 Flash` 深度润色；还支持**自定义听写场景**。
- **确定性防 AI 抢答与静音幻觉守卫**：普通听写模式下口述问句绝不触发 AI 擅自回复，误触短静音自动拦截字幕水印幻觉。

### 🪶 17 MB 纯原生精工体验
- **Rust + GPUI Kit + AppKit + Objective-C++**：告别 Electron，正式签名公证安装包仅 **17 MB**（解压后 `.app` 41 MB），支持 **Sparkle 增量自动更新**（增量包约 3 MB）。
- **灵动岛悬浮胶囊**：始终深邃黑，60fps 声波动画，不抢焦点，支持顶部/底部/自由拖拽记忆，永不回显听写文本。
- **macOS Tahoe 9 页原生设置界面**：浅色 / 深色双主题、经典 / 液态玻璃材质、4 套可选应用图标、FLAC 无损历史归档、会议纪要与透明单条费用估算。

<div align="center">
<img src="assets/feature-gallery-zh.png" alt="Vocal More 界面画廊 — 低声音频、实时识别、智能润色、费用估算与 FLAC 归档" width="100%" />
</div>

---

## 📊 竞品对比

| 维度 | **Vocal More** | Wispr Flow | Superwhisper | macOS 自带听写 |
| --- | :---: | :---: | :---: | :---: |
| **开源协议** | ✅ GPL-3.0 开源 | ❌ 闭源 | ❌ 闭源 | ❌ 闭源 |
| **使用成本** | **免费 + 自带 Key**（日均几分钱） | &#36;15 / 月 | &#36;8.49 / 月 | 免费 |
| **架构与体积** | **纯原生 Rust + GPUI（17 MB DMG）** | Electron（200+ MB） | 原生（~50 MB） | 系统内置 |
| **办公室低声 DSP（+34 dB + 4 阶高通）** | ✅ 原生 `vDSP` + 8 秒校准 | ❌ | ❌ | ❌ |
| **看屏幕说话 + 光标代码热词** | ✅ 活跃窗口裁剪 + AX 语境 | ✅ | 部分支持 | ❌ |
| **粘贴后自动学习个人词典** | ✅ 静默观察自动学词 | ✅ | 手动维护 | ❌ |
| **防 AI 抢答守卫** | ✅ 确定性回退守卫 | ❌ | ❌ | 不适用 |
| **中英混说与方言能力** | ✅ 74 语种 · 39 种中文方言 | 良好 | 良好 | 基础 |
| **签名公证与增量更新** | ✅ Apple 公证 + Sparkle 增量 | ✅ | ✅ | 系统自带 |

---

## 🚀 30 秒快速上手

### macOS（推荐 — Apple Silicon，macOS 14+）

1. 前往 [**GitHub Releases**](https://github.com/sm-yjr/vocal-more/releases/latest) 下载最新的签名公证 DMG（不弹“已损坏/无法验证开发者”警告）。
2. 将 **Vocal More.app** 拖入 `应用程序` 文件夹并打开。
3. 跟随 3 步首次引导完成配置：
   - 填入你的 **阿里云百炼（DashScope）API Key**（[点此获取](https://dashscope.console.aliyun.com/apiKey)）。
   - 授予 **麦克风** 与 **辅助功能** 权限（用于全局 `Fn` 热键、自动粘贴与光标语境）。
   - 运行 **8 秒低语校准**，一键适配你的工位环境。
4. **在任意输入框按住 `Fn` 轻声说话，松手即上屏！**

> **关于模型与费用（v0.8.1）**：当前默认接入阿里云百炼（DashScope）的 `Qwen Audio 3.1 ASR Flash`、`Qwen3.8 Omni Flash Realtime` 与 `Qwen3.8 Flash`，国内直连超低延迟、按量计费极低（日常单条听写仅约 ¥0.01–0.04）。OpenAI / Groq / 国际区端点与本地离线模型（Whisper / SenseVoice）已在 [路线图](#%EF%B8%8F-路线图) 首位，欢迎 **点 Star 并在 Issue 投票**！

### Windows（Windows 10 / 11 x64）

仓库同时提供 Windows 参考版本（含悬浮胶囊、托盘菜单、设置窗口、便携 ZIP 与安装包）。详见 [docs/windows.md](docs/windows.md)。

<details>
<summary><strong>🛠️ 开发者从源码构建</strong></summary>

#### macOS（Rust + GPUI Kit 桌面版）
需要 Rust 工具链、Xcode Command Line Tools 与构建期 Python 3.11+：

```bash
git clone https://github.com/sm-yjr/vocal-more.git
cd vocal-more
bash script/build_and_run.sh run
```

隔离数据目录、测试与验收说明详见 [rust/README.md](rust/README.md)。

#### 运行 Python 测试套件
```bash
uv sync --group dev
uv run python -m pytest -q
```

#### Windows 源码运行与打包
```powershell
uv sync --group dev
$env:PYTHONUTF8 = "1"
$env:DASHSCOPE_API_KEY = "your-api-key"
uv run vocal-more
```
便携包与 Inno Setup 安装包构建详见 [docs/windows.md](docs/windows.md)。

</details>

---

## 🔒 隐私与安全设计

- **直连官方 API（BYOK）**：你的音频和 API Key 直接从本机发往你配置的模型服务，无任何中转服务器或账号追踪。
- **辅助功能严格 Fail-Closed**：密码框、安全输入框与排除应用列表在读取前即被阻断。
- **屏幕帧阅后即焚**：「看屏幕说话」默认关闭；开启后截屏仅存内存用于理解当前上下文，永不落盘，不写入录音历史或诊断包。
- **胶囊不回显隐私**：悬浮胶囊仅显示波形和状态，绝不在公共屏幕上展示你的听写文本。
- **数据完全本地化**：录音历史、个人词典与 FLAC 无损音频全部保存在本机（`~/.vocal-more/rust-backend`）。

---

## 🏗️ 系统架构

```text
┌───────────────────────────────────────────────────────────────────────────┐
│                         Vocal More (macOS 原生版)                         │
├─────────────────────────────┬─────────────────────────────────────────────┤
│  AppKit 灵动岛悬浮胶囊      │  GPUI Kit 9 页原生设置（macOS Tahoe 风格）  │
│  • 60fps 声波动画           │  • 浅色 / 深色 / 液态玻璃材质               │
│  • 不抢焦点悬浮层           │  • 个人词典工作台 · FLAC 历史与费用估算     │
├─────────────────────────────┴─────────────────────────────────────────────┤
│                       Rust 业务核心与后台运行时                           │
│  • 双轨 hybrid_asr 路由     • 确定性防 AI 抢答与静音幻觉守卫              │
│  • 活跃窗口裁剪 + 16×16去重 • 自动词典学习 SQLite 引擎                    │
│  • 全局热键监听（Fn 等）    • Sparkle 懒加载增量更新                      │
├───────────────────────────────────────────────────────────────────────────┤
│               原生 Objective-C++ 音频引擎（C ABI 导出）                   │
│  CoreAudio / AVAudioEngine → 4 阶 Butterworth 高通（vDSP_biquadD）        │
│  → +34 dB 低声增益 → 动态压缩与软拐点限幅 → 16 kHz 单声道 PCM16           │
└───────────────────────────────────────────────────────────────────────────┘
```

---

## 🗺️ 路线图

项目正在高速迭代，欢迎 **点亮 ⭐ Star** 并在 [Issues](https://github.com/sm-yjr/vocal-more/issues) 中为你最需要的功能投票：

- [ ] **多模型服务商支持**：OpenAI Realtime / Whisper API、Groq、Deepgram 及 DashScope 国际区端点
- [ ] **本地离线识别引擎**：Apple Silicon 本地 Whisper / SenseVoice / CoreML 离线听写
- [ ] **Windows 原生 Rust + GPUI 版**：将 v0.8+ 全栈 Rust + GPUI 架构完整带到 Windows
- [ ] **Homebrew Cask 安装**：支持 `brew install --cask vocal-more`

---

## 🤝 参与贡献

欢迎提 Issue、提交 PR、分享你的低声办公体验或贡献新的模型适配器！提交前请阅读 [CONTRIBUTING.md](CONTRIBUTING.md)。

如果 Vocal More 让你在办公室也能畅快用语音输入，请给项目点一个 **⭐ Star** —— 这是对独立开源作者最大的鼓励，也能让更多 macOS 用户看到它！

<div align="center">
  <a href="https://star-history.com/#sm-yjr/vocal-more&Date">
    <img src="https://api.star-history.com/svg?repos=sm-yjr/vocal-more&type=Date" alt="Star History Chart" width="680" />
  </a>
</div>

---

## 📄 开源协议

Vocal More 采用 [**GPL-3.0-only**](LICENSE) 协议开源。第三方组件声明（如 Sparkle）单独保留在对应许可文件中。
