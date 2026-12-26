use std::fmt;

use serde::{Deserialize, Deserializer, Serialize, Serializer, de};

use crate::DomainError;

// Why masking drops the whole path: addon and stream URLs routinely carry
// the secret in a path segment or the query, so keeping any of it in a
// `Debug`/`Display` rendering would leak it into logs. Only the origin and
// a trailing `manifest.json` (never a secret) survive.
fn masked(raw: &str) -> String {
    let Some((scheme, rest)) = raw.split_once("://") else {
        return "…".to_owned();
    };
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    let host = authority
        .rsplit_once('@')
        .map_or(authority, |(_, host)| host);
    let tail = if raw
        .split(['?', '#'])
        .next()
        .is_some_and(|path| path.ends_with("/manifest.json"))
    {
        "/…/manifest.json"
    } else if authority_end < rest.len() {
        "/…"
    } else {
        ""
    };
    format!("{scheme}://{host}{tail}")
}

fn validate(
    field: &'static str,
    raw: &str,
    schemes: &[&str],
    max: usize,
) -> Result<String, DomainError> {
    let value = raw.trim();
    if value.is_empty() {
        return Err(DomainError::Empty { field });
    }
    if value.len() > max {
        return Err(DomainError::TooLong { field, max });
    }
    if value.chars().any(|c| c.is_control() || c == ' ') {
        return Err(DomainError::InvalidUrl { field });
    }
    let Some((scheme, rest)) = value.split_once("://") else {
        return Err(DomainError::InvalidUrl { field });
    };
    if !schemes.contains(&scheme.to_ascii_lowercase().as_str()) {
        return Err(DomainError::InvalidUrl { field });
    }
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    let host = authority
        .rsplit_once('@')
        .map_or(authority, |(_, host)| host);
    if host.is_empty() {
        return Err(DomainError::InvalidUrl { field });
    }
    // Why: a bare `host:` or `host:abc` would pass a host check and only
    // fail later, far from the boundary that accepted it.
    if let Some((name, port)) = host.rsplit_once(':') {
        let bracketed = name.starts_with('[') && name.ends_with(']');
        if name.is_empty()
            || (!bracketed && name.contains(':'))
            || port.is_empty()
            || !port.bytes().all(|b| b.is_ascii_digit())
            || port.parse::<u32>().is_ok_and(|p| p > u32::from(u16::MAX))
        {
            return Err(DomainError::InvalidUrl { field });
        }
    }
    Ok(value.to_owned())
}

macro_rules! url_type {
    ($name:ident, $field:literal, $schemes:expr, $doc:literal) => {
        #[doc = $doc]
        ///
        /// The raw value may embed a secret (userinfo, path segment, query),
        /// so `Debug` and `Display` render only the masked origin. Call
        /// `expose` at the point of use; serialization keeps the raw value
        /// because persistence and sync need it to work at all.
        #[derive(Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
        pub struct $name(String);

        impl $name {
            /// Parse and validate a URL.
            pub fn parse(raw: &str) -> Result<Self, DomainError> {
                Ok(Self(validate($field, raw, $schemes, 8192)?))
            }

            /// The raw URL, secret included. Keep it out of logs.
            #[must_use]
            pub fn expose(&self) -> &str {
                &self.0
            }

            /// Origin-only rendering, safe for logs and UI.
            #[must_use]
            pub fn masked(&self) -> String {
                masked(&self.0)
            }
        }

        impl fmt::Debug for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(f, "{}({})", stringify!($name), self.masked())
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&self.masked())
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
                Self::parse(&raw).map_err(de::Error::custom)
            }
        }
    };
}

url_type!(HttpUrl, "url", &["http", "https"], "An `http`/`https` URL.");
url_type!(
    TrackerUrl,
    "tracker url",
    &["udp", "http", "https", "ws", "wss"],
    "A torrent tracker announce URL."
);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secret_never_renders() {
        let url =
            HttpUrl::parse("https://user:p4ss@example.com/SECRETTOKEN/manifest.json?k=SECRET2")
                .unwrap();
        for rendered in [format!("{url:?}"), format!("{url}"), url.masked()] {
            assert!(!rendered.contains("SECRET"), "{rendered}");
            assert!(!rendered.contains("p4ss"), "{rendered}");
        }
        assert_eq!(url.masked(), "https://example.com/…/manifest.json");
        assert!(url.expose().contains("SECRETTOKEN"));
    }

    #[test]
    fn masked_keeps_origin_and_port() {
        let url = HttpUrl::parse("https://example.com:8443/a/b?x=1").unwrap();
        assert_eq!(url.masked(), "https://example.com:8443/…");
        let bare = HttpUrl::parse("https://example.com").unwrap();
        assert_eq!(bare.masked(), "https://example.com");
    }

    #[test]
    fn rejects_bad_urls() {
        for raw in [
            "",
            "example.com/x",
            "ftp://example.com/x",
            "https:///x",
            "https://exa mple.com/x",
            "https://example.com:99999/x",
            "https://example.com:/x",
            "javascript://example.com/%0aalert(1)",
        ] {
            assert!(HttpUrl::parse(raw).is_err(), "{raw}");
        }
    }

    #[test]
    fn tracker_schemes_and_masking() {
        let t =
            TrackerUrl::parse("udp://tracker.example.com:6969/announce?passkey=SECRET").unwrap();
        assert_eq!(t.masked(), "udp://tracker.example.com:6969/…");
        assert!(!format!("{t:?}").contains("SECRET"));
        assert!(TrackerUrl::parse("magnet:?xt=urn:btih:abc").is_err());
    }

    #[test]
    fn serde_roundtrip_keeps_raw_but_validates() {
        let url = HttpUrl::parse("https://example.com/x?k=SECRET").unwrap();
        let json = serde_json::to_string(&url).unwrap();
        let back: HttpUrl = serde_json::from_str(&json).unwrap();
        assert_eq!(back, url);
        assert!(serde_json::from_str::<HttpUrl>("\"ftp://example.com\"").is_err());
    }
}
