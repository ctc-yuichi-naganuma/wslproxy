//! `network_mode=auto` のモード判定とパラメータ算出 (`docs/spec/network.md`)。
//!
//! 判定源は **`.wslconfig` の `networkingMode`**。NAT のときだけ vEthernet(WSL)
//! アダプタから listen_addr / allow_cidr を算出する。判定は **fail-closed**:
//! 確証が得られない場合は明示設定を促して起動失敗する。
//!
//! > 重要: vEthernet(WSL) アダプタは NAT・Mirrored いずれでも存在しうるため、
//! > **アダプタの有無でモードを判定してはならない** (`docs/spec/network.md`)。アダプタは
//! > 「NAT と判明した後に」接続パラメータを算出する材料としてのみ使う。

use crate::cidr::Cidr;
use crate::config::NetworkMode;
use std::io::ErrorKind;
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};

/// `.wslconfig` から読み取った WSL ネットワーキングモード。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WslNetworkingMode {
    Nat,
    Mirrored,
}

/// `decide` の判定結果。NAT でアダプタ未検出のときは fail-closed にせず待機する。
/// 確証が得られない (読取不可・未対応値・候補複数) ときのみ `Err`。
#[derive(Debug, Clone)]
pub enum Decision {
    /// bind できるパラメータが確定した (Mirrored / NAT 一意)。
    Resolved(AutoDecision),
    /// NAT と判定したが vEthernet(WSL) アダプタが不在。出現まで待機する。
    WaitingForAdapter { networking_mode_raw: String },
}

/// auto 判定の最終結果 (NAT パラメータ算出まで完了したもの)。
#[derive(Debug, Clone)]
pub struct AutoDecision {
    pub mode: NetworkMode,
    pub listen_addr: Ipv4Addr,
    /// 接続元許可。NAT はアダプタネットワーク、Mirrored は loopback (`127.0.0.0/8`)。
    pub allow_cidrs: Vec<Cidr>,
    pub allow_loopback_clients: bool,
    /// 参照した `networkingMode` 値 (ログ用)。ファイル・キー無しは `"(default nat)"`。
    pub networking_mode_raw: String,
    /// 判定中に出す警告 (広すぎる CIDR 等)。
    pub warnings: Vec<String>,
}

/// `%USERPROFILE%\.wslconfig` のパスを返す。`%USERPROFILE%` 未設定なら `None`。
pub fn wslconfig_path() -> Option<PathBuf> {
    std::env::var_os("USERPROFILE").map(|p| PathBuf::from(p).join(".wslconfig"))
}

/// `.wslconfig` の `[wsl2] networkingMode` を読む。
///
/// - `mirrored` (大文字小文字無視) → `Mirrored`
/// - `nat` / キー無し / ファイル無し → `Nat`
/// - 読取不可 / 未対応値 / 解析不能 → `Err` (fail-closed)
///
/// 第 2 戻り値はログ用の生の `networkingMode` 値 (キー無し時は既定表記)。
pub fn read_networking_mode(path: &Path) -> Result<(WslNetworkingMode, String), String> {
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        // ファイル無しは WSL 既定の NAT とみなす。
        Err(e) if e.kind() == ErrorKind::NotFound => {
            return Ok((
                WslNetworkingMode::Nat,
                "(no .wslconfig: default nat)".into(),
            ));
        }
        // それ以外 (権限不足など) は読取不可 = 判定不能 (判定マトリクスの最終行)。
        Err(e) => {
            return Err(format!(
                ".wslconfig を読めません ({}): {e}。network_mode を明示してください",
                path.display()
            ));
        }
    };

    match parse_networking_mode(&text) {
        // キーが無ければ既定の NAT。
        None => Ok((WslNetworkingMode::Nat, "(key absent: default nat)".into())),
        Some(raw) => {
            let lower = raw.to_ascii_lowercase();
            match lower.as_str() {
                "mirrored" => Ok((WslNetworkingMode::Mirrored, raw)),
                "nat" => Ok((WslNetworkingMode::Nat, raw)),
                // virtioproxy などの未対応値は fail-closed。
                _ => Err(format!(
                    "未対応の networkingMode={raw}。network_mode を nat/mirrored で明示してください"
                )),
            }
        }
    }
}

/// `.wslconfig` (INI 風) のテキストから `networkingMode` の値を取り出す。
///
/// `[wsl2]` セクション内のキーのみ採用する。`;` / `#` はコメント。値が無い場合や
/// キーが見つからない場合は `None`。
fn parse_networking_mode(text: &str) -> Option<String> {
    let mut in_wsl2 = false;
    for raw_line in text.lines() {
        let line = strip_inline_comment(raw_line).trim();
        if line.is_empty() {
            continue;
        }
        if let Some(section) = line.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
            in_wsl2 = section.trim().eq_ignore_ascii_case("wsl2");
            continue;
        }
        if !in_wsl2 {
            continue;
        }
        if let Some((key, value)) = line.split_once('=')
            && key.trim().eq_ignore_ascii_case("networkingMode")
        {
            let v = value.trim().trim_matches('"').trim();
            if v.is_empty() {
                return None;
            }
            return Some(v.to_string());
        }
    }
    None
}

/// 行内コメント (`;` / `#`) を除去する。
fn strip_inline_comment(line: &str) -> &str {
    let cut = line.find([';', '#']).unwrap_or(line.len());
    &line[..cut]
}

/// NAT パラメータ算出の候補となる vEthernet(WSL) アダプタ。
#[derive(Debug, Clone)]
pub struct VEthCandidate {
    pub name: String,
    pub ip: Ipv4Addr,
    pub prefixlen: u8,
}

impl VEthCandidate {
    /// このアダプタのネットワークを表す CIDR。
    pub fn network_cidr(&self) -> Cidr {
        Cidr::from_ipv4_prefix(self.ip, self.prefixlen)
    }
}

/// vEthernet(WSL) パターンに一致するアダプタ候補を列挙する。
///
/// 条件: IPv4 unicast・RFC1918・loopback/link-local でない・フレンドリ名が
/// `vEthernet (WSL` で始まる。アドレスを持って列挙される時点で up とみなす
/// (if-addrs は IP の付いたアダプタのみ返す)。
pub fn find_wsl_adapters() -> Vec<VEthCandidate> {
    let ifaces = match if_addrs::get_if_addrs() {
        Ok(v) => v,
        Err(_) => return Vec::new(),
    };
    let mut out = Vec::new();
    for iface in ifaces {
        if !name_matches_wsl(&iface.name) {
            continue;
        }
        if let if_addrs::IfAddr::V4(v4) = iface.addr {
            if v4.ip.is_loopback() || v4.ip.is_link_local() || v4.ip.is_unspecified() {
                continue;
            }
            if !v4.ip.is_private() {
                continue;
            }
            out.push(VEthCandidate {
                name: iface.name,
                ip: v4.ip,
                prefixlen: v4.prefixlen,
            });
        }
    }
    out
}

/// フレンドリ名が WSL の Hyper-V vEthernet パターンか (例: `vEthernet (WSL)` /
/// `vEthernet (WSL (Hyper-V firewall))`)。大文字小文字は無視する。
fn name_matches_wsl(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.starts_with("vethernet (wsl")
}

/// `.wslconfig` を判定源にモードを決め、NAT ならアダプタからパラメータを算出する
/// (`docs/spec/network.md` の判定マトリクス)。adapters は依存性注入のためのパラメータ
/// (テスト容易性のため実アダプタ列挙と分離)。
///
/// NAT でアダプタが**不在 (0 件)** のときは fail-closed にせず
/// `Decision::WaitingForAdapter` を返し、呼び出し側が出現まで待機する。
/// 候補が**複数**で一意に決められない場合のみ `Err` (ambiguous)。
pub fn decide(
    networking_mode: WslNetworkingMode,
    networking_mode_raw: String,
    adapters: &[VEthCandidate],
) -> Result<Decision, String> {
    match networking_mode {
        WslNetworkingMode::Mirrored => Ok(Decision::Resolved(AutoDecision {
            mode: NetworkMode::Mirrored,
            listen_addr: Ipv4Addr::LOCALHOST,
            allow_cidrs: vec!["127.0.0.0/8".parse().expect("static cidr")],
            allow_loopback_clients: true,
            networking_mode_raw,
            warnings: Vec::new(),
        })),
        WslNetworkingMode::Nat => match adapters {
            // 不在 (0 件): 致命終了せず出現まで待機する。
            [] => Ok(Decision::WaitingForAdapter {
                networking_mode_raw,
            }),
            [one] => {
                let cidr = one.network_cidr();
                let mut warnings = Vec::new();
                // 極端に広い CIDR は警告。
                if one.prefixlen < 16 {
                    warnings.push(format!(
                        "auto NAT: allow_cidr={cidr} が広すぎます (/{} < /16)",
                        one.prefixlen
                    ));
                }
                Ok(Decision::Resolved(AutoDecision {
                    mode: NetworkMode::Nat,
                    listen_addr: one.ip,
                    allow_cidrs: vec![cidr],
                    allow_loopback_clients: false,
                    networking_mode_raw,
                    warnings,
                }))
            }
            many => {
                let list = many
                    .iter()
                    .map(|c| format!("{} ({}/{})", c.name, c.ip, c.prefixlen))
                    .collect::<Vec<_>>()
                    .join(", ");
                Err(format!(
                    "network_mode=auto: NAT で vEthernet(WSL) 候補が複数あり一意に決められません \
                     [{list}]。network_mode/listen_addr を明示してください"
                ))
            }
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cand(name: &str, ip: &str, prefix: u8) -> VEthCandidate {
        VEthCandidate {
            name: name.into(),
            ip: ip.parse().unwrap(),
            prefixlen: prefix,
        }
    }

    /// `Decision::Resolved` を取り出す (テスト用)。
    fn resolved(d: Decision) -> AutoDecision {
        match d {
            Decision::Resolved(a) => a,
            Decision::WaitingForAdapter { .. } => {
                panic!("expected Resolved, got WaitingForAdapter")
            }
        }
    }

    #[test]
    fn parses_networking_mode_from_wsl2_section() {
        let t = "[wsl2]\nnetworkingMode=mirrored\nmemory=8GB\n";
        assert_eq!(parse_networking_mode(t).as_deref(), Some("mirrored"));
    }

    #[test]
    fn parses_quoted_and_commented() {
        let t = "[wsl2]\n  networkingMode = \"NAT\"  ; comment\n";
        assert_eq!(parse_networking_mode(t).as_deref(), Some("NAT"));
    }

    #[test]
    fn ignores_key_outside_wsl2() {
        let t = "[other]\nnetworkingMode=mirrored\n";
        assert!(parse_networking_mode(t).is_none());
    }

    #[test]
    fn absent_key_is_none() {
        assert!(parse_networking_mode("[wsl2]\nmemory=8GB\n").is_none());
    }

    #[test]
    fn read_unsupported_value_fails() {
        // virtioproxy は未対応値 → fail-closed。
        let dir = std::env::temp_dir();
        let p = dir.join("wnp-test-wslconfig-virtio.conf");
        std::fs::write(&p, "[wsl2]\nnetworkingMode=virtioproxy\n").unwrap();
        let r = read_networking_mode(&p);
        std::fs::remove_file(&p).ok();
        assert!(r.is_err());
    }

    #[test]
    fn read_missing_file_is_nat() {
        let p = Path::new("Z:\\definitely\\missing\\.wslconfig");
        let (m, _) = read_networking_mode(p).unwrap();
        assert_eq!(m, WslNetworkingMode::Nat);
    }

    #[test]
    fn name_matching() {
        assert!(name_matches_wsl("vEthernet (WSL)"));
        assert!(name_matches_wsl("vEthernet (WSL (Hyper-V firewall))"));
        assert!(!name_matches_wsl("Ethernet"));
        assert!(!name_matches_wsl("vEthernet (Default Switch)"));
    }

    #[test]
    fn mirrored_decides_loopback() {
        let d = resolved(decide(WslNetworkingMode::Mirrored, "mirrored".into(), &[]).unwrap());
        assert_eq!(d.mode, NetworkMode::Mirrored);
        assert_eq!(d.listen_addr, Ipv4Addr::LOCALHOST);
        assert!(d.allow_loopback_clients);
    }

    #[test]
    fn nat_unique_adapter_computes_params() {
        // テスト例: vEthernet(WSL)=172.28.64.1/20。
        let adapters = vec![cand("vEthernet (WSL)", "172.28.64.1", 20)];
        let d = resolved(decide(WslNetworkingMode::Nat, "nat".into(), &adapters).unwrap());
        assert_eq!(d.mode, NetworkMode::Nat);
        assert_eq!(d.listen_addr, "172.28.64.1".parse::<Ipv4Addr>().unwrap());
        // allow_cidr = 172.28.64.0/20 が WSL の NAT IP を含む (AC-27)。
        assert!(d.allow_cidrs[0].contains("172.28.72.31".parse().unwrap()));
        assert!(!d.allow_cidrs[0].contains("172.29.0.1".parse().unwrap()));
    }

    #[test]
    fn nat_no_adapter_waits() {
        // 不在 (0 件) は致命終了せず WaitingForAdapter を返す。
        let d = decide(WslNetworkingMode::Nat, "nat".into(), &[]).unwrap();
        assert!(matches!(d, Decision::WaitingForAdapter { .. }));
    }

    #[test]
    fn nat_multiple_adapters_fail_ambiguous() {
        let adapters = vec![
            cand("vEthernet (WSL)", "172.28.64.1", 20),
            cand("vEthernet (WSL (Hyper-V firewall))", "172.30.0.1", 20),
        ];
        let err = decide(WslNetworkingMode::Nat, "nat".into(), &adapters).unwrap_err();
        assert!(err.contains("複数"));
    }

    #[test]
    fn nat_wide_cidr_warns() {
        let adapters = vec![cand("vEthernet (WSL)", "172.16.0.1", 8)];
        let d = resolved(decide(WslNetworkingMode::Nat, "nat".into(), &adapters).unwrap());
        assert!(!d.warnings.is_empty());
    }
}
