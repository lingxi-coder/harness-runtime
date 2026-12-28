//! Bash command network declarations. Parsing a declaration does not grant it.
//! A reviewed list is consulted only after the session's deny/allow rules.

use sandbox_runtime::host::{canonicalize_host, is_valid_host};

/// A validated host or wildcard with an optional, exact port.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandDomain {
    host: String,
    port: Option<u16>,
}

/// The refinements reported by the native schema.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DomainError {
    /// Malformed domain, address or port.
    Invalid,
    /// The declared spelling would dial a different canonical host.
    NonCanonical,
    /// An unspecified address or an alternate spelling of an IPv4 destination.
    AddressAlias,
}

impl CommandDomain {
    /// Validate the declaration without resolving or connecting to the host.
    pub fn parse(entry: &str) -> Result<Self, DomainError> {
        use DomainError::{AddressAlias, Invalid, NonCanonical};
        let (host, port) = if entry.ends_with(']') {
            (entry, None)
        } else if let Some((host, port)) = entry.rsplit_once(':') {
            let n = port.parse::<u16>().map_err(|_| Invalid)?;
            if n == 0 || port != n.to_string() {
                return Err(Invalid);
            }
            (host, Some(n))
        } else {
            (entry, None)
        };
        if let Some(ip) = host.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
            let addr = ip.parse::<std::net::Ipv6Addr>().map_err(|_| Invalid)?;
            let canonical = canonicalize_host(ip).ok_or(Invalid)?;
            if !ip.eq_ignore_ascii_case(&canonical) {
                return Err(Invalid);
            }
            // A command grant is for one destination. Require a direct
            // spelling for mapped IPv4 and the two reserved NAT64 prefixes.
            let segments = addr.segments();
            if addr.is_unspecified()
                || addr.to_ipv4_mapped().is_some()
                || segments[..6] == [0x64, 0xff9b, 0, 0, 0, 0]
                || segments[..3] == [0x64, 0xff9b, 1]
            {
                return Err(AddressAlias);
            }
            return Ok(Self {
                host: canonical,
                port,
            });
        }
        let base = host.strip_prefix("*.").unwrap_or(host);
        if base.is_empty()
            || base.starts_with('.')
            || base.ends_with('.')
            || !base
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b'-'))
            || (!base.contains('.') && (base != "localhost" || base != host))
            || (base != host && base.contains(".."))
        {
            return Err(Invalid);
        }
        // Numeric final labels are interpreted as IPv4 by the URL parser.
        // Only an already canonical dotted quad is a valid declaration.
        let last = base.rsplit('.').next().unwrap_or_default();
        if last.bytes().all(|b| b.is_ascii_digit())
            || last
                .strip_prefix("0x")
                .or_else(|| last.strip_prefix("0X"))
                .is_some_and(|hex| hex.bytes().all(|b| b.is_ascii_hexdigit()))
        {
            let addr = base.parse::<std::net::Ipv4Addr>().map_err(|_| Invalid)?;
            if addr.octets()[0] == 0 {
                return Err(AddressAlias);
            }
        }
        if !is_valid_host(base)
            || canonicalize_host(base).is_none_or(|h| !h.eq_ignore_ascii_case(base))
        {
            return Err(NonCanonical);
        }
        Ok(Self {
            host: host.to_ascii_lowercase(),
            port,
        })
    }

    /// Called on an unmatched proxy destination. Session denies take priority.
    #[must_use]
    pub fn matches(&self, host: &str, port: u16) -> bool {
        Self::matches_any(std::slice::from_ref(self), host, port)
    }

    /// Normalize a proxy destination once, regardless of the number of rules.
    #[must_use]
    pub fn matches_any(domains: &[Self], host: &str, port: u16) -> bool {
        if domains.is_empty() || !is_valid_host(host) {
            return false;
        }
        let Some(host) = canonicalize_host(host) else {
            return false;
        };
        let ip = host.parse::<std::net::IpAddr>().is_ok();
        domains.iter().any(|rule| {
            rule.port.is_none_or(|required| required == port)
                && match rule.host.strip_prefix('*') {
                    Some(suffix) => !ip && host.ends_with(suffix),
                    None => host == rule.host,
                }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn declarations_reject_ambiguous_addresses_before_review() {
        for entry in [
            "0.0.0.0",
            "0.1.2.3:80",
            "*.0.0.0.0",
            "[::]",
            "[::ffff:c000:201]:443",
            "[64:ff9b::c000:201]",
            "[64:ff9b:1::1]",
        ] {
            assert_eq!(
                CommandDomain::parse(entry),
                Err(DomainError::AddressAlias),
                "{entry}"
            );
        }
        for entry in [
            "127.1",
            "192.0.2.000",
            "example.1",
            "*.a.0xfeed",
            "[::ffff:192.0.2.1]",
        ] {
            assert_eq!(
                CommandDomain::parse(entry),
                Err(DomainError::Invalid),
                "{entry}"
            );
        }
        for entry in [
            "127.0.0.1",
            "[::1]",
            "[64:ff9b:0:1::1]",
            "docs.1a",
            "test.0xffg",
        ] {
            assert!(CommandDomain::parse(entry).is_ok(), "{entry}");
        }
    }

    #[test]
    fn declarations_match_only_the_requested_destination() {
        let host = CommandDomain::parse("*.EXAMPLE.test:443").unwrap();
        assert!(host.matches("a.example.test", 443));
        assert!(!host.matches("example.test", 443));
        assert!(!host.matches("a.example.test", 80));
        assert!(!host.matches("a.example.test.invalid", 443));
        assert!(CommandDomain::parse("[::1]:8080")
            .unwrap()
            .matches("::1", 8080));
        assert!(!CommandDomain::parse("*.127.0.0.1")
            .unwrap()
            .matches("127.0.0.1", 443));
        for pattern in [
            "",
            "*.com",
            "host",
            "a.b:0",
            "a.b:01",
            "a.b:65536",
            "127.1",
            "a.b.",
            "::1",
            "[0:0:0:0:0:0:0:1]",
            "https://a.b",
            "a.b/",
        ] {
            assert!(CommandDomain::parse(pattern).is_err(), "{pattern}");
        }
    }
}
