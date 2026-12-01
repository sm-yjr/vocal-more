// SPDX-License-Identifier: GPL-3.0-only
//! Price snapshot from the shipped Python backend, not a live billing quote.
use crate::catalog::CONTRACT;
use serde_json::{Value, json};

fn number(v: &Value) -> f64 {
    v.as_f64()
        .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
        .filter(|n| n.is_finite())
        .unwrap_or(0.0)
        .max(0.0)
}
fn integer(v: &Value) -> u64 {
    number(v) as u64
}
fn rounded(value: f64, places: u32) -> f64 {
    let value = value.max(0.0);
    let scale = 10_u64.pow(places);
    if value >= (1_u64 << 52) as f64 / scale as f64 {
        // Keep general formatting for magnitudes outside exact integer conversion.
        return format!("{:.*}", places as usize, value)
            .parse()
            .unwrap_or(0.0);
    }
    let bits = value.to_bits();
    let exponent = (bits >> 52) as i32;
    let shift = 1075 - exponent;
    if shift >= 128 {
        return 0.0;
    }
    // Round the binary significand times 10^places exactly, including ties.
    let significand = (bits & ((1_u64 << 52) - 1)) | (1_u64 << 52);
    let scaled = u128::from(significand) * u128::from(scale);
    let floor = scaled >> shift;
    let remainder = scaled - (floor << shift);
    let half = 1_u128 << (shift - 1);
    let units =
        floor + u128::from(remainder > half || (remainder == half && !floor.is_multiple_of(2)));
    units as f64 / scale as f64
}
fn details(value: &Value) -> Value {
    Value::Object(
        value
            .as_object()
            .map(|o| {
                o.iter()
                    .map(|(k, v)| (k.clone(), json!(integer(v))))
                    .collect()
            })
            .unwrap_or_default(),
    )
}
pub fn normalize_usage(raw: &Value) -> Value {
    if raw.is_null() {
        return Value::Null;
    }
    let input = integer(raw.get("prompt_tokens").unwrap_or(&raw["input_tokens"]));
    let output = integer(
        raw.get("completion_tokens")
            .unwrap_or(&raw["output_tokens"]),
    );
    let total = integer(&raw["total_tokens"]);
    let input_details = details(
        raw.get("prompt_tokens_details")
            .unwrap_or(&raw["input_tokens_details"]),
    );
    let output_details = details(
        raw.get("completion_tokens_details")
            .unwrap_or(&raw["output_tokens_details"]),
    );
    let mut value = json!({"prompt_tokens":input,"completion_tokens":output,
        "total_tokens":if total == 0 {input.saturating_add(output)} else {total},
        "prompt_tokens_details":input_details,"completion_tokens_details":output_details});
    if raw.get("input_tokens").is_some() || raw.get("output_tokens").is_some() {
        value["input_tokens"] = json!(input);
        value["output_tokens"] = json!(output);
        value["input_tokens_details"] = input_details;
        value["output_tokens_details"] = output_details;
    }
    value
}
pub fn asr(model: &str, seconds: f64, raw_usage: &Value) -> Value {
    let seconds = if seconds.is_finite() {
        seconds.max(0.0)
    } else {
        0.0
    };
    let prices = &CONTRACT["pricing"];
    if let Some(rate) = prices["asr_seconds"][model].as_f64() {
        return json!({"stage":"asr","model":model,"region":"cn-beijing",
            "pricing_basis":"audio_seconds","audio_seconds":rounded(seconds,3),
            "unit_price_cny_per_second":rate,"cost_cny":rounded(seconds*rate,6),"estimated":false,"usage":null});
    }
    let Some(prices) = prices["omni"][model].as_object() else {
        return Value::Null;
    };
    let mut usage = normalize_usage(raw_usage);
    let estimated = usage.is_null();
    if estimated {
        let tokens = if seconds > 0.0 {
            (seconds.max(1.0) * 7.0).round_ties_even().max(1.0) as u64
        } else {
            0
        };
        usage = json!({"input_tokens":tokens,"output_tokens":0,"total_tokens":tokens,
            "input_tokens_details":{"audio_tokens":tokens},"output_tokens_details":{}});
    }
    let mut costs = json!({});
    let mut total = 0.0;
    let input_text_tokens = integer(&usage["input_tokens_details"]["text_tokens"]);
    let mut input_audio_tokens = integer(&usage["input_tokens_details"]["audio_tokens"]);
    let mut output_text_tokens = integer(&usage["output_tokens_details"]["text_tokens"]);
    let output_audio_tokens = integer(&usage["output_tokens_details"]["audio_tokens"]);
    let prompt_tokens = integer(&usage["prompt_tokens"]);
    let completion_tokens = integer(&usage["completion_tokens"]);
    if input_text_tokens == 0 && input_audio_tokens == 0 && prompt_tokens > 0 {
        input_audio_tokens = prompt_tokens;
    }
    if output_text_tokens == 0 && output_audio_tokens == 0 && completion_tokens > 0 {
        output_text_tokens = completion_tokens;
    }
    for (name, tokens) in [
        ("input_text", input_text_tokens),
        ("input_audio", input_audio_tokens),
        ("output_text", output_text_tokens),
        ("output_audio", output_audio_tokens),
    ] {
        let cost = tokens as f64 * number(&prices[name]) / 1_000_000.0;
        costs[name] = json!(rounded(cost, 6));
        total += cost;
    }
    json!({"stage":"asr","model":model,"region":"cn-beijing","pricing_basis":"token_usage",
        "audio_seconds":rounded(seconds,3),"cost_cny":rounded(total,6),"estimated":estimated,"usage":usage,
        "cost_breakdown_cny":costs})
}
pub fn polish(model: &str, thinking: bool, raw_usage: &Value) -> Value {
    let usage = normalize_usage(raw_usage);
    let Some(tiers) = CONTRACT["pricing"]["text"][model].as_array() else {
        return Value::Null;
    };
    if usage.is_null() {
        return Value::Null;
    }
    let input = integer(&usage["prompt_tokens"]);
    let output = integer(&usage["completion_tokens"]);
    let tier = tiers
        .iter()
        .find(|t| input <= integer(&t["max_prompt_tokens"]))
        .or_else(|| tiers.last())
        .unwrap();
    let input_price = number(
        &tier[if thinking {
            "input_thinking"
        } else {
            "input_non_thinking"
        }],
    );
    let output_price = number(&tier["output"]);
    let input_cost = input as f64 * input_price / 1_000_000.0;
    let output_cost = output as f64 * output_price / 1_000_000.0;
    json!({"stage":"polish","model":model,"region":"cn-beijing","pricing_basis":"token_usage",
        "cost_cny":rounded(input_cost+output_cost,6),"estimated":false,"usage":usage,
        "thinking_enabled":thinking,"input_price_cny_per_million":input_price,"output_price_cny_per_million":output_price,
        "cost_breakdown_cny":{"input":rounded(input_cost,6),"output":rounded(output_cost,6)}})
}
pub fn merge(items: &[Value]) -> Value {
    let items: Vec<_> = items.iter().filter(|i| i.is_object()).collect();
    if items.is_empty() {
        return Value::Null;
    }
    let cost = |stage: &str| {
        rounded(
            items
                .iter()
                .filter(|i| i["stage"] == stage)
                .map(|i| number(&i["cost_cny"]))
                .sum(),
            6,
        )
    };
    let (asr, polish) = (cost("asr"), cost("polish"));
    let mut merged = json!({"currency":"CNY","region":"cn-beijing","total_cost_cny":rounded(asr+polish,6),
        "asr_cost_cny":asr,"polish_cost_cny":polish,"estimated":items.iter().any(|i| i["estimated"] == true)});
    for item in items {
        if let Some(stage) = item["stage"].as_str().filter(|s| !s.is_empty()) {
            let aggregate = &mut merged[stage];
            if aggregate.is_null() {
                *aggregate = item.clone();
                continue;
            }
            aggregate["cost_cny"] = json!(rounded(
                number(&aggregate["cost_cny"]) + number(&item["cost_cny"]),
                6
            ));
            if item.get("audio_seconds").is_some() {
                aggregate["audio_seconds"] = json!(rounded(
                    number(&aggregate["audio_seconds"]) + number(&item["audio_seconds"]),
                    3
                ));
            }
            aggregate["estimated"] =
                json!(aggregate["estimated"] == true || item["estimated"] == true);
            if let Some(costs) = item["cost_breakdown_cny"].as_object() {
                for (name, amount) in costs {
                    let total = &mut aggregate["cost_breakdown_cny"][name];
                    *total = json!(rounded(number(total) + number(amount), 6));
                }
            }
            add_usage(&mut aggregate["usage"], &item["usage"]);
        }
    }
    merged
}

fn add_usage(total: &mut Value, incoming: &Value) {
    let Some(fields) = incoming.as_object() else {
        return;
    };
    for (key, value) in fields {
        let sum = &mut total[key];
        if value.is_object() {
            add_usage(sum, value);
        } else {
            *sum = json!(integer(sum).saturating_add(integer(value)));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn segment_usage_and_breakdown_are_additive() {
        let item = |seconds, cost, tokens, estimated| {
            json!({
                "stage":"asr","audio_seconds":seconds,"cost_cny":cost,"estimated":estimated,
                "usage":{"input_tokens":tokens,"input_tokens_details":{"audio_tokens":tokens}},
                "cost_breakdown_cny":{"input_audio":cost}
            })
        };
        let total = merge(&[item(2, 0.01, 10, true), item(3, 0.02, 20, false)]);
        assert_eq!(total["asr"]["audio_seconds"], 5.0);
        assert_eq!(
            total["asr"]["usage"]["input_tokens_details"]["audio_tokens"],
            30
        );
        assert_eq!(total["asr"]["cost_breakdown_cny"]["input_audio"], 0.03);
        assert_eq!(total["asr"]["cost_cny"], total["total_cost_cny"]);
        assert_eq!(total["asr"]["estimated"], true);
    }
}
