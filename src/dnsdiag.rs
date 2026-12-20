//! DNS 環境スナップショット (SPEC FR-L8)。
//!
//! `dns_error` 急増時に「Windows がどの DNS 環境で名前解決していたか」を後から推定するための
//! 診断情報を `dns.context.snapshot` event の `fields` として組み立てる。wslproxy は OS resolver
//! (`lookup_host`) を使うため per-query の問い合わせ先 DNS サーバは取得できず、本モジュールは
//! アダプタ単位の環境スナップショット (best-effort) に徹する。取得失敗でも常駐は継続する
//! (`adapters_error` に理由を残す)。
//!
//! 記録粒度: アダプタ名 / 状態 / IPv4 metric / DNS サーバ / connection suffix / NRPT 有無まで。
//! 接続ログが既に全宛先 host を記録するのと同粒度で、出力先はローカルのログファイルに限る (SEC)。

use crate::logging::EventFields;
use std::hash::{Hash, Hasher};

/// アダプタ 1 枚分のスナップショット。`fields.adapters[]` の 1 要素になる。
#[derive(Debug, Hash)]
struct AdapterSnapshot {
    name: String,
    /// `up` / `down` 等 (OperStatus)。現状 up のみ列挙するが、将来の緩和に備え値として持つ。
    state: &'static str,
    /// IPv4 interface metric (経路優先度の推定材料)。取得不能は 0。
    ipv4_metric: u32,
    dns_servers: Vec<String>,
    suffix: String,
}

/// `dns.context.snapshot` の `fields` を組み立てる。
///
/// - `adapters`: up 状態 (loopback 除く) のアダプタごとの name/state/ipv4_metric/dns_servers/suffix
/// - `nrpt_present`: NRPT ポリシーの best-effort レジストリ判定 (GPO / ローカルの両置き場)
/// - `resolver`: 固定 `"windows_os"` (OS resolver 利用の制約を明示)
/// - `context_id`: 内容 (adapters + nrpt) の決定的ハッシュ hex。同一環境の重複判別用
/// - `adapters_error`: 列挙失敗時のみ。理由文字列 (このとき `adapters` は空配列)
pub fn snapshot_fields() -> EventFields {
    let (adapters, adapters_error) = match enumerate_adapters() {
        Ok(a) => (a, None),
        Err(e) => (Vec::new(), Some(e)),
    };
    let nrpt_present = nrpt_present();

    // 決定的ハッシュ (DefaultHasher::new は固定鍵 SipHash)。プロセス/再起動を跨いで同一環境なら
    // 同じ id になり、snapshot の重複 (変化なし) を目視で判別できる。
    let mut hasher = std::hash::DefaultHasher::new();
    adapters.hash(&mut hasher);
    nrpt_present.hash(&mut hasher);
    let context_id = format!("{:016x}", hasher.finish());

    let adapters_json: Vec<serde_json::Value> = adapters
        .iter()
        .map(|a| {
            serde_json::json!({
                "name": a.name,
                "state": a.state,
                "ipv4_metric": a.ipv4_metric,
                "dns_servers": a.dns_servers,
                "suffix": a.suffix,
            })
        })
        .collect();

    let mut fields = EventFields::new()
        .with("adapters", adapters_json)
        .with("nrpt_present", nrpt_present)
        .with("resolver", "windows_os")
        .with("context_id", context_id);
    if let Some(e) = adapters_error {
        fields = fields.with("adapters_error", e);
    }
    fields
}

/// up 状態 (loopback 除く) のアダプタを列挙する。
#[cfg(windows)]
fn enumerate_adapters() -> Result<Vec<AdapterSnapshot>, String> {
    use windows_sys::Win32::Foundation::{ERROR_BUFFER_OVERFLOW, ERROR_SUCCESS};
    use windows_sys::Win32::NetworkManagement::IpHelper::{
        GAA_FLAG_SKIP_ANYCAST, GAA_FLAG_SKIP_MULTICAST, GAA_FLAG_SKIP_UNICAST,
        GetAdaptersAddresses, IP_ADAPTER_ADDRESSES_LH,
    };
    use windows_sys::Win32::Networking::WinSock::{
        AF_INET, AF_INET6, AF_UNSPEC, SOCKADDR_IN, SOCKADDR_IN6,
    };

    // IF_TYPE_SOFTWARE_LOOPBACK (IANA ifType 24)。127.0.0.1 は DNS 環境の推定に寄与しない。
    const IF_TYPE_SOFTWARE_LOOPBACK: u32 = 24;
    // Ndis::IfOperStatusUp (=1)。この定数 1 つのために feature Win32_NetworkManagement_Ndis を
    // 増やさずローカル定義する (RFC 2863 の ifOperStatus up)。
    const IF_OPER_STATUS_UP: i32 = 1;

    // 必要サイズ問い合わせ → 確保 → 本取得 (公式パターン)。並行変化で足りなくなる稀ケースに
    // 備え数回リトライする。
    let flags = GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST | GAA_FLAG_SKIP_UNICAST;
    let mut size: u32 = 0;
    // SAFETY: buffer=null + size=0 は「必要サイズを size へ返す」契約 (ERROR_BUFFER_OVERFLOW)。
    let rc = unsafe {
        GetAdaptersAddresses(
            AF_UNSPEC as u32,
            flags,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut size,
        )
    };
    if rc != ERROR_BUFFER_OVERFLOW && rc != ERROR_SUCCESS {
        return Err(format!("GetAdaptersAddresses サイズ取得失敗: code {rc}"));
    }
    let mut buf: Vec<u8> = Vec::new();
    for _ in 0..4 {
        buf.resize(size.max(1024) as usize, 0);
        // SAFETY: buf は size バイト以上を確保済み。IP_ADAPTER_ADDRESSES_LH のリンクリストが
        // buf 内に書かれる (buf 生存中のみ参照する)。
        let rc = unsafe {
            GetAdaptersAddresses(
                AF_UNSPEC as u32,
                flags,
                std::ptr::null_mut(),
                buf.as_mut_ptr() as *mut IP_ADAPTER_ADDRESSES_LH,
                &mut size,
            )
        };
        match rc {
            ERROR_SUCCESS => {
                let mut out = Vec::new();
                let mut cur = buf.as_ptr() as *const IP_ADAPTER_ADDRESSES_LH;
                while !cur.is_null() {
                    // SAFETY: cur は GetAdaptersAddresses が構築したリスト内ノード。
                    let a = unsafe { &*cur };
                    if a.OperStatus == IF_OPER_STATUS_UP && a.IfType != IF_TYPE_SOFTWARE_LOOPBACK {
                        let mut dns_servers = Vec::new();
                        let mut d = a.FirstDnsServerAddress;
                        while !d.is_null() {
                            // SAFETY: DNS サーバリストも同一 buf 内のノード。
                            let ds = unsafe { &*d };
                            let sa = ds.Address.lpSockaddr;
                            if !sa.is_null() {
                                // SAFETY: sa_family に応じた実体へ再解釈する (WinSock の契約)。
                                let family = unsafe { (*sa).sa_family };
                                if family == AF_INET {
                                    let v4 = unsafe { &*(sa as *const SOCKADDR_IN) };
                                    // SAFETY: IN_ADDR は union だが全 variant が同一 4 バイト。
                                    let o = unsafe { v4.sin_addr.S_un.S_addr }.to_ne_bytes();
                                    dns_servers.push(
                                        std::net::Ipv4Addr::new(o[0], o[1], o[2], o[3]).to_string(),
                                    );
                                } else if family == AF_INET6 {
                                    let v6 = unsafe { &*(sa as *const SOCKADDR_IN6) };
                                    // SAFETY: IN6_ADDR の Byte variant は 16 バイト配列。
                                    let b = unsafe { v6.sin6_addr.u.Byte };
                                    dns_servers.push(std::net::Ipv6Addr::from(b).to_string());
                                }
                            }
                            d = ds.Next;
                        }
                        out.push(AdapterSnapshot {
                            name: pwstr_to_string(a.FriendlyName),
                            state: "up",
                            ipv4_metric: a.Ipv4Metric,
                            dns_servers,
                            suffix: pwstr_to_string(a.DnsSuffix),
                        });
                    }
                    cur = a.Next;
                }
                // 出力順を安定させる (context_id のハッシュを列挙順に依存させない)。
                out.sort_by(|x, y| x.name.cmp(&y.name));
                return Ok(out);
            }
            ERROR_BUFFER_OVERFLOW => continue, // size が更新済み。確保し直して再試行。
            rc => return Err(format!("GetAdaptersAddresses 失敗: code {rc}")),
        }
    }
    Err("GetAdaptersAddresses が収束しませんでした (並行変化)".to_string())
}

/// NUL 終端 UTF-16 (PWSTR) を String へ (null は空文字)。
#[cfg(windows)]
fn pwstr_to_string(p: *const u16) -> String {
    if p.is_null() {
        return String::new();
    }
    // SAFETY: PWSTR は NUL 終端の有効領域 (GetAdaptersAddresses の buf 内)。
    let mut len = 0usize;
    unsafe {
        while *p.add(len) != 0 {
            len += 1;
        }
        String::from_utf16_lossy(std::slice::from_raw_parts(p, len))
    }
}

/// NRPT ポリシー有無の best-effort 判定。GPO 由来 (`Policies\...\DnsPolicyConfig`) と
/// ローカル (`Dnscache\Parameters\DnsPolicyConfig`) のどちらかにサブキーがあれば true。
/// 開けない (キー不在含む) は false (診断用の推定材料なので fail-soft)。
#[cfg(windows)]
fn nrpt_present() -> bool {
    const PATHS: [&str; 2] = [
        r"SOFTWARE\Policies\Microsoft\Windows NT\DNSClient\DnsPolicyConfig",
        r"SYSTEM\CurrentControlSet\Services\Dnscache\Parameters\DnsPolicyConfig",
    ];
    PATHS.iter().any(|p| registry_has_subkey(p))
}

/// HKLM 配下 `path` が開け、サブキーを 1 つ以上持つか。
#[cfg(windows)]
fn registry_has_subkey(path: &str) -> bool {
    use windows_sys::Win32::Foundation::ERROR_SUCCESS;
    use windows_sys::Win32::System::Registry::{
        HKEY, HKEY_LOCAL_MACHINE, KEY_READ, RegCloseKey, RegOpenKeyExW, RegQueryInfoKeyW,
    };
    let wide: Vec<u16> = path.encode_utf16().chain(std::iter::once(0)).collect();
    let mut key: HKEY = std::ptr::null_mut();
    // SAFETY: wide は NUL 終端。key は成功時のみ有効になり、直後に必ず close する。
    let rc = unsafe { RegOpenKeyExW(HKEY_LOCAL_MACHINE, wide.as_ptr(), 0, KEY_READ, &mut key) };
    if rc != ERROR_SUCCESS {
        return false;
    }
    let mut subkeys: u32 = 0;
    // SAFETY: key は open 済み。サブキー数のみ問い合わせる (他引数は null 可)。
    let rc = unsafe {
        RegQueryInfoKeyW(
            key,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut subkeys,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    // SAFETY: open 成功した key を必ず閉じる。
    unsafe { RegCloseKey(key) };
    rc == ERROR_SUCCESS && subkeys > 0
}

/// 非 Windows ビルド用スタブ (アダプタ列挙は Windows 専用機能)。
#[cfg(not(windows))]
fn enumerate_adapters() -> Result<Vec<AdapterSnapshot>, String> {
    Err("windows 以外ではアダプタ列挙は未対応です".to_string())
}

#[cfg(not(windows))]
fn nrpt_present() -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshot_fields_builds_without_panicking() {
        // 実機のアダプタ構成に依存しない範囲の不変を固定する: 必須キーが揃い、resolver は
        // 固定値、context_id は 16 桁 hex。adapters の中身は環境依存なので数・値は問わない。
        let fields = snapshot_fields();
        assert_eq!(
            fields.get("resolver").and_then(|v| v.as_str()),
            Some("windows_os")
        );
        assert!(fields.get("adapters").is_some_and(|v| v.is_array()));
        assert!(fields.get("nrpt_present").is_some_and(|v| v.is_boolean()));
        let id = fields
            .get("context_id")
            .and_then(|v| v.as_str())
            .map(str::to_string)
            .expect("context_id");
        assert_eq!(id.len(), 16);
        assert!(id.chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    #[cfg(windows)]
    fn snapshot_context_id_is_deterministic() {
        // 同一環境での連続取得は同じ context_id (決定的ハッシュ)。ネットワーク変化と競合した
        // 稀な失敗はあり得るが、通常のテスト実行では安定する。
        let a = snapshot_fields();
        let b = snapshot_fields();
        assert_eq!(a.get("context_id").cloned(), b.get("context_id").cloned());
    }
}
