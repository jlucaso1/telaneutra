use std::fmt;

use serde::{Deserialize, Deserializer, Serialize, Serializer, de};

use crate::DomainError;
use crate::error::check_text;

macro_rules! text_id {
    ($name:ident, $field:literal, $max:literal, $doc:literal) => {
        #[doc = $doc]
        #[derive(Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
        pub struct $name(String);

        impl $name {
            /// Validate and wrap a raw value.
            pub fn new(raw: &str) -> Result<Self, DomainError> {
                Ok(Self(check_text($field, raw, $max)?))
            }

            /// The wrapped value.
            #[must_use]
            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl fmt::Debug for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(f, "{}({:?})", stringify!($name), self.0)
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&self.0)
            }
        }

        impl Serialize for $name {
            fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                serializer.serialize_str(&self.0)
            }
        }

        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                let raw = String::deserialize(deserializer)?;
                Self::new(&raw).map_err(de::Error::custom)
            }
        }
    };
}

text_id!(
    WorkId,
    "work id",
    512,
    "Identity of a work (movie, series, episode) as named by its catalog, \
     e.g. `tt0133093` or `kitsu:123`. Opaque: never parse structure out of it."
);
text_id!(
    DeviceId,
    "device id",
    128,
    "Identity of one install/device, used to break merge ties deterministically."
);
text_id!(
    EventId,
    "event id",
    128,
    "Identity of one library event; unique per device at minimum."
);
text_id!(Title, "title", 1024, "A non-empty human-readable title.");

/// A torrent info hash: 40 hex chars (v1) or 64 (v2), stored lowercase.
#[derive(Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct InfoHash(String);

impl InfoHash {
    /// Parse hex, normalizing case so equality is case-insensitive.
    pub fn parse(raw: &str) -> Result<Self, DomainError> {
        let value = raw.trim();
        if !matches!(value.len(), 40 | 64) || !value.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(DomainError::InvalidInfoHash);
        }
        Ok(Self(value.to_ascii_lowercase()))
    }

    /// Lowercase hex.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Whether this is a v2 (SHA-256) hash.
    #[must_use]
    pub fn is_v2(&self) -> bool {
        self.0.len() == 64
    }
}

impl fmt::Debug for InfoHash {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "InfoHash({:?})", self.0)
    }
}

impl fmt::Display for InfoHash {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl Serialize for InfoHash {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for InfoHash {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Self::parse(&raw).map_err(de::Error::custom)
    }
}

/// Milliseconds since the Unix epoch. Wall clock, never monotonic: merge
/// ordering only needs a value every device can produce and compare.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize)]
#[serde(transparent)]
pub struct Timestamp(i64);

impl Timestamp {
    /// The epoch.
    pub const EPOCH: Self = Self(0);

    /// Wrap milliseconds since the epoch; negative values are rejected
    /// because no library event predates the epoch, so one signals a bug.
    pub fn from_millis(millis: i64) -> Result<Self, DomainError> {
        if millis < 0 {
            return Err(DomainError::OutOfRange { field: "timestamp" });
        }
        Ok(Self(millis))
    }

    /// Milliseconds since the epoch.
    #[must_use]
    pub const fn as_millis(self) -> i64 {
        self.0
    }
}

impl<'de> Deserialize<'de> for Timestamp {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let millis = i64::deserialize(deserializer)?;
        Self::from_millis(millis).map_err(de::Error::custom)
    }
}

/// A plausible BCP 47 language tag (`en`, `pt-BR`, `zh-Hant`), normalized
/// so the primary subtag is lowercase and a region subtag uppercase.
#[derive(Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct LanguageCode(String);

impl LanguageCode {
    /// Parse and normalize a language tag.
    pub fn parse(raw: &str) -> Result<Self, DomainError> {
        let value = raw.trim();
        let mut parts = value.split('-');
        let primary = parts.next().unwrap_or_default();
        if !(2..=3).contains(&primary.len()) || !primary.bytes().all(|b| b.is_ascii_alphabetic()) {
            return Err(DomainError::InvalidLanguage);
        }
        let mut normalized = primary.to_ascii_lowercase();
        for part in parts {
            if part.is_empty() || part.len() > 8 || !part.bytes().all(|b| b.is_ascii_alphanumeric())
            {
                return Err(DomainError::InvalidLanguage);
            }
            normalized.push('-');
            // Why: `pt-br` and `pt-BR` must compare equal, and BCP 47
            // casing is the convention other software already emits.
            if part.len() == 2 && part.bytes().all(|b| b.is_ascii_alphabetic()) {
                normalized.push_str(&part.to_ascii_uppercase());
            } else if part.len() == 4 && part.bytes().all(|b| b.is_ascii_alphabetic()) {
                let mut chars = part.chars();
                if let Some(first) = chars.next() {
                    normalized.extend(first.to_uppercase());
                    normalized.push_str(&chars.as_str().to_ascii_lowercase());
                }
            } else {
                normalized.push_str(&part.to_ascii_lowercase());
            }
        }
        Ok(Self(normalized))
    }

    /// The normalized tag.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Primary language subtag, e.g. `pt` for `pt-BR`.
    #[must_use]
    pub fn primary(&self) -> &str {
        self.0.split('-').next().unwrap_or(&self.0)
    }
}

impl fmt::Debug for LanguageCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "LanguageCode({:?})", self.0)
    }
}

impl fmt::Display for LanguageCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl Serialize for LanguageCode {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for LanguageCode {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Self::parse(&raw).map_err(de::Error::custom)
    }
}

macro_rules! ranged_f32 {
    ($name:ident, $field:literal, $min:expr, $max:expr, $doc:literal) => {
        #[doc = $doc]
        #[derive(Debug, Clone, Copy, PartialEq, PartialOrd, Serialize)]
        #[serde(transparent)]
        pub struct $name(f32);

        impl $name {
            /// Validate range and finiteness.
            pub fn new(value: f32) -> Result<Self, DomainError> {
                if !value.is_finite() || !($min..=$max).contains(&value) {
                    return Err(DomainError::OutOfRange { field: $field });
                }
                Ok(Self(value))
            }

            /// The wrapped value.
            #[must_use]
            pub const fn get(self) -> f32 {
                self.0
            }
        }

        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                let value = f32::deserialize(deserializer)?;
                Self::new(value).map_err(de::Error::custom)
            }
        }
    };
}

ranged_f32!(Rating, "rating", 0.0, 10.0, "A 0–10 rating.");
ranged_f32!(
    PlaybackSpeed,
    "playback speed",
    0.25,
    4.0,
    "Playback rate multiplier, 0.25–4×."
);
ranged_f32!(Volume, "volume", 0.0, 1.0, "Output volume, 0–1.");

/// A calendar date that exists, serialized as `YYYY-MM-DD`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct SimpleDate {
    year: u16,
    month: u8,
    day: u8,
}

impl SimpleDate {
    /// Build from parts, rejecting dates that do not exist.
    pub fn new(year: u16, month: u8, day: u8) -> Result<Self, DomainError> {
        if !(1800..=2200).contains(&year) || !(1..=12).contains(&month) {
            return Err(DomainError::InvalidDate);
        }
        let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
        let days = match month {
            1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
            4 | 6 | 9 | 11 => 30,
            2 if leap => 29,
            _ => 28,
        };
        if day == 0 || day > days {
            return Err(DomainError::InvalidDate);
        }
        Ok(Self { year, month, day })
    }

    /// Parse `YYYY-MM-DD`.
    pub fn parse(raw: &str) -> Result<Self, DomainError> {
        let mut parts = raw.trim().split('-');
        let (Some(y), Some(m), Some(d), None) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            return Err(DomainError::InvalidDate);
        };
        if y.len() != 4 || m.len() != 2 || d.len() != 2 {
            return Err(DomainError::InvalidDate);
        }
        let year: u16 = y.parse().map_err(|_| DomainError::InvalidDate)?;
        let month: u8 = m.parse().map_err(|_| DomainError::InvalidDate)?;
        let day: u8 = d.parse().map_err(|_| DomainError::InvalidDate)?;
        Self::new(year, month, day)
    }

    /// Year.
    #[must_use]
    pub const fn year(self) -> u16 {
        self.year
    }

    /// Month, 1–12.
    #[must_use]
    pub const fn month(self) -> u8 {
        self.month
    }

    /// Day of month.
    #[must_use]
    pub const fn day(self) -> u8 {
        self.day
    }
}

impl fmt::Display for SimpleDate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:04}-{:02}-{:02}", self.year, self.month, self.day)
    }
}

impl Serialize for SimpleDate {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for SimpleDate {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Self::parse(&raw).map_err(de::Error::custom)
    }
}

impl Default for LanguageCode {
    fn default() -> Self {
        Self("en".to_owned())
    }
}

impl Default for PlaybackSpeed {
    fn default() -> Self {
        Self(1.0)
    }
}

impl Default for Volume {
    fn default() -> Self {
        Self(1.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_trim_and_reject() {
        assert_eq!(WorkId::new("  tt0133093 ").unwrap().as_str(), "tt0133093");
        assert!(WorkId::new("   ").is_err());
        assert!(WorkId::new("a\nb").is_err());
        assert!(Title::new(&"x".repeat(1025)).is_err());
        assert!(serde_json::from_str::<WorkId>("\"\"").is_err());
    }

    #[test]
    fn info_hash_normalizes_and_validates() {
        let v1 = InfoHash::parse(&"AB".repeat(20)).unwrap();
        assert_eq!(v1.as_str(), "ab".repeat(20));
        assert!(!v1.is_v2());
        assert!(InfoHash::parse(&"cd".repeat(32)).unwrap().is_v2());
        assert!(InfoHash::parse("abc").is_err());
        assert!(InfoHash::parse(&"zz".repeat(20)).is_err());
    }

    #[test]
    fn language_normalizes_case() {
        assert_eq!(LanguageCode::parse("PT-br").unwrap().as_str(), "pt-BR");
        assert_eq!(LanguageCode::parse("zh-hant").unwrap().as_str(), "zh-Hant");
        assert_eq!(LanguageCode::parse("en").unwrap().primary(), "en");
        for raw in ["", "e", "english", "en-", "en--US", "12", "en_US"] {
            assert!(LanguageCode::parse(raw).is_err(), "{raw}");
        }
    }

    #[test]
    fn ranged_values_reject_nan_and_overflow() {
        assert!(Rating::new(10.0).is_ok());
        assert!(Rating::new(10.1).is_err());
        assert!(Rating::new(f32::NAN).is_err());
        assert!(PlaybackSpeed::new(0.0).is_err());
        assert!(Volume::new(-0.1).is_err());
        assert!(serde_json::from_str::<Volume>("2.0").is_err());
    }

    #[test]
    fn dates_must_exist() {
        assert_eq!(SimpleDate::parse("2024-02-29").unwrap().day(), 29);
        assert!(SimpleDate::parse("2023-02-29").is_err());
        assert!(SimpleDate::parse("1900-02-29").is_err());
        assert!(SimpleDate::parse("2000-02-29").is_ok());
        assert!(SimpleDate::parse("2024-13-01").is_err());
        assert!(SimpleDate::parse("2024-1-01").is_err());
        let json = serde_json::to_string(&SimpleDate::parse("1999-03-31").unwrap()).unwrap();
        assert_eq!(json, "\"1999-03-31\"");
    }

    #[test]
    fn timestamp_rejects_negative() {
        assert!(Timestamp::from_millis(-1).is_err());
        assert_eq!(Timestamp::EPOCH.as_millis(), 0);
        assert!(serde_json::from_str::<Timestamp>("-5").is_err());
    }
}
