use std::num::NonZeroU64;

use serde::{Deserialize, Serialize};

use crate::{LanguageCode, PlaybackSpeed, Volume};

/// UI theme choice.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum Theme {
    /// Follow the operating system.
    #[default]
    System,
    /// Light theme.
    Light,
    /// Dark theme.
    Dark,
}

/// Hardware decoding policy.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum HardwareDecoding {
    /// Use it when the platform path is known-good, fall back silently.
    #[default]
    Auto,
    /// Require it; surface an error instead of software decoding.
    On,
    /// Never use it.
    Off,
}

/// User preferences. Every field defaults, so a preferences file written
/// by another version (older or newer) loads with the missing fields at
/// their defaults and unknown fields ignored.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Preferences {
    /// UI theme.
    pub theme: Theme,
    /// Interface language.
    pub language: LanguageCode,
    /// Preferred subtitle language; absent follows `language`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subtitle_language: Option<LanguageCode>,
    /// Whether subtitles show by default.
    pub subtitles_enabled: bool,
    /// Whether the next episode starts automatically.
    pub autoplay_next: bool,
    /// Default playback rate.
    pub playback_speed: PlaybackSpeed,
    /// Last output volume.
    pub volume: Volume,
    /// Hardware decoding policy.
    pub hardware_decoding: HardwareDecoding,
    /// Cap for the streaming cache; absent means the platform default.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_cache_bytes: Option<NonZeroU64>,
    /// Telemetry opt-in. Off unless the user turns it on: the product
    /// promise is zero telemetry by default.
    pub telemetry_enabled: bool,
}

impl Default for Preferences {
    fn default() -> Self {
        Self {
            theme: Theme::System,
            language: LanguageCode::default(),
            subtitle_language: None,
            subtitles_enabled: true,
            autoplay_next: true,
            playback_speed: PlaybackSpeed::default(),
            volume: Volume::default(),
            hardware_decoding: HardwareDecoding::Auto,
            max_cache_bytes: None,
            telemetry_enabled: false,
        }
    }
}

impl Preferences {
    /// Subtitle language in effect: the explicit choice, else the UI one.
    #[must_use]
    pub fn effective_subtitle_language(&self) -> &LanguageCode {
        self.subtitle_language.as_ref().unwrap_or(&self.language)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_are_private_and_sane() {
        let prefs = Preferences::default();
        assert!(!prefs.telemetry_enabled);
        assert_eq!(prefs.language.as_str(), "en");
        assert_eq!(prefs.playback_speed.get(), 1.0);
        assert_eq!(prefs.effective_subtitle_language().as_str(), "en");
    }

    #[test]
    fn partial_and_future_json_loads() {
        let prefs: Preferences =
            serde_json::from_str(r#"{"theme":"dark","future_field":42}"#).unwrap();
        assert_eq!(prefs.theme, Theme::Dark);
        assert!(prefs.autoplay_next);
        let empty: Preferences = serde_json::from_str("{}").unwrap();
        assert_eq!(empty, Preferences::default());
    }

    #[test]
    fn invalid_values_rejected() {
        assert!(serde_json::from_str::<Preferences>(r#"{"volume":2.0}"#).is_err());
        assert!(serde_json::from_str::<Preferences>(r#"{"language":"not a tag"}"#).is_err());
        assert!(serde_json::from_str::<Preferences>(r#"{"playback_speed":0}"#).is_err());
    }

    #[test]
    fn roundtrip() {
        let prefs = Preferences {
            subtitle_language: Some(LanguageCode::parse("pt-BR").unwrap()),
            max_cache_bytes: NonZeroU64::new(1 << 30),
            ..Preferences::default()
        };
        let json = serde_json::to_string(&prefs).unwrap();
        assert_eq!(serde_json::from_str::<Preferences>(&json).unwrap(), prefs);
        assert_eq!(prefs.effective_subtitle_language().as_str(), "pt-BR");
    }
}
