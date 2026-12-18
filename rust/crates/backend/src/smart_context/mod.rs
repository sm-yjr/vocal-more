// SPDX-License-Identifier: GPL-3.0-only
//! Session-local, synchronous context preparation. No AX reads, network or shared session state.
pub mod boundary;
pub mod classify;
pub mod diagnostics;
pub mod pack;
pub mod predict;
pub mod privacy;
pub mod snapshot;
pub mod terms;
pub mod types;

pub use boundary::{DeliveryAdjustment, adapt_delivery};
pub use diagnostics::{ContextDiagnostics, InjectionStatus};
pub use pack::{build_prompt_appendix, build_recognition_turns};
pub use predict::refine_for_transcript;
pub use snapshot::{parse_snapshot, sanitized_snapshot_json};
pub use terms::{build_vocabulary, build_vocabulary_with_overrides};
pub use types::*;

use crate::{config::Config, context::MAX_CONTEXT_TURNS};
use std::time::Instant;

pub struct SmartContextEngine;

impl SmartContextEngine {
    /// Optional one-time regex compilation for a background startup worker.
    /// This touches no user data and schedules no ongoing work.
    pub fn warm_up() {
        privacy::warm_up();
        terms::warm_up();
        predict::warm_up();
    }

    pub fn empty(config: &Config) -> PreparedContext {
        PreparedContext {
            policy: ContextPolicy::from_config(config),
            access: ContextAccess::Empty,
            snapshot: None,
            prediction: InputPrediction::default(),
            ranked_terms: vec![],
            scene: String::new(),
            manual_context: String::new(),
            semantic_memory: String::new(),
            recent_turns: vec![],
            redacted_count: 0,
            inference_elapsed_us: 0,
        }
    }

    pub fn revoked(config: &Config) -> PreparedContext {
        PreparedContext {
            access: ContextAccess::Revoked,
            ..Self::empty(config)
        }
    }

    pub fn prepare(config: &Config, input: ContextInput<'_>) -> PreparedContext {
        let start = Instant::now();
        let mut p = Self::empty(config);
        if let Some(raw) = input.snapshot {
            if privacy::snapshot_is_excluded(raw, &p.policy.excluded_bundle_ids) {
                p.access = ContextAccess::Revoked;
                p.inference_elapsed_us = start.elapsed().as_micros() as u64;
                return p;
            }
            if p.policy.cursor_enabled {
                p.snapshot = parse_snapshot(raw, &p.policy.excluded_bundle_ids);
                p.redacted_count = p.snapshot.as_ref().map_or(0, |s| s.redacted_count);
            }
        }
        let mut clean = |s: &str| {
            let (text, n) = privacy::redact(s.trim());
            p.redacted_count += n;
            snapshot::head(&text, 1600).to_owned()
        };
        p.scene = clean(input.scene);
        p.manual_context = clean(input.manual_context);
        if p.policy.semantic_memory_enabled {
            p.semantic_memory = clean(input.semantic_memory);
            p.recent_turns = input
                .recent_turns
                .iter()
                .rev()
                .filter(|s| !s.trim().is_empty())
                .take(MAX_CONTEXT_TURNS)
                .map(|s| clean(s))
                .collect();
            p.recent_turns.reverse();
        }
        if p.snapshot.is_some()
            || !p.scene.is_empty()
            || !p.manual_context.is_empty()
            || !p.semantic_memory.is_empty()
            || !p.recent_turns.is_empty()
        {
            p.access = ContextAccess::Allowed;
            let domain = p
                .snapshot
                .as_ref()
                .map_or(Domain::General, classify::classify);
            if p.policy.dynamic_hotwords_enabled || p.policy.prediction_enabled {
                let entries = if config.get("asr.use_dictionary_corpus") == true {
                    input.entries
                } else {
                    &[]
                };
                p.ranked_terms = terms::rank(&p, domain, entries);
            }
            p.prediction = predict::predict(&p, domain);
        }
        p.inference_elapsed_us = start.elapsed().as_micros() as u64;
        p
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dictionary::Entry;
    use serde_json::json;
    #[test]
    fn revocation_discards_all_sources_even_if_cursor_disabled() {
        let config = Config::from_persisted(
            &json!({"cursor_context_enabled":false,"dictionary_learning":{"excluded_bundle_ids":["COM.Vault"]}}),
        );
        let raw = json!({"app_bundle_id":"com.vault","before_cursor":"PrivateData"});
        let p = SmartContextEngine::prepare(
            &config,
            ContextInput {
                snapshot: Some(&raw),
                scene: "MyScene",
                semantic_memory: "FooBar",
                recent_turns: &["SecretWord".into()],
                ..Default::default()
            },
        );
        assert_eq!(p.access, ContextAccess::Revoked);
        assert!(p.snapshot.is_none() && p.ranked_terms.is_empty() && p.scene.is_empty());
        assert!(
            build_recognition_turns(&p).is_empty() && build_prompt_appendix(&p, None).is_empty()
        );
        assert!(
            build_vocabulary(
                &p,
                &config,
                &[Entry {
                    term: "PrivateTerm".into(),
                    aliases: vec![]
                }],
                true
            )
            .is_empty()
        );
    }
    #[test]
    fn source_and_feature_toggles_are_independent() {
        let mut config = Config::from_persisted(
            &json!({"semantic_memory":{"enabled":false},"screen_context_enabled":false,"smart_context":{"prediction_enabled":false}}),
        );
        let raw = json!({"before_cursor":"FooBar","range_quality":"exact"});
        let input = ContextInput {
            snapshot: Some(&raw),
            semantic_memory: "ExcludedMemory",
            ..Default::default()
        };
        let p = SmartContextEngine::prepare(&config, input);
        assert!(!p.policy.screen_enabled && p.semantic_memory.is_empty());
        assert!(p.prediction.predicted_terms.is_empty() && p.prediction.guidance.is_empty());
        assert!(p.prediction.boundary_plan.enabled);
        assert!(build_vocabulary(&p, &config, &[], true).contains_key("FooBar"));
        config.apply_form(&json!({"smart_context":{"prediction_enabled":true,"dynamic_hotwords_enabled":false,"boundary_adjustment_enabled":false}})).unwrap();
        let p = SmartContextEngine::prepare(&config, input);
        assert!(!p.prediction.predicted_terms.is_empty() && !p.prediction.boundary_plan.enabled);
        assert!(build_vocabulary(&p, &config, &[], true).is_empty());
        config
            .apply_update("cursor_context_enabled", &json!(false))
            .unwrap();
        let p = SmartContextEngine::prepare(&config, input);
        assert_eq!(p.access, ContextAccess::Empty);
        assert!(p.snapshot.is_none() && p.ranked_terms.is_empty());
    }

    #[cfg(feature = "perf-test")]
    #[test]
    fn measure_preparation_latency() {
        let config = Config::default();
        let raw = json!({"app_name":"Cursor","window_title":"README.md — Vocal More","before_cursor":"检查 `SpeechAnalyzer` 和 AudioRecorder 的 tail_padding_ms 参数，使用百炼","after_cursor":"确保 QwenAudio3 和 VAD 正常工作","range_quality":"exact"});
        let mut entries: Vec<_> = (0..1999)
            .map(|i| Entry {
                term: format!("SampleTerm{i}"),
                aliases: vec![format!("示例术语{i}")],
            })
            .collect();
        entries.insert(
            0,
            Entry {
                term: "DashScope".into(),
                aliases: vec!["百炼".into()],
            },
        );
        let start = Instant::now();
        SmartContextEngine::warm_up();
        eprintln!("one-time warm-up {}us", start.elapsed().as_micros());
        for size in [100, 2000] {
            let input = ContextInput {
                snapshot: Some(&raw),
                scene: "Rust 代码评审",
                semantic_memory: "使用 QwenAudio3 和 Tokio",
                recent_turns: &["检查声学模型".into(), "测试 RustAnalyzer".into()],
                entries: &entries[..size],
                ..Default::default()
            };
            let first = SmartContextEngine::prepare(&config, input);
            assert_eq!(first.ranked_terms[0].term, "DashScope");
            let mut samples: Vec<_> = (0..200)
                .map(|_| {
                    SmartContextEngine::prepare(&config, std::hint::black_box(input))
                        .inference_elapsed_us
                })
                .collect();
            samples.sort_unstable();
            eprintln!(
                "entries={size} first={}us p50={}us p95={}us",
                first.inference_elapsed_us, samples[100], samples[190]
            );
        }
    }
}
