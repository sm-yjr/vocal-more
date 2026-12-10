// SPDX-License-Identifier: GPL-3.0-only
use crate::config::Config;
use serde_json::Value;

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
    if transport == "built_in"
        || BUILTIN_NAME_SIGNATURES
            .iter()
            .any(|sig| name.contains(sig))
    {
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
    CardioidVoiceProcessingActive,
    CardioidGainTooHigh,
    CardioidNoiseGateOff,
    CardioidInputVolumeHigh,
}

impl ProfileAdvisory {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::InputMuted => "input_muted",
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

        let unmuted_builtin = json!({"name": "MacBook Pro Microphone", "input_muted": false, "input_volume": 1.0});
        assert_eq!(
            evaluate_advisory(DeviceProfile::BuiltIn, Some(&unmuted_builtin), &cfg),
            None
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
}
