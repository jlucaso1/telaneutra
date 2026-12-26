//! SSRF containment for user-supplied addon URLs.
//!
//! Addon URLs are untrusted input: a pasted or synced URL must not turn the
//! player into a client for the LAN, the loopback interface or a cloud
//! metadata endpoint. Every request — including every redirect hop — is
//! checked here before the transport runs:
//!
//! - literal IPs are classified directly, including IPv4-mapped/NAT64 IPv6
//!   and the loose `inet_aton` forms (`2130706433`, `0x7f000001`,
//!   `0177.0.0.1`) that system resolvers happily interpret as loopback;
//! - hostnames are resolved and *every* answer must pass, so a name mixing
//!   a public and a private address (rebinding) is blocked;
//! - `localhost`, `*.localhost`, `*.local`, `*.internal` and the metadata
//!   hostnames are classified without trusting DNS.
//!
//! Metadata, link-local and reserved space are blocked unconditionally — no
//! legitimate addon lives there. Loopback and private space need the
//! explicit opt-ins in [`SsrfPolicy`] (local development addons, LAN
//! self-hosting).
//!
//! Residual risk, stated plainly: the transport re-resolves the hostname
//! when connecting, so a DNS answer that changes between this check and the
//! connect (classic TOCTOU rebinding) is not pinned. Closing that needs
//! connect-to-validated-IP with SNI/Host override, which ureq does not
//! expose; the check still stops the static and mixed-answer cases, which
//! are the ones a pasted URL can carry.

use std::fmt;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, ToSocketAddrs};

use crate::error::{Error, Result};
use crate::url::{Host, Url};

/// Which non-public destinations the user explicitly opted into.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SsrfPolicy {
    /// Allow loopback (`127.0.0.0/8`, `::1`, `localhost`). For addons the
    /// user runs on their own machine.
    pub allow_loopback: bool,
    /// Allow RFC 1918 / ULA / CGNAT space and `*.local` / `*.internal`
    /// names. For self-hosted addons on the LAN.
    pub allow_private: bool,
}

impl SsrfPolicy {
    /// Public internet only. The default.
    pub fn strict() -> Self {
        Self::default()
    }

    /// Loopback and private space allowed; metadata/link-local/reserved
    /// still blocked.
    pub fn allow_local() -> Self {
        SsrfPolicy {
            allow_loopback: true,
            allow_private: true,
        }
    }
}

/// Why a destination was blocked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum SsrfReason {
    /// Cloud metadata endpoint (169.254.169.254, fd00:ec2::254,
    /// metadata.google.internal, …). Never allowed.
    Metadata,
    Loopback,
    Private,
    /// Link-local (169.254.0.0/16, fe80::/10). Never allowed.
    LinkLocal,
    /// Reserved, documentation, multicast, unspecified or broadcast space.
    /// Never allowed.
    Reserved,
}

impl fmt::Display for SsrfReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let text = match self {
            SsrfReason::Metadata => "a cloud metadata endpoint",
            SsrfReason::Loopback => "loopback",
            SsrfReason::Private => "a private address",
            SsrfReason::LinkLocal => "a link-local address",
            SsrfReason::Reserved => "a reserved address",
        };
        f.write_str(text)
    }
}

/// Classification of a single IP address.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IpClass {
    Public,
    Metadata,
    Loopback,
    Private,
    LinkLocal,
    Reserved,
}

pub fn classify_ip(ip: IpAddr) -> IpClass {
    match ip {
        IpAddr::V4(ip) => classify_ipv4(ip),
        IpAddr::V6(ip) => classify_ipv6(ip),
    }
}

fn classify_ipv4(ip: Ipv4Addr) -> IpClass {
    let [a, b, c, d] = ip.octets();
    // Known metadata endpoints first: they sit inside link-local/CGNAT-ish
    // space but deserve their own, unconditionally blocked, class.
    if matches!(
        (a, b, c, d),
        (169, 254, 169, 254) // EC2/GCP/Azure/OpenStack IMDS
        | (169, 254, 170, 2) // ECS task metadata
        | (100, 100, 100, 200) // Alibaba Cloud metadata
    ) {
        return IpClass::Metadata;
    }
    match a {
        0 => IpClass::Reserved,                             // 0.0.0.0/8 "this host"
        10 => IpClass::Private,                             // RFC 1918
        127 => IpClass::Loopback,                           // 127.0.0.0/8
        100 if (64..=127).contains(&b) => IpClass::Private, // CGNAT 100.64/10
        169 if b == 254 => IpClass::LinkLocal,              // 169.254.0.0/16
        172 if (16..=31).contains(&b) => IpClass::Private,
        192 if b == 168 => IpClass::Private,
        192 if b == 0 && c == 0 => IpClass::Reserved, // 192.0.0.0/24
        192 if b == 0 && c == 2 => IpClass::Reserved, // TEST-NET-1
        198 if b == 51 && c == 100 => IpClass::Reserved, // TEST-NET-2
        203 if b == 0 && c == 113 => IpClass::Reserved, // TEST-NET-3
        198 if b == 18 || b == 19 => IpClass::Reserved, // benchmarking
        224..=239 => IpClass::Reserved,               // multicast
        240..=255 => IpClass::Reserved,               // reserved + broadcast
        _ => IpClass::Public,
    }
}

fn classify_ipv6(ip: Ipv6Addr) -> IpClass {
    if ip == Ipv6Addr::LOCALHOST {
        return IpClass::Loopback;
    }
    if ip == Ipv6Addr::UNSPECIFIED {
        return IpClass::Reserved;
    }
    let segments = ip.segments();
    // EC2 IMDS over IPv6.
    if segments == [0xfd00, 0x0ec2, 0, 0, 0, 0, 0, 0x254] {
        return IpClass::Metadata;
    }
    // IPv4-mapped ::ffff:a.b.c.d and NAT64 64:ff9b::a.b.c.d carry an IPv4
    // destination; classify the embedded address, not the wrapper.
    if segments[..5] == [0, 0, 0, 0, 0] && segments[5] == 0xffff {
        return classify_ipv4(embedded_ipv4(segments));
    }
    if segments[..6] == [0x0064, 0xff9b, 0, 0, 0, 0] {
        return classify_ipv4(embedded_ipv4(segments));
    }
    match segments[0] {
        s if (0xfe80..=0xfebf).contains(&s) => IpClass::LinkLocal, // fe80::/10
        s if (0xfc00..=0xfdff).contains(&s) => IpClass::Private,   // fc00::/7 ULA
        s if (0xff00..=0xffff).contains(&s) => IpClass::Reserved,  // multicast
        0x2001 if segments[1] == 0x0db8 => IpClass::Reserved,      // documentation
        0x0100 if segments[1] & 0xffc0 == 0 => IpClass::Reserved,  // discard-only 100::/64
        _ => IpClass::Public,
    }
}

fn embedded_ipv4(segments: [u16; 8]) -> Ipv4Addr {
    Ipv4Addr::new(
        (segments[6] >> 8) as u8,
        (segments[6] & 0xff) as u8,
        (segments[7] >> 8) as u8,
        (segments[7] & 0xff) as u8,
    )
}

/// Check one IP against the policy.
pub fn check_ip(ip: IpAddr, policy: SsrfPolicy) -> std::result::Result<(), SsrfReason> {
    match classify_ip(ip) {
        IpClass::Public => Ok(()),
        IpClass::Loopback if policy.allow_loopback => Ok(()),
        IpClass::Private if policy.allow_private => Ok(()),
        IpClass::Metadata => Err(SsrfReason::Metadata),
        IpClass::Loopback => Err(SsrfReason::Loopback),
        IpClass::Private => Err(SsrfReason::Private),
        IpClass::LinkLocal => Err(SsrfReason::LinkLocal),
        IpClass::Reserved => Err(SsrfReason::Reserved),
    }
}

/// Hostname resolution, injectable so client tests never touch the network.
pub trait Resolver: Send + Sync {
    fn resolve(&self, host: &str, port: u16) -> Result<Vec<IpAddr>>;
}

/// Resolver backed by the system resolver (`getaddrinfo`).
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemResolver;

impl Resolver for SystemResolver {
    fn resolve(&self, host: &str, port: u16) -> Result<Vec<IpAddr>> {
        let addrs = (host, port).to_socket_addrs().map_err(|_| Error::Dns {
            host: host.to_owned(),
        })?;
        let ips: Vec<IpAddr> = addrs.map(|addr| addr.ip()).collect();
        if ips.is_empty() {
            return Err(Error::Dns {
                host: host.to_owned(),
            });
        }
        Ok(ips)
    }
}

/// Validate a request URL's destination against the policy, resolving
/// hostnames through `resolver`.
pub(crate) fn check_url(url: &Url, policy: SsrfPolicy, resolver: &dyn Resolver) -> Result<()> {
    match &url.host {
        Host::Ip(ip) => check_ip(*ip, policy).map_err(|reason| blocked(url, reason)),
        Host::Name(name) => check_hostname(name, url, policy, resolver),
    }
}

fn blocked(url: &Url, reason: SsrfReason) -> Error {
    Error::BlockedBySsrf {
        host: url.host.bare(),
        reason,
    }
}

fn check_hostname(
    name: &str,
    url: &Url,
    policy: SsrfPolicy,
    resolver: &dyn Resolver,
) -> Result<()> {
    // Names with a fixed meaning are classified without asking DNS, which a
    // hostile resolver or hosts entry could lie about.
    if name == "metadata.google.internal" || name == "metadata.google" {
        return Err(blocked(url, SsrfReason::Metadata));
    }
    if name == "localhost" || name.ends_with(".localhost") {
        return if policy.allow_loopback {
            Ok(())
        } else {
            Err(blocked(url, SsrfReason::Loopback))
        };
    }
    if name.ends_with(".local") || name.ends_with(".internal") || name.ends_with(".home.arpa") {
        return if policy.allow_private {
            Ok(())
        } else {
            Err(blocked(url, SsrfReason::Private))
        };
    }
    // Loose IPv4 forms the system resolver would interpret as an address
    // (2130706433, 0x7f000001, 0177.1, …) must be classified as that
    // address, never handed to DNS as a "hostname".
    if let Some(ip) = parse_loose_ipv4(name) {
        return check_ip(IpAddr::V4(ip), policy).map_err(|reason| blocked(url, reason));
    }
    if is_numeric_host(name) {
        // Numeric-looking but not a valid loose address: fail closed instead
        // of letting resolver quirks decide what it means.
        return Err(blocked(url, SsrfReason::Reserved));
    }

    let ips = resolver.resolve(name, url.effective_port())?;
    if ips.is_empty() {
        return Err(Error::Dns {
            host: name.to_owned(),
        });
    }
    for ip in ips {
        check_ip(ip, policy).map_err(|reason| blocked(url, reason))?;
    }
    Ok(())
}

/// True when every label looks like a number (decimal, octal or hex), i.e.
/// the resolver might treat the whole host as an `inet_aton` address.
fn is_numeric_host(name: &str) -> bool {
    name.split('.').all(|label| {
        !label.is_empty()
            && (label.bytes().all(|b| b.is_ascii_digit())
                || label.strip_prefix("0x").is_some_and(|hex| {
                    !hex.is_empty() && hex.bytes().all(|b| b.is_ascii_hexdigit())
                }))
    })
}

/// Parse the `inet_aton` IPv4 forms: 1–4 dot-separated parts in decimal,
/// octal (leading `0`) or hex (`0x`), where the last part fills the
/// remaining bytes. Returns `None` for ordinary hostnames.
fn parse_loose_ipv4(name: &str) -> Option<Ipv4Addr> {
    if !is_numeric_host(name) {
        return None;
    }
    let parts: Vec<u32> = name
        .split('.')
        .map(parse_aton_part)
        .collect::<Option<Vec<_>>>()?;
    if parts.is_empty() || parts.len() > 4 {
        return None;
    }
    let (head, last) = parts.split_at(parts.len() - 1);
    if head.iter().any(|&part| part > 0xff) {
        return None;
    }
    let remaining = 4 - head.len();
    let last = last[0];
    if u64::from(last) >= (1u64 << (8 * remaining)) {
        return None;
    }
    let mut octets = [0u8; 4];
    for (i, &part) in head.iter().enumerate() {
        octets[i] = part as u8;
    }
    for i in 0..remaining {
        let shift = 8 * (remaining - 1 - i);
        octets[head.len() + i] = (last >> shift) as u8;
    }
    Some(Ipv4Addr::from(octets))
}

fn parse_aton_part(part: &str) -> Option<u32> {
    if let Some(hex) = part.strip_prefix("0x") {
        u32::from_str_radix(hex, 16).ok()
    } else if part.len() > 1 && part.starts_with('0') {
        u32::from_str_radix(part, 8).ok()
    } else {
        part.parse().ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    #[test]
    fn metadata_always_blocked() {
        for addr in [
            "169.254.169.254",
            "169.254.170.2",
            "100.100.100.200",
            "fd00:ec2::254",
        ] {
            assert_eq!(
                check_ip(ip(addr), SsrfPolicy::allow_local()),
                Err(SsrfReason::Metadata),
                "{addr}"
            );
        }
    }

    #[test]
    fn loopback_and_private_need_opt_in() {
        assert_eq!(
            check_ip(ip("127.0.0.1"), SsrfPolicy::strict()),
            Err(SsrfReason::Loopback)
        );
        assert_eq!(
            check_ip(ip("::1"), SsrfPolicy::strict()),
            Err(SsrfReason::Loopback)
        );
        assert!(check_ip(ip("127.0.0.1"), SsrfPolicy::allow_local()).is_ok());
        // Loopback opt-in alone does not open the LAN, and vice versa.
        let loopback_only = SsrfPolicy {
            allow_loopback: true,
            allow_private: false,
        };
        assert_eq!(
            check_ip(ip("192.168.1.10"), loopback_only),
            Err(SsrfReason::Private)
        );
        assert_eq!(
            check_ip(ip("10.0.0.5"), SsrfPolicy::strict()),
            Err(SsrfReason::Private)
        );
        assert_eq!(
            check_ip(ip("fd12::1"), SsrfPolicy::strict()),
            Err(SsrfReason::Private)
        );
        assert!(check_ip(ip("8.8.8.8"), SsrfPolicy::strict()).is_ok());
        assert!(check_ip(ip("2606:4700:4700::1111"), SsrfPolicy::strict()).is_ok());
    }

    #[test]
    fn mapped_and_reserved_blocked() {
        assert_eq!(
            check_ip(ip("::ffff:127.0.0.1"), SsrfPolicy::strict()),
            Err(SsrfReason::Loopback)
        );
        assert_eq!(
            check_ip(ip("64:ff9b::a9fe:a9fe"), SsrfPolicy::allow_local()),
            Err(SsrfReason::Metadata)
        );
        assert_eq!(
            check_ip(ip("169.254.1.1"), SsrfPolicy::allow_local()),
            Err(SsrfReason::LinkLocal)
        );
        assert_eq!(
            check_ip(ip("fe80::1"), SsrfPolicy::allow_local()),
            Err(SsrfReason::LinkLocal)
        );
        assert_eq!(
            check_ip(ip("0.0.0.0"), SsrfPolicy::allow_local()),
            Err(SsrfReason::Reserved)
        );
        assert_eq!(
            check_ip(ip("255.255.255.255"), SsrfPolicy::allow_local()),
            Err(SsrfReason::Reserved)
        );
    }

    #[test]
    fn loose_ipv4_forms() {
        assert_eq!(
            parse_loose_ipv4("2130706433"),
            Some(Ipv4Addr::new(127, 0, 0, 1))
        );
        assert_eq!(
            parse_loose_ipv4("0x7f000001"),
            Some(Ipv4Addr::new(127, 0, 0, 1))
        );
        assert_eq!(
            parse_loose_ipv4("0177.0.0.1"),
            Some(Ipv4Addr::new(127, 0, 0, 1))
        );
        assert_eq!(parse_loose_ipv4("127.1"), Some(Ipv4Addr::new(127, 0, 0, 1)));
        assert_eq!(parse_loose_ipv4("addon.example"), None);
        assert_eq!(parse_loose_ipv4("999.999.999.999"), None);
        assert!(is_numeric_host("999.999.999.999"));
    }
}
