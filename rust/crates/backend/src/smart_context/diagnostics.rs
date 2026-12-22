// SPDX-License-Identifier: GPL-3.0-only
use super::{privacy, terms::is_valid_hotword, types::*};
use serde::Serialize;
use serde_json::{Map, Value, json};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum InjectionStatus {
    #[default]
    Pending,
    IncludedInStart,
    ContextUpdateSent,
    InlinePromptSent,
    PolishOnly,
    LocalOnly,
    Skipped,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ContextDiagnostics {
    pub view_rev: u64,
    pub generation: u64,
    pub access: ContextAccess,
    bundle_id: String,
    app_name: String,
    pub domain: Domain,
    pub position: InputPosition,
    pub intent: InputIntent,
    pub language: LanguageHint,
    pub format: FormatHint,
    pub confidence: PredictionConfidence,
    predicted_terms: Vec<String>,
    pub hotword_count: usize,
    pub super_hotword_count: usize,
    pub recent_turn_count: usize,
    pub visible_text_chars: usize,
    pub redacted_count: usize,
    pub ax_elapsed_ms: u64,
    pub inference_elapsed_us: u64,
    pub injection: InjectionStatus,
    pub boundary_adjusted: bool,
}

impl PreparedContext {
    pub fn diagnostics(
        &self,
        view_rev: u64,
        generation: u64,
        injection: InjectionStatus,
    ) -> ContextDiagnostics {
        let p = &self.prediction;
        let snapshot = self.snapshot.as_ref();
        let is_raw = |term: &str| {
            snapshot.is_some_and(|s| {
                let c = &s.cursor;
                [
                    &c.before_cursor,
                    &c.after_cursor,
                    &c.selected_text,
                    &c.window_title,
                    &c.visible_text,
                ]
                .iter()
                .any(|v| v.trim().eq_ignore_ascii_case(term))
            })
        };
        let predicted_terms = p
            .predicted_terms
            .iter()
            .map(|t| t.term.trim())
            .filter(|s| {
                s.chars().count() <= 24
                    && is_valid_hotword(s)
                    && privacy::safe_term(s)
                    && !is_raw(s)
            })
            .take(8)
            .map(str::to_owned)
            .collect();
        let app_name = snapshot
            .map(|s| s.cursor.app_name.as_str())
            .filter(|name| !is_raw(name))
            .unwrap_or_default();
        let bundle_id = snapshot
            .map(|s| s.cursor.app_bundle_id.clone())
            .unwrap_or_default();
        ContextDiagnostics {
            view_rev,
            generation,
            access: self.access,
            bundle_id,
            app_name: privacy::redact(app_name).0,
            domain: p.domain,
            position: p.position,
            intent: p.intent,
            language: p.language,
            format: p.format,
            confidence: p.confidence,
            predicted_terms,
            hotword_count: 0,
            super_hotword_count: 0,
            recent_turn_count: self.recent_turns.len(),
            visible_text_chars: snapshot.map_or(0, |s| s.cursor.visible_text.chars().count()),
            redacted_count: self.redacted_count,
            ax_elapsed_ms: snapshot.map_or(0, |s| s.capture_elapsed_ms),
            inference_elapsed_us: self.inference_elapsed_us,
            injection,
            boundary_adjusted: false,
        }
    }
}

impl ContextDiagnostics {
    pub fn with_vocabulary(mut self, vocabulary: &Map<String, Value>) -> Self {
        self.hotword_count = vocabulary.len();
        self.super_hotword_count = vocabulary.values().filter(|v| **v == 50).count();
        self
    }

    pub fn with_counts(mut self, hotword_count: usize, super_hotword_count: usize) -> Self {
        self.hotword_count = hotword_count;
        self.super_hotword_count = super_hotword_count;
        self
    }

    pub fn matches_excluded(&self, excluded_bundle_ids: &[String]) -> bool {
        privacy::bundle_id_is_excluded(&self.bundle_id, excluded_bundle_ids)
    }

    pub fn to_public_json(&self) -> Value {
        json!({
            "view_rev":self.view_rev,"generation":self.generation,"access":self.access,"app_name":self.app_name,
            "domain":self.domain,"position":self.position,"intent":self.intent,"language":self.language,"format":self.format,
            "confidence":self.confidence,"predicted_terms":self.predicted_terms,
            "hotword_count":self.hotword_count,"super_hotword_count":self.super_hotword_count,
            "recent_turn_count":self.recent_turn_count,"visible_text_chars":self.visible_text_chars,
            "redacted_count":self.redacted_count,
            "ax_elapsed_ms":self.ax_elapsed_ms,"inference_elapsed_us":self.inference_elapsed_us,
            "injection":self.injection,"boundary_adjusted":self.boundary_adjusted
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        config::Config,
        smart_context::{SmartContextEngine, build_vocabulary},
    };
    #[test]
    fn public_projection_contains_only_bounded_sanitized_summary() {
        let raw = json!({"app_name":"Cursor","before_cursor":"private text ghp_TestSecret","selected_text":"PrivateChoice","after_cursor":"OtherText","window_title":"PrivateTitle","capture_elapsed_ms":7});
        let config = Config::default();
        let p = SmartContextEngine::prepare(
            &config,
            ContextInput {
                snapshot: Some(&raw),
                scene: "TermOne TermTwo TermThree TermFour TermFive TermSix TermSeven TermEight TermNine",
                ..Default::default()
            },
        );
        let v = build_vocabulary(&p, &config, &[], true);
        let j = p
            .diagnostics(4, 5, InjectionStatus::IncludedInStart)
            .with_vocabulary(&v)
            .to_public_json();
        assert_eq!(j["hotword_count"], v.len());
        assert_eq!(j["super_hotword_count"], v.len());
        assert_eq!(j["predicted_terms"].as_array().unwrap().len(), 8);
        assert_eq!(j["injection"], "included_in_start");
        assert_eq!(j["ax_elapsed_ms"], 7);
        assert_eq!(j["redacted_count"], 1);
        for text in [
            "private text",
            "TestSecret",
            "PrivateChoice",
            "OtherText",
            "PrivateTitle",
            "before_cursor",
            "selected_text",
            "window_title",
        ] {
            assert!(!j.to_string().contains(text), "{j}");
        }
    }

    #[test]
    fn visible_text_exposes_char_count_only_and_never_leaks_raw_content() {
        let raw = json!({
            "app_name": "T3 Code",
            "visible_text": "OnlyRawVisibleText"
        });
        let config = Config::default();
        let p = SmartContextEngine::prepare(
            &config,
            ContextInput {
                snapshot: Some(&raw),
                ..Default::default()
            },
        );
        let j = p
            .diagnostics(1, 2, InjectionStatus::IncludedInStart)
            .to_public_json();
        assert_eq!(j["visible_text_chars"], "OnlyRawVisibleText".chars().count());
        assert!(!j.to_string().contains("OnlyRawVisibleText"), "{j}");

        let multiline = json!({
            "app_name": "T3 Code",
            "visible_text": "界面机密正文段落\n检查 `ScreenContextCache` 和 sk-live999999"
        });
        let p2 = SmartContextEngine::prepare(
            &config,
            ContextInput {
                snapshot: Some(&multiline),
                ..Default::default()
            },
        );
        let j2 = p2
            .diagnostics(1, 3, InjectionStatus::IncludedInStart)
            .to_public_json();
        assert!(j2["visible_text_chars"].as_u64().unwrap() > 10);
        assert_eq!(j2["redacted_count"], 1);
        let serialized = j2.to_string();
        assert!(!serialized.contains("界面机密正文段落"), "{j2}");
        assert!(!serialized.contains("sk-live999999"), "{j2}");
        assert!(!serialized.contains("\"visible_text\":"), "{j2}");
    }
}
