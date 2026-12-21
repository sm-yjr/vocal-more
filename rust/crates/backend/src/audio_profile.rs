// SPDX-License-Identifier: GPL-3.0-only
use crate::config::Config;
use serde_json::{Value, json};

#[derive(Clone, Copy, Debug, PartialEq)]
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

pub fn resolve_audio_preset(name: &str) -> &'static AudioPresetSpec {
    AUDIO_PRESETS
        .iter()
        .find(|spec| spec.id == name)
        .unwrap_or(&AUDIO_PRESETS[1])
}

pub fn recommended_preset(profile: DeviceProfile) -> &'static str {
    match profile {
        DeviceProfile::BuiltIn => "whisper",
        DeviceProfile::CardioidUsb => "cardioid",
        DeviceProfile::Bluetooth | DeviceProfile::ExternalUsb | DeviceProfile::Unknown => "normal",
    }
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
    let audio = &config["audio"];
    if audio["gain_mode"] != "manual"
        || audio["highpass_filter"] != true
        || audio["soft_limiter"] != true
    {
        return None;
    }
    let gain = audio["gain"].as_f64()?;
    let freq = audio["highpass_freq"].as_f64()?;
    let noise_gate = audio["noise_gate"] == true;
    let capture_backend = audio["capture_backend"].as_str();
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeviceProfile {
    CardioidUsb,
    ExternalUsb,
    BuiltIn,
    Bluetooth,
    Unknown,
}

impl DeviceProfile {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::CardioidUsb => "cardioid_usb",
            Self::ExternalUsb => "external_usb",
            Self::BuiltIn => "built_in",
            Self::Bluetooth => "bluetooth",
            Self::Unknown => "unknown",
        }
    }
}

const BUILTIN_NAME_SIGNATURES: &[&str] = &["studio display", "macbook", "imac"];

const CARDIOID_SIGNATURES: &[&str] = &[
    "razer seiren",
    "seiren x",
    "seiren mini",
    "seiren v2",
    "seiren v3",
    "seiren pro",
    "seiren emote",
    "shure mv",
    "sm7",
    "elgato wave",
    "hyperx solocast",
    "hyperx quadcast",
    "blue yeti",
    "yeti nano",
    "yeti x",
    "blue snowball",
    "at2020",
    "atr2100",
    "nt-usb",
    "podmic",
    "samson q2u",
    "fifine",
    "maono",
    "cardioid",
    "supercardioid",
    "condenser",
    "shure",
    "rode",
    "røde",
];

pub fn classify_device(device: Option<&Value>) -> DeviceProfile {
    let Some(device) = device else {
        return DeviceProfile::Unknown;
    };
    let name = device["name"].as_str().unwrap_or_default().to_lowercase();
    let manufacturer = device["manufacturer"]
        .as_str()
        .unwrap_or_default()
        .to_lowercase();
    let transport = device["transport"]
        .as_str()
        .unwrap_or_default()
        .to_lowercase();

    if transport == "bluetooth" {
        return DeviceProfile::Bluetooth;
    }
    if transport == "built_in" || BUILTIN_NAME_SIGNATURES.iter().any(|sig| name.contains(sig)) {
        return DeviceProfile::BuiltIn;
    }
    if CARDIOID_SIGNATURES
        .iter()
        .any(|sig| name.contains(sig) || manufacturer.contains(sig))
    {
        return DeviceProfile::CardioidUsb;
    }
    if matches!(transport.as_str(), "usb" | "thunderbolt") {
        return DeviceProfile::ExternalUsb;
    }
    DeviceProfile::Unknown
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProfileAdvisory {
    InputMuted,
    VoiceIsolationActive,
    CardioidVoiceProcessingActive,
    CardioidGainTooHigh,
    CardioidNoiseGateOff,
    CardioidInputVolumeHigh,
}

impl ProfileAdvisory {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::InputMuted => "input_muted",
            Self::VoiceIsolationActive => "voice_isolation_active",
            Self::CardioidVoiceProcessingActive => "cardioid_voice_processing_active",
            Self::CardioidGainTooHigh => "cardioid_gain_too_high",
            Self::CardioidNoiseGateOff => "cardioid_noise_gate_off",
            Self::CardioidInputVolumeHigh => "cardioid_input_volume_high",
        }
    }
}

pub fn evaluate_advisory(
    profile: DeviceProfile,
    device: Option<&Value>,
    cfg: &Config,
) -> Option<ProfileAdvisory> {
    if device.is_some_and(|d| d["input_muted"] == true) {
        return Some(ProfileAdvisory::InputMuted);
    }
    if device.is_some_and(|d| d["active_microphone_mode"] == "voice_isolation") {
        return Some(ProfileAdvisory::VoiceIsolationActive);
    }
    if profile == DeviceProfile::CardioidUsb {
        if cfg.get("audio.capture_backend") == "voice_processing" {
            return Some(ProfileAdvisory::CardioidVoiceProcessingActive);
        }
        if cfg.get("audio.gain_mode") == "manual"
            && cfg.get("audio.gain").as_f64().unwrap_or(1.0) > 2.85
        {
            return Some(ProfileAdvisory::CardioidGainTooHigh);
        }
        if cfg.get("audio.noise_gate") != true {
            return Some(ProfileAdvisory::CardioidNoiseGateOff);
        }
        if device
            .and_then(|d| d["input_volume"].as_f64())
            .is_some_and(|v| v > 0.92)
        {
            return Some(ProfileAdvisory::CardioidInputVolumeHigh);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn classifies_cardioid_builtin_bluetooth_and_generic_usb_devices() {
        assert_eq!(classify_device(None), DeviceProfile::Unknown);

        let seiren = json!({
            "name": "Razer Seiren X",
            "manufacturer": "Razer Inc.",
            "transport": "usb"
        });
        assert_eq!(classify_device(Some(&seiren)), DeviceProfile::CardioidUsb);
        assert_eq!(DeviceProfile::CardioidUsb.as_str(), "cardioid_usb");

        let rode_by_manufacturer = json!({
            "name": "USB Microphone",
            "manufacturer": "RØDE Microphones",
            "transport": "usb"
        });
        assert_eq!(
            classify_device(Some(&rode_by_manufacturer)),
            DeviceProfile::CardioidUsb
        );

        let studio_display = json!({
            "name": "Studio Display Microphone",
            "manufacturer": "Apple Inc.",
            "transport": "usb"
        });
        assert_eq!(
            classify_device(Some(&studio_display)),
            DeviceProfile::BuiltIn
        );
        assert_eq!(DeviceProfile::BuiltIn.as_str(), "built_in");

        let macbook = json!({
            "name": "MacBook Pro Microphone",
            "manufacturer": "Apple Inc.",
            "transport": "built_in"
        });
        assert_eq!(classify_device(Some(&macbook)), DeviceProfile::BuiltIn);

        let airpods = json!({
            "name": "AirPods Pro",
            "manufacturer": "Apple Inc.",
            "transport": "bluetooth"
        });
        assert_eq!(classify_device(Some(&airpods)), DeviceProfile::Bluetooth);
        assert_eq!(DeviceProfile::Bluetooth.as_str(), "bluetooth");

        let generic_usb = json!({
            "name": "Scarlett 2i2 USB",
            "manufacturer": "Focusrite",
            "transport": "usb"
        });
        assert_eq!(
            classify_device(Some(&generic_usb)),
            DeviceProfile::ExternalUsb
        );
        assert_eq!(DeviceProfile::ExternalUsb.as_str(), "external_usb");

        let virtual_mic = json!({
            "name": "BlackHole 2ch",
            "manufacturer": "Existential Audio",
            "transport": "virtual"
        });
        assert_eq!(classify_device(Some(&virtual_mic)), DeviceProfile::Unknown);
        assert_eq!(DeviceProfile::Unknown.as_str(), "unknown");
    }

    #[test]
    fn evaluates_every_profile_advisory_in_priority_order() {
        let mut cfg = Config::default();

        let muted_builtin = json!({"name": "MacBook Pro Microphone", "input_muted": true});
        assert_eq!(
            evaluate_advisory(DeviceProfile::BuiltIn, Some(&muted_builtin), &cfg),
            Some(ProfileAdvisory::InputMuted)
        );
        assert_eq!(ProfileAdvisory::InputMuted.as_str(), "input_muted");

        let unmuted_builtin =
            json!({"name": "MacBook Pro Microphone", "input_muted": false, "input_volume": 1.0, "active_microphone_mode": "standard"});
        assert_eq!(
            evaluate_advisory(DeviceProfile::BuiltIn, Some(&unmuted_builtin), &cfg),
            None
        );

        let voice_isolation_builtin = json!({
            "name": "MacBook Pro Microphone",
            "input_muted": false,
            "active_microphone_mode": "voice_isolation"
        });
        assert_eq!(
            evaluate_advisory(DeviceProfile::BuiltIn, Some(&voice_isolation_builtin), &cfg),
            Some(ProfileAdvisory::VoiceIsolationActive)
        );
        assert_eq!(
            ProfileAdvisory::VoiceIsolationActive.as_str(),
            "voice_isolation_active"
        );

        // InputMuted still takes highest priority over VoiceIsolationActive.
        let muted_voice_isolation = json!({
            "name": "MacBook Pro Microphone",
            "input_muted": true,
            "active_microphone_mode": "voice_isolation"
        });
        assert_eq!(
            evaluate_advisory(DeviceProfile::BuiltIn, Some(&muted_voice_isolation), &cfg),
            Some(ProfileAdvisory::InputMuted)
        );

        // VoiceIsolationActive takes priority over cardioid advisories too.
        let voice_isolation_seiren = json!({
            "name": "Razer Seiren X",
            "transport": "usb",
            "input_muted": false,
            "active_microphone_mode": "voice_isolation"
        });
        assert_eq!(
            evaluate_advisory(
                DeviceProfile::CardioidUsb,
                Some(&voice_isolation_seiren),
                &cfg
            ),
            Some(ProfileAdvisory::VoiceIsolationActive)
        );

        let seiren = json!({
            "name": "Razer Seiren X",
            "transport": "usb",
            "input_muted": false,
            "input_volume": 0.96
        });

        cfg.apply_update("audio.capture_backend", &json!("voice_processing"))
            .unwrap();
        assert_eq!(
            evaluate_advisory(DeviceProfile::CardioidUsb, Some(&seiren), &cfg),
            Some(ProfileAdvisory::CardioidVoiceProcessingActive)
        );
        assert_eq!(
            ProfileAdvisory::CardioidVoiceProcessingActive.as_str(),
            "cardioid_voice_processing_active"
        );

        cfg.apply_update("audio.capture_backend", &json!("low_latency"))
            .unwrap();
        cfg.apply_update("audio.gain_mode", &json!("manual"))
            .unwrap();
        cfg.apply_update("audio.gain", &json!(4.0)).unwrap();
        assert_eq!(
            evaluate_advisory(DeviceProfile::CardioidUsb, Some(&seiren), &cfg),
            Some(ProfileAdvisory::CardioidGainTooHigh)
        );
        assert_eq!(
            ProfileAdvisory::CardioidGainTooHigh.as_str(),
            "cardioid_gain_too_high"
        );

        cfg.apply_update("audio.gain", &json!(1.41)).unwrap();
        assert_eq!(
            evaluate_advisory(DeviceProfile::CardioidUsb, Some(&seiren), &cfg),
            Some(ProfileAdvisory::CardioidNoiseGateOff)
        );
        assert_eq!(
            ProfileAdvisory::CardioidNoiseGateOff.as_str(),
            "cardioid_noise_gate_off"
        );

        cfg.apply_update("audio.noise_gate", &json!(true)).unwrap();
        assert_eq!(
            evaluate_advisory(DeviceProfile::CardioidUsb, Some(&seiren), &cfg),
            Some(ProfileAdvisory::CardioidInputVolumeHigh)
        );
        assert_eq!(
            ProfileAdvisory::CardioidInputVolumeHigh.as_str(),
            "cardioid_input_volume_high"
        );

        let calibrated_seiren = json!({
            "name": "Razer Seiren X",
            "transport": "usb",
            "input_muted": false,
            "input_volume": 0.75
        });
        assert_eq!(
            evaluate_advisory(DeviceProfile::CardioidUsb, Some(&calibrated_seiren), &cfg),
            None
        );
    }

    #[test]
    fn recommends_expected_preset_for_every_device_profile() {
        assert_eq!(recommended_preset(DeviceProfile::BuiltIn), "whisper");
        assert_eq!(recommended_preset(DeviceProfile::CardioidUsb), "cardioid");
        assert_eq!(recommended_preset(DeviceProfile::Bluetooth), "normal");
        assert_eq!(recommended_preset(DeviceProfile::ExternalUsb), "normal");
        assert_eq!(recommended_preset(DeviceProfile::Unknown), "normal");
    }

    #[test]
    fn preset_updates_form_patch_and_active_matching_stay_consistent() {
        let default_cfg = Config::default();
        assert_eq!(active_audio_preset(&default_cfg.0), None);

        for spec in AUDIO_PRESETS {
            let updates = audio_preset_updates(spec.id);
            let mut cfg = Config::default();
            for (key, value) in &updates {
                cfg.apply_update(key, value).unwrap();
            }
            assert_eq!(active_audio_preset(&cfg.0), Some(spec.id), "{}", spec.id);

            let patch = audio_preset_form_patch(spec.id);
            assert_eq!(active_audio_preset(&patch), Some(spec.id), "{}", spec.id);
            assert_eq!(patch["audio"]["gain_mode"], "manual");
            assert_eq!(patch["audio"]["gain"], spec.gain);
            assert_eq!(patch["audio"]["highpass_filter"], true);
            assert_eq!(patch["audio"]["highpass_freq"], spec.highpass_freq);
            assert_eq!(patch["audio"]["soft_limiter"], true);
            assert_eq!(patch["audio"]["noise_gate"], spec.noise_gate);
            assert_eq!(
                patch["audio"]["noise_gate_threshold_db"].as_f64(),
                spec.noise_gate_threshold_db
            );
            assert_eq!(
                patch["audio"]["capture_backend"].as_str(),
                spec.capture_backend
            );
        }

        assert_eq!(
            audio_preset_updates("unknown-preset"),
            audio_preset_updates("normal")
        );
        assert_eq!(
            audio_preset_form_patch("unknown-preset"),
            audio_preset_form_patch("normal")
        );

        let mut cardioid = audio_preset_form_patch("cardioid");
        cardioid["audio"]["capture_backend"] = json!("voice_processing");
        assert_eq!(active_audio_preset(&cardioid), None);

        let mut whisper = audio_preset_form_patch("whisper");
        whisper["audio"]["noise_gate"] = json!(true);
        assert_eq!(active_audio_preset(&whisper), None);

        let mut auto_whisper = audio_preset_form_patch("whisper");
        auto_whisper["audio"]["gain_mode"] = json!("automatic");
        assert_eq!(active_audio_preset(&auto_whisper), None);
    }
}
