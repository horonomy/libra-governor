//! Destination deny-list on the RESOLVED address (ADR-0028 D6), checked at
//! every connect. Pure: no I/O.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

/// Cloud instance-metadata endpoints (IPv4, /32 each). Checked FIRST, before
/// loopback, private-range lifting or any allow flag: nothing the operator
/// configures can make the client talk to one of these. 100.100.100.200 sits
/// inside CGNAT and 192.0.0.192 inside the IETF-reserved /24, so the order
/// matters; the table is the single place to extend.
pub const METADATA_V4: &[([u8; 4], &str)] = &[
    ([169, 254, 169, 254], "AWS, GCP and Azure IMDS"),
    ([169, 254, 170, 2], "AWS ECS task metadata"),
    ([100, 100, 100, 200], "Alibaba Cloud metadata"),
    ([168, 63, 129, 16], "Azure wireserver"),
    ([192, 0, 0, 192], "Oracle Cloud legacy metadata"),
];

/// IPv6 metadata prefixes (/64 each), as their first four 16-bit segments.
pub const METADATA_V6_PREFIX64: &[([u16; 4], &str)] = &[
    (
        [0xfd00, 0x0ec2, 0, 0],
        "AWS IPv6 IMDS (fd00:ec2::/64, incl. ::254)",
    ),
    ([0xfd20, 0x00ce, 0, 0], "GCP IPv6 metadata (fd20:ce::/64)"),
    (
        [0xfd00, 0x00c1, 0, 0],
        "Oracle Cloud IPv6 metadata (fd00:c1::/64)",
    ),
];

/// Cloud instance-metadata endpoints (IPv4, /32 each). Checked FIRST, before
/// loopback, private-range lifting or any allow flag: nothing the operator
/// configures can make the client talk to one of these. 100.100.100.200 sits
/// inside CGNAT and 192.0.0.192 inside the IETF-reserved /24, so the order
/// matters; the table is the single place to extend.
pub const METADATA_V4: &[([u8; 4], &str)] = &[
    ([169, 254, 169, 254], "AWS, GCP and Azure IMDS"),
    ([169, 254, 170, 2], "AWS ECS task metadata"),
    ([100, 100, 100, 200], "Alibaba Cloud metadata"),
    ([168, 63, 129, 16], "Azure wireserver"),
    ([192, 0, 0, 192], "Oracle Cloud legacy metadata"),
];

/// IPv6 metadata prefixes (/64 each), as their first four 16-bit segments.
pub const METADATA_V6_PREFIX64: &[([u16; 4], &str)] = &[
    (
        [0xfd00, 0x0ec2, 0, 0],
        "AWS IPv6 IMDS (fd00:ec2::/64, incl. ::254)",
    ),
    ([0xfd20, 0x00ce, 0, 0], "GCP IPv6 metadata (fd20:ce::/64)"),
    (
        [0xfd00, 0x00c1, 0, 0],
        "Oracle Cloud IPv6 metadata (fd00:c1::/64)",
    ),
];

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
    /// Cloud instance-metadata endpoints. Never allowable, whatever the flags.
    Metadata,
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
        // Metadata endpoints first: no flag, and no range lifting below,
        // can ever allow them (100.100.100.200 sits inside CGNAT).
        if METADATA_V4.iter().any(|(m, _)| *m == o) {
            return Err(DenyReason::Metadata);
        }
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
        // 240.0.0.0/4 (reserved), 192.0.0.0/24 (IETF), 192.88.99.0/24
        // (deprecated 6to4 relay anycast), 198.18.0.0/15 (benchmarking).
        let reserved = o[0] >= 240
            || (o[0] == 192 && o[1] == 0 && o[2] == 0)
            || (o[0] == 192 && o[1] == 88 && o[2] == 99)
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
        let s = a.segments();
        // IPv6 metadata prefixes: first, so no flag and no private-range
        // lifting (they are all inside fc00::/7) can allow them.
        if METADATA_V6_PREFIX64.iter().any(|(p, _)| s[..4] == *p) {
            return Err(DenyReason::Metadata);
        }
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
        // IPv4-mapped ::ffff:a.b.c.d: just that IPv4 address.
        if s[..5] == [0, 0, 0, 0, 0] && s[5] == 0xffff {
            return self.check_v4(embedded_v4(&s[6..]));
        }
        // The rest of ::/96 (IPv4-compatible ::a.b.c.d) is refused whole.
        if s[..6] == [0, 0, 0, 0, 0, 0] {
            return Err(DenyReason::Reserved);
        }
        // SIIT-translated ::ffff:0:a.b.c.d (::ffff:0:0:0/96): check the
        // embedded IPv4, then refuse the translation prefix itself.
        if s[..4] == [0, 0, 0, 0] && s[4] == 0xffff && s[5] == 0 {
            self.check_v4(embedded_v4(&s[6..]))?;
            return Err(DenyReason::Nat64);
        }
        if (s[0] & 0xffc0) == 0xfe80 {
            return Err(DenyReason::LinkLocal);
        }
        // fec0::/10 (deprecated site-local) is private space nothing may reach.
        if (s[0] & 0xffc0) == 0xfec0 {
            return Err(DenyReason::Reserved);
        }
        if (s[0] & 0xfe00) == 0xfc00 {
            return self.private_or(DenyReason::Private);
        }
        if (s[0] & 0xff00) == 0xff00 {
            return Err(DenyReason::Multicast);
        }
        // Documentation: 2001:db8::/32 and 3fff::/20.
        if (s[0] == 0x2001 && s[1] == 0x0db8) || (s[0] == 0x3fff && (s[1] & 0xf000) == 0) {
            return Err(DenyReason::Documentation);
        }
        // 100::/64 discard-only prefix.
        if s[0] == 0x0100 && s[1..4] == [0, 0, 0] {
            return Err(DenyReason::Reserved);
        }
        // NAT64 64:ff9b::/96 and the local-use 64:ff9b:1::/48 (RFC 8215):
        // refused outright; the /96's embedded IPv4 is checked first so the
        // stricter reason wins.
        if s[0] == 0x64 && s[1] == 0xff9b {
            if s[2..6] == [0, 0, 0, 0] {
                self.check_v4(embedded_v4(&s[6..]))?;
            }
            return Err(DenyReason::Nat64);
        }
        // 6to4 2002::/16 embeds the IPv4 in bits 16..48.
        if s[0] == 0x2002 {
            self.check_v4(embedded_v4(&s[1..3]))?;
            return Err(DenyReason::SixToFour);
        }
        // 2001::/23 (IETF protocol assignments: Teredo, ORCHID, ...) is
        // refused whole; Teredo (2001::/32) embeds a bit-inverted client IPv4.
        if s[0] == 0x2001 && s[1] < 0x0200 {
            if s[1] == 0 {
                self.check_v4(embedded_v4(&[!s[6], !s[7]]))?;
                return Err(DenyReason::Teredo);
            }
            return Err(DenyReason::Reserved);
        }
        // ISATAP interface ids (…:0:5efe:a.b.c.d / …:200:5efe:a.b.c.d).
        if (s[4] & !0x0200) == 0 && s[5] == 0x5efe {
            self.check_v4(embedded_v4(&s[6..]))?;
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

    #[test]
    fn metadata_endpoints_are_refused_first_whatever_the_flags() {
        let lax = DestinationPolicy {
            allow_private: true,
            allow_loopback: true,
        };
        for addr in [
            "169.254.169.254",
            "100.100.100.200",
            "fd00:ec2::254",
            "fd00:ec2::1",
            "fd00:ec2:0:0:1:2:3:4",
            "::ffff:169.254.169.254",
            "::ffff:100.100.100.200",
        ] {
            assert!(lax.check_ip(ip(addr)).is_err(), "lax {addr}");
            assert!(STRICT.check_ip(ip(addr)).is_err(), "strict {addr}");
        }
        assert_eq!(
            lax.check_ip(ip("100.100.100.200")),
            Err(DenyReason::Metadata)
        );
        assert_eq!(lax.check_ip(ip("fd00:ec2::254")), Err(DenyReason::Metadata));
        // The rest of CGNAT and fd00::/8 is still liftable by allow_private.
        assert!(lax.check_ip(ip("100.100.100.201")).is_ok());
        assert!(lax.check_ip(ip("fd00:ec3::1")).is_ok());
    }

    #[test]
    fn the_translation_and_transition_prefixes_are_refused() {
        for addr in [
            // SIIT ::ffff:0:a.b.c.d, even around a public IPv4.
            "::ffff:0:8.8.8.8",
            "::ffff:0:10.0.0.1",
            "::ffff:0:127.0.0.1",
            // Local-use NAT64 64:ff9b:1::/48.
            "64:ff9b:1::1",
            "64:ff9b:1:ffff::8.8.8.8",
            // Site-local, discard-only, documentation 3fff::/20.
            "fec0::1",
            "feff::1",
            "100::1",
            "100::ffff",
            "3fff::1",
            "3fff:0fff::1",
            // IETF protocol assignments 2001::/23 beyond Teredo.
            "2001:1::1",
            "2001:10::1",
            "2001:1ff::1",
            // Deprecated 6to4 relay anycast.
            "192.88.99.1",
            // The whole IPv4-compatible ::/96.
            "::8.8.8.8",
            "::2",
            "::ffff:0:0",
        ] {
            assert!(STRICT.check_ip(ip(addr)).is_err(), "strict {addr}");
            assert!(
                DestinationPolicy {
                    allow_private: true,
                    allow_loopback: true
                }
                .check_ip(ip(addr))
                .is_err(),
                "lax {addr}"
            );
        }
        // Just outside those prefixes is ordinary public space.
        for addr in ["2001:200::1", "100:1::1", "3ffe::1", "2a00:1450::1"] {
            assert!(STRICT.check_ip(ip(addr)).is_ok(), "{addr}");
        }
    }

    #[test]
    fn isatap_addresses_have_their_embedded_ipv4_rechecked() {
        for addr in [
            "2606:4700::5efe:10.0.0.1",
            "2606:4700::200:5efe:169.254.169.254",
        ] {
            assert!(STRICT.check_ip(ip(addr)).is_err(), "{addr}");
        }
        assert!(STRICT.check_ip(ip("2606:4700::5efe:8.8.8.8")).is_ok());
        let p = DestinationPolicy {
            allow_private: true,
            allow_loopback: false,
        };
        assert!(p.check_ip(ip("2606:4700::5efe:10.0.0.1")).is_ok());
        assert!(p.check_ip(ip("2606:4700::5efe:169.254.169.254")).is_err());
    }

    fn every_flag_combination() -> [DestinationPolicy; 4] {
        [
            DestinationPolicy {
                allow_private: false,
                allow_loopback: false,
            },
            DestinationPolicy {
                allow_private: true,
                allow_loopback: false,
            },
            DestinationPolicy {
                allow_private: false,
                allow_loopback: true,
            },
            DestinationPolicy {
                allow_private: true,
                allow_loopback: true,
            },
        ]
    }

    #[test]
    fn the_metadata_tables_name_every_required_endpoint() {
        let v4: Vec<[u8; 4]> = METADATA_V4.iter().map(|(a, _)| *a).collect();
        for required in [
            [169, 254, 169, 254],
            [169, 254, 170, 2],
            [100, 100, 100, 200],
            [168, 63, 129, 16],
            [192, 0, 0, 192],
        ] {
            assert!(v4.contains(&required), "{required:?}");
        }
        let v6: Vec<[u16; 4]> = METADATA_V6_PREFIX64.iter().map(|(a, _)| *a).collect();
        for required in [
            [0xfd00, 0x0ec2, 0, 0],
            [0xfd20, 0x00ce, 0, 0],
            [0xfd00, 0x00c1, 0, 0],
        ] {
            assert!(v6.contains(&required), "{required:x?}");
        }
    }

    #[test]
    fn every_metadata_ipv4_entry_is_denied_under_every_flag_combination_and_embedding() {
        for (o, name) in METADATA_V4 {
            let (hi, lo) = (
                (u16::from(o[0]) << 8) | u16::from(o[1]),
                (u16::from(o[2]) << 8) | u16::from(o[3]),
            );
            let v4 = IpAddr::V4(Ipv4Addr::from(*o));
            let embedded = [
                ("v4-mapped", [0, 0, 0, 0, 0, 0xffff, hi, lo]),
                ("NAT64", [0x64, 0xff9b, 0, 0, 0, 0, hi, lo]),
                ("6to4", [0x2002, hi, lo, 0, 0, 0, 0, 1]),
                ("SIIT", [0, 0, 0, 0, 0xffff, 0, hi, lo]),
                ("Teredo", [0x2001, 0, 0, 0, 0, 0, !hi, !lo]),
                ("ISATAP", [0x2606, 0x4700, 0, 0, 0, 0x5efe, hi, lo]),
            ];
            for policy in every_flag_combination() {
                assert_eq!(policy.check_ip(v4), Err(DenyReason::Metadata), "{name}");
                for (form, seg) in embedded {
                    let a = IpAddr::V6(Ipv6Addr::from(seg));
                    assert_eq!(
                        policy.check_ip(a),
                        Err(DenyReason::Metadata),
                        "{name} as {form} with {policy:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn every_metadata_ipv6_prefix_is_denied_under_every_flag_combination() {
        for (prefix, name) in METADATA_V6_PREFIX64 {
            for tail in [
                [0, 0, 0, 0],
                [0, 0, 0, 1],
                [0, 0, 0, 0x254],
                [0xffff, 0xffff, 0xffff, 0xffff],
                [1, 2, 3, 4],
            ] {
                let mut seg = [0u16; 8];
                seg[..4].copy_from_slice(prefix);
                seg[4..].copy_from_slice(&tail);
                let a = IpAddr::V6(Ipv6Addr::from(seg));
                for policy in every_flag_combination() {
                    assert_eq!(
                        policy.check_ip(a),
                        Err(DenyReason::Metadata),
                        "{name} {a} with {policy:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn neighbours_of_the_metadata_entries_are_not_swept_in() {
        let lax = DestinationPolicy {
            allow_private: true,
            allow_loopback: true,
        };
        // Same /24 or /64 neighbours that are not metadata endpoints.
        assert_eq!(lax.check_ip("100.100.100.201".parse().unwrap()), Ok(()));
        assert_eq!(lax.check_ip("fd20:cf::1".parse().unwrap()), Ok(()));
        assert_eq!(lax.check_ip("fd00:c2::1".parse().unwrap()), Ok(()));
        assert_eq!(lax.check_ip("fd00:ec3::1".parse().unwrap()), Ok(()));
        assert_ne!(
            lax.check_ip("168.63.129.17".parse().unwrap()),
            Err(DenyReason::Metadata)
        );
    }
}
