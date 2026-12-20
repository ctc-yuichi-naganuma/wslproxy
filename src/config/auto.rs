use crate::autodetect::{self, AutoDecision, Decision};
use crate::cidr::Cidr;
use std::net::Ipv4Addr;
use std::path::Path;

use super::resolved::{NetParams, NetworkMode};

/// auto の起動時/再判定時パラメータ解決の結果。
///
/// `Resolved` は bind できるパラメータが確定した状態。`Waiting` は NAT と判定したが
/// vEthernet(WSL) アダプタが未検出で、出現まで待機すべき状態。確証が得られない
/// (読取不可・未対応値・候補複数) ときは `Err` で返す (fail-closed)。
#[derive(Debug, Clone)]
pub enum AutoOutcome {
    Resolved {
        params: NetParams,
        warnings: Vec<String>,
    },
    Waiting {
        reason: String,
        warnings: Vec<String>,
    },
}

/// auto の NetParams 解決。`.wslconfig` 判定 → NAT ならアダプタ算出。
/// NAT でアダプタ不在なら `Waiting` を返し、判定不能なら `Err` (fail-closed)。
/// 起動時・再判定時・出現待ちポーリングの全てで使う。
pub fn resolve_auto_netparams(
    wslconfig_path: Option<&Path>,
    explicit_listen_addr: Option<Ipv4Addr>,
    explicit_allow_cidr: Option<Cidr>,
) -> Result<AutoOutcome, String> {
    let path = wslconfig_path
        .ok_or("network_mode=auto: %USERPROFILE% を解決できず .wslconfig を特定できません")?;
    let (mode, raw) = autodetect::read_networking_mode(path)?;
    let adapters = autodetect::find_wsl_adapters();
    let decision = autodetect::decide(mode, raw, &adapters)?;
    outcome_from_decision(decision, explicit_listen_addr, explicit_allow_cidr)
}

/// `Decision` を `AutoOutcome` へ写像する (検出結果注入のためテスト容易性で分離)。
fn outcome_from_decision(
    decision: Decision,
    explicit_listen_addr: Option<Ipv4Addr>,
    explicit_allow_cidr: Option<Cidr>,
) -> Result<AutoOutcome, String> {
    match decision {
        Decision::Resolved(d) => {
            let (params, warnings) =
                apply_auto_overrides(d, explicit_listen_addr, explicit_allow_cidr)?;
            Ok(AutoOutcome::Resolved { params, warnings })
        }
        Decision::WaitingForAdapter {
            networking_mode_raw,
        } => Ok(AutoOutcome::Waiting {
            reason: format!(
                "NAT と判定しましたが vEthernet(WSL) アダプタが未検出です \
                 (networkingMode={networking_mode_raw})。アダプタ出現まで待機します"
            ),
            warnings: Vec::new(),
        }),
    }
}

/// 自動検出結果に明示上書きを適用し検証する。
///
/// auto NAT は通常の CLI > TOML > 検出とは扱いを分ける (FR-C3 例外):
/// - `listen_addr`: **検出値を使い、明示は採用しない** (失効防止)。
/// - `allow_cidr`: 検出網が既定。明示は検出網との積を採り、部分集合のみ尊重する。
///
/// auto Mirrored は loopback 既定で、明示 listen_addr が上書きできる (警告つき)。
fn apply_auto_overrides(
    decision: AutoDecision,
    explicit_listen_addr: Option<Ipv4Addr>,
    explicit_allow_cidr: Option<Cidr>,
) -> Result<(NetParams, Vec<String>), String> {
    let mut warnings = decision.warnings.clone();

    let (listen_addr, allow_cidrs) = match decision.mode {
        NetworkMode::Nat => {
            // listen_addr は検出値固定。明示があっても採用しない (FR-C3 例外)。
            if let Some(a) = explicit_listen_addr
                && a != decision.listen_addr
            {
                warnings.push(format!(
                    "auto NAT: listen_addr 明示 ({a}) は採用しません。検出値 {} を使います \
                     (固定するには network_mode=nat を明示)",
                    decision.listen_addr
                ));
            }
            // 検出網 (NAT の allow_cidrs は単一のアダプタネットワーク)。
            let detected_net = *decision
                .allow_cidrs
                .first()
                .expect("NAT decision には検出網が 1 つある");
            // allow_cidr: 検出網との積。部分集合のみ尊重し、超える/重ならない場合は検出網。
            let allow = match explicit_allow_cidr {
                Some(c) if c == detected_net => vec![detected_net],
                Some(c) if detected_net.contains_cidr(&c) => {
                    warnings.push(format!(
                        "auto NAT: allow_cidr を検出網 {detected_net} 内の部分集合 {c} に絞り込みます"
                    ));
                    vec![c]
                }
                Some(c) => {
                    warnings.push(format!(
                        "auto NAT: allow_cidr 明示 {c} は検出網 {detected_net} を超える/重ならない \
                         ため無視し、検出網を使います (open proxy 防止)"
                    ));
                    vec![detected_net]
                }
                None => vec![detected_net],
            };
            (decision.listen_addr, allow)
        }
        NetworkMode::Mirrored => {
            // listen_addr: 明示が loopback 既定を上書きできる (警告つき)。
            let listen = match explicit_listen_addr {
                Some(a) => {
                    if !a.is_loopback() {
                        warnings.push(format!(
                            "auto Mirrored: loopback 以外 ({a}) に bind します。LAN へ露出しないこと"
                        ));
                    } else if a != decision.listen_addr {
                        warnings.push(format!("auto Mirrored: listen_addr を明示値 {a} で上書き"));
                    }
                    a
                }
                None => decision.listen_addr,
            };
            // allow_cidr: 明示があれば採用し、loopback 許可を維持する。
            let allow = match explicit_allow_cidr {
                Some(c) => {
                    let mut v = vec![c];
                    if decision.allow_loopback_clients {
                        v.push("127.0.0.0/8".parse().expect("static cidr"));
                    }
                    v
                }
                None => decision.allow_cidrs.clone(),
            };
            (listen, allow)
        }
    };

    warnings.push(format!(
        "auto 判定: mode={:?} listen_addr={listen_addr} allow_cidr={} (networkingMode={})",
        decision.mode,
        allow_cidrs
            .iter()
            .map(|c| c.to_string())
            .collect::<Vec<_>>()
            .join(","),
        decision.networking_mode_raw,
    ));

    // SEC-5 検証。0.0.0.0 / IPv6 は parse 段階で排除済み。
    // auto NAT は listen_addr ∈ 検出網 かつ allow_cidr ⊆ 検出網 を要求する
    // (allow_cidr をゲートウェイを含まない部分集合へ絞っても弾かれないように、
    //  明示 nat の listen_addr ∈ allow_cidr とは別ルール)。
    if decision.mode == NetworkMode::Nat {
        let detected_net = *decision.allow_cidrs.first().expect("NAT 検出網");
        if !detected_net.contains(listen_addr) {
            return Err(format!(
                "auto NAT: listen_addr ({listen_addr}) が検出網 ({detected_net}) に含まれていません"
            ));
        }
        for c in &allow_cidrs {
            if !detected_net.contains_cidr(c) {
                return Err(format!(
                    "auto NAT: allow_cidr ({c}) が検出網 ({detected_net}) を超えています"
                ));
            }
        }
    }

    Ok((
        NetParams {
            network_mode: decision.mode,
            listen_addr,
            allow_cidrs,
        },
        warnings,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::autodetect::WslNetworkingMode;

    // --- auto の NetParams 解決 (検出結果注入) ---

    /// `Decision::Resolved` から `AutoDecision` を取り出す (テスト用)。
    fn decided(
        mode: WslNetworkingMode,
        raw: &str,
        adapters: &[autodetect::VEthCandidate],
    ) -> AutoDecision {
        match autodetect::decide(mode, raw.into(), adapters).unwrap() {
            Decision::Resolved(a) => a,
            Decision::WaitingForAdapter { .. } => panic!("expected Resolved"),
        }
    }

    fn nat_adapter() -> Vec<autodetect::VEthCandidate> {
        vec![autodetect::VEthCandidate {
            name: "vEthernet (WSL)".into(),
            ip: "172.28.64.1".parse().unwrap(),
            prefixlen: 20,
        }]
    }

    #[test]
    fn auto_mirrored_decision_binds_loopback() {
        let decision = decided(WslNetworkingMode::Mirrored, "mirrored", &[]);
        let (np, _w) = apply_auto_overrides(decision, None, None).unwrap();
        assert_eq!(np.network_mode, NetworkMode::Mirrored);
        assert_eq!(np.listen_addr, Ipv4Addr::LOCALHOST);
        assert!(np.client_allowed("127.0.0.1".parse().unwrap()));
    }

    #[test]
    fn auto_nat_decision_uses_adapter_params() {
        let decision = decided(WslNetworkingMode::Nat, "nat", &nat_adapter());
        let (np, _w) = apply_auto_overrides(decision, None, None).unwrap();
        assert_eq!(np.listen_addr, "172.28.64.1".parse::<Ipv4Addr>().unwrap());
        assert!(np.client_allowed("172.28.72.31".parse().unwrap()));
    }

    #[test]
    fn auto_nat_ignores_explicit_listen_addr_uses_detected() {
        // auto NAT では明示 listen_addr は採用されず検出値を使う (AC-27)。
        let decision = decided(WslNetworkingMode::Nat, "nat", &nat_adapter());
        let (np, w) =
            apply_auto_overrides(decision, Some("172.28.70.5".parse().unwrap()), None).unwrap();
        assert_eq!(np.listen_addr, "172.28.64.1".parse::<Ipv4Addr>().unwrap());
        assert!(w.iter().any(|m| m.contains("採用しません")));
    }

    #[test]
    fn auto_nat_allow_cidr_subset_is_respected() {
        // 明示 allow_cidr が検出網の部分集合なら絞り込みを尊重する (AC-27)。
        let decision = decided(WslNetworkingMode::Nat, "nat", &nat_adapter());
        let subset: Cidr = "172.28.64.0/24".parse().unwrap();
        let (np, w) = apply_auto_overrides(decision, None, Some(subset)).unwrap();
        assert_eq!(np.allow_cidrs, vec![subset]);
        // listen_addr (検出ゲートウェイ 172.28.64.1) は subset に含まれるが、
        // SEC-5 検証は検出網基準なので、ゲートウェイを外す部分集合でも通る。
        assert!(w.iter().any(|m| m.contains("絞り込み")));
    }

    #[test]
    fn auto_nat_allow_cidr_subset_without_gateway_is_allowed() {
        // ゲートウェイ IP (172.28.64.1) を含まない部分集合でも弾かれない。
        // 172.28.72.0/24 は検出網 172.28.64.0/20 (64〜79) 内だが .64.1 を含まない。
        let decision = decided(WslNetworkingMode::Nat, "nat", &nat_adapter());
        let subset: Cidr = "172.28.72.0/24".parse().unwrap();
        let (np, _w) = apply_auto_overrides(decision, None, Some(subset)).unwrap();
        assert_eq!(np.allow_cidrs, vec![subset]);
        assert!(!np.client_allowed("172.28.64.1".parse().unwrap()));
        assert!(np.client_allowed("172.28.72.5".parse().unwrap()));
        assert_eq!(np.listen_addr, "172.28.64.1".parse::<Ipv4Addr>().unwrap());
    }

    #[test]
    fn auto_nat_no_adapter_maps_to_waiting() {
        // NAT 判定でアダプタ不在は AutoOutcome::Waiting (致命でない)。
        let decision = autodetect::decide(WslNetworkingMode::Nat, "nat".into(), &[]).unwrap();
        match outcome_from_decision(decision, None, None).unwrap() {
            AutoOutcome::Waiting { reason, .. } => assert!(reason.contains("vEthernet")),
            AutoOutcome::Resolved { .. } => panic!("expected Waiting"),
        }
    }

    #[test]
    fn auto_nat_unique_adapter_maps_to_resolved() {
        let decision =
            autodetect::decide(WslNetworkingMode::Nat, "nat".into(), &nat_adapter()).unwrap();
        match outcome_from_decision(decision, None, None).unwrap() {
            AutoOutcome::Resolved { params, .. } => {
                assert_eq!(params.network_mode, NetworkMode::Nat);
                assert_eq!(
                    params.listen_addr,
                    "172.28.64.1".parse::<Ipv4Addr>().unwrap()
                );
            }
            AutoOutcome::Waiting { .. } => panic!("expected Resolved"),
        }
    }

    #[test]
    fn auto_nat_allow_cidr_broader_is_ignored_with_warning() {
        // 検出網を超える明示 allow_cidr は無視して検出網を使う (open proxy 防止)。
        let decision = decided(WslNetworkingMode::Nat, "nat", &nat_adapter());
        let broader: Cidr = "172.28.0.0/16".parse().unwrap();
        let (np, w) = apply_auto_overrides(decision, None, Some(broader)).unwrap();
        assert_eq!(
            np.allow_cidrs,
            vec!["172.28.64.0/20".parse::<Cidr>().unwrap()]
        );
        assert!(w.iter().any(|m| m.contains("超える")));
    }
}
