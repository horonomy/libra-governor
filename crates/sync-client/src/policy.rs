//! Destination deny-list on the RESOLVED address (ADR-0028 D6), checked at
//! every connect. Pure: no I/O.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

/// Why an address is refused. Carries no address text (nothing to leak).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DenyReason {
    Loopback,
    Unspecified,
    LinkLocal,
    Private,
    Cgnat,
    Multicast,
    Broadcast,
    Reserved,
    Documentation,
    Nat64,
    SixToFour,
    Teredo,
}

impl std::fmt::Display for DenyReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("destination refused")
    }
}

impl std::error::Error for DenyReason {}

/// What the operator allowed. Link-local and metadata ranges are never
/// allowable; `allow_private` lifts only private and CGNAT; `allow_loopback`
/// is the explicit dev flag.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DestinationPolicy {
    pub allow_private: bool,
    pub allow_loopback: bool,
}

impl DestinationPolicy {
    /// Check one address; any IPv4 embedded in an IPv6 address is extracted
    /// and checked against the IPv4 rules too.
    pub fn check_ip(&self, ip: IpAddr) -> Result<(), DenyReason> {
        match ip {
            IpAddr::V4(v4) => self.check_v4(v4),
            IpAddr::V6(v6) => self.check_v6(v6),
        }
    }

    /// Check every resolved address; the first refused one fails the lot, so
    /// a name with one good and one bad answer is never connected to.
    pub fn check_all(&self, addrs: &[SocketAddr]) -> Result<(), DenyReason> {
        if addrs.is_empty() {
            return Err(DenyReason::Reserved);
        }
        addrs.iter().try_for_each(|a| self.check_ip(a.ip()))
    }

    fn check_v4(&self, a: Ipv4Addr) -> Result<(), DenyReason> {
        let o = a.octets();
        if a.is_loopback() {
            return if self.allow_loopback {
                Ok(())
            } else {
                Err(DenyReason::Loopback)
            };
        }
        if a.is_unspecified() || o[0] == 0 {
            return Err(DenyReason::Unspecified);
        }
        if a.is_link_local() {
            return Err(DenyReason::LinkLocal);
        }
        if a.is_private() {
            return self.private_or(DenyReason::Private);
        }
        if o[0] == 100 && (o[1] & 0xc0) == 64 {
            return self.private_or(DenyReason::Cgnat);
        }
        if a.is_multicast() {
            return Err(DenyReason::Multicast);
        }
        if a.is_broadcast() {
            return Err(DenyReason::Broadcast);
        }
        if a.is_documentation() {
            return Err(DenyReason::Documentation);
        }
        // 240.0.0.0/4 (reserved), 192.0.0.0/24 (IETF), 198.18.0.0/15 (benchmarking).
        let reserved = o[0] >= 240
            || (o[0] == 192 && o[1] == 0 && o[2] == 0)
            || (o[0] == 198 && (o[1] & 0xfe) == 18);
        if reserved {
            return Err(DenyReason::Reserved);
        }
        Ok(())
    }

    fn private_or(&self, reason: DenyReason) -> Result<(), DenyReason> {
        if self.allow_private {
            Ok(())
        } else {
            Err(reason)
        }
    }

    fn check_v6(&self, a: Ipv6Addr) -> Result<(), DenyReason> {
        if a.is_loopback() {
            return if self.allow_loopback {
                Ok(())
            } else {
                Err(DenyReason::Loopback)
            };
        }
        if a.is_unspecified() {
            return Err(DenyReason::Unspecified);
        }
        let s = a.segments();
        // IPv4-mapped (::ffff:a.b.c.d) and IPv4-compatible (::a.b.c.d).
        let mapped = s[..5] == [0, 0, 0, 0, 0] && s[5] == 0xffff;
        let compatible = s[..6] == [0, 0, 0, 0, 0, 0];
        if mapped || compatible {
            return self.check_v4(embedded_v4(&s[6..]));
        }
        if (s[0] & 0xffc0) == 0xfe80 {
            return Err(DenyReason::LinkLocal);
        }
        if (s[0] & 0xfe00) == 0xfc00 {
            return self.private_or(DenyReason::Private);
        }
        if (s[0] & 0xff00) == 0xff00 {
            return Err(DenyReason::Multicast);
        }
        if s[0] == 0x2001 && s[1] == 0x0db8 {
            return Err(DenyReason::Documentation);
        }
        // NAT64 64:ff9b::/96: refused outright, and its embedded IPv4 is
        // checked too (the stricter of the two reasons wins).
        if s[0] == 0x64 && s[1] == 0xff9b && s[2..6] == [0, 0, 0, 0] {
            self.check_v4(embedded_v4(&s[6..]))?;
            return Err(DenyReason::Nat64);
        }
        // 6to4 2002::/16 embeds the IPv4 in bits 16..48.
        if s[0] == 0x2002 {
            self.check_v4(embedded_v4(&s[1..3]))?;
            return Err(DenyReason::SixToFour);
        }
        // Teredo 2001::/32 embeds the (bit-inverted) client IPv4 in the low 32 bits.
        if s[0] == 0x2001 && s[1] == 0 {
            let inverted = embedded_v4(&[!s[6], !s[7]]);
            self.check_v4(inverted)?;
            return Err(DenyReason::Teredo);
        }
        Ok(())
    }
}

/// Two 16-bit segments as an IPv4 address.
fn embedded_v4(seg: &[u16]) -> Ipv4Addr {
    Ipv4Addr::new(
        (seg[0] >> 8) as u8,
        (seg[0] & 0xff) as u8,
        (seg[1] >> 8) as u8,
        (seg[1] & 0xff) as u8,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    const STRICT: DestinationPolicy = DestinationPolicy {
        allow_private: false,
        allow_loopback: false,
    };

    #[test]
    fn every_denied_range_is_refused_by_default() {
        let denied = [
            ("127.0.0.1", DenyReason::Loopback),
            ("127.9.9.9", DenyReason::Loopback),
            ("::1", DenyReason::Loopback),
            ("0.0.0.0", DenyReason::Unspecified),
            ("0.1.2.3", DenyReason::Unspecified),
            ("::", DenyReason::Unspecified),
            ("169.254.169.254", DenyReason::LinkLocal),
            ("169.254.0.1", DenyReason::LinkLocal),
            ("fe80::1", DenyReason::LinkLocal),
            ("10.1.2.3", DenyReason::Private),
            ("172.16.0.1", DenyReason::Private),
            ("172.31.255.255", DenyReason::Private),
            ("192.168.1.1", DenyReason::Private),
            ("fc00::1", DenyReason::Private),
            ("fd12:3456::1", DenyReason::Private),
            ("100.64.0.1", DenyReason::Cgnat),
            ("100.127.255.255", DenyReason::Cgnat),
            ("224.0.0.1", DenyReason::Multicast),
            ("ff02::1", DenyReason::Multicast),
            ("255.255.255.255", DenyReason::Broadcast),
            ("240.0.0.1", DenyReason::Reserved),
            ("192.0.0.8", DenyReason::Reserved),
            ("198.18.0.1", DenyReason::Reserved),
            ("192.0.2.1", DenyReason::Documentation),
            ("198.51.100.1", DenyReason::Documentation),
            ("203.0.113.1", DenyReason::Documentation),
            ("2001:db8::1", DenyReason::Documentation),
            ("64:ff9b::8.8.8.8", DenyReason::Nat64),
            ("2002:0808:0808::1", DenyReason::SixToFour),
            ("2001:0:4136:e378:8000:63bf:f7f7:f7f7", DenyReason::Teredo),
        ];
        for (addr, want) in denied {
            assert_eq!(STRICT.check_ip(ip(addr)), Err(want), "{addr}");
        }
    }

    #[test]
    fn embedded_ipv4_is_extracted_and_checked() {
        for addr in [
            "::ffff:127.0.0.1",
            "::ffff:10.0.0.1",
            "::ffff:169.254.169.254",
            "::127.0.0.1",
            "::10.0.0.1",
            "::169.254.169.254",
            "64:ff9b::169.254.169.254",
            "64:ff9b::10.0.0.1",
            "2002:a9fe:a9fe::1",
            "2002:0a00:0001::1",
        ] {
            assert!(STRICT.check_ip(ip(addr)).is_err(), "{addr}");
        }
        // A mapped public address is just that public address.
        assert!(STRICT.check_ip(ip("::ffff:8.8.8.8")).is_ok());
    }

    #[test]
    fn a_public_address_is_allowed() {
        for addr in [
            "8.8.8.8",
            "1.1.1.1",
            "93.184.216.34",
            "2606:4700:4700::1111",
        ] {
            assert!(STRICT.check_ip(ip(addr)).is_ok(), "{addr}");
        }
    }

    #[test]
    fn allow_private_lifts_only_private_and_cgnat() {
        let p = DestinationPolicy {
            allow_private: true,
            allow_loopback: false,
        };
        for addr in [
            "10.0.0.1",
            "192.168.0.1",
            "172.20.0.1",
            "100.64.0.1",
            "fd00::1",
            "::ffff:10.0.0.1",
        ] {
            assert!(p.check_ip(ip(addr)).is_ok(), "{addr}");
        }
        // Never allowable, whatever the flags.
        for addr in [
            "169.254.169.254",
            "fe80::1",
            "::ffff:169.254.169.254",
            "127.0.0.1",
            "224.0.0.1",
            "2001:db8::1",
        ] {
            assert!(p.check_ip(ip(addr)).is_err(), "{addr}");
        }
    }

    #[test]
    fn the_loopback_dev_flag_allows_loopback_only() {
        let p = DestinationPolicy {
            allow_private: false,
            allow_loopback: true,
        };
        assert!(p.check_ip(ip("127.0.0.1")).is_ok());
        assert!(p.check_ip(ip("::1")).is_ok());
        assert!(p.check_ip(ip("::ffff:127.0.0.1")).is_ok());
        assert!(p.check_ip(ip("10.0.0.1")).is_err());
        assert!(p.check_ip(ip("169.254.169.254")).is_err());
    }

    #[test]
    fn one_bad_answer_refuses_the_whole_set_and_an_empty_set_is_refused() {
        let ok: SocketAddr = "8.8.8.8:443".parse().unwrap();
        let bad: SocketAddr = "169.254.169.254:443".parse().unwrap();
        assert!(STRICT.check_all(&[ok]).is_ok());
        assert_eq!(STRICT.check_all(&[ok, bad]), Err(DenyReason::LinkLocal));
        assert!(STRICT.check_all(&[]).is_err());
    }

    #[test]
    fn the_refusal_text_never_contains_an_address() {
        let msg = DenyReason::LinkLocal.to_string();
        assert!(!msg.contains("169"));
    }
}
