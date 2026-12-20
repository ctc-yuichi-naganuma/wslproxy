//! IPv4/IPv6 CIDR filter. Listener-side WSL network calculation remains IPv4,
//! while destination allow-listing accepts both address families.

use std::fmt;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::str::FromStr;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cidr(CidrKind);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CidrKind {
    V4 { base: u32, mask: u32 },
    V6 { base: u128, mask: u128 },
}

impl Cidr {
    pub fn contains(&self, addr: Ipv4Addr) -> bool {
        self.contains_ip(IpAddr::V4(addr))
    }

    pub fn contains_ip(&self, addr: IpAddr) -> bool {
        match (self.0, addr) {
            (CidrKind::V4 { base, mask }, IpAddr::V4(addr)) => u32::from(addr) & mask == base,
            (CidrKind::V6 { base, mask }, IpAddr::V6(addr)) => u128::from(addr) & mask == base,
            _ => false,
        }
    }

    pub fn from_ipv4_prefix(addr: Ipv4Addr, prefix: u8) -> Self {
        let prefix = prefix.min(32);
        let mask = prefix_mask_v4(prefix);
        Cidr(CidrKind::V4 {
            base: u32::from(addr) & mask,
            mask,
        })
    }

    pub fn from_ipv6_prefix(addr: Ipv6Addr, prefix: u8) -> Self {
        let prefix = prefix.min(128);
        let mask = prefix_mask_v6(prefix);
        Cidr(CidrKind::V6 {
            base: u128::from(addr) & mask,
            mask,
        })
    }

    pub fn prefix_len(&self) -> u8 {
        match self.0 {
            CidrKind::V4 { mask, .. } => mask.count_ones() as u8,
            CidrKind::V6 { mask, .. } => mask.count_ones() as u8,
        }
    }

    pub fn contains_cidr(&self, other: &Cidr) -> bool {
        match (self.0, other.0) {
            (
                CidrKind::V4 { base, mask },
                CidrKind::V4 {
                    base: other_base, ..
                },
            ) => self.prefix_len() <= other.prefix_len() && other_base & mask == base,
            (
                CidrKind::V6 { base, mask },
                CidrKind::V6 {
                    base: other_base, ..
                },
            ) => self.prefix_len() <= other.prefix_len() && other_base & mask == base,
            _ => false,
        }
    }
}

fn prefix_mask_v4(prefix: u8) -> u32 {
    if prefix == 0 {
        0
    } else {
        u32::MAX << (32 - prefix)
    }
}
fn prefix_mask_v6(prefix: u8) -> u128 {
    if prefix == 0 {
        0
    } else {
        u128::MAX << (128 - prefix)
    }
}

impl fmt::Display for Cidr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0 {
            CidrKind::V4 { base, .. } => {
                write!(f, "{}/{}", Ipv4Addr::from(base), self.prefix_len())
            }
            CidrKind::V6 { base, .. } => {
                write!(f, "{}/{}", Ipv6Addr::from(base), self.prefix_len())
            }
        }
    }
}

impl FromStr for Cidr {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let (addr_part, prefix_part) = s
            .split_once('/')
            .ok_or_else(|| format!("CIDR には prefix が必要です: {s}"))?;
        let addr: IpAddr = addr_part
            .trim()
            .parse()
            .map_err(|_| format!("不正な IP アドレス: {addr_part}"))?;
        let prefix: u8 = prefix_part
            .trim()
            .parse()
            .map_err(|_| format!("不正な prefix: {prefix_part}"))?;
        match addr {
            IpAddr::V4(addr) if prefix <= 32 => {
                let mask = prefix_mask_v4(prefix);
                Ok(Cidr(CidrKind::V4 {
                    base: u32::from(addr) & mask,
                    mask,
                }))
            }
            IpAddr::V6(addr) if prefix <= 128 => {
                let mask = prefix_mask_v6(prefix);
                Ok(Cidr(CidrKind::V6 {
                    base: u128::from(addr) & mask,
                    mask,
                }))
            }
            IpAddr::V4(_) => Err(format!("IPv4 prefix は 0..=32 の範囲です: {prefix}")),
            IpAddr::V6(_) => Err(format!("IPv6 prefix は 0..=128 の範囲です: {prefix}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn parses_and_matches_v4() {
        let c: Cidr = "172.28.64.0/20".parse().unwrap();
        assert!(c.contains("172.28.64.1".parse().unwrap()));
        assert!(!c.contains("10.0.0.1".parse().unwrap()));
    }
    #[test]
    fn parses_and_matches_v6() {
        let c: Cidr = "2001:db8::/32".parse().unwrap();
        assert!(c.contains_ip("2001:db8::1".parse().unwrap()));
        assert!(!c.contains_ip("2001:db9::1".parse().unwrap()));
        assert!(!c.contains_ip("192.0.2.1".parse().unwrap()));
    }
    #[test]
    fn host_route_matches_single_address() {
        let c: Cidr = "127.0.0.1/32".parse().unwrap();
        assert!(c.contains("127.0.0.1".parse().unwrap()));
        assert!(!c.contains("127.0.0.2".parse().unwrap()));
    }
    #[test]
    fn zero_prefix_matches_all() {
        let c: Cidr = "0.0.0.0/0".parse().unwrap();
        assert!(c.contains("8.8.8.8".parse().unwrap()));
    }
    #[test]
    fn from_ipv4_prefix_and_display() {
        let c = Cidr::from_ipv4_prefix("172.28.64.1".parse().unwrap(), 20);
        assert_eq!(c.to_string(), "172.28.64.0/20");
    }
    #[test]
    fn from_ipv6_prefix_and_display() {
        let c = Cidr::from_ipv6_prefix("2001:db8::1234".parse().unwrap(), 32);
        assert_eq!(c.to_string(), "2001:db8::/32");
        assert!(c.contains_ip("2001:db8::1".parse().unwrap()));
    }
    #[test]
    fn contains_cidr_checks_family() {
        let net: Cidr = "172.28.64.0/20".parse().unwrap();
        assert!(net.contains_cidr(&"172.28.64.0/24".parse().unwrap()));
        assert!(!net.contains_cidr(&"2001:db8::/32".parse().unwrap()));
    }
    #[test]
    fn rejects_bad_input() {
        assert!("notacidr".parse::<Cidr>().is_err());
        assert!("10.0.0.0/33".parse::<Cidr>().is_err());
        assert!("2001:db8::/129".parse::<Cidr>().is_err());
    }
}
