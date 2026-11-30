// SPDX-License-Identifier: GPL-3.0-only
use serde_json::Value;
use std::{collections::HashMap, sync::LazyLock};

/// Versioned product constants. Generated from the Python reference only by a
/// developer tool; embedded in the executable, with no Python runtime dependency.
pub static CONTRACT: LazyLock<Value> = LazyLock::new(|| {
    serde_json::from_str(include_str!("../assets/product-contract.json"))
        .expect("validated product contract")
});

fn model_index(key: &str) -> HashMap<&'static str, &'static Value> {
    CONTRACT[key]
        .as_array()
        .expect("validated model list")
        .iter()
        .map(|model| (model["id"].as_str().expect("validated model ID"), model))
        .collect()
}

pub fn asr_model(id: &str) -> Option<&'static Value> {
    static MODELS: LazyLock<HashMap<&str, &Value>> =
        LazyLock::new(|| model_index("all_asr_models"));
    MODELS.get(id).copied()
}

pub fn llm_model(id: &str) -> Option<&'static Value> {
    static MODELS: LazyLock<HashMap<&str, &Value>> = LazyLock::new(|| model_index("llm_models"));
    MODELS.get(id).copied()
}
