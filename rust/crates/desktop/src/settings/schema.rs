// SPDX-License-Identifier: GPL-3.0-only
//! The editable surface is explicit, independent from its visual arrangement.
//! Backend validation remains authoritative; this schema adds early UI feedback.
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
}
impl Tab {
    pub const ALL: [Self; 7] = [
        Self::Engine,
        Self::Audio,
        Self::Recognition,
        Self::SmartContext,
        Self::Dictionary,
        Self::History,
        Self::General,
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
    Model,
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
        "留空为直连，支持 http://host:port 和 socks5://host:port。",
        "Leave blank for a direct connection. Supports http://host:port and socks5://host:port."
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
        "Drag the capsule during hands-free recording to move it."
    ),
    field!(
        "ui.language",
        General,
        "界面语言",
        "Interface language",
        false,
        Kind::Choice(&[("zh", "简体中文", "简体中文"), ("en", "English", "English")]),
        "切换菜单栏、悬浮胶囊和设置窗口的语言。",
        "Switch the language for the menu bar, capsule, and settings window."
    ),
    field!(
        "update_channel",
        General,
        "更新通道",
        "Update channel",
        false,
        Kind::Choice(&[("stable", "稳定版", "Stable"), ("beta", "Beta", "Beta")]),
        "选择接收稳定版或 Beta 更新。",
        "Receive stable or Beta updates."
    ),
    field!(
        "ui.advanced_settings",
        General,
        "默认展开高级选项",
        "Expand advanced sections",
        false,
        Kind::Toggle,
        "打开设置页时默认展开高级参数和诊断信息。",
        "Keep advanced controls and diagnostics expanded by default."
    ),
    field!(
        "default_mode",
        General,
        "默认模式",
        "Default recording mode",
        false,
        Kind::Choice(&[
            ("walkie_talkie", "按住说话", "Push to talk"),
            ("realtime_long", "免提长录音", "Hands-free")
        ]),
        "短按切换免提，按住说话、松开结束。",
        "Tap to toggle hands-free. Hold to speak and release to finish."
    ),
    field!(
        "auto_paste",
        General,
        "自动粘贴",
        "Automatically paste results",
        false,
        Kind::Toggle,
        "识别完成后自动粘贴到当前输入位置。",
        "Paste the result into the active app when dictation finishes."
    ),
    field!(
        "restore_clipboard",
        General,
        "恢复剪贴板",
        "Restore clipboard",
        true,
        Kind::Toggle,
        "粘贴后恢复原来的剪贴板内容。",
        "Restore the previous clipboard contents after pasting."
    ),
    field!(
        "audio.input_device",
        Audio,
        "输入设备",
        "Input device",
        false,
        Kind::Device,
        "使用系统默认设备或指定麦克风。",
        "Use the system default or pick a microphone."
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
        "实际运行模式和回退原因见下方音频采集诊断。",
        "See Capture diagnostics below for the active mode and any fallback."
    ),
    field!(
        "audio.instant_capture",
        Audio,
        "即时采集待机",
        "Instant capture standby",
        true,
        Kind::Toggle,
        "听写后保留 90 秒内存预录，连续说话不漏首字。超时、锁屏或休眠后自动释放。",
        "Keep a 90-second memory buffer after dictation so consecutive phrases do not clip. Releases on idle, lock, or sleep."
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
        "低声输入建议用手动增益配合高通滤波。",
        "Use manual gain with a high-pass filter for low-voice input."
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
        "放大低声人声，注意避免带入过多环境噪声。",
        "Boost quiet speech without raising room noise too far."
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
        "Sets the full-scale level for the capsule waveform."
    ),
    field!(
        "audio.highpass_filter",
        Audio,
        "高通滤波",
        "High-pass filter",
        true,
        Kind::Toggle,
        "滤除风扇、空调和桌面振动等低频噪声。",
        "Cut low-frequency rumble from fans, AC, and desk vibration."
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
        "高增益下压限峰值，减少破音和削波。",
        "Limit loud peaks at high gain to prevent clipping."
    ),
    field!(
        "audio.noise_gate",
        Audio,
        "降噪门",
        "Noise gate",
        true,
        Kind::Toggle,
        "停顿时压低底噪、键盘和风扇声，不截断说话。适合心形桌面麦。",
        "Lower room, keyboard, and fan noise between phrases without cutting speech. Useful for cardioid desktop mics."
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
        "低于该电平的背景声会被压低，心形麦常用 -38 dBFS。",
        "Sounds below this level are reduced. Cardioid mics usually work well around -38 dBFS."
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
        "松开快捷键后多录一小段，避免漏掉句尾字。",
        "Keep recording briefly after key release so final syllables are not cut off."
    ),
    field!(
        "asr.model",
        Recognition,
        "识别模型",
        "Recognition model",
        false,
        Kind::Model,
        "选择用于语音转文字的识别模型。",
        "Choose the speech recognition model."
    ),
    field!(
        "asr.language",
        Recognition,
        "识别语言",
        "Recognition language",
        false,
        Kind::Choice(&[
            ("auto", "自动识别", "Automatic"),
            ("zh", "中文", "Chinese"),
            ("en", "英语", "English")
        ]),
        "自动识别支持中英双语混说。",
        "Automatic handles mixed Chinese and English dictation."
    ),
    field!(
        "cursor_context_enabled",
        SmartContext,
        "读光标上下文",
        "Read cursor context",
        false,
        Kind::Toggle,
        "开始听写时读取光标附近文本、选中内容和窗口标题，提高术语准确率。",
        "Read text near the cursor, the selection, and the window title to improve term accuracy."
    ),
    field!(
        "screen_context_enabled",
        SmartContext,
        "看当前窗口",
        "Active window context",
        false,
        Kind::Toggle,
        "听写时读取当前窗口画面，帮助识别界面术语、代码和人名。需支持视觉的模型和屏幕录制权限。",
        "Read the active window during dictation to recognize visible terms, code, and names. Requires a vision model and Screen Recording permission."
    ),
    field!(
        "semantic_memory.enabled",
        SmartContext,
        "个人语义记忆",
        "Personal semantic memory",
        false,
        Kind::Toggle,
        "按应用记录常用术语和上下文，并在后台整理通用偏好，不拖慢上屏。",
        "Save per-app terms and context in the background without delaying paste."
    ),
    field!(
        "semantic_memory.model",
        SmartContext,
        "记忆整理模型",
        "Memory model",
        true,
        Kind::Model,
        "后台整理记忆使用的模型，默认 Qwen 4 Max，也可改用 Flash 模型降低费用。",
        "Model used to organize memory in the background. Defaults to Qwen 4 Max, or switch to Flash to lower cost."
    ),
    field!(
        "smart_context.prediction_enabled",
        SmartContext,
        "智能输入预测",
        "Speech input prediction",
        false,
        Kind::Toggle,
        "结合当前应用、光标位置和选区，本地预测领域、语言、格式和候选术语，不增加额外请求。",
        "Predict domain, language, format, and candidate terms locally from the active app and cursor without extra network requests."
    ),
    field!(
        "smart_context.dynamic_hotwords_enabled",
        SmartContext,
        "动态热词增强",
        "Dynamic hotword boost",
        false,
        Kind::Toggle,
        "提取光标附近的代码标识符与中英文专有名词，并与词典融合加权。",
        "Extract nearby code identifiers and bilingual proper nouns and rank them alongside your dictionary."
    ),
    field!(
        "smart_context.boundary_adjustment_enabled",
        SmartContext,
        "智能光标衔接",
        "Smart cursor alignment",
        false,
        Kind::Toggle,
        "句中插入或列表续写时自动清理重复空格、标点和列表符号，位置不确定时保持原文。",
        "Clean duplicate spaces, punctuation, and list markers during mid-sentence or list insertion; leaves text unchanged when uncertain."
    ),
    field!(
        "smart_context.context_detail",
        SmartContext,
        "上下文详细程度",
        "Context detail",
        false,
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
        "控制发送给模型的上下文范围；精简模式仅传领域与术语，不传光标正文和近期听写。",
        "Control how much context is sent to models. Minimal sends only domain and terms without cursor text or recent turns."
    ),
    field!(
        "asr.realtime_url",
        Recognition,
        "空间实时端点",
        "Workspace realtime endpoint",
        true,
        Kind::Text,
        "留空使用公共端点。自定义端点须符合 wss://…maas.aliyuncs.com/api-ws/v1/realtime。",
        "Leave blank for the public endpoint. Custom URLs must match wss://…maas.aliyuncs.com/api-ws/v1/realtime."
    ),
    field!(
        "enable_polish",
        Recognition,
        "启用文本润色",
        "Enable polish",
        false,
        Kind::Toggle,
        "清理口语词并按所选风格整理文本。3.1 模型在原话轻修下直接一步输出。",
        "Remove filler words and format output. The 3.1 model handles Light clean in a single pass."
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
        "Choose standard dictation or AI prompt formatting."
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
        "保留原语言，或统一输出为中文或英文。",
        "Keep the spoken language or output in Chinese or English."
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
        "How much to remove filler words and tighten phrasing."
    ),
    field!(
        "llm.structured",
        Recognition,
        "结构化输出",
        "Structured output",
        true,
        Kind::Toggle,
        "按内容自动分段或列点。",
        "Break long speech into paragraphs and lists."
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
        "Set the tone of polished text."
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
        "Match technical writing, work messages, or casual chat."
    ),
    field!(
        "llm.model",
        Recognition,
        "润色模型",
        "Polish model",
        true,
        Kind::Model,
        "第二阶段文本润色使用的模型。",
        "Model used for second-stage polishing."
    ),
    field!(
        "llm.temperature",
        Recognition,
        "生成温度",
        "Temperature",
        true,
        Kind::Slider {
            min: 0.,
            max: 1.,
            step: 0.1,
            unit: "",
            gain_db: false
        },
        "数值越低越贴近原话，越高表达变化越多。",
        "Lower values stay closer to your words. Higher values vary phrasing more."
    ),
    field!(
        "llm.enable_thinking",
        Recognition,
        "深度思考",
        "Thinking",
        true,
        Kind::Toggle,
        "仅对支持深度思考的模型生效。",
        "Available only on models that support thinking."
    ),
    field!(
        "dictionary_learning.enabled",
        Dictionary,
        "自动学习词典",
        "Automatic dictionary learning",
        false,
        Kind::Toggle,
        "在本机观察粘贴后的手动修改，自动排除敏感应用。",
        "Watch post-paste edits locally and skip excluded apps."
    ),
    field!(
        "dictionary_learning.excluded_bundle_ids",
        Dictionary,
        "隐私排除应用",
        "Privacy excluded apps",
        true,
        Kind::List,
        "名单中的应用会跳过窗口截屏、光标读取、语义记忆和自动词典学习。",
        "Skip window screenshots, cursor context, semantic memory, and dictionary learning in these apps."
    ),
];

/// Visual grouping for fields inside each tab; every field belongs to exactly one section.
pub const SECTIONS: &[(Tab, &str, &str, &[&str])] = &[
    (
        Tab::Engine,
        "DashScope 连接",
        "DashScope connection",
        &["api_key"],
    ),
    (Tab::General, "更新", "Updates", &["update_channel"]),
    (
        Tab::General,
        "听写与输入",
        "Dictation and input",
        &["default_mode", "auto_paste"],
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
        "输入设备",
        "Input device",
        &["audio.input_device"],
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
        Tab::Recognition,
        "语音识别",
        "Speech recognition",
        &["asr.model", "asr.language"],
    ),
    (
        Tab::SmartContext,
        "上下文来源",
        "Context sources",
        &[
            "screen_context_enabled",
            "cursor_context_enabled",
            "semantic_memory.enabled",
            "semantic_memory.model",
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
        "端点与模型规格",
        "Endpoint and model specs",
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
        Tab::Recognition,
        "润色模型与自定义提示词",
        "Polish model and custom prompts",
        &["llm.model", "llm.temperature", "llm.enable_thinking"],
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
];

pub fn get<'a>(config: &'a Value, key: &str) -> &'a Value {
    key.split('.').fold(config, |value, part| &value[part])
}

#[derive(Clone, Copy, Debug)]
pub struct AudioPresetSpec {
    pub id: &'static str,
    pub gain: f64,
    pub gain_tolerance: f64,
    pub highpass_freq: i64,
    pub noise_gate: bool,
    pub noise_gate_threshold_db: Option<f64>,
    pub capture_backend: Option<&'static str>,
}

pub const AUDIO_PRESETS: &[AudioPresetSpec] = &[
    AudioPresetSpec {
        id: "whisper",
        gain: 8.0,
        gain_tolerance: 0.25,
        highpass_freq: 220,
        noise_gate: false,
        noise_gate_threshold_db: None,
        capture_backend: None,
    },
    AudioPresetSpec {
        id: "normal",
        gain: 4.0,
        gain_tolerance: 0.25,
        highpass_freq: 200,
        noise_gate: false,
        noise_gate_threshold_db: None,
        capture_backend: None,
    },
    AudioPresetSpec {
        id: "noisy",
        gain: 6.0,
        gain_tolerance: 0.25,
        highpass_freq: 280,
        noise_gate: false,
        noise_gate_threshold_db: None,
        capture_backend: None,
    },
    AudioPresetSpec {
        id: "cardioid",
        gain: 1.41,
        gain_tolerance: 0.2,
        highpass_freq: 120,
        noise_gate: true,
        noise_gate_threshold_db: Some(-38.0),
        capture_backend: Some("low_latency"),
    },
];

fn resolve_audio_preset(name: &str) -> &'static AudioPresetSpec {
    AUDIO_PRESETS
        .iter()
        .find(|spec| spec.id == name)
        .unwrap_or(&AUDIO_PRESETS[1])
}

pub fn audio_preset_updates(name: &str) -> serde_json::Map<String, Value> {
    let spec = resolve_audio_preset(name);
    let mut updates = serde_json::Map::new();
    updates.insert("audio.gain_mode".into(), json!("manual"));
    updates.insert("audio.gain".into(), json!(spec.gain));
    updates.insert("audio.highpass_filter".into(), json!(true));
    updates.insert("audio.highpass_freq".into(), json!(spec.highpass_freq));
    updates.insert("audio.soft_limiter".into(), json!(true));
    updates.insert("audio.noise_gate".into(), json!(spec.noise_gate));
    if let Some(threshold) = spec.noise_gate_threshold_db {
        updates.insert("audio.noise_gate_threshold_db".into(), json!(threshold));
    }
    if let Some(backend) = spec.capture_backend {
        updates.insert("audio.capture_backend".into(), json!(backend));
    }
    updates
}

pub fn audio_preset_form_patch(name: &str) -> Value {
    let spec = resolve_audio_preset(name);
    let mut audio = serde_json::Map::new();
    audio.insert("gain_mode".into(), json!("manual"));
    audio.insert("gain".into(), json!(spec.gain));
    audio.insert("highpass_filter".into(), json!(true));
    audio.insert("highpass_freq".into(), json!(spec.highpass_freq));
    audio.insert("soft_limiter".into(), json!(true));
    audio.insert("noise_gate".into(), json!(spec.noise_gate));
    if let Some(threshold) = spec.noise_gate_threshold_db {
        audio.insert("noise_gate_threshold_db".into(), json!(threshold));
    }
    if let Some(backend) = spec.capture_backend {
        audio.insert("capture_backend".into(), json!(backend));
    }
    json!({ "audio": Value::Object(audio) })
}

pub fn active_audio_preset(config: &Value) -> Option<&'static str> {
    if get(config, "audio.gain_mode") != "manual"
        || get(config, "audio.highpass_filter") != true
        || get(config, "audio.soft_limiter") != true
    {
        return None;
    }
    let gain = get(config, "audio.gain").as_f64()?;
    let freq = get(config, "audio.highpass_freq").as_f64()?;
    let noise_gate = get(config, "audio.noise_gate") == true;
    let capture_backend = get(config, "audio.capture_backend").as_str();
    AUDIO_PRESETS.iter().find_map(|spec| {
        (spec.noise_gate == noise_gate
            && spec
                .capture_backend
                .is_none_or(|backend| capture_backend == Some(backend))
            && (gain - spec.gain).abs() < spec.gain_tolerance
            && (freq - spec.highpass_freq as f64).abs() < 5.0)
            .then_some(spec.id)
    })
}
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

pub fn format_model_spec_value(key: &str, value: &Value, english: bool) -> String {
    let t = |zh: &'static str, en: &'static str| if english { en } else { zh };
    if value.is_null() {
        return "—".into();
    }
    match key {
        "transport" => match value.as_str() {
            Some("realtime_ws") => t("实时 WebSocket", "Realtime WebSocket").into(),
            Some("short_file") => t("短音频文件识别", "Short-audio file transcription").into(),
            Some("omni_offline") => {
                t("多模态离线文件识别", "Multimodal offline transcription").into()
            }
            Some("file" | "http" | "rest") => t("文件转写", "File transcription").into(),
            _ => t("自定义传输", "Custom transport").into(),
        },
        "pipeline" => match value.as_str() {
            Some("hybrid_asr") => t("混合模式", "Hybrid").into(),
            Some("native_asr") => t("直接输出", "Direct").into(),
            Some("cascade" | "two_stage" | "asr_llm") => {
                t("识别 + 二阶段润色", "ASR + second-stage polish").into()
            }
            Some("inline_generation") => t("多模态模型内润色", "Inline multimodal polish").into(),
            _ => t("标准识别", "Standard ASR").into(),
        },
        "supports_super_hotwords"
        | "supports_native_disfluency_removal"
        | "supports_screen_context"
        | "handles_inline_polish"
        | "supports_instant_hotwords" => match value.as_bool() {
            Some(true) => t("支持", "Supported").into(),
            Some(false) => t("不支持", "Not supported").into(),
            None => "—".into(),
        },
        "language_count" | "chinese_dialect_count" => value
            .as_u64()
            .map(|count| {
                if english {
                    count.to_string()
                } else {
                    format!("{count} 种")
                }
            })
            .unwrap_or_else(|| "—".into()),
        "max_input_tokens" => value
            .as_u64()
            .map(|tokens| format!("{} tokens", format_thousands(tokens)))
            .unwrap_or_else(|| "—".into()),
        "max_audio_seconds" | "rollover_audio_seconds" => value
            .as_u64()
            .map(|secs| {
                if english {
                    format!("{secs} s")
                } else {
                    format!("{secs} 秒")
                }
            })
            .unwrap_or_else(|| "—".into()),
        _ => match value {
            Value::Bool(flag) => t(
                if *flag { "支持" } else { "不支持" },
                if *flag { "Supported" } else { "Not supported" },
            )
            .into(),
            Value::Number(num) => num.to_string(),
            Value::String(text) if !text.trim().is_empty() => text.clone(),
            _ => "—".into(),
        },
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

        // Model specs: no raw transport/pipeline/boolean strings across all shipped catalog values
        assert_eq!(
            format_model_spec_value("transport", &json!("realtime_ws"), false),
            "实时 WebSocket"
        );
        assert_eq!(
            format_model_spec_value("transport", &json!("short_file"), true),
            "Short-audio file transcription"
        );
        assert_eq!(
            format_model_spec_value("transport", &json!("omni_offline"), false),
            "多模态离线文件识别"
        );
        assert_eq!(
            format_model_spec_value("pipeline", &json!("hybrid_asr"), false),
            "混合模式"
        );
        assert_eq!(
            format_model_spec_value("pipeline", &json!("cascade"), true),
            "ASR + second-stage polish"
        );
        assert_eq!(
            format_model_spec_value("pipeline", &json!("inline_generation"), false),
            "多模态模型内润色"
        );
        assert_eq!(
            format_model_spec_value("supports_super_hotwords", &json!(true), false),
            "支持"
        );
        assert_eq!(
            format_model_spec_value("supports_super_hotwords", &json!(false), true),
            "Not supported"
        );
        assert_eq!(
            format_model_spec_value("max_input_tokens", &json!(12000), true),
            "12,000 tokens"
        );
        assert_eq!(
            format_model_spec_value("rollover_audio_seconds", &json!(60), false),
            "60 秒"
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
    /// Extract actual persisted keys from the existing TypeScript form model,
    /// then verify that every key is mapped to a native control or composite.
    /// This fails when a new old-UI option is added without migration coverage.
    #[test]
    fn native_controls_cover_existing_form_contract() {
        let source = include_str!("../../../../../frontend/settings/src/settings/types.ts");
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
            include_str!(
                "../../../../../frontend/settings/src/components/settings/general-settings.tsx"
            ),
            include_str!(
                "../../../../../frontend/settings/src/components/settings/audio-settings.tsx"
            ),
            include_str!(
                "../../../../../frontend/settings/src/components/settings/recognition-settings.tsx"
            ),
            include_str!(
                "../../../../../frontend/settings/src/components/settings/polish-settings.tsx"
            ),
            include_str!(
                "../../../../../frontend/settings/src/components/settings/shortcuts-settings.tsx"
            ),
            include_str!(
                "../../../../../frontend/settings/src/components/settings/dictionary-settings.tsx"
            ),
            include_str!(
                "../../../../../frontend/settings/src/components/settings/history-settings.tsx"
            ),
            include_str!("../../../../../frontend/settings/src/components/settings/onboarding.tsx"),
            include_str!(
                "../../../../../frontend/settings/src/components/settings/whisper-calibration-wizard.tsx"
            ),
        ];
        let mut count = 0;
        for source in sources {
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
        let source = include_str!("../../../../../rust/crates/backend/src/application.rs");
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
        for action in ACTIONS {
            let native_method = match *action {
                "openMicrophoneSettings" => Some("open_microphone_settings"),
                "openScreenRecordingSettings" => Some("open_screen_recording_settings"),
                "checkForUpdates" => Some("platform_check_updates"),
                _ => None,
            };
            if let Some(method) = native_method {
                let platform = include_str!("../platform/mod.rs");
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
                "semantic_memory.model",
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

        let model = FIELDS
            .iter()
            .find(|field| field.key == "semantic_memory.model")
            .expect("semantic_memory.model field");
        assert_eq!(model.tab, Tab::SmartContext);
        assert!(model.advanced);
        assert!(matches!(model.kind, Kind::Model));
        assert!(model.hint_zh.contains("Qwen 4 Max"));
        assert!(model.hint_en.contains("Qwen 4 Max"));

        let detail = FIELDS
            .iter()
            .find(|field| field.key == "smart_context.context_detail")
            .expect("smart_context.context_detail field");
        assert_eq!(detail.tab, Tab::SmartContext);
        assert!(matches!(detail.kind, Kind::Choice(_)));

        let excluded = FIELDS
            .iter()
            .find(|field| field.key == "dictionary_learning.excluded_bundle_ids")
            .expect("excluded_bundle_ids field");
        assert!(excluded.hint_zh.contains("窗口截屏"));
        assert!(excluded.hint_zh.contains("语义记忆"));
        assert!(excluded.hint_en.contains("window screenshots"));
        assert!(excluded.hint_en.contains("semantic memory"));
    }
}
