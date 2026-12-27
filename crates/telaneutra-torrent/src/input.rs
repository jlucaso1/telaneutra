//! What the caller hands us: a magnet URI or a bare info-hash.
//!
//! Parsing reuses telaneutra-source (`parse_magnet` / `InfoHash::parse`, hex and
//! base32 `btih`, v2-only magnets rejected) and adds the one thing the
//! resolver does not keep: the BEP 53 `so=` file-selection hint addons
//! sometimes embed in the magnet.

use telaneutra_source::{InfoHash, Magnet, parse_magnet};

use crate::error::{Result, TorrentError};

/// A torrent to open, normalised. Trackers are kept verbatim (the engine
/// also does DHT/PEX/LSD discovery; trackers are just the fastest first
/// peers when the addon knew them).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TorrentInput {
    pub info_hash: InfoHash,
    pub trackers: Vec<String>,
    pub display_name: Option<String>,
    /// BEP 53 `so=` first selected file index, when the magnet carried one.
    pub file_index_hint: Option<usize>,
}

impl TorrentInput {
    /// Accepts a `magnet:?xt=urn:btih:...` URI or a bare info-hash
    /// (40-char hex or 32-char base32). Anything else is rejected here,
    /// before any engine or network work starts.
    pub fn parse(s: &str) -> Result<Self> {
        let s = s.trim();
        if s.starts_with("magnet:?") {
            let hint = file_index_hint(s);
            let Magnet {
                info_hash,
                trackers,
                display_name,
            } = parse_magnet(s).map_err(|e| TorrentError::InvalidInput(e.to_string()))?;
            return Ok(Self {
                info_hash,
                trackers,
                display_name,
                file_index_hint: hint,
            });
        }
        let info_hash =
            InfoHash::parse(s).map_err(|e| TorrentError::InvalidInput(e.to_string()))?;
        Ok(Self {
            info_hash,
            trackers: Vec::new(),
            display_name: None,
            file_index_hint: None,
        })
    }

    pub fn from_info_hash(info_hash: InfoHash, trackers: Vec<String>) -> Self {
        Self {
            info_hash,
            trackers: normalize_trackers(trackers),
            display_name: None,
            file_index_hint: None,
        }
    }

    /// Canonical magnet URI for engines that take a URI (librqbit does).
    /// Trackers and display name are percent-encoded; the info-hash is hex.
    pub fn to_magnet_uri(&self) -> String {
        let mut uri = format!("magnet:?xt=urn:btih:{}", self.info_hash.to_hex());
        if let Some(name) = &self.display_name {
            uri.push_str("&dn=");
            uri.push_str(&percent_encode(name));
        }
        for tracker in &self.trackers {
            uri.push_str("&tr=");
            uri.push_str(&percent_encode(tracker));
        }
        if let Some(index) = self.file_index_hint {
            uri.push_str(&format!("&so={index}"));
        }
        uri
    }
}

/// Addon `sources` are not bare tracker URLs: Stremio shape is
/// `tracker:<announce-url>` plus `dht:<info-hash>` entries.
/// Passing them verbatim into the magnet's `tr=` made every
/// tracker unparseable, leaving DHT-only discovery (a handful
/// of peers, download near zero). Keep only real announce URLs.
fn normalize_trackers(sources: Vec<String>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for source in sources {
        let url = source
            .trim()
            .strip_prefix("tracker:")
            .unwrap_or(source.trim());
        if (url.starts_with("udp://")
            || url.starts_with("http://")
            || url.starts_with("https://")
            || url.starts_with("ws://")
            || url.starts_with("wss://"))
            && !out.iter().any(|existing| existing == url)
        {
            out.push(url.to_owned());
        }
    }
    out
}

/// BEP 53: `so=0,2,4-6` selects file indices. We keep only the first
/// index as a hint; an explicit caller selection always wins over it.
fn file_index_hint(magnet_uri: &str) -> Option<usize> {
    let query = magnet_uri.strip_prefix("magnet:?")?;
    for pair in query.split('&') {
        let Some((key, value)) = pair.split_once('=') else {
            continue;
        };
        if key == "so" {
            let first = value.split([',', '-']).next()?;
            return first.trim().parse::<usize>().ok();
        }
    }
    None
}

fn percent_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for byte in s.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char)
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    // Well-known test vector shape only; not a real swarm we contact.
    const HASH_HEX: &str = "0123456789abcdef0123456789abcdef01234567";

    #[test]
    fn parses_magnet_with_trackers_name_and_file_hint() {
        let uri = format!(
            "magnet:?xt=urn:btih:{HASH_HEX}&dn=Some%20Movie%202026&tr=udp%3A%2F%2Ftracker.example%3A1337%2Fannounce&tr=https%3A%2F%2Ftracker2.example%2Fannounce&so=2,4-6"
        );
        let input = TorrentInput::parse(&uri).unwrap();
        assert_eq!(input.info_hash.to_hex(), HASH_HEX);
        assert_eq!(input.display_name.as_deref(), Some("Some Movie 2026"));
        assert_eq!(
            input.trackers,
            vec![
                "udp://tracker.example:1337/announce".to_string(),
                "https://tracker2.example/announce".to_string(),
            ]
        );
        assert_eq!(input.file_index_hint, Some(2));
    }

    #[test]
    fn parses_bare_hex_and_base32_info_hash() {
        let hex = TorrentInput::parse(HASH_HEX).unwrap();
        assert_eq!(hex.info_hash.to_hex(), HASH_HEX);
        assert!(hex.trackers.is_empty());
        assert_eq!(hex.file_index_hint, None);

        // Same 20 bytes in base32 (RFC 4648, no padding).
        let b32 = TorrentInput::parse("AERUKZ4JVPG66AJDIVTYTK6N54ASGRLH").unwrap();
        assert_eq!(b32.info_hash, hex.info_hash);
    }

    #[test]
    fn magnet_uri_round_trips() {
        let uri = format!(
            "magnet:?xt=urn:btih:{HASH_HEX}&dn=Some%20Movie&tr=udp%3A%2F%2Ftracker.example%3A1337%2Fannounce&so=1"
        );
        let input = TorrentInput::parse(&uri).unwrap();
        let again = TorrentInput::parse(&input.to_magnet_uri()).unwrap();
        assert_eq!(again, input);
    }

    #[test]
    fn addon_sources_normalize_to_tracker_urls() {
        let hash = InfoHash::parse(HASH_HEX).unwrap();
        let input = TorrentInput::from_info_hash(
            hash,
            vec![
                format!("dht:{HASH_HEX}"),
                "tracker:udp://tracker.example:1337/announce".into(),
                "tracker:https://tracker2.example/announce".into(),
                "udp://tracker.example:1337/announce".into(),
                "not-a-tracker".into(),
            ],
        );
        assert_eq!(
            input.trackers,
            vec![
                "udp://tracker.example:1337/announce".to_string(),
                "https://tracker2.example/announce".to_string(),
            ]
        );
        let uri = input.to_magnet_uri();
        assert!(uri.contains("tr=udp%3A%2F%2Ftracker.example"), "{uri}");
        assert!(!uri.contains("tracker%3Audp"), "{uri}");
    }

    #[test]
    fn rejects_garbage_and_v2_only() {
        for bad in [
            "",
            "not a magnet",
            "magnet:?dn=no-hash-here",
            "magnet:?xt=urn:btmh:1220abcdef",
            "0123456789abcdef", // too short for hex, wrong length for base32
            "zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz",
        ] {
            assert!(
                matches!(TorrentInput::parse(bad), Err(TorrentError::InvalidInput(_))),
                "expected InvalidInput for {bad:?}, got {:?}",
                TorrentInput::parse(bad)
            );
        }
    }
}
