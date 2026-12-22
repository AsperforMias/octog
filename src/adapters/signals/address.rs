// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Address allow list shared by host names and IP literals (RFC 0229 §3.2).
//!
//! The decision is an allow list, not a deny list: an address is reachable only when it is
//! global unicast and outside the transition, translation and special-purpose ranges.

use std::collections::VecDeque;
use std::future::Future;
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::pin::Pin;
use std::sync::Arc;

/// Result of a name resolution as consumed by the HTTP client.
pub type Addrs = Box<dyn Iterator<Item = SocketAddr> + Send>;

/// Error returned when a resolution is rejected or fails.
pub type ResolveError = Box<dyn std::error::Error + Send + Sync>;

/// Future produced by a resolver.
pub type Resolving = Pin<Box<dyn Future<Output = Result<Addrs, ResolveError>> + Send>>;

/// Lookup of a host name; the production implementation is the system resolver.
pub type Lookup = Arc<
    dyn Fn(&str, u16) -> Pin<Box<dyn Future<Output = io::Result<Vec<IpAddr>>> + Send>>
        + Send
        + Sync,
>;

/// Resolves a host name with the system resolver.
pub async fn system_lookup(host: String, port: u16) -> io::Result<Vec<IpAddr>> {
    let addresses = tokio::net::lookup_host((host, port)).await?;
    Ok(addresses.map(|address| address.ip()).collect())
}

/// Typed rejection of a forbidden address.
///
/// The HTTP boundary walks the error chain for this type (never message text) so a rejected
/// hop is reported as `ForbiddenTarget` instead of a generic transport failure.
#[derive(Debug)]
pub struct ForbiddenAddress;

impl std::fmt::Display for ForbiddenAddress {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("signal source host resolved to a forbidden address")
    }
}

impl std::error::Error for ForbiddenAddress {}

/// Resolves first and then checks **every** returned address; one forbidden address rejects
/// the whole resolution (RFC 0229 §3.2).
///
/// Enforcement point: the HTTP client connects only to the addresses this resolver returns, so
/// there is no validate-then-resolve-again race. An empty answer is a failure, not a pass.
/// The rejected address is never named in the error: it would end up in logs.
#[derive(Clone)]
pub struct ValidatingResolver {
    lookup: Lookup,
}

impl std::fmt::Debug for ValidatingResolver {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ValidatingResolver")
    }
}

impl ValidatingResolver {
    /// Builds the production resolver on top of the system resolver.
    pub fn new() -> Self {
        Self::with_lookup(Arc::new(|host: &str, port| {
            let host = host.to_string();
            Box::pin(system_lookup(host, port))
        }))
    }

    /// Builds a resolver on top of an injected lookup; tests only.
    pub fn with_lookup(lookup: Lookup) -> Self {
        Self { lookup }
    }
}

impl Default for ValidatingResolver {
    fn default() -> Self {
        Self::new()
    }
}

impl reqwest::dns::Resolve for ValidatingResolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let lookup = Arc::clone(&self.lookup);
        Box::pin(async move {
            let name = name.as_str().to_owned();
            let addresses = lookup(&name, 443)
                .await
                .map_err(|error| io::Error::new(error.kind(), "signal source lookup failed"))?;
            if addresses.is_empty() {
                return Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    "signal source host resolved to no address",
                )
                .into());
            }
            let mut allowed = VecDeque::new();
            for address in addresses {
                if !is_allowed_address(address) {
                    return Err(
                        Box::new(ForbiddenAddress) as Box<dyn std::error::Error + Send + Sync>
                    );
                }
                allowed.push_back(SocketAddr::new(address, 443));
            }
            Ok(Box::new(allowed.into_iter()) as reqwest::dns::Addrs)
        })
    }
}

/// Parses an IP-literal host, accepting the bracketed IPv6 spelling of URLs.
pub fn literal_address(host: &str) -> Option<IpAddr> {
    let text = host
        .strip_prefix('[')
        .and_then(|inner| inner.strip_suffix(']'))
        .unwrap_or(host);
    text.parse().ok()
}

/// `true` only for addresses the allow list permits (RFC 0229 §3.2).
pub fn is_allowed_address(address: IpAddr) -> bool {
    match address {
        IpAddr::V4(address) => is_allowed_ipv4(address),
        IpAddr::V6(address) => is_allowed_ipv6(address),
    }
}

fn is_allowed_ipv4(address: Ipv4Addr) -> bool {
    let octets = address.octets();
    !matches!(
        octets,
        [0, ..]                      // unspecified / "this network"
            | [10, ..]
            | [100, 64..=127, ..]     // CGNAT
            | [127, ..]
            | [169, 254, ..]          // link-local, cloud metadata
            | [172, 16..=31, ..]
            | [192, 0, 0, ..]         // IETF protocol assignments
            | [192, 0, 2, ..]         // documentation
            | [192, 88, 99, ..]       // 6to4 relay anycast (deprecated)
            | [192, 168, ..]
            | [198, 18..=19, ..]      // benchmarking
            | [198, 51, 100, ..]      // documentation
            | [203, 0, 113, ..]       // documentation
            | [224..=255, ..] // multicast, reserved, broadcast
    )
}

fn is_allowed_ipv6(address: Ipv6Addr) -> bool {
    let segments = address.segments();
    // Global unicast is 2000::/3; everything else (loopback, unspecified, IPv4-mapped,
    // NAT64, unique local, link-local, multicast) is rejected here.
    if segments[0] & 0xE000 != 0x2000 {
        return false;
    }
    // Transition, translation and special-purpose prefixes inside 2000::/3.
    let teredo_or_ietf = segments[0] == 0x2001 && segments[1] & 0xFE00 == 0; // 2001::/23
    let documentation = segments[0] == 0x2001 && segments[1] == 0x0DB8;
    let six_to_four = segments[0] == 0x2002;
    let documentation_v2 = segments[0] == 0x3FFF && segments[1] & 0xF000 == 0; // 3fff::/20
    !(teredo_or_ietf || documentation || six_to_four || documentation_v2)
}

#[cfg(test)]
mod tests {
    use std::str::FromStr;

    use reqwest::dns::Resolve as _;

    use super::*;

    #[test]
    fn ipv4_allow_list_rejects_every_special_purpose_range() {
        let forbidden = [
            "0.0.0.0",
            "0.1.2.3",
            "10.0.0.1",
            "100.64.0.1",
            "100.127.255.254",
            "127.0.0.1",
            "169.254.169.254",
            "172.16.0.1",
            "172.31.255.255",
            "192.0.0.8",
            "192.0.2.1",
            "192.88.99.1",
            "192.168.1.1",
            "198.18.0.1",
            "198.51.100.1",
            "203.0.113.1",
            "224.0.0.1",
            "255.255.255.255",
        ];
        for text in forbidden {
            let address: Ipv4Addr = text.parse().unwrap();
            assert!(!is_allowed_ipv4(address), "{text} must be forbidden");
        }
        for text in [
            "1.1.1.1",
            "8.8.8.8",
            "100.63.255.255",
            "100.128.0.1",
            "172.15.0.1",
            "172.32.0.1",
            "192.0.1.1",
        ] {
            let address: Ipv4Addr = text.parse().unwrap();
            assert!(is_allowed_ipv4(address), "{text} must be allowed");
        }
    }

    #[test]
    fn ipv6_allow_list_rejects_transition_and_special_ranges() {
        let forbidden = [
            "::",
            "::1",
            "::ffff:169.254.169.254",
            "::ffff:8.8.8.8",
            "64:ff9b::a9fe:a9fe",
            "64:ff9b:1::a9fe:a9fe",
            "2001::1",
            "2001:db8::1",
            "2002:a9fe:a9fe::1",
            "fc00::1",
            "fd00::1",
            "fe80::1",
            "ff02::1",
            "3fff::1",
        ];
        for text in forbidden {
            let address: Ipv6Addr = text.parse().unwrap();
            assert!(!is_allowed_ipv6(address), "{text} must be forbidden");
        }
        for text in [
            "2606:4700::1111",
            "2001:4860:4860::8888",
            "2a00:1450:4001:81b::200e",
        ] {
            address_allowed(text);
        }
    }

    fn address_allowed(text: &str) {
        let address: Ipv6Addr = text.parse().unwrap();
        assert!(is_allowed_ipv6(address), "{text} must be allowed");
    }

    #[tokio::test]
    async fn mixed_resolution_is_rejected_as_a_whole() {
        let resolver = ValidatingResolver::with_lookup(Arc::new(|_, _| {
            Box::pin(async {
                Ok(vec![
                    IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34)),
                    IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1)),
                ])
            })
        }));
        let name = reqwest::dns::Name::from_str("example.com").unwrap();
        let error = match resolver.resolve(name).await {
            Ok(_) => panic!("a mixed answer must be rejected"),
            Err(error) => error,
        };
        assert_eq!(
            error.to_string(),
            "signal source host resolved to a forbidden address"
        );
    }

    #[tokio::test]
    async fn allowed_resolution_and_empty_answer() {
        let resolver = ValidatingResolver::with_lookup(Arc::new(|_, _| {
            Box::pin(async { Ok(vec![IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34))]) })
        }));
        let name = reqwest::dns::Name::from_str("example.com").unwrap();
        let addresses: Vec<SocketAddr> = resolver.resolve(name).await.unwrap().collect();
        assert_eq!(
            addresses,
            vec![SocketAddr::new(
                IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34)),
                443
            )]
        );

        let empty =
            ValidatingResolver::with_lookup(Arc::new(|_, _| Box::pin(async { Ok(Vec::new()) })));
        let name = reqwest::dns::Name::from_str("example.com").unwrap();
        assert!(empty.resolve(name).await.is_err());
    }

    #[test]
    fn literal_parsing_accepts_bracketed_ipv6() {
        assert_eq!(
            literal_address("[64:ff9b::a9fe:a9fe]"),
            Some("64:ff9b::a9fe:a9fe".parse().unwrap())
        );
        assert_eq!(
            literal_address("169.254.169.254"),
            Some("169.254.169.254".parse().unwrap())
        );
        assert_eq!(literal_address("example.com"), None);
    }
}
