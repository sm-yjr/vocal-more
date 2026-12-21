// SPDX-License-Identifier: GPL-3.0-only
//! The editable surface is explicit, independent from its visual arrangement.
//! Backend validation remains authoritative; this schema adds early UI feedback.
use gpui_kit::assets::IconName;
use serde_json::{Value, json};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tab {
    Engine,
    Audio,
    Recognition,
    SmartContext,
    Dictionary,
    History,
    General,
    Labs,
}
impl Tab {
    pub const ALL: [Self; 8] = [
        Self::Engine,
        Self::Audio,
        Self::Recognition,
        Self::SmartContext,
        Self::Dictionary,
        Self::History,
        Self::General,
        Self::Labs,
    ];
    pub fn id(self) -> &'static str {
        match self {
            Self::Engine => "engine",
            Self::Audio => "audio",
            Self::Recognition => "recognition",
            Self::SmartContext => "smart-context",
            Self::Dictionary => "dictionary",
            Self::History => "history",
            Self::General => "general",
            Self::Labs => "labs",
        }
    }

    pub fn title(self, english: bool) -> &'static str {
        let (zh, en) = match self {
            Self::Engine => ("概览", "Home"),
            Self::Audio => ("音频与快捷键", "Input"),
            Self::Recognition => ("识别与润色", "Recognition"),
            Self::SmartContext => ("智能上下文", "Smart Context"),
            Self::Dictionary => ("词典", "Dictionary"),
            Self::History => ("历史", "History"),
            Self::General => ("通用与外观", "General"),
            Self::Labs => ("实验室", "Labs"),
        };
        if english { en } else { zh }
    }

    pub fn from_id(value: &str) -> Self {
        match value {
            "" | "home" | "engine" => Self::Engine,
            "audio" | "input" | "shortcuts" => Self::Audio,
            "recognition" | "ai" | "polish" => Self::Recognition,
            "smart-context" | "smart_context" | "context" => Self::SmartContext,
            "dictionary" => Self::Dictionary,
            "history" => Self::History,
            "general" | "appearance" => Self::General,
            "labs" | "lab" | "experimental" | "always-on" | "always_on" => Self::Labs,
            _ => Self::Engine,
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub enum Kind {
    Toggle,
    Text,
    Secret,
    List,
    Choice(&'static [(&'static str, &'static str, &'static str)]),
    Device,
    Slider {
        min: f32,
        max: f32,
        step: f32,
        unit: &'static str,
        gain_db: bool,
    },
}
#[derive(Clone, Copy, Debug)]
pub struct Field {
    pub key: &'static str,
    pub tab: Tab,
    pub zh: &'static str,
    pub en: &'static str,
    pub hint_zh: &'static str,
    pub hint_en: &'static str,
    pub advanced: bool,
    pub kind: Kind,
}
impl Field {
    pub fn title(self, en: bool) -> &'static str {
        if en { self.en } else { self.zh }
    }
    pub fn hint(self, en: bool) -> &'static str {
        if en { self.hint_en } else { self.hint_zh }
    }
}
macro_rules! field {
    ($key:literal,$tab:ident,$zh:literal,$en:literal,$advanced:literal,$kind:expr,$hintzh:literal,$hinten:literal) => {
        Field {
            key: $key,
            tab: Tab::$tab,
            zh: $zh,
            en: $en,
            advanced: $advanced,
            kind: $kind,
            hint_zh: $hintzh,
            hint_en: $hinten,
        }
    };
}
pub const FIELDS: &[Field] = &[
    field!(
        "ui.reduce_motion",
        General,
        "减少动态效果",
        "Reduce motion",
        false,
        Kind::Toggle,
        "简化界面过渡和波形动效。",
        "Simplify transitions and waveform animation."
    ),
    field!(
        "ui.interface_material",
        General,
        "界面材质",
        "Interface material",
        false,
        Kind::Choice(&[
            ("classic", "经典", "Classic"),
            ("glass", "液态玻璃", "Liquid Glass")
        ]),
        "",
        ""
    ),
    field!(
        "ui.color_scheme",
        General,
        "配色方案",
        "Color scheme",
        false,
        Kind::Choice(&[
            ("auto", "跟随系统", "System"),
            ("light", "浅色", "Light"),
            ("dark", "深色", "Dark")
        ]),
        "",
        ""
    ),
    field!(
        "ui.icon_visibility",
        General,
        "图标显示位置",
        "Icon visibility",
        false,
        Kind::Choice(&[
            ("menu_only", "仅菜单栏", "Menu bar only"),
            ("menu_and_dock", "菜单栏与程序坞", "Menu bar and Dock"),
            ("dock_only", "仅程序坞", "Dock only")
        ]),
        "",
        ""
    ),
    field!(
        "ui.app_icon",
        General,
        "图标样式",
        "Icon style",
        false,
        Kind::Choice(&[
            ("default", "默认", "Default"),
            ("night", "暗夜", "Night"),
            ("wave", "声波", "Wave"),
            ("minimal", "极简", "Minimal")
        ]),
        "",
        ""
    ),
    field!(
        "api_key",
        Engine,
        "DashScope API Key",
        "DashScope API Key",
        false,
        Kind::Secret,
        "保存在本机，点击“显示”后才读取。",
        "Stored locally. Click Show to view it."
    ),
    field!(
        "network.proxy_url",
        General,
        "网络代理",
        "Network proxy",
        true,
        Kind::Text,
        "留空直连，支持 http:// 或 socks5:// 代理。",
        "Blank for direct access; supports http:// or socks5://."
    ),
    field!(
        "ui.capsule_position",
        General,
        "悬浮胶囊位置",
        "Floating capsule position",
        false,
        Kind::Choice(&[
            ("bottom", "底部居中", "Bottom center"),
            ("top", "顶部居中", "Top center"),
            ("custom", "记住拖拽位置", "Remember dragged")
        ]),
        "免提录音时可直接拖动胶囊调整位置。",
        "Drag the capsule during hands-free recording to reposition."
    ),
    field!(
        "ui.language",
        General,
        "界面语言",
        "Interface language",
        false,
        Kind::Choice(&[("zh", "简体中文", "简体中文"), ("en", "English", "English")]),
        "设置菜单栏、胶囊与设置窗口语言。",
        "Language for the menu bar, capsule, and settings."
    ),
    field!(
        "ui.advanced_settings",
        General,
        "默认展开高级选项",
        "Expand advanced sections",
        false,
        Kind::Toggle,
        "默认展开各页的高级参数与诊断。",
        "Keep advanced controls and diagnostics expanded."
    ),
    field!(
        "icloud_sync.enabled",
        General,
        "iCloud 多设备同步",
        "iCloud sync",
        false,
        Kind::Toggle,
        "跨 Mac 合并词典、隐私排除应用与语义记忆，不同步 API Key。",
        "Merge dictionary, privacy exclusions, and semantic memory across Macs. API key stays local."
    ),
    field!(
        "default_mode",
        Audio,
        "触发方式",
        "Trigger mode",
        false,
        Kind::Choice(&[
            (
                "realtime_long",
                "轻按进免提，按住说话",
                "Tap for hands-free, hold to talk"
            ),
            ("walkie_talkie", "仅按住说话，松开结束", "Push to talk only")
        ]),
        "设置轻按进免提，或仅按住说话。",
        "Tap to toggle hands-free, or hold-to-talk only."
    ),
    field!(
        "auto_paste",
        Audio,
        "自动粘贴",
        "Automatically paste results",
        false,
        Kind::Toggle,
        "停麦后直接粘贴到当前光标处。",
        "Paste directly at the cursor when dictation finishes."
    ),
    field!(
        "restore_clipboard",
        General,
        "恢复剪贴板",
        "Restore clipboard",
        true,
        Kind::Toggle,
        "粘贴后恢复原来的剪贴板内容。",
        "Restore your previous clipboard after pasting."
    ),
    field!(
        "audio.input_device",
        Audio,
        "输入设备",
        "Input device",
        false,
        Kind::Device,
        "跟随系统默认，或指定麦克风。",
        "Follow system default or pick a microphone."
    ),
    field!(
        "audio.capture_backend",
        Audio,
        "麦克风引擎",
        "Capture backend",
        true,
        Kind::Choice(&[
            (
                "low_latency",
                "低延迟原生采集",
                "Low-latency native capture"
            ),
            (
                "voice_processing",
                "Apple 语音处理",
                "Apple Voice Processing"
            )
        ]),
        "运行模式与回退原因见下方采集诊断。",
        "See Capture diagnostics below for active mode and fallback."
    ),
    field!(
        "audio.instant_capture",
        Audio,
        "即时采集待机",
        "Instant capture standby",
        true,
        Kind::Toggle,
        "停麦后保留 90 秒预录防漏首字，空闲或锁屏自动释放。",
        "Keep a 90s buffer after dictation to avoid clipping; releases on idle or lock."
    ),
    field!(
        "always_on.enabled",
        Labs,
        "常开录音模式",
        "Always-On recording",
        false,
        Kind::Toggle,
        "全天本地滚动录音并留存上下文；快捷键改为标记时间段，仅截取该段转写。",
        "Keep local rolling recording active all day; shortcuts mark a time window and transcribe only that slice."
    ),
    field!(
        "always_on.retention_hours",
        Labs,
        "本地保留时长",
        "Local retention window",
        true,
        Kind::Slider {
            min: 1.,
            max: 168.,
            step: 1.,
            unit: "h",
            gain_db: false
        },
        "超过保留时长的旧录音片段会自动清理。",
        "Automatically prune sealed local segments older than this window."
    ),
    field!(
        "always_on.max_storage_mb",
        Labs,
        "最大本地缓存",
        "Max local cache",
        true,
        Kind::Slider {
            min: 64.,
            max: 4096.,
            step: 64.,
            unit: "MB",
            gain_db: false
        },
        "达到上限时优先淘汰最早的已封存片段（16 kHz 单声道约 115 MB/小时）。",
        "Prune oldest sealed segments once storage hits this cap (~115 MB/hour at 16 kHz mono)."
    ),
    field!(
        "always_on.preroll_ms",
        Labs,
        "标记前缓冲",
        "Mark pre-roll",
        true,
        Kind::Slider {
            min: 0.,
            max: 500.,
            step: 50.,
            unit: "ms",
            gain_db: false
        },
        "按下标记时向前补齐的毫秒数，防止漏掉首字。",
        "Milliseconds of rolling audio prepended when starting a mark."
    ),
    field!(
        "audio.gain_mode",
        Audio,
        "增益控制",
        "Gain control",
        true,
        Kind::Choice(&[
            ("automatic", "自动增益", "Automatic gain"),
            ("manual", "手动软件增益", "Manual software gain")
        ]),
        "低声说话建议配合手动增益与高通滤波。",
        "Use manual gain with a high-pass filter for whispering."
    ),
    field!(
        "audio.gain",
        Audio,
        "软件增益",
        "Software gain",
        true,
        Kind::Slider {
            min: -6.,
            max: 34.,
            step: 1.,
            unit: "dB",
            gain_db: true
        },
        "放大轻声人声，避免过高引入底噪。",
        "Boost quiet speech without pulling in room noise."
    ),
    field!(
        "audio.waveform_ceiling_dbfs",
        Audio,
        "波形标定",
        "Waveform calibration",
        true,
        Kind::Slider {
            min: -30.,
            max: 0.,
            step: 1.,
            unit: "dBFS",
            gain_db: false
        },
        "仅调整胶囊波形的满幅刻度。",
        "Adjusts only the capsule waveform ceiling."
    ),
    field!(
        "audio.highpass_filter",
        Audio,
        "高通滤波",
        "High-pass filter",
        true,
        Kind::Toggle,
        "滤除风扇、空调与桌面低频嗡声。",
        "Cut low-frequency rumble from fans, AC, and desks."
    ),
    field!(
        "audio.highpass_freq",
        Audio,
        "高通截止频率",
        "High-pass cutoff",
        true,
        Kind::Slider {
            min: 50.,
            max: 500.,
            step: 10.,
            unit: "Hz",
            gain_db: false
        },
        "滤除低于该频率的环境低频噪声。",
        "Cut ambient rumble below this frequency."
    ),
    field!(
        "audio.soft_limiter",
        Audio,
        "动态压缩与软限幅",
        "Dynamics and soft limiter",
        true,
        Kind::Toggle,
        "高增益下压限峰值，防止破音削波。",
        "Limit loud peaks at high gain to prevent clipping."
    ),
    field!(
        "audio.noise_gate",
        Audio,
        "降噪门",
        "Noise gate",
        true,
        Kind::Toggle,
        "停顿时压低底噪与键盘声，适合心形麦。",
        "Quiet room and keyboard noise between phrases; ideal for cardioid mics."
    ),
    field!(
        "audio.noise_gate_threshold_db",
        Audio,
        "降噪门阈值",
        "Noise gate threshold",
        true,
        Kind::Slider {
            min: -60.,
            max: -20.,
            step: 1.,
            unit: "dBFS",
            gain_db: false
        },
        "低于该电平时压低背景声（心形麦常用 -38 dBFS）。",
        "Quiets sounds below this level (cardioid mics typically -38 dBFS)."
    ),
    field!(
        "audio.tail_padding_ms",
        Audio,
        "松键尾音宽限",
        "Release tail padding",
        true,
        Kind::Slider {
            min: 0.,
            max: 500.,
            step: 25.,
            unit: "ms",
            gain_db: false
        },
        "松键后多录一小段，避免截断尾音。",
        "Record briefly after key release so final words aren't clipped."
    ),
    field!(
        "cursor_context_enabled",
        SmartContext,
        "读光标上下文",
        "Read cursor context",
        false,
        Kind::Toggle,
        "读取光标附近文本与选区，提升术语准确率。",
        "Read nearby text and selection to improve term accuracy."
    ),
    field!(
        "screen_context_enabled",
        SmartContext,
        "看当前窗口",
        "Active window context",
        false,
        Kind::Toggle,
        "结合当前窗口画面识别术语与代码，需屏幕录制权限。",
        "Read the active window for terms and code; needs Screen Recording permission."
    ),
    field!(
        "semantic_memory.enabled",
        SmartContext,
        "个人语义记忆",
        "Personal semantic memory",
        false,
        Kind::Toggle,
        "按应用后台积累常用术语与偏好，不拖慢上屏。",
        "Learn per-app terms and preferences in the background without delaying paste."
    ),
    field!(
        "smart_context.prediction_enabled",
        SmartContext,
        "智能输入预测",
        "Speech input prediction",
        true,
        Kind::Toggle,
        "本地预测当前领域、格式与候选术语，无额外请求。",
        "Predict domain, format, and terms locally with no extra requests."
    ),
    field!(
        "smart_context.dynamic_hotwords_enabled",
        SmartContext,
        "动态热词增强",
        "Dynamic hotword boost",
        true,
        Kind::Toggle,
        "提取光标附近的标识符与专有名词，融入热词加权。",
        "Boost nearby code identifiers and proper nouns alongside your dictionary."
    ),
    field!(
        "smart_context.boundary_adjustment_enabled",
        SmartContext,
        "智能光标衔接",
        "Smart cursor alignment",
        true,
        Kind::Toggle,
        "句中插入时自动清理重复空格与标点，不确定则保持原样。",
        "Clean duplicate spaces and punctuation on mid-sentence paste; stays untouched when unsure."
    ),
    field!(
        "smart_context.context_detail",
        SmartContext,
        "上下文详细程度",
        "Context detail",
        true,
        Kind::Choice(&[
            (
                "minimal",
                "精简（仅领域与术语）",
                "Minimal (domain & terms only)"
            ),
            ("balanced", "平衡（推荐）", "Balanced (recommended)"),
            (
                "extended",
                "丰富（更长前后文）",
                "Extended (more surrounding text)"
            )
        ]),
        "控制发给模型的上下文范围；精简模式不传正文。",
        "Control context sent to models; Minimal omits cursor text and recent turns."
    ),
    field!(
        "asr.whisper_omni_route",
        Audio,
        "气声优先模式（Omni 忠实转写）",
        "Unvoiced Whisper Route (Omni Verbatim)",
        false,
        Kind::Toggle,
        "极低声纯气声时改用 Omni 实时模型按停顿分段忠实转写，再交由润色模型校准同音字与标点。",
        "Route unvoiced whispers through Qwen3.8 Omni Realtime with pause-chunked verbatim transcription, then polish in Stage 2."
    ),
    field!(
        "asr.realtime_url",
        Recognition,
        "空间实时端点",
        "Workspace realtime endpoint",
        true,
        Kind::Text,
        "留空用公共端点；自定义须为 wss://…maas.aliyuncs.com/api-ws/v1/realtime。",
        "Blank uses public endpoint; custom URLs must match wss://…maas.aliyuncs.com/api-ws/v1/realtime."
    ),
    field!(
        "enable_polish",
        Recognition,
        "启用文本润色",
        "Enable polish",
        false,
        Kind::Toggle,
        "去除口语词并整理排版，由实时模型一步输出。",
        "Clean filler words and refine output directly in realtime."
    ),
    field!(
        "llm.polish_mode",
        Recognition,
        "输出类型",
        "Output type",
        true,
        Kind::Choice(&[
            ("dictation", "口述文本", "Dictation"),
            ("prompt", "提示词", "Prompt")
        ]),
        "选择常规听写或 AI 提示词格式。",
        "Choose standard dictation or AI prompt format."
    ),
    field!(
        "llm.output_language",
        Recognition,
        "输出语言",
        "Output language",
        false,
        Kind::Choice(&[
            ("auto", "保留原语言", "Preserve original"),
            ("zh", "中文", "Chinese"),
            ("en", "英语", "English")
        ]),
        "保留口述语言，或统一译为中/英文。",
        "Keep spoken language or output in Chinese or English."
    ),
    field!(
        "llm.level",
        Recognition,
        "润色强度",
        "Polish level",
        false,
        Kind::Choice(&[
            ("minimal", "轻度", "Minimal"),
            ("balanced", "适中", "Balanced"),
            ("strong", "深度", "Strong")
        ]),
        "控制去口语词和改写句式的幅度。",
        "Control how strongly phrasing is cleaned up."
    ),
    field!(
        "llm.structured",
        Recognition,
        "结构化输出",
        "Structured output",
        true,
        Kind::Toggle,
        "按内容自动分段或列点。",
        "Split long speech into paragraphs and bullets."
    ),
    field!(
        "llm.tone",
        Recognition,
        "表达语气",
        "Tone",
        true,
        Kind::Choice(&[
            ("neutral", "自然", "Neutral"),
            ("gentle", "温和", "Gentle"),
            ("direct", "直接", "Direct")
        ]),
        "调整输出文本的语气。",
        "Set the tone of polished output."
    ),
    field!(
        "llm.persona",
        Recognition,
        "写作风格",
        "Persona",
        true,
        Kind::Choice(&[
            ("default", "默认", "Default"),
            ("technical", "技术", "Technical"),
            ("bilingual", "双语", "Bilingual"),
            ("professional", "专业", "Professional"),
            ("chat", "聊天", "Chat")
        ]),
        "匹配技术文档、工作沟通或日常聊天。",
        "Match technical docs, work messages, or casual chat."
    ),
    field!(
        "dictionary_learning.enabled",
        Dictionary,
        "自动学习词典",
        "Automatic dictionary learning",
        false,
        Kind::Toggle,
        "本地观察粘贴后修改，云端分类候选纠错，跳过密码框与排除应用。",
        "Watches edits locally, classifies candidate corrections in the cloud, skips password fields and excluded apps."
    ),
    field!(
        "dictionary_learning.excluded_bundle_ids",
        Dictionary,
        "隐私排除应用",
        "Privacy excluded apps",
        true,
        Kind::List,
        "跳过名单应用的窗口截屏、光标读取、语义记忆与词典学习。",
        "Skip window screenshots, cursor reads, semantic memory, and dictionary learning."
    ),
];

/// Semantic Lucide icon anchors for primary (`!advanced`) setting rows.
/// Recessed advanced-drawer controls intentionally omit row icons to preserve visual hierarchy.
pub fn field_icon(key: &str) -> Option<IconName> {
    match key {
        "api_key" => Some(IconName::KeyRound),
        "default_mode" => Some(IconName::Keyboard),
        "auto_paste" => Some(IconName::ClipboardPaste),
        "audio.input_device" => Some(IconName::Mic),
        "asr.whisper_omni_route" => Some(IconName::AudioLines),
        "always_on.enabled" => Some(IconName::Mic),
        "enable_polish" => Some(IconName::WandSparkles),
        "llm.output_language" => Some(IconName::Globe),
        "llm.level" => Some(IconName::Gauge),
        "cursor_context_enabled" => Some(IconName::TextCursorInput),
        "screen_context_enabled" => Some(IconName::ScanEye),
        "semantic_memory.enabled" => Some(IconName::Brain),
        "dictionary_learning.enabled" => Some(IconName::BookOpenCheck),
        "ui.language" => Some(IconName::Globe),
        "ui.app_icon" => Some(IconName::Palette),
        "ui.icon_visibility" => Some(IconName::Dock),
        "ui.color_scheme" => Some(IconName::SunMoon),
        "ui.interface_material" => Some(IconName::Layers),
        "ui.reduce_motion" => Some(IconName::Wind),
        "ui.capsule_position" => Some(IconName::PanelBottom),
        "ui.advanced_settings" => Some(IconName::SlidersHorizontal),
        "icloud_sync.enabled" => Some(IconName::Cloud),
        _ => None,
    }
}

/// Core everyday capabilities highlighted with a calm primary-tinted icon anchor.
pub fn field_featured(key: &str) -> bool {
    matches!(
        key,
        "auto_paste"
            | "enable_polish"
            | "screen_context_enabled"
            | "cursor_context_enabled"
            | "semantic_memory.enabled"
            | "dictionary_learning.enabled"
            | "icloud_sync.enabled"
    )
}

/// Visual grouping for fields inside each tab; every field belongs to exactly one section.
pub const SECTIONS: &[(Tab, &str, &str, &[&str])] = &[
    (
        Tab::Engine,
        "DashScope 连接",
        "DashScope connection",
        &["api_key"],
    ),
    (
        Tab::General,
        "界面与图标",
        "Interface and icon",
        &["ui.language", "ui.app_icon", "ui.icon_visibility"],
    ),
    (
        Tab::General,
        "外观",
        "Appearance",
        &[
            "ui.color_scheme",
            "ui.interface_material",
            "ui.reduce_motion",
        ],
    ),
    (
        Tab::General,
        "悬浮胶囊",
        "Floating capsule",
        &["ui.capsule_position"],
    ),
    (
        Tab::General,
        "iCloud 同步",
        "iCloud Sync",
        &["icloud_sync.enabled"],
    ),
    (
        Tab::General,
        "粘贴、网络与维护",
        "Paste, network, and maintenance",
        &[
            "restore_clipboard",
            "network.proxy_url",
            "ui.advanced_settings",
        ],
    ),
    (
        Tab::Audio,
        "快捷键与触发",
        "Shortcuts and trigger",
        &["default_mode", "auto_paste"],
    ),
    (
        Tab::Audio,
        "输入设备",
        "Input device",
        &["audio.input_device"],
    ),
    (
        Tab::Audio,
        "低声预设",
        "Low-voice presets",
        &["asr.whisper_omni_route"],
    ),
    (
        Tab::Labs,
        "常开录音模式",
        "Always-On recording",
        &[
            "always_on.enabled",
            "always_on.retention_hours",
            "always_on.max_storage_mb",
            "always_on.preroll_ms",
        ],
    ),
    (
        Tab::Audio,
        "采集引擎与信号处理",
        "Capture engine and signal processing",
        &[
            "audio.capture_backend",
            "audio.instant_capture",
            "audio.gain_mode",
            "audio.gain",
            "audio.highpass_filter",
            "audio.highpass_freq",
            "audio.soft_limiter",
            "audio.noise_gate",
            "audio.noise_gate_threshold_db",
            "audio.waveform_ceiling_dbfs",
            "audio.tail_padding_ms",
        ],
    ),
    (
        Tab::SmartContext,
        "上下文来源",
        "Context sources",
        &[
            "screen_context_enabled",
            "cursor_context_enabled",
            "semantic_memory.enabled",
        ],
    ),
    (
        Tab::SmartContext,
        "语音输入预测",
        "Speech input prediction",
        &[
            "smart_context.prediction_enabled",
            "smart_context.dynamic_hotwords_enabled",
            "smart_context.boundary_adjustment_enabled",
            "smart_context.context_detail",
        ],
    ),
    (
        Tab::Recognition,
        "空间实时端点",
        "Workspace realtime endpoint",
        &["asr.realtime_url"],
    ),
    (
        Tab::Recognition,
        "润色风格",
        "Polish style",
        &["enable_polish", "llm.output_language", "llm.level"],
    ),
    (
        Tab::Recognition,
        "风格微调",
        "Style details",
        &[
            "llm.polish_mode",
            "llm.structured",
            "llm.tone",
            "llm.persona",
        ],
    ),
    (
        Tab::Dictionary,
        "自动学习与隐私",
        "Automatic learning and privacy",
        &[
            "dictionary_learning.enabled",
            "dictionary_learning.excluded_bundle_ids",
        ],
    ),
];

/// Composite controls and workflow-owned persisted values are listed separately.
pub const COMPOSITE_KEYS: &[&str] = &[
    "hotkey.active_hotkeys",
    "hotkey.custom_key",
    "hotkey.custom_keys",
    "llm.prompt_overrides",
    "ui.onboarding_completed",
    "ui.onboarding_skipped",
    "asr.backend",
];

/// Persisted config keys intentionally retired from the Settings UI (kept in config for backward compatibility).
pub const RETIRED_UI_KEYS: &[&str] = &[
    "hotkey.double_tap_threshold",
    "streaming_paste",
    "native_fast_paste",
    "asr.model",
    "asr.language",
    "llm.model",
    "llm.temperature",
    "llm.enable_thinking",
    "semantic_memory.model",
    "update_channel",
];
pub const PROMPT_CATEGORIES: &[(&str, &str, &str)] = &[
    ("output_type", "输出类型", "Output type"),
    ("level", "润色程度", "Level"),
    ("structured", "结构化", "Structure"),
    ("tone", "语气", "Tone"),
    ("persona", "风格", "Persona"),
];
pub const ACTIONS: &[&str] = &[
    "revealApiKey",
    "checkDashScopeModels",
    "openExternal",
    "openConfigFile",
    "refreshDevices",
    "refreshEnvironment",
    "openAccessibilitySettings",
    "openMicrophoneSettings",
    "openScreenRecordingSettings",
    "checkForUpdates",
    "setAsrModel",
    "setDevice",
    "setActiveHotkeys",
    "startMicTest",
    "stopMicTest",
    "playMicTest",
    "addDictEntry",
    "updateDictEntry",
    "batchAddDictEntries",
    "removeDictEntry",
    "restoreDictEntries",
    "reloadDict",
    "openDictFile",
    "approveDictionaryLearning",
    "rejectDictionaryLearning",
    "rejectAllDictionaryLearning",
    "undoDictionaryLearning",
    "clearDictionaryLearningHistory",
    "getRecordings",
    "retryTranscription",
    "deleteRecording",
    "playRecording",
    "stopRecording",
    "copyTranscript",
    "compactRecordingHistory",
    "getSemanticMemory",
    "deleteSemanticMemoryItem",
    "addSemanticMemoryNote",
    "clearSemanticMemory",
    "refreshSemanticMemory",
    "getSmartContextDiagnostics",
    "clearSmartContextDiagnostics",
    "syncIcloudNow",
    "openFilesAndFoldersSettings",
];

pub fn get<'a>(config: &'a Value, key: &str) -> &'a Value {
    key.split('.').fold(config, |value, part| &value[part])
}

pub use vocal_more_backend::audio_profile::{
    AUDIO_PRESETS, AudioPresetSpec, active_audio_preset, audio_preset_form_patch,
    audio_preset_updates,
};
pub fn put(config: &mut Value, key: &str, value: Value) {
    let mut target = config;
    let mut parts = key.split('.').peekable();
    while let Some(part) = parts.next() {
        if !target.is_object() {
            *target = json!({});
        }
        if parts.peek().is_none() {
            target[part] = value;
            return;
        }
        target = target
            .as_object_mut()
            .unwrap()
            .entry(part)
            .or_insert(json!({}));
    }
}
pub fn list_from_text(value: &str) -> Value {
    json!(
        value
            .split([',', '，', '\n'])
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .collect::<Vec<_>>()
    )
}
pub fn display_value(value: &Value) -> String {
    match value {
        Value::Null => String::new(),
        Value::String(v) => v.clone(),
        Value::Array(a) => a
            .iter()
            .filter_map(Value::as_str)
            .collect::<Vec<_>>()
            .join(", "),
        _ => value.to_string(),
    }
}

fn format_thousands(n: u64) -> String {
    let raw = n.to_string();
    let mut out = String::with_capacity(raw.len() + raw.len() / 3);
    for (idx, ch) in raw.chars().rev().enumerate() {
        if idx > 0 && idx % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    out.chars().rev().collect()
}

pub fn choice_label(key: &str, value: &str, english: bool) -> Option<&'static str> {
    let field = FIELDS.iter().find(|field| field.key == key)?;
    let Kind::Choice(options) = field.kind else {
        return None;
    };
    options
        .iter()
        .find(|(candidate, _, _)| *candidate == value)
        .map(|(_, zh, en)| if english { *en } else { *zh })
}

pub fn format_diagnostic_value(key: &str, value: &Value, english: bool) -> String {
    let t = |zh: &'static str, en: &'static str| if english { en } else { zh };
    if value.is_null() {
        return "—".into();
    }
    match key {
        "device_name" => value
            .as_str()
            .filter(|s| !s.trim().is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| t("未检测到设备", "No input detected").into()),
        "device_profile" => match value.as_str() {
            Some("cardioid_usb") => t("心形/超心形 USB 麦克风", "Cardioid USB microphone").into(),
            Some("external_usb") => t("外接 USB / 雷雳麦克风", "External USB microphone").into(),
            Some("built_in") => t("内置麦克风", "Built-in microphone").into(),
            Some("bluetooth") => t("蓝牙麦克风", "Bluetooth microphone").into(),
            _ => t("通用输入设备", "Generic input").into(),
        },
        "device_transport" => match value.as_str() {
            Some("usb") => "USB".into(),
            Some("built_in") => t("内置", "Built-in").into(),
            Some("bluetooth") => t("蓝牙", "Bluetooth").into(),
            Some("thunderbolt") => t("雷雳", "Thunderbolt").into(),
            Some("virtual") => t("虚拟设备", "Virtual").into(),
            Some("aggregate") => t("聚合设备", "Aggregate").into(),
            Some("pci") => "PCI".into(),
            Some("hdmi") => "HDMI".into(),
            Some("displayport") => "DisplayPort".into(),
            Some("airplay") => "AirPlay".into(),
            Some("continuity") => t("连续互通", "Continuity").into(),
            Some(other) if !other.trim().is_empty() => other.to_owned(),
            _ => "—".into(),
        },
        "input_volume" => value
            .as_f64()
            .filter(|v| v.is_finite())
            .map(|v| format!("{}%", (v.clamp(0., 1.) * 100.).round() as u64))
            .unwrap_or_else(|| "—".into()),
        "input_muted" => match value.as_bool() {
            Some(true) => t("已静音", "Muted").into(),
            Some(false) => t("正常", "Unmuted").into(),
            None => "—".into(),
        },
        "noise_gate_effective" => match value.as_bool() {
            Some(true) => t("已生效", "Active").into(),
            Some(false) => t("未启用", "Off").into(),
            None => "—".into(),
        },
        "phase" => match value.as_str() {
            Some("starting") => t("启动中", "Starting").into(),
            Some("active" | "recording" | "mic_test") => t("采集中", "Active").into(),
            Some("failed") => t("采集异常", "Faulted").into(),
            Some("planned" | "idle") => t("空闲就绪", "Idle").into(),
            _ => t("未知状态", "Unknown").into(),
        },
        "capture_channels" => value
            .as_u64()
            .map(|count| format!("{count} {}", t("声道", "ch")))
            .unwrap_or_else(|| "—".into()),
        "processing_mode" => match value.as_str() {
            Some("macos_voice_processing") => t("Apple 语音处理", "Apple Voice Processing").into(),
            Some("vocal_more_array") => t("多麦克风阵列处理", "Array processing").into(),
            Some("standard") => t("低延迟标准采集", "Standard low-latency").into(),
            _ => t("标准采集", "Standard capture").into(),
        },
        "echo_cancellation" => match value.as_str() {
            Some("active") => t("已启用", "Active").into(),
            Some("ready") => t("就绪", "Ready").into(),
            Some("unavailable" | "off") => t("未启用", "Off").into(),
            _ => t("未知", "Unknown").into(),
        },
        "gain_control" => match value.as_str() {
            Some("apple_agc") => t("Apple 自动增益", "Apple AGC").into(),
            Some("software_fallback") => t("软件增益回退", "Software fallback").into(),
            Some("software" | "manual_software" | "manual") => {
                t("手动软件增益", "Manual software gain").into()
            }
            _ => t("自动适配", "Adaptive").into(),
        },
        "microphone_permission" => match value.as_str() {
            Some("authorized" | "granted") => t("已授权", "Authorized").into(),
            Some("not_determined") => t("尚未请求", "Not requested").into(),
            Some("restricted") => t("系统受限", "Restricted").into(),
            Some("denied") => t("已拒绝", "Denied").into(),
            _ => t("尚未确认", "Unverified").into(),
        },
        "native_backend" => match value.as_str() {
            Some("objective_cpp") => t("原生低延迟引擎", "Native low-latency engine").into(),
            _ => t("原生采集引擎", "Native capture engine").into(),
        },
        "standby_state" => match value.as_str() {
            Some("ready" | "armed") => t("已就绪（热待机）", "Ready (hot standby)").into(),
            Some("arming") => t("正在预热", "Arming").into(),
            Some("promoted" | "active") => t("已接管录音", "Promoted to capture").into(),
            Some("bypassed") => t("已自动跳过", "Bypassed").into(),
            Some("suspended") => t("已暂停（锁屏/休眠）", "Suspended (sleep/lock)").into(),
            Some("unsupported") => t("当前设备不支持", "Unsupported").into(),
            Some("disabled" | "off" | "inactive") => t("未启用", "Off").into(),
            _ => t("未知", "Unknown").into(),
        },
        "standby_reason" => match value.as_str() {
            Some("eligible" | "armed") => {
                t("150ms 内存预录已激活", "150 ms RAM pre-roll active").into()
            }
            Some("promoted") => t("已切换至本次录音", "Promoted into active capture").into(),
            Some("bluetooth_input" | "bluetooth") => t(
                "蓝牙设备自动跳过以保护立体声音质",
                "Bypassed for Bluetooth to preserve stereo output",
            )
            .into(),
            Some("virtual_or_aggregate_input" | "virtual_or_aggregate") => t(
                "虚拟或聚合设备自动跳过",
                "Bypassed for virtual/aggregate device",
            )
            .into(),
            Some("voice_processing") => t(
                "Apple 语音处理模式使用标准预热",
                "Uses standard warmup for Voice Processing",
            )
            .into(),
            Some("suspended") => t(
                "系统锁屏或休眠期间已释放",
                "Released while locked or asleep",
            )
            .into(),
            Some("idle_timeout") => t("空闲超时已自动释放", "Released after idle timeout").into(),
            Some("disabled") => t("设置中已关闭", "Disabled in settings").into(),
            Some("released") => t("热待机已释放", "Standby released").into(),
            Some("failed") => t(
                "热待机初始化失败（已回退）",
                "Standby init failed (fallback)",
            )
            .into(),
            Some("device_unavailable" | "no_input") => {
                t("未检测到可用输入设备", "No input device available").into()
            }
            Some("permission_required" | "unauthorized") => {
                t("等待麦克风权限", "Waiting for microphone permission").into()
            }
            Some("unsupported_format" | "unsupported_abi" | "unsupported_device") => {
                t("当前设备不支持热待机", "Not supported by current device").into()
            }
            Some(other) if !other.trim().is_empty() => other.to_owned(),
            _ => "—".into(),
        },
        "active_microphone_mode" => match value.as_str() {
            Some("standard") => t("标准模式", "Standard").into(),
            Some("voice_isolation") => t("语音突显", "Voice Isolation").into(),
            Some("wide_spectrum") => t("宽谱模式", "Wide Spectrum").into(),
            Some("unavailable") => t("不可用", "Unavailable").into(),
            _ => t("系统默认", "System default").into(),
        },
        "source_sample_rate_hz" | "output_sample_rate_hz" => value
            .as_f64()
            .filter(|rate| rate.is_finite() && *rate > 0.)
            .map(|rate| format!("{} Hz", format_thousands(rate.round() as u64)))
            .unwrap_or_else(|| "—".into()),
        "queue_dropped_blocks" | "runtime_fault_count" => value
            .as_u64()
            .map(|count| count.to_string())
            .unwrap_or_else(|| "—".into()),
        _ => match value {
            Value::Bool(flag) => t(
                if *flag { "已启用" } else { "未启用" },
                if *flag { "Enabled" } else { "Disabled" },
            )
            .into(),
            Value::Number(num) => num.to_string(),
            Value::String(text) if !text.trim().is_empty() => text.clone(),
            _ => "—".into(),
        },
    }
}

pub fn format_last_session(last: &Value, native_backend: &Value, english: bool) -> String {
    let t = |zh: &'static str, en: &'static str| if english { en } else { zh };
    if !last.is_object() {
        return t("暂无最近录音诊断", "No recent session diagnostics").into();
    }
    let mut parts = Vec::new();
    match last["start_verified"].as_bool() {
        Some(true) => parts.push(t("启动已验证", "Start verified").to_owned()),
        Some(false) => parts.push(t("启动未验证", "Start unverified").to_owned()),
        None => {}
    }
    if let Some(dropped) = last["queue_dropped_blocks"].as_u64() {
        parts.push(format!("{dropped} {}", t("丢块", "dropped blocks")));
    }
    if !native_backend.is_null() {
        parts.push(format_diagnostic_value(
            "native_backend",
            native_backend,
            english,
        ));
    }
    if parts.is_empty() {
        t("暂无最近录音诊断", "No recent session diagnostics").into()
    } else {
        parts.join(" · ")
    }
}

pub fn format_calibration_value(key: &str, value: &Value, english: bool) -> String {
    let t = |zh: &'static str, en: &'static str| if english { en } else { zh };
    match key {
        "audio.gain_mode" => value
            .as_str()
            .and_then(|raw| choice_label(key, raw, english))
            .unwrap_or_else(|| t("手动软件增益", "Manual software gain"))
            .into(),
        "audio.gain" => {
            if let Some(linear) = value.as_f64().filter(|v| v.is_finite() && *v > 0.) {
                let db = (20. * linear.log10()).round();
                format!("{db:+.0} dB ({linear:.1}×)")
            } else {
                "—".into()
            }
        }
        "audio.highpass_freq" => value
            .as_f64()
            .map(|freq| format!("{freq:.0} Hz"))
            .unwrap_or_else(|| "—".into()),
        "audio.waveform_ceiling_dbfs" | "audio.noise_gate_threshold_db" => value
            .as_f64()
            .map(|db| format!("{db:.0} dBFS"))
            .unwrap_or_else(|| "—".into()),
        "audio.highpass_filter" | "audio.soft_limiter" | "audio.noise_gate" => {
            match value.as_bool() {
                Some(true) => t("开启", "On").into(),
                Some(false) => t("关闭", "Off").into(),
                None => "—".into(),
            }
        }
        _ => match value {
            Value::Bool(flag) => t(
                if *flag { "开启" } else { "关闭" },
                if *flag { "On" } else { "Off" },
            )
            .into(),
            Value::String(raw) => choice_label(key, raw, english)
                .map(str::to_owned)
                .unwrap_or_else(|| raw.clone()),
            _ => display_value(value),
        },
    }
}

pub fn format_model_check_status(
    status: &str,
    latency_ms: Option<u64>,
    error: Option<&str>,
    english: bool,
) -> String {
    let t = |zh: &'static str, en: &'static str| if english { en } else { zh };
    let latency = latency_ms.map(|ms| format!("{ms} ms"));
    if status == "ok" {
        return match latency {
            Some(ms) => format!("{} · {ms}", t("可用", "Available")),
            None => t("可用", "Available").into(),
        };
    }
    let reason = error
        .map(str::trim)
        .filter(|msg| !msg.is_empty())
        .map(|msg| {
            let lower = msg.to_ascii_lowercase();
            if lower.contains("timeout") || lower.contains("timed out") {
                t("连接超时", "Connection timed out")
            } else if lower.contains("401")
                || lower.contains("unauthorized")
                || lower.contains("invalid api")
                || lower.contains("invalid_api_key")
                || lower.contains("authentication")
            {
                t("API Key 无效或未授权", "Invalid or unauthorized API key")
            } else if lower.contains("403")
                || lower.contains("forbidden")
                || lower.contains("accessdenied")
                || lower.contains("access denied")
            {
                t("无访问权限", "Access denied")
            } else if lower.contains("429")
                || lower.contains("rate")
                || lower.contains("quota")
                || lower.contains("throttl")
            {
                t("请求受限或额度不足", "Rate limited or quota reached")
            } else if lower.contains("404")
                || lower.contains("not found")
                || lower.contains("not exist")
                || lower.contains("unsupported model")
            {
                t("模型不可用", "Model unavailable")
            } else if lower.contains("proxy") {
                t("代理连接失败", "Proxy connection failed")
            } else if lower.contains("dns")
                || lower.contains("connect")
                || lower.contains("network")
                || lower.contains("tls")
            {
                t("网络连接失败", "Network connection failed")
            } else {
                t("连接异常", "Connection error")
            }
        })
        .unwrap_or_else(|| t("不可用", "Unavailable"));
    match latency {
        Some(ms) => format!("{reason} · {ms}"),
        None => reason.into(),
    }
}
pub fn valid_proxy(value: &str) -> bool {
    if value.is_empty() {
        return true;
    }
    let Some((scheme, rest)) = value.split_once("://") else {
        return false;
    };
    if !["http", "socks5"].contains(&scheme.to_ascii_lowercase().as_str()) {
        return false;
    }
    let rest = rest.strip_suffix('/').unwrap_or(rest);
    if rest.contains(['@', '?', '#', '/', ' ']) {
        return false;
    }
    let Some((host, port)) = rest.rsplit_once(':') else {
        return false;
    };
    !host.is_empty()
        && (!host.contains(':') || (host.starts_with('[') && host.ends_with(']')))
        && port.parse::<u16>().is_ok_and(|port| port > 0)
}
pub fn valid_endpoint(value: &str) -> bool {
    if value.is_empty() {
        return true;
    }
    let Some((scheme, rest)) = value.split_once("://") else {
        return false;
    };
    if !scheme.eq_ignore_ascii_case("wss") {
        return false;
    }
    let Some(host) = rest
        .strip_suffix("/api-ws/v1/realtime")
        .or_else(|| rest.strip_suffix("/api-ws/v1/realtime/"))
    else {
        return false;
    };
    host.len() > ".maas.aliyuncs.com".len()
        && host.to_ascii_lowercase().ends_with(".maas.aliyuncs.com")
        && host
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-')
}
/// Errors carry Chinese and English text so the UI can follow its language.
pub fn validate(key: &str, value: &Value) -> Result<(), (&'static str, &'static str)> {
    if key == "network.proxy_url" && !valid_proxy(value.as_str().unwrap_or("")) {
        return Err((
            "代理地址格式不正确，请使用 http://主机:端口 或 socks5://主机:端口",
            "Invalid proxy URL; use http://host:port or socks5://host:port",
        ));
    }
    if key == "asr.realtime_url" && !valid_endpoint(value.as_str().unwrap_or("")) {
        return Err((
            "业务空间端点格式不正确，应为 wss://…maas.aliyuncs.com/api-ws/v1/realtime",
            "Invalid workspace endpoint",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn every_field_belongs_to_exactly_one_section_on_its_tab() {
        for field in FIELDS {
            let homes = SECTIONS
                .iter()
                .filter(|(_, _, _, keys)| keys.contains(&field.key))
                .collect::<Vec<_>>();
            assert_eq!(homes.len(), 1, "{} must be in one section", field.key);
            assert_eq!(
                homes[0].0, field.tab,
                "{} section is on another tab",
                field.key
            );
        }
        for (_, _, _, keys) in SECTIONS {
            for key in *keys {
                assert!(FIELDS.iter().any(|field| field.key == *key), "{key}");
            }
        }
    }
    #[test]
    fn nested_updates_preserve_unrelated_data() {
        let mut config =
            json!({"llm":{"unknown":{"future":true},"tone":"neutral"},"audio":{"gain":2}});
        put(&mut config, "llm.tone", json!("direct"));
        assert_eq!(get(&config, "llm.tone"), "direct");
        assert_eq!(get(&config, "llm.unknown.future"), true);
        assert_eq!(get(&config, "audio.gain"), 2);
    }
    #[test]
    fn legacy_tab_ids_resolve_to_redesigned_destinations() {
        assert_eq!(Tab::from_id(""), Tab::Engine);
        assert_eq!(Tab::from_id("home"), Tab::Engine);
        assert_eq!(Tab::from_id("recognition"), Tab::Recognition);
        assert_eq!(Tab::from_id("polish"), Tab::Recognition);
        assert_eq!(Tab::from_id("ai"), Tab::Recognition);
        assert_eq!(Tab::from_id("smart-context"), Tab::SmartContext);
        assert_eq!(Tab::from_id("smart_context"), Tab::SmartContext);
        assert_eq!(Tab::from_id("context"), Tab::SmartContext);
        assert_eq!(Tab::from_id("shortcuts"), Tab::Audio);
        assert_eq!(Tab::from_id("appearance"), Tab::General);
        assert_eq!(Tab::from_id("general"), Tab::General);
        assert_eq!(Tab::from_id("unknown-future-tab"), Tab::Engine);
    }
    #[test]
    fn endpoint_and_proxy_validation() {
        for value in ["", "http://127.0.0.1:7890", "socks5://[::1]:1080"] {
            assert!(valid_proxy(value), "{value}");
        }
        for value in [
            "http://host:0",
            "http://host:65536",
            "https://host:80",
            "http://user:password@host:80",
            "http://host:80/path",
        ] {
            assert!(!valid_proxy(value), "{value}");
        }
        assert!(valid_endpoint(
            "wss://workspace.cn-beijing.maas.aliyuncs.com/api-ws/v1/realtime"
        ));
        assert!(!valid_endpoint(
            "wss://maas.aliyuncs.com.evil.example/api-ws/v1/realtime"
        ));
    }
    #[test]
    fn localized_formatters_hide_raw_enums_and_json_literals() {
        // Diagnostics: real backend values including `authorized`, `planned`, `objective_cpp`, and null vs 0
        assert_eq!(
            format_diagnostic_value("microphone_permission", &json!("authorized"), false),
            "已授权"
        );
        assert_eq!(
            format_diagnostic_value("microphone_permission", &json!("authorized"), true),
            "Authorized"
        );
        assert_eq!(
            format_diagnostic_value("native_backend", &json!("objective_cpp"), false),
            "原生低延迟引擎"
        );
        assert_eq!(
            format_diagnostic_value("phase", &json!("planned"), true),
            "Idle"
        );
        assert_eq!(
            format_diagnostic_value("processing_mode", &json!("macos_voice_processing"), false),
            "Apple 语音处理"
        );
        assert_eq!(
            format_diagnostic_value("gain_control", &json!("apple_agc"), true),
            "Apple AGC"
        );
        assert_eq!(
            format_diagnostic_value("standby_state", &json!("ready"), false),
            "已就绪（热待机）"
        );
        assert_eq!(
            format_diagnostic_value("standby_state", &json!("disabled"), true),
            "Off"
        );
        assert_eq!(
            format_diagnostic_value("standby_reason", &json!("bluetooth_input"), true),
            "Bypassed for Bluetooth to preserve stereo output"
        );
        assert!(
            FIELDS
                .iter()
                .any(|item| item.key == "audio.instant_capture")
        );
        assert_eq!(
            format_diagnostic_value("source_sample_rate_hz", &json!(48000.0), true),
            "48,000 Hz"
        );
        assert_eq!(
            format_diagnostic_value("queue_dropped_blocks", &Value::Null, true),
            "—"
        );
        assert_eq!(
            format_diagnostic_value("queue_dropped_blocks", &json!(0), true),
            "0"
        );

        // Idle snapshot last_session with nonzero drop count
        let last = json!({"start_verified": true, "queue_dropped_blocks": 3});
        assert_eq!(
            format_last_session(&last, &json!("objective_cpp"), false),
            "启动已验证 · 3 丢块 · 原生低延迟引擎"
        );
        assert_eq!(
            format_last_session(&last, &json!("objective_cpp"), true),
            "Start verified · 3 dropped blocks · Native low-latency engine"
        );
        assert_eq!(
            format_last_session(&Value::Null, &json!("objective_cpp"), true),
            "No recent session diagnostics"
        );

        // Calibration values: human units instead of raw JSON primitives
        assert_eq!(
            format_calibration_value("audio.gain_mode", &json!("manual"), false),
            "手动软件增益"
        );
        assert_eq!(
            format_calibration_value("audio.gain", &json!(10.0), false),
            "+20 dB (10.0×)"
        );
        assert_eq!(
            format_calibration_value("audio.highpass_filter", &json!(true), true),
            "On"
        );
        assert_eq!(
            format_calibration_value("audio.highpass_freq", &json!(220), false),
            "220 Hz"
        );
        assert_eq!(
            format_calibration_value("audio.waveform_ceiling_dbfs", &json!(-12), true),
            "-12 dBFS"
        );
        assert_eq!(
            format_calibration_value("audio.noise_gate", &json!(true), false),
            "开启"
        );
        assert_eq!(
            format_calibration_value("audio.noise_gate", &json!(false), true),
            "Off"
        );
        assert_eq!(
            format_calibration_value("audio.noise_gate_threshold_db", &json!(-38.0), true),
            "-38 dBFS"
        );
        assert_eq!(
            format_diagnostic_value("device_profile", &json!("cardioid_usb"), false),
            "心形/超心形 USB 麦克风"
        );
        assert_eq!(
            format_diagnostic_value("device_profile", &json!("cardioid_usb"), true),
            "Cardioid USB microphone"
        );
        assert_eq!(
            format_diagnostic_value("device_transport", &json!("usb"), true),
            "USB"
        );
        assert_eq!(
            format_diagnostic_value("input_volume", &json!(0.68), true),
            "68%"
        );
        assert_eq!(
            format_diagnostic_value("input_muted", &json!(true), false),
            "已静音"
        );
        assert_eq!(
            format_diagnostic_value("noise_gate_effective", &json!(true), true),
            "Active"
        );

        // Model check status: localized, no empty error suffix on success, timeouts beat `model` word
        assert_eq!(
            format_model_check_status("ok", Some(128), Some(""), false),
            "可用 · 128 ms"
        );
        assert_eq!(
            format_model_check_status("ok", Some(128), None, true),
            "Available · 128 ms"
        );
        assert_eq!(
            format_model_check_status(
                "error",
                Some(240),
                Some("ASR provider error: InvalidApiKey (401)"),
                false
            ),
            "API Key 无效或未授权 · 240 ms"
        );
        assert_eq!(
            format_model_check_status("error", None, Some("Model check timed out"), true),
            "Connection timed out"
        );
        assert_eq!(
            format_model_check_status(
                "error",
                Some(5000),
                Some("Model check connection or response timed out"),
                false
            ),
            "连接超时 · 5000 ms"
        );
    }

    #[test]
    fn canonical_audio_presets_roundtrip_updates_patches_and_detection() {
        for preset in ["whisper", "normal", "noisy", "cardioid"] {
            let patch = audio_preset_form_patch(preset);
            let mut config = json!({
                "audio": {
                    "capture_backend": "low_latency"
                }
            });
            for (k, v) in patch["audio"].as_object().unwrap() {
                config["audio"][k] = v.clone();
            }
            assert_eq!(active_audio_preset(&config), Some(preset), "{preset}");

            let updates = audio_preset_updates(preset);
            let mut flat_config = json!({
                "audio": {
                    "capture_backend": "low_latency"
                }
            });
            for (k, v) in updates {
                put(&mut flat_config, &k, v);
            }
            assert_eq!(active_audio_preset(&flat_config), Some(preset), "{preset}");
        }

        let mut cardioid = audio_preset_form_patch("cardioid");
        assert_eq!(active_audio_preset(&cardioid), Some("cardioid"));
        cardioid["audio"]["capture_backend"] = json!("voice_processing");
        assert_eq!(active_audio_preset(&cardioid), None);

        let mut whisper = audio_preset_form_patch("whisper");
        whisper["audio"]["noise_gate"] = json!(true);
        assert_eq!(active_audio_preset(&whisper), None);

        assert_eq!(
            audio_preset_updates("unknown-preset"),
            audio_preset_updates("normal")
        );
    }
    fn read_repo_file(rel_path: &str) -> String {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../..")
            .join(rel_path);
        std::fs::read_to_string(&path)
            .unwrap_or_else(|err| panic!("failed to read {}: {err}", path.display()))
    }
    /// Extract actual persisted keys from the existing TypeScript form model,
    /// then verify that every key is mapped to a native control or composite.
    /// This fails when a new old-UI option is added without migration coverage.
    #[test]
    fn native_controls_cover_existing_form_contract() {
        let source = read_repo_file("frontend/settings/src/settings/types.ts");
        let form = source
            .split("export interface FormState {")
            .nth(1)
            .unwrap()
            .split("export type SettingsMessage")
            .next()
            .unwrap();
        let mut section = None::<String>;
        let mut keys = Vec::new();
        for line in form.lines() {
            let indentation = line.len() - line.trim_start().len();
            let line = line.trim();
            if indentation == 2 && line.ends_with('{') {
                section = Some(line.split(':').next().unwrap().to_string());
                continue;
            }
            if indentation == 2 && line == "}" {
                section = None;
                continue;
            }
            if !(indentation == 2 || indentation == 4) {
                continue;
            }
            let Some((key, _)) = line.split_once(':') else {
                continue;
            };
            if !key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
                continue;
            }
            keys.push(if indentation == 4 {
                format!("{}.{}", section.as_deref().unwrap(), key)
            } else {
                key.to_string()
            });
        }
        assert!(keys.len() > 30, "form parser must cover nested options");
        let missing = keys
            .iter()
            .filter(|key| {
                !FIELDS.iter().any(|field| field.key == key.as_str())
                    && !COMPOSITE_KEYS.contains(&key.as_str())
                    && !RETIRED_UI_KEYS.contains(&key.as_str())
            })
            .collect::<Vec<_>>();
        assert!(missing.is_empty(), "Missing native controls: {missing:?}");
    }
    #[test]
    fn native_actions_cover_existing_frontend_workflows() {
        let sources = [
            "frontend/settings/src/components/settings/general-settings.tsx",
            "frontend/settings/src/components/settings/audio-settings.tsx",
            "frontend/settings/src/components/settings/recognition-settings.tsx",
            "frontend/settings/src/components/settings/polish-settings.tsx",
            "frontend/settings/src/components/settings/shortcuts-settings.tsx",
            "frontend/settings/src/components/settings/dictionary-settings.tsx",
            "frontend/settings/src/components/settings/history-settings.tsx",
            "frontend/settings/src/components/settings/onboarding.tsx",
            "frontend/settings/src/components/settings/whisper-calibration-wizard.tsx",
        ];
        let mut count = 0;
        for rel_path in sources {
            let source = read_repo_file(rel_path);
            for suffix in source.split("sendAction(\"").skip(1) {
                let action = suffix.split('"').next().unwrap();
                assert!(
                    ACTIONS.contains(&action),
                    "Missing migrated action: {action}"
                );
                count += 1;
            }
        }
        assert!(
            count > 25,
            "action parser must cover the existing workflow buttons"
        );
    }
    #[test]
    fn every_action_has_an_authoritative_backend_or_native_route() {
        let source = read_repo_file("rust/crates/backend/src/application.rs");
        let registry = source.split("fn ui_method(action: &str)").nth(1).unwrap();
        let aliases = registry
            .lines()
            .filter_map(|line| {
                let line = line.trim();
                if !line.starts_with('"') || !line.contains(" => ") {
                    return None;
                }
                line[1..].split('"').next()
            })
            .collect::<Vec<_>>();
        assert!(
            aliases.len() > 25,
            "backend registry parser must see the full settings protocol"
        );
        let platform = read_repo_file("rust/crates/desktop/src/platform/mod.rs");
        for action in ACTIONS {
            let native_method = match *action {
                "openMicrophoneSettings" => Some("open_microphone_settings"),
                "openScreenRecordingSettings" => Some("open_screen_recording_settings"),
                "checkForUpdates" => Some("platform_check_updates"),
                _ => None,
            };
            if let Some(method) = native_method {
                assert!(
                    platform.contains(&format!("{method:?}")),
                    "Missing native route: {method}"
                );
            } else {
                assert!(
                    aliases.contains(action),
                    "Settings action rejected by backend: {action}"
                );
            }
        }
    }
    #[test]
    fn smart_context_and_semantic_memory_schema_contract() {
        let sources_section = SECTIONS
            .iter()
            .find(|(tab, zh, en, _)| {
                *tab == Tab::SmartContext && *zh == "上下文来源" && *en == "Context sources"
            })
            .expect("Context sources section must exist on SmartContext tab");
        assert_eq!(
            sources_section.3,
            &[
                "screen_context_enabled",
                "cursor_context_enabled",
                "semantic_memory.enabled",
            ]
        );
        let prediction_section = SECTIONS
            .iter()
            .find(|(tab, zh, en, _)| {
                *tab == Tab::SmartContext
                    && *zh == "语音输入预测"
                    && *en == "Speech input prediction"
            })
            .expect("Speech input prediction section must exist on SmartContext tab");
        assert_eq!(
            prediction_section.3,
            &[
                "smart_context.prediction_enabled",
                "smart_context.dynamic_hotwords_enabled",
                "smart_context.boundary_adjustment_enabled",
                "smart_context.context_detail",
            ]
        );
        let enabled = FIELDS
            .iter()
            .find(|field| field.key == "semantic_memory.enabled")
            .expect("semantic_memory.enabled field");
        assert_eq!(enabled.tab, Tab::SmartContext);
        assert!(!enabled.advanced);
        assert!(matches!(enabled.kind, Kind::Toggle));

        for retired in [
            "asr.model",
            "asr.language",
            "llm.model",
            "llm.temperature",
            "llm.enable_thinking",
            "semantic_memory.model",
            "update_channel",
        ] {
            assert!(
                RETIRED_UI_KEYS.contains(&retired),
                "{retired} must be listed in RETIRED_UI_KEYS"
            );
            assert!(
                !FIELDS.iter().any(|field| field.key == retired),
                "retired field {retired} must not exist in FIELDS"
            );
            assert!(
                field_icon(retired).is_none(),
                "retired field {retired} must not carry a row icon"
            );
        }

        for key in [
            "smart_context.prediction_enabled",
            "smart_context.dynamic_hotwords_enabled",
            "smart_context.boundary_adjustment_enabled",
            "smart_context.context_detail",
        ] {
            let field = FIELDS
                .iter()
                .find(|field| field.key == key)
                .unwrap_or_else(|| panic!("{key} field missing"));
            assert_eq!(field.tab, Tab::SmartContext);
            assert!(
                field.advanced,
                "{key} must live under progressive disclosure"
            );
        }

        let detail = FIELDS
            .iter()
            .find(|field| field.key == "smart_context.context_detail")
            .expect("smart_context.context_detail field");
        assert_eq!(detail.tab, Tab::SmartContext);
        assert!(detail.advanced);
        assert!(matches!(detail.kind, Kind::Choice(_)));

        let excluded = FIELDS
            .iter()
            .find(|field| field.key == "dictionary_learning.excluded_bundle_ids")
            .expect("excluded_bundle_ids field");
        assert!(excluded.hint_zh.contains("窗口截屏"));
        assert!(excluded.hint_zh.contains("语义记忆"));
        assert!(excluded.hint_en.contains("window screenshots"));
        assert!(excluded.hint_en.contains("semantic memory"));

        let learning = FIELDS
            .iter()
            .find(|field| field.key == "dictionary_learning.enabled")
            .expect("dictionary_learning.enabled field");
        assert!(learning.hint_zh.contains("云端"));
        assert!(learning.hint_en.contains("cloud"));
    }

    #[test]
    fn every_field_icon_and_home_icon_embeds_non_empty_svg_assets() {
        use crate::assets::Assets;
        use gpui_kit::AssetSource;

        for field in FIELDS {
            if field.advanced {
                assert!(
                    field_icon(field.key).is_none(),
                    "advanced field {} must not carry a row icon anchor",
                    field.key
                );
                assert!(
                    !field_featured(field.key),
                    "advanced field {} must not be featured",
                    field.key
                );
            } else {
                let icon = field_icon(field.key)
                    .unwrap_or_else(|| panic!("primary field {} is missing a row icon", field.key));
                let path = icon.path();
                let bytes = Assets
                    .load(path.as_ref())
                    .unwrap_or_else(|err| panic!("failed to load icon {} for {}: {err}", path, field.key))
                    .unwrap_or_else(|| panic!("blank/missing icon asset {} for {} — add it to SettingsIcons in assets.rs", path, field.key));
                assert!(
                    !bytes.is_empty(),
                    "icon asset {} for {} loaded empty bytes",
                    path,
                    field.key
                );
            }
        }

        for home_icon in [
            IconName::Mic,
            IconName::Info,
            IconName::Keyboard,
            IconName::AudioLines,
            IconName::WandSparkles,
        ] {
            let path = home_icon.path();
            let bytes = Assets
                .load(path.as_ref())
                .unwrap_or_else(|err| panic!("failed to load home icon {path}: {err}"))
                .unwrap_or_else(|| panic!("missing home icon asset {path} in SettingsIcons"));
            assert!(!bytes.is_empty(), "home icon {path} loaded empty bytes");
        }
    }

    #[test]
    fn always_on_lives_under_labs_tab() {
        assert_eq!(Tab::from_id("labs"), Tab::Labs);
        assert_eq!(Tab::from_id("experimental"), Tab::Labs);
        assert_eq!(Tab::from_id("always_on"), Tab::Labs);
        assert_eq!(Tab::Labs.title(false), "实验室");
        assert_eq!(Tab::Labs.title(true), "Labs");
        for key in [
            "always_on.enabled",
            "always_on.retention_hours",
            "always_on.max_storage_mb",
            "always_on.preroll_ms",
        ] {
            let field = FIELDS
                .iter()
                .find(|field| field.key == key)
                .unwrap_or_else(|| panic!("missing field {key}"));
            assert_eq!(field.tab, Tab::Labs, "{key} must belong to Tab::Labs");
        }
    }

    #[test]
    fn whisper_omni_route_and_microphone_mode_diagnostics_contract() {
        let field = FIELDS
            .iter()
            .find(|field| field.key == "asr.whisper_omni_route")
            .expect("asr.whisper_omni_route field missing");
        assert_eq!(field.tab, Tab::Audio);
        assert!(!field.advanced);
        assert!(matches!(field.kind, Kind::Toggle));
        assert!(field_icon("asr.whisper_omni_route").is_some());

        assert_eq!(
            format_diagnostic_value("active_microphone_mode", &json!("voice_isolation"), false),
            "语音突显"
        );
        assert_eq!(
            format_diagnostic_value("active_microphone_mode", &json!("voice_isolation"), true),
            "Voice Isolation"
        );
        assert_eq!(
            format_diagnostic_value("active_microphone_mode", &json!("standard"), true),
            "Standard"
        );
        assert_eq!(
            format_diagnostic_value("active_microphone_mode", &json!("wide_spectrum"), false),
            "宽谱模式"
        );
    }
}
