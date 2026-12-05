//! Plan 7.1 / G-11 / D-024: the internal-address verdict has to cover the
//! ranges that alias a loopback/private destination without spelling it out.
//!
//! `::/96` (IPv4-compatible), `64:ff9b::/96` (NAT64) and `2002::/16` (6to4)
//! embed an IPv4 address, so a gateway would dial whatever they carry; the
//! benchmarking range `198.18.0.0/15` is never a real destination; and IPv6
//! documentation/site-local ranges were missing while their IPv4 counterpart
//! was already refused.

use rustscrapling_http::is_internal_address;
use std::net::IpAddr;

fn ip(text: &str) -> IpAddr {
    text.parse().expect("a literal IP address")
}

#[test]
fn ipv4_internal_ranges_are_refused() {
    for address in [
        "127.0.0.1",
        "127.255.255.254",
        "10.0.0.1",
        "172.16.0.1",
        "192.168.1.1",
        "169.254.169.254",
        "100.64.0.1",
        "100.127.255.255",
        "0.0.0.0",
        "0.1.2.3",
        "192.0.0.1",
        "192.0.2.1",
        "198.18.0.0",
        "198.18.0.1",
        "198.19.255.255",
        "203.0.113.9",
        "224.0.0.1",
        "240.0.0.1",
        "255.255.255.255",
    ] {
        assert!(
            is_internal_address(ip(address)),
            "{address} must be internal"
        );
    }
    for address in ["93.184.216.34", "8.8.8.8", "1.1.1.1", "198.20.0.1"] {
        assert!(
            !is_internal_address(ip(address)),
            "{address} must be public"
        );
    }
}

#[test]
fn ipv6_internal_ranges_are_refused() {
    for address in [
        "::",
        "::1",
        // IPv4-compatible `::/96`, including an embedded loopback.
        "::127.0.0.1",
        "::10.0.0.1",
        // IPv4-mapped `::ffff:0:0/96` is strictly rejected under D-042
        // (both private and public embedded IPv4 addresses).
        "::ffff:0:0",
        "::ffff:127.0.0.1",
        "::ffff:10.0.0.1",
        "::ffff:93.184.216.34",
        "::ffff:8.8.8.8",
        // NAT64 `64:ff9b::/96` with an embedded internal IPv4.
        "64:ff9b::7f00:1",
        "64:ff9b::a00:1",
        // 6to4 `2002::/16` with an embedded internal IPv4.
        "2002:7f00:1::",
        "2002:a00:1::",
        "2001:db8::1",
        "2001:db8:ffff::1",
        "fec0::1",
        "fc00::1",
        "fd12:3456:789a::1",
        "fdff:ffff:ffff:ffff:ffff:ffff:ffff:ffff",
        "fe80::1",
        "febf:ffff:ffff:ffff:ffff:ffff:ffff:ffff",
        "ff02::1",
    ] {
        assert!(
            is_internal_address(ip(address)),
            "{address} must be internal"
        );
    }
    for address in [
        "2606:4700:4700::1111",
        "2001:4860:4860::8888",
        // The same prefixes stay usable when the embedded IPv4 is public.
        "64:ff9b::808:808",
        "2002:808:808::",
    ] {
        assert!(
            !is_internal_address(ip(address)),
            "{address} must be public"
        );
    }
}
