// SPDX-License-Identifier: GPL-3.0-only
use serde_json::{Value, json};
use vocal_more_backend::config::{Config, ConfigRepository};

fn set(value: &mut Value, key: &str, updated: &Value) {
    let parts: Vec<_> = key.split('.').collect();
    let mut node = value;
    for part in &parts[..parts.len() - 1] {
        node = &mut node[*part];
    }
    node[parts[parts.len() - 1]] = updated.clone();
}

#[test]
fn configuration_updates_match_python_reference() {
    let cases: Vec<Value> =
        serde_json::from_str(include_str!("../fixtures/config-updates.json")).unwrap();
    for case in cases {
        let mut config = Config::default();
        let result = config.apply_update(case["key"].as_str().unwrap(), &case["input"]);
        if case["error"] == true {
            assert!(result.is_err(), "expected error: {case}");
            continue;
        }
        result.unwrap_or_else(|e| panic!("{case}: {e}"));
        let mut expected = Config::default().0;
        for (key, value) in case["changes"].as_object().unwrap() {
            set(&mut expected, key, value);
        }
        assert_eq!(config.0, expected, "case {case}");
    }
}

#[test]
fn old_configuration_migration_matches_python_reference() {
    let cases: Vec<Value> =
        serde_json::from_str(include_str!("../fixtures/config-migrations.json")).unwrap();
    for case in cases {
        assert_eq!(
            Config::from_persisted(&case["input"]).0,
            case["expected"],
            "case {case}"
        );
    }
}

#[test]
fn persisted_config_reload_and_failed_form_are_transactional() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("config.yaml");
    let mut repo = ConfigRepository::open(&path)?;
    repo.update("api_key", &json!("synthetic-secret"))?;
    repo.update("audio.gain", &json!(4))?;
    let before = std::fs::read(&path)?;
    assert!(
        repo.update_form(&json!({"audio":{"gain":8,"nonexistent":true}}))
            .is_err()
    );
    assert_eq!(before, std::fs::read(&path)?);
    let reload = ConfigRepository::open(&path)?;
    assert_eq!(reload.config.get("audio.gain").as_f64(), Some(4.0));
    assert_eq!(reload.config.public()["api_key"], "");
    assert_eq!(reload.config.get("api_key"), "synthetic-secret");
    Ok(())
}

#[test]
fn update_channel_accepts_stable_and_beta() -> anyhow::Result<()> {
    let mut config = Config::default();
    assert!(config.get("update_channel").is_null());

    config.apply_update("update_channel", &json!("beta"))?;
    assert_eq!(config.get("update_channel"), "beta");

    config.apply_update("update_channel", &json!("stable"))?;
    assert_eq!(config.get("update_channel"), "stable");

    // Retired alpha preference: dropped so the build's own channel applies.
    config.apply_update("update_channel", &json!("nightly"))?;
    assert!(config.get("update_channel").is_null());
    Ok(())
}

#[test]
fn proxy_url_is_validated_and_normalized() -> anyhow::Result<()> {
    let mut config = Config::default();
    config.apply_update("network.proxy_url", &json!("socks5://LOCALHOST:1080/"))?;
    assert_eq!(config.get("network.proxy_url"), "socks5://localhost:1080");

    for invalid in [
        "https://localhost:7890",
        "http://localhost",
        "http://user:pass@localhost:7890",
    ] {
        assert!(
            config
                .apply_update("network.proxy_url", &json!(invalid))
                .is_err()
        );
    }
    Ok(())
}

#[test]
fn ipv6_proxy_remains_usable_after_persistence_and_reload() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("config.yaml");
    let mut repo = ConfigRepository::open(&path)?;
    for proxy in ["socks5://[::1]:1080", "http://[2001:db8::1]:7890"] {
        repo.update("network.proxy_url", &json!(proxy))?;
        assert_eq!(repo.config.get("network.proxy_url"), proxy);
        reqwest::Proxy::all(repo.config.get("network.proxy_url").as_str().unwrap())?;
        let reloaded = ConfigRepository::open(&path)?;
        assert_eq!(reloaded.config.get("network.proxy_url"), proxy);
    }
    Ok(())
}

#[test]
fn skipped_onboarding_survives_reload() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("config.yaml");
    let mut repo = ConfigRepository::open(&path)?;
    repo.update("ui.onboarding_skipped", &json!(true))?;
    let reload = ConfigRepository::open(&path)?;
    assert_eq!(reload.config.get("ui.onboarding_skipped"), &json!(true));
    assert_eq!(reload.config.get("ui.onboarding_completed"), &json!(false));
    Ok(())
}

#[test]
fn capsule_position_and_custom_coords_persist_safely() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("config.yaml");
    let mut repo = ConfigRepository::open(&path)?;
    repo.update("ui.capsule_position", &json!("top"))?;
    repo.update("ui.capsule_custom_x", &json!(1.5))?;
    repo.update("ui.capsule_custom_y", &json!(-0.2))?;
    let reload = ConfigRepository::open(&path)?;
    assert_eq!(reload.config.get("ui.capsule_position"), &json!("top"));
    assert_eq!(reload.config.get("ui.capsule_custom_x"), &json!(1.0));
    assert_eq!(reload.config.get("ui.capsule_custom_y"), &json!(0.0));
    repo.update("ui.capsule_position", &json!("invalid-mode"))?;
    assert_eq!(repo.config.get("ui.capsule_position"), &json!("bottom"));
    repo.update("ui.capsule_custom_x", &Value::Null)?;
    assert!(repo.config.get("ui.capsule_custom_x").is_null());
    Ok(())
}

#[test]
fn optional_ui_preferences_survive_reload() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("config.yaml");
    let mut repo = ConfigRepository::open(&path)?;
    let preferences = [
        ("ui.color_scheme", json!("dark")),
        ("ui.interface_material", json!("classic")),
        ("ui.reduce_motion", json!(true)),
        ("ui.app_icon", json!("wave")),
        ("ui.icon_visibility", json!("dock_only")),
    ];
    for (key, value) in &preferences {
        assert!(repo.config.get(key).is_null(), "{key}");
        repo.update(key, value)?;
    }

    let reloaded = ConfigRepository::open(&path)?;
    for (key, value) in &preferences {
        assert_eq!(reloaded.config.get(key), value, "{key}");
    }
    Ok(())
}

#[test]
fn invalid_ui_choices_fall_back_to_defaults() -> anyhow::Result<()> {
    let mut config = Config::default();
    for (key, explicit, default) in [
        ("ui.color_scheme", "light", "auto"),
        ("ui.interface_material", "classic", "glass"),
        ("ui.app_icon", "night", "default"),
        ("ui.icon_visibility", "menu_and_dock", "menu_only"),
    ] {
        config.apply_update(key, &json!(explicit))?;
        assert_eq!(config.get(key), explicit, "{key}");
        config.apply_update(key, &json!("invalid"))?;
        assert_eq!(config.get(key), default, "{key}");
    }
    Ok(())
}

#[test]
fn reduce_motion_uses_config_boolean_coercion() -> anyhow::Result<()> {
    let mut config = Config::default();
    for (input, expected) in [
        (Value::Null, false),
        (json!(" On "), true),
        (json!("invalid"), true),
        (json!(0), false),
        (json!(true), true),
        (json!(false), false),
    ] {
        config.apply_update("ui.reduce_motion", &input)?;
        assert_eq!(config.get("ui.reduce_motion"), &json!(expected), "{input}");
    }
    Ok(())
}

#[test]
fn noise_gate_defaults_clamping_and_persistence() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("config.yaml");
    let mut repo = ConfigRepository::open(&path)?;
    assert_eq!(repo.config.get("audio.noise_gate"), &json!(false));
    assert_eq!(
        repo.config.get("audio.noise_gate_threshold_db"),
        &json!(-38.0)
    );

    repo.update("audio.noise_gate", &json!(true))?;
    repo.update("audio.noise_gate_threshold_db", &json!(-90.0))?;
    assert_eq!(
        repo.config.get("audio.noise_gate_threshold_db"),
        &json!(-65.0)
    );
    repo.update("audio.noise_gate_threshold_db", &json!(-5.0))?;
    assert_eq!(
        repo.config.get("audio.noise_gate_threshold_db"),
        &json!(-15.0)
    );
    repo.update("audio.noise_gate_threshold_db", &json!(-42.0))?;

    let reloaded = ConfigRepository::open(&path)?;
    assert_eq!(reloaded.config.get("audio.noise_gate"), &json!(true));
    assert_eq!(
        reloaded.config.get("audio.noise_gate_threshold_db"),
        &json!(-42.0)
    );
    Ok(())
}

#[test]
fn fresh_defaults_enable_omni_realtime_deepseek_polish_screen_context_and_semantic_memory() {
    let config = Config::default();
    assert_eq!(config.get("asr.backend"), "realtime_ws");
    assert_eq!(config.get("asr.model"), "qwen3.8-omni-flash-realtime");
    assert_eq!(config.get("llm.model"), "deepseek-v4.1-flash-1214");
    assert_eq!(config.get("screen_context_enabled"), &json!(true));
    assert_eq!(
        config.get("semantic_memory"),
        &json!({"enabled": true, "model": "qwen4-max"})
    );
}

#[test]
fn persisted_configs_migrate_legacy_defaults_once_and_preserve_explicit_choices()
-> anyhow::Result<()> {
    let legacy_default = Config::from_persisted(&json!({
        "asr": {
            "backend": "realtime_ws",
            "model": "qwen3.8-omni-flash-realtime"
        },
        "llm": {
            "model": "qwen3.8-flash"
        },
        "screen_context_enabled": false
    }));
    assert_eq!(legacy_default.get("asr.backend"), "realtime_ws");
    assert_eq!(
        legacy_default.get("asr.model"),
        "qwen3.8-omni-flash-realtime"
    );
    assert_eq!(legacy_default.get("llm.model"), "deepseek-v4.1-flash-1214");
    assert_eq!(legacy_default.get("screen_context_enabled"), &json!(true));
    assert_eq!(
        legacy_default.get("semantic_memory"),
        &json!({"enabled": true, "model": "qwen4-max"})
    );

    // Reloading the upgraded config stays idempotent.
    let reloaded_upgraded = Config::from_persisted(&legacy_default.0);
    assert_eq!(reloaded_upgraded.0, legacy_default.0);

    // Legacy pre-semantic_memory message ASR migrates cleanly to qwen3.8-omni-flash-realtime
    // and enables screen_context_enabled once.
    let legacy_msg = Config::from_persisted(&json!({
        "asr": {
            "backend": "realtime_ws",
            "model": "qwen-audio-3.1-asr-flash-message"
        },
        "screen_context_enabled": false
    }));
    assert_eq!(legacy_msg.get("asr.model"), "qwen3.8-omni-flash-realtime");
    assert_eq!(legacy_msg.get("llm.model"), "deepseek-v4.1-flash-1214");
    assert_eq!(legacy_msg.get("screen_context_enabled"), &json!(true));

    for (label, backend) in [
        ("legacy_short_file", "short_file"),
        ("legacy_omni_offline", "omni_offline"),
    ] {
        let migrated = Config::from_persisted(&json!({
            "asr": {
                "backend": backend
            },
            "screen_context_enabled": false
        }));
        assert_eq!(migrated.get("asr.backend"), "realtime_ws", "{label}");
        assert_eq!(
            migrated.get("asr.model"),
            "qwen3.8-omni-flash-realtime",
            "{label}"
        );
        assert_eq!(
            migrated.get("llm.model"),
            "deepseek-v4.1-flash-1214",
            "{label}"
        );
        assert_eq!(
            migrated.get("screen_context_enabled"),
            &json!(false),
            "{label}"
        );
    }

    // ConfigRepository::open persists the upgraded defaults + markers on legacy upgrade once.
    let legacy_dir = tempfile::tempdir()?;
    let legacy_path = legacy_dir.path().join("config.yaml");
    std::fs::write(
        &legacy_path,
        "asr:\n  backend: realtime_ws\n  model: qwen-audio-3.1-asr-flash-message\nscreen_context_enabled: false\n",
    )?;
    let opened_legacy = ConfigRepository::open(&legacy_path)?;
    assert_eq!(
        opened_legacy.config.get("asr.model"),
        "qwen3.8-omni-flash-realtime"
    );
    assert_eq!(
        opened_legacy.config.get("llm.model"),
        "deepseek-v4.1-flash-1214"
    );
    assert_eq!(
        opened_legacy.config.get("screen_context_enabled"),
        &json!(true)
    );
    let persisted_yaml = std::fs::read_to_string(&legacy_path)?;
    assert!(
        persisted_yaml.contains("semantic_memory:"),
        "expected legacy upgrade to persist semantic_memory marker: {persisted_yaml}"
    );

    // Once semantic_memory is persisted, screen_context_enabled sticks across reloads while
    // persisted retired model keys normalize to the unified Qwen3.8 Omni Realtime pipeline.
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("config.yaml");
    let mut repo = ConfigRepository::open(&path)?;
    repo.update("asr.model", &json!("qwen-audio-3.1-asr-flash-message"))?;
    repo.update("llm.model", &json!("qwen3.8-flash"))?;
    repo.update("screen_context_enabled", &json!(false))?;
    let reloaded = ConfigRepository::open(&path)?;
    assert_eq!(reloaded.config.get("asr.backend"), "realtime_ws");
    assert_eq!(
        reloaded.config.get("asr.model"),
        "qwen3.8-omni-flash-realtime"
    );
    assert_eq!(reloaded.config.get("llm.model"), "deepseek-v4.1-flash-1214");
    assert_eq!(reloaded.config.get("screen_context_enabled"), &json!(false));
    let persisted_after_reload = std::fs::read_to_string(&path)?;
    assert!(
        persisted_after_reload.contains("qwen3.8-omni-flash-realtime")
            && persisted_after_reload.contains("deepseek-v4.1-flash-1214"),
        "expected retired model keys to be persisted on open: {persisted_after_reload}"
    );
    Ok(())
}

#[test]
fn semantic_memory_model_accepts_valid_llm_models_and_falls_back() -> anyhow::Result<()> {
    let mut config = Config::default();
    for valid in [
        "qwen3.8-flash",
        "qwen4-max",
        "qwen3.8-max",
        "qwen3.7-plus",
        "qwen3.5-plus",
    ] {
        config.apply_update("semantic_memory.model", &json!(valid))?;
        assert_eq!(config.get("semantic_memory.model"), valid);
    }
    for invalid in [json!("nonexistent"), json!(""), json!(123), Value::Null] {
        config.apply_update("semantic_memory.model", &invalid)?;
        assert_eq!(config.get("semantic_memory.model"), "qwen4-max");
    }
    config.apply_update("semantic_memory.enabled", &json!(false))?;
    assert_eq!(config.get("semantic_memory.enabled"), &json!(false));
    Ok(())
}

#[test]
fn smart_context_migration_preserves_existing_preferences() -> anyhow::Result<()> {
    let id = "01a1fcb7-cb8b-7162-8c30-ec8f0f0d0fab";
    let previous = json!({
        "cursor_context_enabled":false,"screen_context_enabled":false,
        "semantic_memory":{"enabled":false,"model":"qwen3.8-max"},
        "dictionary_learning":{"excluded_bundle_ids":["com.example.Private"]},
        "asr":{"scenes":{"active_id":id,"entries":[{"id":id,"name":"编程","description":"Rust"}]}}
    });
    let mut config = Config::from_persisted(&previous);
    assert_eq!(
        config.get("smart_context"),
        &json!({
            "prediction_enabled":true,"dynamic_hotwords_enabled":true,
            "boundary_adjustment_enabled":true,"context_detail":"balanced"
        })
    );
    config.apply_form(
        &json!({"smart_context":{"prediction_enabled":"off","context_detail":"extended"}}),
    )?;
    let reloaded = Config::from_persisted(&config.0);
    assert_eq!(reloaded.0, config.0);
    assert_eq!(reloaded.get("smart_context.context_detail"), "extended");
    assert_eq!(reloaded.get("smart_context.prediction_enabled"), false);
    for key in [
        "cursor_context_enabled",
        "screen_context_enabled",
        "semantic_memory",
        "dictionary_learning.excluded_bundle_ids",
        "asr.scenes",
    ] {
        assert_eq!(reloaded.get(key), Config(previous.clone()).get(key));
    }
    Ok(())
}
