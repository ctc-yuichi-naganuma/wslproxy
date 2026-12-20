//! 宛先 IPv4/IPv6 の内部レンジ判定 (SEC-7/8)。
//!
//! loopback / link-local / multicast / broadcast / unspecified / RFC1918 /
//! CGNAT (`100.64.0.0/10`) / IPv6 ULA / embedded IPv4 に加え、Windows ホスト自身の全ローカルアダプタ
//! アドレスを起動時と `network_mode=auto` の再判定時に収集して照合する。

use crate::cidr::Cidr;
use std::collections::HashSet;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::sync::{Arc, OnceLock, RwLock};

/// 内部宛先判定器。起動時に一度構築し、各接続で使い回す。ホスト自 IP 集合は
/// `network_mode=auto` の再判定時に差し替わるため内部可変 (`RwLock`) で保持する。
#[derive(Debug, Clone)]
pub struct InternalDestPolicy {
    /// 内部宛先拒否を有効にするか (`reject_private_destinations`)。
    reject_private: bool,
    /// ホスト自身のローカル IPv4/IPv6 アドレス。再判定時に再収集して差し替える (AC-33)。
    host_addrs: Arc<RwLock<HashSet<IpAddr>>>,
    /// 内部宛先であっても明示的に許可する CIDR (`allow_private_dest_cidrs`)。
    allow_cidrs: Vec<Cidr>,
}

impl InternalDestPolicy {
    pub fn new(reject_private: bool, host_addrs: HashSet<IpAddr>, allow_cidrs: Vec<Cidr>) -> Self {
        Self {
            reject_private,
            host_addrs: Arc::new(RwLock::new(host_addrs)),
            allow_cidrs,
        }
    }

    /// ホストのローカル IPv4/IPv6 アドレスを収集する。列挙失敗を空集合へ縮退させると
    /// host-own GUA を public と誤判定するため、呼び出し側へ明示的に返す。
    pub fn collect_host_addrs() -> Result<HashSet<IpAddr>, String> {
        let mut set = HashSet::new();
        let ifaces = if_addrs::get_if_addrs()
            .map_err(|e| format!("ローカルIPアドレスの列挙に失敗しました: {e}"))?;
        for iface in ifaces {
            set.insert(iface.ip());
        }
        Ok(set)
    }

    /// ホスト自 IP 集合を再収集して差し替える (AC-33)。`network_mode=auto` の
    /// 再判定時に呼び、再判定後に追加されたホスト自 IP も内部宛先として拒否する。
    /// 戻り値は更新後の件数。
    pub fn refresh_host_addrs(&self) -> Result<usize, String> {
        self.refresh_host_addrs_with(Self::collect_host_addrs())
    }

    fn refresh_host_addrs_with(
        &self,
        collected: Result<HashSet<IpAddr>, String>,
    ) -> Result<usize, String> {
        // `?` を write lock より前に置き、失敗時は直前の正常な集合を必ず保持する。
        let fresh = collected?;
        let len = fresh.len();
        let mut guard = self
            .host_addrs
            .write()
            .map_err(|_| "ホストIPアドレス集合の更新ロックが破損しています".to_string())?;
        *guard = fresh;
        Ok(len)
    }

    /// この IP が標準的な内部レンジに属するか (許可リストは考慮しない)。
    pub fn is_internal_range(&self, addr: IpAddr) -> bool {
        let standard_internal = match addr {
            IpAddr::V4(v4) => {
                v4.is_loopback()
                    || v4.is_link_local()
                    || v4.is_multicast()
                    || v4.is_broadcast()
                    || v4.is_unspecified()
                    || v4.is_private()
                    || special_purpose_ranges().iter().any(|c| c.contains(v4))
            }
            IpAddr::V6(v6) => {
                v6.is_loopback()
                    || v6.is_unspecified()
                    || v6.is_multicast()
                    || is_ipv6_unicast_link_local(v6)
                    || is_ipv6_unique_local(v6)
                    || embedded_ipv4(v6)
                        .map(|v4| self.is_internal_range(IpAddr::V4(v4)))
                        .unwrap_or(false)
            }
        };
        standard_internal
            || self
                .host_addrs
                .read()
                .map(|h| h.contains(&addr))
                .unwrap_or(false)
    }

    /// 宛先 IP を許可してよいか。`true` なら connect 可、`false` なら拒否 (403)。
    pub fn is_allowed(&self, addr: IpAddr) -> bool {
        if !self.reject_private {
            return true;
        }
        if !self.is_internal_range(addr) {
            return true;
        }
        // 内部レンジだが、明示許可 CIDR に含まれていれば許可。embedded IPv4 は
        // 元の IPv6 と抽出後の IPv4 の双方で照合し、deny/allow の family を揃える。
        self.allow_cidrs.iter().any(|c| c.contains_ip(addr))
            || match addr {
                IpAddr::V6(v6) => embedded_ipv4(v6)
                    .map(|v4| self.allow_cidrs.iter().any(|c| c.contains(v4)))
                    .unwrap_or(false),
                IpAddr::V4(_) => false,
            }
    }
}

fn is_ipv6_unicast_link_local(addr: Ipv6Addr) -> bool {
    (addr.segments()[0] & 0xffc0) == 0xfe80
}
fn is_ipv6_unique_local(addr: Ipv6Addr) -> bool {
    (addr.segments()[0] & 0xfe00) == 0xfc00
}
/// IPv4-mapped、IPv4-compatible、well-known NAT64、6to4 から埋め込み IPv4 を抽出する。
/// 抽出した IPv4 は通常の SEC-7/8 判定へ再投入する。
fn embedded_ipv4(addr: Ipv6Addr) -> Option<Ipv4Addr> {
    if let Some(v4) = addr.to_ipv4_mapped() {
        return Some(v4);
    }
    let o = addr.octets();
    if o[..12] == [0; 12] || o[..12] == [0x00, 0x64, 0xff, 0x9b, 0, 0, 0, 0, 0, 0, 0, 0] {
        return Some(Ipv4Addr::new(o[12], o[13], o[14], o[15]));
    }
    if o[0] == 0x20 && o[1] == 0x02 {
        return Some(Ipv4Addr::new(o[2], o[3], o[4], o[5]));
    }
    None
}

/// 今回拒否する特殊用途 IPv4 レンジ (SEC-7)。一度だけ構築して使い回す。
/// **`is_internal_range` の IPv4 側で std の判定に無いレンジは全てここに集める** —
/// 手書きの octet 比較を別に置くと、SEC-7 の拒否レンジ一覧が 2 箇所に割れる。
///
/// std の `is_benchmarking`/`is_documentation`/`is_reserved` は unstable feature の
/// ため使わず、自前 `Cidr` で判定する。RFC6890 完全網羅は謳わない (AS112 系は今回見送り)。
fn special_purpose_ranges() -> &'static [Cidr] {
    static RANGES: OnceLock<Vec<Cidr>> = OnceLock::new();
    RANGES.get_or_init(|| {
        [
            // this network。**/8 全体を拒否する** (`is_unspecified` が見る 0.0.0.0 単体は
            // このレンジに包含され、呼び出し側の `is_unspecified()` は冗長な念押し)。
            "0.0.0.0/8",
            // CGNAT 共有アドレス空間 (RFC 6598)。`is_private()` は RFC1918 のみで含まない。
            "100.64.0.0/10",
            "192.0.0.0/24",    // IETF protocol assignments
            "192.0.2.0/24",    // TEST-NET-1
            "198.51.100.0/24", // TEST-NET-2
            "203.0.113.0/24",  // TEST-NET-3
            "198.18.0.0/15",   // benchmarking
            "192.88.99.0/24",  // 6to4 relay anycast (deprecated)
            "240.0.0.0/4",     // reserved / future use (255.255.255.255 は broadcast と重複可)
        ]
        .iter()
        .map(|s| s.parse().expect("static special-purpose cidr"))
        .collect()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn policy(reject: bool, allow: &[&str]) -> InternalDestPolicy {
        InternalDestPolicy::new(
            reject,
            HashSet::new(),
            allow.iter().map(|s| s.parse().unwrap()).collect(),
        )
    }

    #[test]
    fn rejects_standard_internal_ranges() {
        let p = policy(true, &[]);
        assert!(!p.is_allowed("127.0.0.1".parse().unwrap()));
        assert!(!p.is_allowed("10.1.2.3".parse().unwrap()));
        assert!(!p.is_allowed("172.16.0.1".parse().unwrap()));
        assert!(!p.is_allowed("192.168.0.1".parse().unwrap()));
        assert!(!p.is_allowed("169.254.1.1".parse().unwrap()));
        assert!(!p.is_allowed("224.0.0.1".parse().unwrap()));
        assert!(!p.is_allowed("0.0.0.0".parse().unwrap()));
    }

    #[test]
    fn rejects_cgnat_shared_range() {
        // CGNAT 100.64.0.0/10 (SEC-7)。
        let p = policy(true, &[]);
        assert!(!p.is_allowed("100.64.0.1".parse().unwrap()));
        assert!(!p.is_allowed("100.127.255.254".parse().unwrap()));
        // 範囲外 (100.63.x / 100.128.x) はパブリック扱い。
        assert!(p.is_allowed("100.63.255.255".parse().unwrap()));
        assert!(p.is_allowed("100.128.0.1".parse().unwrap()));
    }

    #[test]
    fn refresh_host_addrs_picks_up_new_local_ip() {
        // 起動時は空集合でも、再収集後に追加されたホスト自 IP は拒否される (AC-33)。
        // probe は真に公開な IP を使う (TEST-NET 等の特殊用途は denylist で拒否されるため)。
        let p = InternalDestPolicy::new(true, HashSet::new(), vec![]);
        let probe: Ipv4Addr = "93.184.216.34".parse().unwrap();
        assert!(p.is_allowed(probe.into())); // まだ未収集なのでパブリック扱い。
        // 収集結果を擬似的に差し替える。
        if let Ok(mut g) = p.host_addrs.write() {
            g.insert(probe.into());
        }
        assert!(!p.is_allowed(probe.into())); // 再収集後はホスト自 IP として拒否。
    }

    #[test]
    fn refresh_failure_preserves_last_known_addresses() {
        let retained = "2606:4700:4700::1111".parse::<IpAddr>().unwrap();
        let p = InternalDestPolicy::new(true, HashSet::from([retained]), vec![]);
        assert!(
            p.refresh_host_addrs_with(Err("adapter enumeration failed".into()))
                .is_err()
        );
        assert!(!p.is_allowed(retained));
        assert_eq!(*p.host_addrs.read().unwrap(), HashSet::from([retained]));
    }

    #[test]
    fn allows_public_addresses() {
        let p = policy(true, &[]);
        assert!(p.is_allowed("8.8.8.8".parse().unwrap()));
        assert!(p.is_allowed("93.184.216.34".parse().unwrap()));
    }

    #[test]
    fn rejects_ipv6_internal_and_allows_global() {
        let p = policy(true, &[]);
        for addr in [
            "::1",
            "::",
            "fe80::1",
            "fd00::1",
            "ff02::1",
            "::ffff:127.0.0.1",
            "::10.0.0.1",
            "64:ff9b::a00:1",
            "2002:0a00:0001::",
        ] {
            assert!(!p.is_allowed(addr.parse().unwrap()), "{addr}");
        }
        assert!(p.is_allowed("2606:4700:4700::1111".parse().unwrap()));
    }

    #[test]
    fn embedded_ipv4_allow_cidr_uses_extracted_family() {
        let p = policy(true, &["10.0.0.0/8"]);
        for addr in [
            "::ffff:10.0.0.1",
            "::10.0.0.1",
            "64:ff9b::a00:1",
            "2002:0a00:0001::",
        ] {
            assert!(p.is_allowed(addr.parse().unwrap()), "{addr}");
        }
    }

    #[test]
    fn ipv6_allow_cidr_exception_permits_specific_internal() {
        let p = policy(true, &["fd12:3456::/32"]);
        assert!(p.is_allowed("fd12:3456::1".parse().unwrap()));
        assert!(!p.is_allowed("fd12:789a::1".parse().unwrap()));
    }

    #[test]
    fn allow_cidr_exception_permits_specific_internal() {
        let p = policy(true, &["10.10.0.0/16"]);
        assert!(p.is_allowed("10.10.5.5".parse().unwrap()));
        assert!(!p.is_allowed("10.20.5.5".parse().unwrap()));
    }

    #[test]
    fn disabled_reject_allows_everything() {
        let p = policy(false, &[]);
        assert!(p.is_allowed("127.0.0.1".parse().unwrap()));
        assert!(p.is_allowed("10.0.0.1".parse().unwrap()));
    }

    #[test]
    fn host_self_addresses_are_internal() {
        let mut hosts = HashSet::new();
        // 真に公開な IP をホスト自 IP として登録し、特殊用途 denylist と独立に検証する。
        hosts.insert("8.8.4.4".parse::<IpAddr>().unwrap());
        let p = InternalDestPolicy::new(true, hosts, vec![]);
        // 通常はパブリックでも、ホスト自身の IP なら拒否する。
        assert!(!p.is_allowed("8.8.4.4".parse().unwrap()));
    }

    #[test]
    fn host_self_ipv6_address_is_internal() {
        let mut hosts = HashSet::new();
        hosts.insert("2606:4700:4700::1111".parse::<IpAddr>().unwrap());
        let p = InternalDestPolicy::new(true, hosts, vec![]);
        assert!(!p.is_allowed("2606:4700:4700::1111".parse().unwrap()));
    }

    #[test]
    fn rejects_special_purpose_ranges() {
        // 今回拒否する特殊用途レンジが既定で拒否される (SEC-7)。
        let p = policy(true, &[]);
        assert!(!p.is_allowed("0.0.0.5".parse().unwrap())); // 0.0.0.0/8
        assert!(!p.is_allowed("192.0.0.8".parse().unwrap())); // IETF protocol assignments
        assert!(!p.is_allowed("192.0.2.1".parse().unwrap())); // TEST-NET-1
        assert!(!p.is_allowed("198.51.100.1".parse().unwrap())); // TEST-NET-2
        assert!(!p.is_allowed("203.0.113.1".parse().unwrap())); // TEST-NET-3
        assert!(!p.is_allowed("198.18.0.1".parse().unwrap())); // benchmarking 下端
        assert!(!p.is_allowed("198.19.255.254".parse().unwrap())); // benchmarking 上端 (/15)
        assert!(!p.is_allowed("192.88.99.1".parse().unwrap())); // 6to4 relay anycast
        assert!(!p.is_allowed("240.0.0.1".parse().unwrap())); // reserved / future use
        assert!(!p.is_allowed("255.255.255.255".parse().unwrap())); // broadcast / 240/4
        // 隣接する公開アドレスは許可されること (レンジ境界の誤判定が無いこと)。
        assert!(p.is_allowed("198.17.255.254".parse().unwrap())); // 198.18/15 の直下
        assert!(p.is_allowed("192.88.98.1".parse().unwrap()));
    }

    #[test]
    fn allow_cidr_exception_permits_special_purpose() {
        // 特殊用途レンジも allow_private_dest_cidrs に明示すれば許可される (SEC-8)。
        let p = policy(true, &["198.18.0.0/15"]);
        assert!(p.is_allowed("198.18.0.1".parse().unwrap()));
        // 例外に含まれない別の特殊用途は依然拒否。
        assert!(!p.is_allowed("192.0.2.1".parse().unwrap()));
    }
}
