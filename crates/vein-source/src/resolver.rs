//! Source resolver: turn addon-provided candidates into one playable
//! source, deterministically.
//!
//! Candidates arrive as direct URLs, magnet links or bare info-hashes,
//! decorated with whatever the addon knew (height, size, seeders, whether
//! a debrid provider already has it cached). [`rank`] validates and scores
//! every candidate and explains rejections; [`resolve`] is `rank` + first.
//! Scoring is a pure function of candidate + policy, ties break by input
//! order, so the same list always resolves the same way.

use std::fmt;

use serde::{Deserialize, Serialize};

use crate::error::{Result, SourceError};
use crate::http::validate_http_url;

/// BitTorrent v1 info-hash (SHA-1, 20 bytes).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct InfoHash(pub [u8; 20]);

impl InfoHash {
    /// Parses 40-char hex or 32-char base32 (the two `btih` encodings).
    pub fn parse(s: &str) -> Result<Self> {
        let s = s.trim();
        if s.len() == 40 {
            let mut out = [0u8; 20];
            for i in 0..20 {
                out[i] = u8::from_str_radix(&s[i * 2..i * 2 + 2], 16)
                    .map_err(|_| SourceError::InvalidSource(format!("bad hex info-hash: {s}")))?;
            }
            return Ok(Self(out));
        }
        if s.len() == 32 {
            return base32_decode(s)
                .map(Self)
                .ok_or_else(|| SourceError::InvalidSource(format!("bad base32 info-hash: {s}")));
        }
        Err(SourceError::InvalidSource(format!(
            "info-hash must be 40 hex or 32 base32 chars, got {} chars",
            s.len()
        )))
    }

    pub fn to_hex(&self) -> String {
        self.0.iter().map(|b| format!("{b:02x}")).collect()
    }
}

impl fmt::Display for InfoHash {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_hex())
    }
}

impl Serialize for InfoHash {
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.to_hex())
    }
}

impl<'de> Deserialize<'de> for InfoHash {
    fn deserialize<D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Self, D::Error> {
        let s = String::deserialize(deserializer)?;
        InfoHash::parse(&s).map_err(serde::de::Error::custom)
    }
}

fn base32_decode(s: &str) -> Option<[u8; 20]> {
    // RFC 4648 alphabet, no padding (32 chars * 5 bits = 160 bits).
    let mut out = [0u8; 20];
    let mut buffer: u32 = 0;
    let mut bits: u32 = 0;
    let mut idx = 0usize;
    for c in s.chars() {
        let value = match c {
            'A'..='Z' => c as u32 - 'A' as u32,
            'a'..='z' => c as u32 - 'a' as u32,
            '2'..='7' => c as u32 - '2' as u32 + 26,
            _ => return None,
        };
        buffer = (buffer << 5) | value;
        bits += 5;
        if bits >= 8 {
            bits -= 8;
            if idx >= 20 {
                return None;
            }
            out[idx] = (buffer >> bits) as u8;
            idx += 1;
        }
    }
    if idx == 20 { Some(out) } else { None }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Magnet {
    pub info_hash: InfoHash,
    pub trackers: Vec<String>,
    pub display_name: Option<String>,
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let Ok(v) = u8::from_str_radix(&s[i + 1..i + 3], 16)
        {
            out.push(v);
            i += 3;
        } else if bytes[i] == b'+' {
            out.push(b' ');
            i += 1;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Parses `magnet:?xt=urn:btih:<hash>&tr=<tracker>&dn=<name>`.
/// v2-only magnets (`urn:btmh:`) are rejected explicitly.
pub fn parse_magnet(uri: &str) -> Result<Magnet> {
    let query = uri
        .strip_prefix("magnet:?")
        .ok_or_else(|| SourceError::InvalidSource(format!("not a magnet uri: {uri}")))?;
    let mut info_hash = None;
    let mut trackers = Vec::new();
    let mut display_name = None;
    for pair in query.split('&') {
        let Some((key, value)) = pair.split_once('=') else {
            continue;
        };
        match key {
            "xt" => {
                let value = percent_decode(value);
                if let Some(hash) = value.strip_prefix("urn:btih:") {
                    info_hash = Some(InfoHash::parse(hash)?);
                } else if value.starts_with("urn:btmh:") {
                    return Err(SourceError::InvalidSource(
                        "bittorrent v2 magnets are not supported yet".into(),
                    ));
                }
            }
            "tr" => trackers.push(percent_decode(value)),
            "dn" => display_name = Some(percent_decode(value)),
            _ => {}
        }
    }
    let info_hash =
        info_hash.ok_or_else(|| SourceError::InvalidSource("magnet without urn:btih".into()))?;
    Ok(Magnet {
        info_hash,
        trackers,
        display_name,
    })
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum CandidateKind {
    /// Direct http(s) link (debrid unrestrict result or plain CDN).
    DirectUrl(String),
    Magnet(String),
    InfoHash {
        hash: String,
        #[serde(default)]
        trackers: Vec<String>,
        #[serde(default)]
        file_index: Option<usize>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceCandidate {
    pub kind: CandidateKind,
    /// Video height in pixels, if known (720, 1080, 2160, ...).
    #[serde(default)]
    pub height: Option<u32>,
    #[serde(default)]
    pub size_bytes: Option<u64>,
    /// Swarm seeders, if known. Irrelevant for cached/direct sources.
    #[serde(default)]
    pub seeders: Option<u32>,
    /// A debrid provider already has this torrent cached: instant start.
    #[serde(default)]
    pub cached: bool,
    #[serde(default)]
    pub filename: Option<String>,
}

impl SourceCandidate {
    pub fn direct(url: impl Into<String>) -> Self {
        Self {
            kind: CandidateKind::DirectUrl(url.into()),
            height: None,
            size_bytes: None,
            seeders: None,
            cached: false,
            filename: None,
        }
    }

    pub fn magnet(uri: impl Into<String>) -> Self {
        Self {
            kind: CandidateKind::Magnet(uri.into()),
            height: None,
            size_bytes: None,
            seeders: None,
            cached: false,
            filename: None,
        }
    }
}

/// A validated, playable source.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ResolvedSource {
    Http {
        url: String,
    },
    Torrent {
        info_hash: InfoHash,
        trackers: Vec<String>,
        file_index: Option<usize>,
        display_name: Option<String>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolverPolicy {
    /// Reject candidates taller than this (bandwidth / decoder limits).
    pub max_height: Option<u32>,
    /// Reject uncached torrents with fewer known seeders than this.
    /// Cached torrents and direct URLs are exempt.
    pub min_seeders: u32,
    /// Prefer direct URLs over cached torrents (both start instantly;
    /// direct avoids a debrid round-trip, cached avoids a dead CDN).
    pub prefer_direct: bool,
}

impl Default for ResolverPolicy {
    fn default() -> Self {
        Self {
            max_height: None,
            min_seeders: 1,
            prefer_direct: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RankedCandidate {
    /// Index into the input slice.
    pub index: usize,
    pub score: i64,
    pub resolved: ResolvedSource,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RejectedCandidate {
    pub index: usize,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Ranking {
    /// Best first.
    pub ranked: Vec<RankedCandidate>,
    pub rejected: Vec<RejectedCandidate>,
}

fn validate(candidate: &SourceCandidate, policy: &ResolverPolicy) -> Result<ResolvedSource> {
    if let (Some(height), Some(max)) = (candidate.height, policy.max_height)
        && height > max
    {
        return Err(SourceError::InvalidSource(format!(
            "height {height} exceeds policy max {max}"
        )));
    }
    match &candidate.kind {
        CandidateKind::DirectUrl(url) => {
            validate_http_url(url)?;
            Ok(ResolvedSource::Http { url: url.clone() })
        }
        CandidateKind::Magnet(uri) => {
            let magnet = parse_magnet(uri)?;
            check_seeders(candidate, policy)?;
            Ok(ResolvedSource::Torrent {
                info_hash: magnet.info_hash,
                trackers: magnet.trackers,
                file_index: None,
                display_name: magnet.display_name.or_else(|| candidate.filename.clone()),
            })
        }
        CandidateKind::InfoHash {
            hash,
            trackers,
            file_index,
        } => {
            let info_hash = InfoHash::parse(hash)?;
            check_seeders(candidate, policy)?;
            Ok(ResolvedSource::Torrent {
                info_hash,
                trackers: trackers.clone(),
                file_index: *file_index,
                display_name: candidate.filename.clone(),
            })
        }
    }
}

fn check_seeders(candidate: &SourceCandidate, policy: &ResolverPolicy) -> Result<()> {
    if candidate.cached {
        return Ok(());
    }
    if let Some(seeders) = candidate.seeders
        && seeders < policy.min_seeders
    {
        return Err(SourceError::InvalidSource(format!(
            "{seeders} seeders below policy min {}",
            policy.min_seeders
        )));
    }
    Ok(())
}

/// Deterministic score; higher is better. Documented weights:
/// - instant start: cached torrent / direct URL dominate everything;
/// - then height (capped at 2160 so 8K does not crush a healthy swarm);
/// - then seeders (capped) for uncached torrents.
pub fn score(candidate: &SourceCandidate, policy: &ResolverPolicy) -> i64 {
    let mut score: i64 = 0;
    match &candidate.kind {
        CandidateKind::DirectUrl(_) => {
            score += if policy.prefer_direct { 20_000 } else { 10_000 };
        }
        CandidateKind::Magnet(_) | CandidateKind::InfoHash { .. } => {
            if candidate.cached {
                score += if policy.prefer_direct { 10_000 } else { 20_000 };
            } else {
                score += candidate.seeders.unwrap_or(0).min(500) as i64;
            }
        }
    }
    if let Some(height) = candidate.height {
        score += (height.min(2160) / 10) as i64;
    }
    score
}

/// Validates and ranks all candidates. Never fails as a whole: unusable
/// candidates land in `rejected` with a reason for the UI/log.
pub fn rank(candidates: &[SourceCandidate], policy: &ResolverPolicy) -> Ranking {
    let mut ranking = Ranking::default();
    for (index, candidate) in candidates.iter().enumerate() {
        match validate(candidate, policy) {
            Ok(resolved) => ranking.ranked.push(RankedCandidate {
                index,
                score: score(candidate, policy),
                resolved,
            }),
            Err(err) => ranking.rejected.push(RejectedCandidate {
                index,
                reason: err.to_string(),
            }),
        }
    }
    // Stable sort: equal scores keep input order.
    ranking
        .ranked
        .sort_by(|a, b| b.score.cmp(&a.score).then(a.index.cmp(&b.index)));
    ranking
}

/// Best playable source, or [`SourceError::NoCandidate`].
pub fn resolve(candidates: &[SourceCandidate], policy: &ResolverPolicy) -> Result<ResolvedSource> {
    rank(candidates, policy)
        .ranked
        .into_iter()
        .next()
        .map(|r| r.resolved)
        .ok_or(SourceError::NoCandidate)
}

#[cfg(test)]
mod tests {
    use super::*;

    const HASH_HEX: &str = "0123456789abcdef0123456789abcdef01234567";

    fn torrent(seeders: u32, height: u32, cached: bool) -> SourceCandidate {
        SourceCandidate {
            kind: CandidateKind::InfoHash {
                hash: HASH_HEX.to_string(),
                trackers: vec![],
                file_index: None,
            },
            height: Some(height),
            size_bytes: None,
            seeders: Some(seeders),
            cached,
            filename: None,
        }
    }

    #[test]
    fn info_hash_hex_and_base32_agree() {
        // RFC 4648 test vector style: 20 zero bytes = 32 'A's.
        let zero = InfoHash::parse("AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA").unwrap();
        assert_eq!(zero, InfoHash([0u8; 20]));
        let hex = InfoHash::parse(HASH_HEX).unwrap();
        assert_eq!(hex.to_hex(), HASH_HEX);
        assert_eq!(hex.to_string(), HASH_HEX);
        // Uppercase hex accepted, normalised to lowercase.
        assert_eq!(InfoHash::parse(&HASH_HEX.to_uppercase()).unwrap(), hex);
        assert!(InfoHash::parse("xyz").is_err());
        assert!(InfoHash::parse(&"g".repeat(40)).is_err());
        assert!(InfoHash::parse(&"1".repeat(32)).is_err(), "1 not in base32");
    }

    #[test]
    fn magnet_parsing_trackers_name_and_errors() {
        let uri = format!(
            "magnet:?xt=urn:btih:{HASH_HEX}&dn=Some%20Movie%202026.mkv\
             &tr=udp%3A%2F%2Ftracker.example%3A1337%2Fannounce&tr=https%3A%2F%2Ft2.example%2Fannounce"
        );
        let magnet = parse_magnet(&uri).unwrap();
        assert_eq!(magnet.info_hash.to_hex(), HASH_HEX);
        assert_eq!(magnet.display_name.as_deref(), Some("Some Movie 2026.mkv"));
        assert_eq!(
            magnet.trackers,
            vec![
                "udp://tracker.example:1337/announce".to_string(),
                "https://t2.example/announce".to_string(),
            ]
        );
        assert!(parse_magnet("https://example.com/f").is_err());
        assert!(parse_magnet("magnet:?dn=no-hash").is_err());
        assert!(parse_magnet("magnet:?xt=urn:btmh:1220abcd").is_err());
    }

    #[test]
    fn cached_beats_healthy_swarm_and_direct_policy_flips() {
        let candidates = vec![
            torrent(400, 2160, false),
            torrent(0, 1080, true),
            SourceCandidate {
                height: Some(1080),
                ..SourceCandidate::direct("https://cdn.example/movie.mkv")
            },
        ];
        let ranking = rank(&candidates, &ResolverPolicy::default());
        let order: Vec<usize> = ranking.ranked.iter().map(|r| r.index).collect();
        assert_eq!(order, vec![1, 2, 0], "cached > direct > swarm by default");

        let prefer_direct = ResolverPolicy {
            prefer_direct: true,
            ..ResolverPolicy::default()
        };
        let order: Vec<usize> = rank(&candidates, &prefer_direct)
            .ranked
            .iter()
            .map(|r| r.index)
            .collect();
        assert_eq!(order, vec![2, 1, 0]);
    }

    #[test]
    fn height_then_seeders_within_swarm() {
        let candidates = vec![torrent(500, 720, false), torrent(10, 1080, false)];
        // 720p: 72 + 500 = 572; 1080p: 108 + 10 = 118 -> seeders can win
        // within the swarm tier, height alone does not dominate.
        let ranking = rank(&candidates, &ResolverPolicy::default());
        assert_eq!(ranking.ranked[0].index, 0);
        // Equal seeders: taller wins.
        let candidates = vec![torrent(50, 720, false), torrent(50, 1080, false)];
        assert_eq!(
            rank(&candidates, &ResolverPolicy::default()).ranked[0].index,
            1
        );
    }

    #[test]
    fn policy_filters_and_rejections_are_explained() {
        let policy = ResolverPolicy {
            max_height: Some(1080),
            min_seeders: 5,
            prefer_direct: false,
        };
        let candidates = vec![
            torrent(100, 2160, false),               // too tall
            torrent(2, 1080, false),                 // too few seeders
            torrent(0, 1080, true),                  // cached: seeders exempt
            SourceCandidate::direct("ftp://nope/f"), // bad scheme
            SourceCandidate::magnet("magnet:?dn=x"), // no hash
        ];
        let ranking = rank(&candidates, &policy);
        assert_eq!(ranking.ranked.len(), 1);
        assert_eq!(ranking.ranked[0].index, 2);
        assert_eq!(ranking.rejected.len(), 4);
        let reasons: Vec<&str> = ranking.rejected.iter().map(|r| r.reason.as_str()).collect();
        assert!(reasons[0].contains("height"));
        assert!(reasons[1].contains("seeders"));
        assert_eq!(
            resolve(&candidates, &policy).unwrap(),
            ranking.ranked[0].resolved
        );
    }

    #[test]
    fn resolve_empty_or_all_invalid_is_no_candidate() {
        assert!(matches!(
            resolve(&[], &ResolverPolicy::default()),
            Err(SourceError::NoCandidate)
        ));
        let bad = vec![SourceCandidate::direct(":://")];
        assert!(matches!(
            resolve(&bad, &ResolverPolicy::default()),
            Err(SourceError::NoCandidate)
        ));
    }

    #[test]
    fn ties_break_by_input_order_deterministically() {
        let candidates = vec![torrent(10, 1080, false), torrent(10, 1080, false)];
        let a = rank(&candidates, &ResolverPolicy::default());
        let b = rank(&candidates, &ResolverPolicy::default());
        assert_eq!(a, b);
        assert_eq!(a.ranked[0].index, 0);
        assert_eq!(a.ranked[1].index, 1);
    }

    #[test]
    fn candidate_and_resolved_serde_round_trip() {
        let candidate: SourceCandidate = serde_json::from_value(serde_json::json!({
            "kind": {"InfoHash": {"hash": HASH_HEX, "trackers": [], "file_index": 2}},
            "height": 1080,
            "seeders": 42,
            "cached": true
        }))
        .unwrap();
        assert_eq!(candidate.height, Some(1080));
        assert!(candidate.cached);
        let resolved = resolve(&[candidate], &ResolverPolicy::default()).unwrap();
        let json = serde_json::to_value(&resolved).unwrap();
        assert_eq!(json["Torrent"]["info_hash"], HASH_HEX);
        assert_eq!(json["Torrent"]["file_index"], 2);
        let back: ResolvedSource = serde_json::from_value(json).unwrap();
        assert_eq!(back, resolved);
    }

    #[test]
    fn magnet_candidate_resolves_with_trackers() {
        let uri = format!("magnet:?xt=urn:btih:{HASH_HEX}&tr=udp%3A%2F%2Ft.example%3A80");
        let candidates = vec![SourceCandidate::magnet(uri)];
        match resolve(&candidates, &ResolverPolicy::default()).unwrap() {
            ResolvedSource::Torrent {
                info_hash,
                trackers,
                ..
            } => {
                assert_eq!(info_hash.to_hex(), HASH_HEX);
                assert_eq!(trackers, vec!["udp://t.example:80".to_string()]);
            }
            other => panic!("expected torrent, got {other:?}"),
        }
    }
}
