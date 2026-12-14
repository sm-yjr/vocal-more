// SPDX-License-Identifier: GPL-3.0-only
use crate::{config::Config, context::CursorContext, dictionary::Entry};
use serde::Serialize;
use serde_json::Value;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ContextDetail {
    Minimal,
    #[default]
    Balanced,
    Extended,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContextPolicy {
    pub cursor_enabled: bool,
    pub screen_enabled: bool,
    pub semantic_memory_enabled: bool,
    pub prediction_enabled: bool,
    pub dynamic_hotwords_enabled: bool,
    pub boundary_adjustment_enabled: bool,
    pub context_detail: ContextDetail,
    pub excluded_bundle_ids: Vec<String>,
}

impl ContextPolicy {
    pub fn from_config(config: &Config) -> Self {
        let enabled = |key| config.get(key).as_bool().unwrap_or(true);
        Self {
            cursor_enabled: enabled("cursor_context_enabled"),
            screen_enabled: enabled("screen_context_enabled"),
            semantic_memory_enabled: enabled("semantic_memory.enabled"),
            prediction_enabled: enabled("smart_context.prediction_enabled"),
            dynamic_hotwords_enabled: enabled("smart_context.dynamic_hotwords_enabled"),
            boundary_adjustment_enabled: enabled("smart_context.boundary_adjustment_enabled"),
            context_detail: match config.get("smart_context.context_detail").as_str() {
                Some("minimal") => ContextDetail::Minimal,
                Some("extended") => ContextDetail::Extended,
                _ => ContextDetail::Balanced,
            },
            excluded_bundle_ids: config
                .get("dictionary_learning.excluded_bundle_ids")
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect(),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RangeQuality {
    Exact,
    #[default]
    Inferred,
    NonText,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BoundaryFeatures {
    pub left: Option<char>,
    pub right: Option<char>,
    pub left_whitespace: bool,
    pub right_whitespace: bool,
    pub start_of_line: bool,
    pub end_of_line: bool,
    pub in_code_span: bool,
    pub list_marker: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CursorSnapshot {
    pub cursor: CursorContext,
    pub field_role: String,
    pub field_subrole: String,
    pub field_kind: String,
    pub placeholder_kind: String,
    pub has_selection: bool,
    pub selection_length: usize,
    pub at_document_start: bool,
    pub at_document_end: bool,
    pub single_line: bool,
    pub range_quality: RangeQuality,
    pub capture_elapsed_ms: u64,
    pub line_prefix: String,
    pub line_suffix: String,
    pub previous_line: String,
    pub indentation: String,
    pub boundary: BoundaryFeatures,
    pub redacted_count: usize,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Domain {
    Code,
    Terminal,
    Chat,
    Email,
    Document,
    Browser,
    Search,
    Notes,
    #[default]
    General,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum InputPosition {
    EmptyInput,
    Append,
    InsertMiddle,
    ReplaceSelection,
    NewLine,
    #[default]
    Unknown,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum InputIntent {
    Search,
    Reply,
    ContinueList,
    CodeComment,
    TechnicalDictation,
    TermReplacement,
    RewriteSelection,
    ProseContinuation,
    #[default]
    General,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LanguageHint {
    Chinese,
    English,
    BilingualZhEn,
    #[default]
    Unknown,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FormatHint {
    #[default]
    NaturalProse,
    SingleLine,
    MarkdownList,
    CodeOrIdentifier,
    TerminalCommand,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PredictionConfidence {
    #[default]
    Low,
    Medium,
    High,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BoundaryPlan {
    pub enabled: bool,
    pub range_quality: RangeQuality,
    pub before_cursor: String,
    pub after_cursor: String,
    pub single_line_search: bool,
    pub list_marker: Option<String>,
    pub code: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RankedTerm {
    pub term: String,
    pub score: u16,
    pub dictionary_hit: bool,
    pub(crate) aliases: Vec<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct InputPrediction {
    pub domain: Domain,
    pub position: InputPosition,
    pub intent: InputIntent,
    pub language: LanguageHint,
    pub format: FormatHint,
    pub confidence: PredictionConfidence,
    pub predicted_terms: Vec<RankedTerm>,
    pub guidance: Vec<String>,
    pub boundary_plan: BoundaryPlan,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ContextAccess {
    #[default]
    Empty,
    Allowed,
    Revoked,
}

/// All inputs belong to the same dictation session. Recent turns are oldest first.
#[derive(Clone, Copy, Default)]
pub struct ContextInput<'a> {
    pub snapshot: Option<&'a Value>,
    pub scene: &'a str,
    pub manual_context: &'a str,
    pub semantic_memory: &'a str,
    pub recent_turns: &'a [String],
    pub entries: &'a [Entry],
}

/// Intentionally not serializable. Only ContextDiagnostics crosses the UI boundary.
#[derive(Clone, Debug)]
pub struct PreparedContext {
    pub policy: ContextPolicy,
    pub access: ContextAccess,
    pub snapshot: Option<CursorSnapshot>,
    pub prediction: InputPrediction,
    pub ranked_terms: Vec<RankedTerm>,
    pub scene: String,
    pub manual_context: String,
    pub semantic_memory: String,
    pub recent_turns: Vec<String>,
    pub redacted_count: usize,
    pub inference_elapsed_us: u64,
}
