//! Minimal URL handling for addon endpoints.
//!
//! Deliberately hand-rolled instead of pulling a URL crate: the client only
//! needs `http(s)://host[:port]/path[?query]`, percent-encoding of path
//! segments and extra args, relative redirect resolution, and — critically —
//! a masked rendering that can never contain the configuration secret addons
//! carry in a path segment. [`Url`]'s `Debug` is masked and the raw string
//! is only handed to the transport.

use std::fmt;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use crate::error::{Error, Result};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Scheme {
    Http,
    Https,
}

impl Scheme {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Scheme::Http => "http",
            Scheme::Https => "https",
        }
    }

    pub(crate) fn default_port(self) -> u16 {
        match self {
            Scheme::Http => 80,
            Scheme::Https => 443,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Host {
    Name(String),
    Ip(IpAddr),
}

impl Host {
    /// Host as it appears in an authority (IPv6 bracketed).
    fn authority(&self) -> String {
        match self {
            Host::Name(name) => name.clone(),
            Host::Ip(IpAddr::V4(ip)) => ip.to_string(),
            Host::Ip(IpAddr::V6(ip)) => format!("[{ip}]"),
        }
    }

    /// Bare host for policy checks and error messages (no brackets).
    pub(crate) fn bare(&self) -> String {
        match self {
            Host::Name(name) => name.clone(),
            Host::Ip(ip) => ip.to_string(),
        }
    }
}

/// A URL reduced to `scheme://host[:port]` plus `/…` when a path or query
/// was present. This is the only form allowed in errors, logs and `Debug`.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct MaskedUrl(String);

impl MaskedUrl {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for MaskedUrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl fmt::Debug for MaskedUrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "MaskedUrl({:?})", self.0)
    }
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct Url {
    pub(crate) scheme: Scheme,
    pub(crate) host: Host,
    pub(crate) port: Option<u16>,
    /// Always empty or starting with `/`; never contains a fragment.
    pub(crate) path: String,
    pub(crate) query: Option<String>,
}

impl Url {
    pub(crate) fn parse(input: &str) -> Result<Url> {
        let input = input.trim();
        let (scheme, rest) = if let Some(rest) = strip_scheme(input, "https") {
            (Scheme::Https, rest)
        } else if let Some(rest) = strip_scheme(input, "http") {
            (Scheme::Http, rest)
        } else {
            return Err(invalid("scheme must be http or https"));
        };

        // Fragment is client-side only; drop it before anything else.
        let rest = match rest.split_once('#') {
            Some((before, _)) => before,
            None => rest,
        };
        let (authority, path_query) = match rest.find(['/', '?']) {
            Some(i) => (&rest[..i], &rest[i..]),
            None => (rest, ""),
        };
        if authority.is_empty() {
            return Err(invalid("missing host"));
        }
        if authority.contains('@') {
            // Credentials in the authority are a secret we neither need nor
            // want to store, log or forward.
            return Err(invalid("userinfo is not supported"));
        }
        let (host, port) = parse_authority(authority)?;

        let (path, query) = match path_query.split_once('?') {
            Some((path, query)) => (path.to_owned(), Some(query.to_owned())),
            None => (path_query.to_owned(), None),
        };
        validate_path(&path)?;
        if let Some(query) = &query {
            validate_query(query)?;
        }

        Ok(Url {
            scheme,
            host,
            port,
            path,
            query,
        })
    }

    pub(crate) fn effective_port(&self) -> u16 {
        self.port.unwrap_or_else(|| self.scheme.default_port())
    }

    /// Full URL string. Contains the secret path segment: hand it only to
    /// the transport, never to logs or errors.
    pub(crate) fn as_string(&self) -> String {
        let mut out = format!("{}://{}", self.scheme.as_str(), self.host.authority());
        if let Some(port) = self.port {
            out.push(':');
            out.push_str(&port.to_string());
        }
        if self.path.is_empty() {
            out.push('/');
        } else {
            out.push_str(&self.path);
        }
        if let Some(query) = &self.query {
            out.push('?');
            out.push_str(query);
        }
        out
    }

    pub(crate) fn masked(&self) -> MaskedUrl {
        let mut out = format!("{}://{}", self.scheme.as_str(), self.host.authority());
        if let Some(port) = self.port {
            out.push(':');
            out.push_str(&port.to_string());
        }
        if (!self.path.is_empty() && self.path != "/") || self.query.is_some() {
            out.push_str("/…");
        }
        MaskedUrl(out)
    }

    /// Append already-encoded path segments to this URL's path.
    pub(crate) fn join_segments(&self, segments: &[String]) -> Url {
        let mut path = self.path.trim_end_matches('/').to_owned();
        for segment in segments {
            path.push('/');
            path.push_str(segment);
        }
        Url {
            scheme: self.scheme,
            host: self.host.clone(),
            port: self.port,
            path,
            query: None,
        }
    }

    /// Resolve a redirect `Location` against this URL (RFC 3986 §5.3,
    /// restricted to http/https targets).
    pub(crate) fn resolve_location(&self, location: &str) -> Result<Url> {
        let location = location.trim();
        if location.is_empty() {
            return Err(invalid("empty redirect location"));
        }
        if strip_scheme(location, "https").is_some() || strip_scheme(location, "http").is_some() {
            return Url::parse(location);
        }
        if let Some(rest) = location.strip_prefix("//") {
            return Url::parse(&format!("{}://{rest}", self.scheme.as_str()));
        }
        // Relative reference: inherits scheme and authority.
        let no_fragment = match location.split_once('#') {
            Some((before, _)) => before,
            None => location,
        };
        let (rel_path, query) = match no_fragment.split_once('?') {
            Some((path, query)) => (path, Some(query.to_owned())),
            None => (no_fragment, None),
        };
        let path = if rel_path.is_empty() {
            self.path.clone()
        } else if rel_path.starts_with('/') {
            normalize_dot_segments(rel_path)
        } else {
            // Merge with the base path's directory.
            let dir = match self.path.rfind('/') {
                Some(i) => &self.path[..=i],
                None => "/",
            };
            normalize_dot_segments(&format!("{dir}{rel_path}"))
        };
        validate_path(&path)?;
        if let Some(query) = &query {
            validate_query(query)?;
        }
        Ok(Url {
            scheme: self.scheme,
            host: self.host.clone(),
            port: self.port,
            path,
            query,
        })
    }
}

impl fmt::Debug for Url {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Url({})", self.masked())
    }
}

/// The addon base URL: user input normalized by stripping a trailing
/// `/manifest.json` and trailing slashes. A configuration secret in the path
/// prefix is preserved for requests and masked everywhere else.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct BaseUrl(Url);

impl BaseUrl {
    pub(crate) fn parse(input: &str) -> Result<BaseUrl> {
        let mut url = Url::parse(input)?;
        if url.query.is_some() {
            return Err(invalid(
                "query string is not supported in an addon URL (configuration belongs in the path)",
            ));
        }
        if let Some(stripped) = url.path.strip_suffix("/manifest.json") {
            url.path = stripped.to_owned();
        }
        while url.path.ends_with('/') {
            url.path.pop();
        }
        Ok(BaseUrl(url))
    }

    pub(crate) fn masked(&self) -> MaskedUrl {
        // Even a bare-host base renders with the ellipsis when it carries a
        // path prefix; a root base has nothing to hide.
        self.0.masked()
    }

    pub(crate) fn join_segments(&self, segments: &[String]) -> Url {
        self.0.join_segments(segments)
    }
}

impl fmt::Debug for BaseUrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "BaseUrl({})", self.masked())
    }
}

fn invalid(reason: &'static str) -> Error {
    Error::InvalidUrl { reason }
}

fn strip_scheme<'a>(input: &'a str, scheme: &str) -> Option<&'a str> {
    let (head, rest) = input.split_once("://")?;
    head.eq_ignore_ascii_case(scheme).then_some(rest)
}

fn parse_authority(authority: &str) -> Result<(Host, Option<u16>)> {
    let (host_part, port_part) = if let Some(rest) = authority.strip_prefix('[') {
        let (inside, after) = rest
            .split_once(']')
            .ok_or_else(|| invalid("unterminated IPv6 host"))?;
        let port = match after {
            "" => None,
            _ => Some(
                after
                    .strip_prefix(':')
                    .ok_or_else(|| invalid("unexpected characters after IPv6 host"))?,
            ),
        };
        let ip: Ipv6Addr = inside.parse().map_err(|_| invalid("invalid IPv6 host"))?;
        (Host::Ip(IpAddr::V6(ip)), port)
    } else {
        match authority.rsplit_once(':') {
            Some((host, port)) if !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()) => {
                (parse_host(host)?, Some(port))
            }
            _ if authority.contains(':') => return Err(invalid("invalid port")),
            _ => (parse_host(authority)?, None),
        }
    };
    let port = match port_part {
        None => None,
        Some(raw) => {
            let port: u32 = raw.parse().map_err(|_| invalid("invalid port"))?;
            if port == 0 || port > u16::MAX as u32 {
                return Err(invalid("port out of range"));
            }
            Some(port as u16)
        }
    };
    Ok((host_part, port))
}

fn parse_host(raw: &str) -> Result<Host> {
    if raw.is_empty() {
        return Err(invalid("missing host"));
    }
    if let Ok(ip) = raw.parse::<Ipv4Addr>() {
        return Ok(Host::Ip(IpAddr::V4(ip)));
    }
    // Hostnames: ASCII letters/digits/hyphen/dot/underscore (punycode for
    // IDN). Anything else — percent-escapes included — is rejected rather
    // than guessed at, which also keeps lookalike encodings of `localhost`
    // out.
    let name = raw.trim_end_matches('.').to_ascii_lowercase();
    if name.is_empty()
        || name.len() > 253
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_'))
        || name.starts_with(['.', '-'])
        || name.contains("..")
    {
        return Err(invalid("invalid host"));
    }
    Ok(Host::Name(name))
}

fn validate_path(path: &str) -> Result<()> {
    if path.bytes().any(|b| {
        b <= b' '
            || b == 0x7f
            || b == b'\\'
            || b == b'"'
            || b == b'<'
            || b == b'>'
            || b == b'^'
            || b == b'`'
            || b == b'{'
            || b == b'}'
            || b == b'|'
    }) {
        return Err(invalid("invalid characters in path"));
    }
    validate_percent_escapes(path)
}

fn validate_query(query: &str) -> Result<()> {
    if query.bytes().any(|b| b <= b' ' || b == 0x7f) {
        return Err(invalid("invalid characters in query"));
    }
    validate_percent_escapes(query)
}

fn validate_percent_escapes(s: &str) -> Result<()> {
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let ok = i + 2 < bytes.len()
                && bytes[i + 1].is_ascii_hexdigit()
                && bytes[i + 2].is_ascii_hexdigit();
            if !ok {
                return Err(invalid("invalid percent-escape"));
            }
            i += 3;
        } else {
            i += 1;
        }
    }
    Ok(())
}

fn normalize_dot_segments(path: &str) -> String {
    let mut out: Vec<&str> = Vec::new();
    for segment in path.split('/') {
        match segment {
            "" | "." => {}
            ".." => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    let mut normalized = String::from("/");
    normalized.push_str(&out.join("/"));
    if (path.ends_with('/') || path.ends_with("/.") || path.ends_with("/.."))
        && !normalized.ends_with('/')
    {
        normalized.push('/');
    }
    normalized
}

/// Percent-encode one path segment (a media type, catalog id or content id).
/// `:` stays literal: series ids are `tt1234567:1:2` and addon servers route
/// on the raw colon. `/`, `?`, `#`, `%`, whitespace and controls are encoded.
pub(crate) fn encode_segment(segment: &str) -> String {
    encode(segment, true)
}

/// Percent-encode an extra-arg key or value. Stricter than a path segment:
/// `&`, `=` and `:` are encoded so a value can never break out of its pair.
pub(crate) fn encode_extra_component(component: &str) -> String {
    encode(component, false)
}

fn encode(input: &str, keep_colon: bool) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(input.len());
    for &byte in input.as_bytes() {
        let unreserved = byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~');
        if unreserved || (keep_colon && byte == b':') {
            out.push(byte as char);
        } else {
            out.push('%');
            out.push(HEX[(byte >> 4) as usize] as char);
            out.push(HEX[(byte & 0x0f) as usize] as char);
        }
    }
    out
}

/// Mask an arbitrary URL string (e.g. a stream URL) for display. Falls back
/// to a fully redacted placeholder when it does not parse.
pub(crate) fn mask_url_string(raw: &str) -> String {
    match Url::parse(raw) {
        Ok(url) => url.masked().to_string(),
        Err(_) => "…".to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base_strips_manifest_suffix_and_slashes() {
        let base = BaseUrl::parse("https://addon.example/secret-config/manifest.json").unwrap();
        assert_eq!(
            base.join_segments(&["catalog".into(), "movie".into(), "top.json".into()])
                .as_string(),
            "https://addon.example/secret-config/catalog/movie/top.json"
        );
        let base = BaseUrl::parse("https://addon.example/").unwrap();
        assert_eq!(
            base.join_segments(&["manifest.json".into()]).as_string(),
            "https://addon.example/manifest.json"
        );
    }

    #[test]
    fn masked_never_contains_secret() {
        let base = BaseUrl::parse("https://addon.example:8443/s3cr3t-token").unwrap();
        assert_eq!(base.masked().as_str(), "https://addon.example:8443/…");
        assert!(!format!("{base:?}").contains("s3cr3t"));
        let root = BaseUrl::parse("https://addon.example").unwrap();
        assert_eq!(root.masked().as_str(), "https://addon.example");
    }

    #[test]
    fn rejects_userinfo_query_and_bad_scheme() {
        assert!(BaseUrl::parse("https://user:pass@addon.example").is_err());
        assert!(BaseUrl::parse("https://addon.example/?token=x").is_err());
        assert!(BaseUrl::parse("ftp://addon.example").is_err());
        assert!(BaseUrl::parse("addon.example").is_err());
        assert!(BaseUrl::parse("https://addon.example:99999").is_err());
        assert!(BaseUrl::parse("https://addon.example/%zz").is_err());
    }

    #[test]
    fn segment_encoding_keeps_series_colons() {
        assert_eq!(encode_segment("tt1234567:1:2"), "tt1234567:1:2");
        assert_eq!(encode_segment("a/b?c d"), "a%2Fb%3Fc%20d");
        assert_eq!(encode_extra_component("a&b=c:d"), "a%26b%3Dc%3Ad");
    }

    #[test]
    fn redirect_resolution() {
        let base = Url::parse("https://addon.example/cfg/catalog/movie/top.json").unwrap();
        assert_eq!(
            base.resolve_location("/other.json").unwrap().as_string(),
            "https://addon.example/other.json"
        );
        assert_eq!(
            base.resolve_location("../series/top.json")
                .unwrap()
                .as_string(),
            "https://addon.example/cfg/catalog/series/top.json"
        );
        assert_eq!(
            base.resolve_location("//cdn.example/x.json")
                .unwrap()
                .as_string(),
            "https://cdn.example/x.json"
        );
        assert_eq!(
            base.resolve_location("https://else.example/y.json#frag")
                .unwrap()
                .as_string(),
            "https://else.example/y.json"
        );
    }
}
