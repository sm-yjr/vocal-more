use anyhow::Result;
use serde_json::{Value, json};
use vocal_more_backend::billing;

#[test]
fn shipped_price_snapshot_and_usage_schemas_match_python() -> Result<()> {
    let cases: Value = serde_json::from_str(include_str!("../fixtures/billing.json"))?;
    for case in cases.as_array().unwrap() {
        let result = if case["stage"] == "asr" {
            billing::asr(
                case["model"].as_str().unwrap(),
                case["seconds"].as_f64().unwrap(),
                &case["usage"],
            )
        } else {
            billing::polish(
                case["model"].as_str().unwrap(),
                case["thinking"].as_bool().unwrap(),
                &case["usage"],
            )
        };
        assert_eq!(result, case["expected"], "{case}");
    }
    Ok(())
}

#[test]
fn qwen4_max_uses_beijing_flat_tier_pricing() {
    let usage = json!({
        "prompt_tokens": 500_000,
        "completion_tokens": 10_000,
        "total_tokens": 510_000
    });
    for thinking in [false, true] {
        let result = billing::polish("qwen4-max", thinking, &usage);
        assert_eq!(result["stage"], "polish");
        assert_eq!(result["model"], "qwen4-max");
        assert_eq!(result["region"], "cn-beijing");
        assert_eq!(result["thinking_enabled"], thinking);
        assert_eq!(result["input_price_cny_per_million"], 10.0);
        assert_eq!(result["output_price_cny_per_million"], 30.0);
        assert_eq!(result["cost_breakdown_cny"]["input"], 5.0);
        assert_eq!(result["cost_breakdown_cny"]["output"], 0.3);
        assert_eq!(result["cost_cny"], 5.3);
    }
}
