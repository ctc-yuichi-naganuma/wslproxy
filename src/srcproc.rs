//! 接続元プロセスの best-effort 特定。
//!
//! `header_read_error` (0 バイト受信のまま即 RST) のような「無言で切られた接続」は `dest` /
//! `ua` を原理的に記録できず、発信元の特定に毎回相関分析が必要になる。接続元がホスト発
//! (peer が 172.28.64.1 / 127.0.0.1 等の自ホストアドレス) なら、`GetExtendedTcpTable`
//! (iphlpapi, TCP_TABLE_OWNER_PID_ALL) で送信元ポートから所有 PID / プロセス名を取得できる。
//! ヘッダ不要なのでこの種の接続にこそ効く。実測では Windows Update Delivery
//! Optimization のバーストに加え、Chromium 系 (Claude Desktop / chrome / msedgewebview2) の
//! proxy preconnect をほぼ全件解決できた。
//!
//! **負荷設計 (実測に基づく)**: `GetExtendedTcpTable` 1 回 = 中央値 1.4ms / p95 5.5ms
//! (735 エントリのホスト)。ナイーブな毎 accept 同期呼び出しを避けるため、
//! ① accept ループでは呼ばず per-connection タスク側で解決する、② テーブルは TTL 付き
//! スナップショットで共有しバースト中の多数の接続が 1 回の取得を共有する (取得は
//! `spawn_blocking`)、③ PID → プロセス名 (`QueryFullProcessImageNameW`) は PID 単位で
//! キャッシュする、④ peer IP が自ホストアドレスのときだけ引く (WSL ゲスト発のソケットは
//! VM 内 Linux カーネルが所有し Windows のテーブルに載らないため、事前判別してスキップする)。
//!
//! **制約 (SPEC FR-L1 の `src_process`)**: best-effort。即 RST された接続は参照時点で
//! テーブルから消えている場合があり、取れなければ `None` (= 接続ログ `null`)。TIME_WAIT 行は
//! 所有 PID が 0 (System Idle) に付け替わるため pid=0 は「取れなかった」扱いにする
//! (`System Idle` を記録しない)。

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::time::Instant;

/// TCP テーブルスナップショットの共有 TTL。バースト中の接続群が 1 回の取得を共有する
/// (設計値 200–500ms の中庸)。
const SNAPSHOT_TTL: Duration = Duration::from_millis(300);
/// lookup ミス時の再取得を許す最小スナップショット年齢。スナップショットより後に確立した
/// 接続は載っていないため、ミス時はスナップショットがこの年齢に達するまで**待ってから** 1 回
/// だけ取り直して再検索する (待ちの間に他タスクが取得した結果は共有する)。これにより持続
/// バースト中でも再取得レートは最大 1/floor 回/秒に束ねられ、かつ生存している接続はほぼ確実に
/// 解決される (待たずに `None` へ落とすと、直前の取得から floor 以内に確立した接続が全て
/// 未帰属になる — スモーク実測で連続 curl の一部が null になった)。resolve 開始後に取得した
/// スナップショットでもミスする接続は本物の不在 (即 RST で行が消えた等) として `None`。
const MISS_REFRESH_FLOOR: Duration = Duration::from_millis(100);
/// 自ホストアドレス集合 (if-addrs 列挙) のキャッシュ TTL。アダプタ構成の変化は低頻度。
const LOCAL_ADDRS_TTL: Duration = Duration::from_secs(10);
/// PID → プロセス名キャッシュの TTL。PID 再利用による誤帰属の窓をこの長さに抑える。
const NAME_CACHE_TTL: Duration = Duration::from_secs(10);
/// PID → プロセス名キャッシュの掃除を始めるエントリ数。システム全体のプロセス数程度で
/// 十分大きく、hot path で毎回 retain しない。
const NAME_CACHE_SWEEP_LEN: usize = 512;

/// (local IPv4, local port) → 所有 PID。pid=0 の行 (TIME_WAIT で System Idle へ付け替え) は
/// 取得側 (`os::fetch_tcp_table`) で除外済み。
type TcpTable = HashMap<(Ipv4Addr, u16), u32>;
type TableFetch = dyn Fn() -> Option<TcpTable> + Send + Sync;
type NameFetch = dyn Fn(u32) -> Option<String> + Send + Sync;
type AddrsFetch = dyn Fn() -> Option<Vec<Ipv4Addr>> + Send + Sync;

/// TTL 付き TCP テーブルスナップショット。
struct Snapshot {
    taken: Instant,
    table: Arc<TcpTable>,
}

/// PID → プロセス名キャッシュのエントリ。取得失敗 (`None`) もキャッシュし、開けない PID への
/// `OpenProcess` 連打を避ける。
struct NameEntry {
    taken: Instant,
    name: Option<Arc<str>>,
}

/// 接続元プロセスの resolver。`proxy::Shared` が保持し、per-connection タスクが
/// accept 直後 (ヘッダ読取前) に [`SrcProcResolver::resolve`] を呼ぶ。
///
/// 取得系 (TCP テーブル / プロセス名 / 自ホストアドレス) は注入可能な closure で持ち、
/// TTL・refresh-on-miss・キャッシュのポリシーを OS 呼び出しなしで決定論テストできる
/// (`connect_candidates` の seam と同方針)。本番配線は [`SrcProcResolver::new`]。
pub struct SrcProcResolver {
    table_fetch: Arc<TableFetch>,
    name_fetch: Arc<NameFetch>,
    addrs_fetch: Arc<AddrsFetch>,
    snapshot: Mutex<Option<Snapshot>>,
    /// テーブル再取得の直列化 (同時ミスでの重複 `GetExtendedTcpTable` を 1 回に併合する)。
    refresh: tokio::sync::Mutex<()>,
    names: Mutex<HashMap<u32, NameEntry>>,
    local_addrs: Mutex<Option<(Instant, Arc<[Ipv4Addr]>)>>,
}

impl SrcProcResolver {
    /// 本番配線 (OS 実装)。非 Windows ではテーブル / プロセス名の取得が常に `None` のため、
    /// `resolve` は常に `None` を返す (呼び出し側の分岐は不要)。
    pub fn new() -> Self {
        SrcProcResolver::with_fetchers(
            Arc::new(os::fetch_tcp_table),
            Arc::new(os::process_name),
            Arc::new(os::host_v4_addrs),
        )
    }

    fn with_fetchers(
        table_fetch: Arc<TableFetch>,
        name_fetch: Arc<NameFetch>,
        addrs_fetch: Arc<AddrsFetch>,
    ) -> Self {
        SrcProcResolver {
            table_fetch,
            name_fetch,
            addrs_fetch,
            snapshot: Mutex::new(None),
            refresh: tokio::sync::Mutex::new(()),
            names: Mutex::new(HashMap::new()),
            local_addrs: Mutex::new(None),
        }
    }

    /// peer (接続元) の所有プロセス名を best-effort で解決する。
    ///
    /// 3 値の意味論 (FR-L1。実測に基づく):
    /// - peer が自ホストアドレスで行が見つかった → `Some(プロセス名)` (実行イメージ basename)
    /// - peer が自ホストアドレスだが行が消えていた (即 RST 等) / 名前を取得できない → `None`
    /// - peer がそれ以外 (WSL ゲスト等。テーブルに載らない) → lookup せず `None`
    pub(crate) async fn resolve(&self, peer: SocketAddr) -> Option<String> {
        let IpAddr::V4(ip) = peer.ip() else {
            // IPv6 接続元は proxy がフィルタで拒否するためここへは来ない (防御)。
            return None;
        };
        if !self.is_host_addr(ip) {
            return None;
        }
        let pid = self.lookup_pid(ip, peer.port()).await?;
        self.process_name(pid).map(|n| n.to_string())
    }

    /// `ip` が自ホストのアドレス (loopback または自アダプタの IPv4) か。アダプタ列挙は
    /// TTL キャッシュし、列挙失敗時は直前の集合を保持する (空集合への置換はしない)。
    fn is_host_addr(&self, ip: Ipv4Addr) -> bool {
        if ip.is_loopback() {
            return true;
        }
        let mut guard = self.local_addrs.lock().unwrap_or_else(|e| e.into_inner());
        let stale = match guard.as_ref() {
            Some((taken, _)) => taken.elapsed() > LOCAL_ADDRS_TTL,
            None => true,
        };
        if stale && let Some(addrs) = (self.addrs_fetch)() {
            *guard = Some((Instant::now(), Arc::from(addrs)));
        }
        guard.as_ref().is_some_and(|(_, addrs)| addrs.contains(&ip))
    }

    /// (ip, port) を local endpoint に持つ行の所有 PID を探す。スナップショットが TTL 内なら
    /// 共有し、ミス時は 1 回だけ取り直して再検索する: この接続はスナップショットより後に確立
    /// していて載っていない可能性があるため、スナップショットが `MISS_REFRESH_FLOOR` 年齢に
    /// 達するまで待ってから取り直す (取得レートの上限を 1/floor に束ねる。待ちの間に他タスクが
    /// 取得した結果は `refresh_snapshot` が共有する)。resolve 開始後に取得したスナップショット
    /// でのミスは確定 (行が消えた = 即 RST 等) として `None` (それ以上取り直さない)。
    async fn lookup_pid(&self, ip: Ipv4Addr, port: u16) -> Option<u32> {
        let key = (ip, port);
        let snap = self.current_snapshot();
        let mut seen = None;
        if let Some((table, taken)) = &snap {
            seen = Some(*taken);
            if taken.elapsed() <= SNAPSHOT_TTL {
                if let Some(pid) = table.get(&key) {
                    return Some(*pid);
                }
                // TTL 内スナップショットでのミス: floor 到達を待ってから取り直す。
                let age = taken.elapsed();
                if age < MISS_REFRESH_FLOOR {
                    tokio::time::sleep(MISS_REFRESH_FLOOR - age).await;
                }
            }
            // TTL 超過スナップショットは検索せず即取り直す (ミス確定を汚さない)。
        }
        let (table, _) = self.refresh_snapshot(seen).await?;
        table.get(&key).copied()
    }

    /// 現在のスナップショット (テーブルと取得時刻)。
    fn current_snapshot(&self) -> Option<(Arc<TcpTable>, Instant)> {
        self.snapshot
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map(|s| (Arc::clone(&s.table), s.taken))
    }

    /// TCP テーブルを取り直す。取得 (1.4ms 中央値の blocking Win32 呼び出し) は
    /// `spawn_blocking` で tokio worker を塞がずに行い、`refresh` mutex で直列化して
    /// 同時ミスの重複取得を 1 回に併合する。`seen` は呼び出し側が直前に見たスナップショットの
    /// 取得時刻: lock / sleep 待ちの間に他タスクが取得を終えて `seen` と異なるスナップショットに
    /// なっていれば、それを再取得せずに共有する (呼び出し側の resolve 開始より後の取得である
    /// ことが保証されるため、そこでのミスは確定として扱える)。
    async fn refresh_snapshot(&self, seen: Option<Instant>) -> Option<(Arc<TcpTable>, Instant)> {
        let _serial = self.refresh.lock().await;
        if let Some((table, taken)) = self.current_snapshot()
            && Some(taken) != seen
        {
            return Some((table, taken));
        }
        let fetch = Arc::clone(&self.table_fetch);
        let table = tokio::task::spawn_blocking(move || fetch()).await.ok()??;
        let table = Arc::new(table);
        let taken = Instant::now();
        *self.snapshot.lock().unwrap_or_else(|e| e.into_inner()) = Some(Snapshot {
            taken,
            table: Arc::clone(&table),
        });
        Some((table, taken))
    }

    /// PID → プロセス名 (実行イメージ basename)。TTL キャッシュで PID 再利用の誤帰属窓を
    /// 抑えつつ、取得失敗 (開けない PID) もキャッシュして `OpenProcess` 連打を避ける。
    fn process_name(&self, pid: u32) -> Option<Arc<str>> {
        let mut guard = self.names.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = guard.get(&pid)
            && entry.taken.elapsed() <= NAME_CACHE_TTL
        {
            return entry.name.clone();
        }
        // 名前取得 (µs 級の Win32 呼び出し) は lock 内で行い、同一 PID の並行問い合わせを
        // 1 回に併合する (I/O を跨がず、要素数はシステムのプロセス数で有界)。
        let name: Option<Arc<str>> = (self.name_fetch)(pid).map(Arc::from);
        if guard.len() >= NAME_CACHE_SWEEP_LEN {
            guard.retain(|_, e| e.taken.elapsed() <= NAME_CACHE_TTL);
        }
        guard.insert(
            pid,
            NameEntry {
                taken: Instant::now(),
                name: name.clone(),
            },
        );
        name
    }
}

impl Default for SrcProcResolver {
    fn default() -> Self {
        SrcProcResolver::new()
    }
}

/// OS 実装 (Windows)。`GetExtendedTcpTable` / `QueryFullProcessImageNameW` / if-addrs。
#[cfg(windows)]
mod os {
    use super::TcpTable;
    use std::net::Ipv4Addr;

    /// IPv4 TCP テーブル (TCP_TABLE_OWNER_PID_ALL) を (local addr, local port) → PID の map へ
    /// 取り込む。pid=0 の行 (TIME_WAIT で System Idle に付け替わる。実測) は
    /// 「取れなかった」扱いにするためここで除外する。取得失敗は `None` (best-effort)。
    pub(super) fn fetch_tcp_table() -> Option<TcpTable> {
        use windows_sys::Win32::Foundation::{ERROR_INSUFFICIENT_BUFFER, NO_ERROR};
        use windows_sys::Win32::NetworkManagement::IpHelper::{
            GetExtendedTcpTable, TCP_TABLE_OWNER_PID_ALL,
        };
        use windows_sys::Win32::Networking::WinSock::AF_INET;

        let mut buf: Vec<u8> = Vec::new();
        let mut size: u32 = 0;
        // 初回はサイズ問い合わせ (ERROR_INSUFFICIENT_BUFFER + 必要サイズ)。取得の合間に
        // テーブルが成長し得るため数回リトライする。
        for _ in 0..5 {
            // SAFETY: buf.len() を正しく渡す単純な FFI。size は in/out。
            let ret = unsafe {
                GetExtendedTcpTable(
                    if buf.is_empty() {
                        std::ptr::null_mut()
                    } else {
                        buf.as_mut_ptr() as *mut _
                    },
                    &mut size,
                    0,
                    AF_INET as u32,
                    TCP_TABLE_OWNER_PID_ALL,
                    0,
                )
            };
            if ret == NO_ERROR && !buf.is_empty() {
                return Some(parse_table(&buf));
            }
            if ret != ERROR_INSUFFICIENT_BUFFER && !(ret == NO_ERROR && buf.is_empty()) {
                return None;
            }
            // 次呼び出しまでの成長分の余裕を持たせる。
            buf.resize(size as usize + 1024, 0);
            size = buf.len() as u32;
        }
        None
    }

    /// `MIB_TCPTABLE_OWNER_PID` のバイト列を map へ変換する。
    fn parse_table(buf: &[u8]) -> TcpTable {
        use windows_sys::Win32::NetworkManagement::IpHelper::MIB_TCPROW_OWNER_PID;

        let mut table = TcpTable::new();
        // MIB_TCPTABLE_OWNER_PID { dwNumEntries: u32, table: [MIB_TCPROW_OWNER_PID; 1] }。
        // 行配列は構造体先頭から MIB_TCPROW_OWNER_PID のアラインメント (u32) で始まる。
        let count = u32::from_ne_bytes(buf[..4].try_into().unwrap()) as usize;
        let row_size = std::mem::size_of::<MIB_TCPROW_OWNER_PID>();
        let base = 4;
        for i in 0..count {
            let off = base + i * row_size;
            let Some(bytes) = buf.get(off..off + row_size) else {
                break; // count とバッファ長の不整合 (成長レース) は手前で打ち切る。
            };
            // SAFETY: MIB_TCPROW_OWNER_PID は u32 のみで構成される POD。サイズ検証済みの
            // バイト列から read_unaligned で読む。
            let row: MIB_TCPROW_OWNER_PID =
                unsafe { std::ptr::read_unaligned(bytes.as_ptr() as *const _) };
            if row.dwOwningPid == 0 {
                continue; // TIME_WAIT の System Idle 付け替え行は採用しない。
            }
            // dwLocalAddr はネットワークバイトオーダの IPv4 (メモリ上のバイト並び = オクテット順)、
            // dwLocalPort は下位 16bit にネットワークバイトオーダのポート。
            let addr = Ipv4Addr::from(row.dwLocalAddr.to_ne_bytes());
            let port = u16::from_be(row.dwLocalPort as u16);
            table.insert((addr, port), row.dwOwningPid);
        }
        table
    }

    /// PID の実行イメージ basename (例: `svchost.exe`)。開けない PID (保護プロセス等) は `None`。
    pub(super) fn process_name(pid: u32) -> Option<String> {
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::System::Threading::{
            OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
            QueryFullProcessImageNameW,
        };

        // SAFETY: PROCESS_QUERY_LIMITED_INFORMATION での open と、null 終端バッファへの
        // パス問い合わせ。handle は必ず CloseHandle する。
        unsafe {
            let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if handle.is_null() {
                return None;
            }
            let mut buf = [0u16; 1024];
            let mut len = buf.len() as u32;
            let ok =
                QueryFullProcessImageNameW(handle, PROCESS_NAME_WIN32, buf.as_mut_ptr(), &mut len);
            CloseHandle(handle);
            if ok == 0 {
                return None;
            }
            let full = String::from_utf16_lossy(&buf[..len as usize]);
            full.rsplit(['\\', '/']).next().map(str::to_string)
        }
    }

    /// 自ホストの IPv4 アドレス集合 (loopback 含む)。列挙失敗は `None` (呼び出し側が直前の
    /// キャッシュを保持する)。
    pub(super) fn host_v4_addrs() -> Option<Vec<Ipv4Addr>> {
        let ifaces = if_addrs::get_if_addrs().ok()?;
        Some(
            ifaces
                .into_iter()
                .filter_map(|i| match i.addr {
                    if_addrs::IfAddr::V4(v4) => Some(v4.ip),
                    _ => None,
                })
                .collect(),
        )
    }
}

/// 非 Windows スタブ。TCP テーブル / プロセス名は取得不能 (`resolve` は常に `None`)。
#[cfg(not(windows))]
mod os {
    use super::TcpTable;
    use std::net::Ipv4Addr;

    pub(super) fn fetch_tcp_table() -> Option<TcpTable> {
        None
    }

    pub(super) fn process_name(_pid: u32) -> Option<String> {
        None
    }

    pub(super) fn host_v4_addrs() -> Option<Vec<Ipv4Addr>> {
        let ifaces = if_addrs::get_if_addrs().ok()?;
        Some(
            ifaces
                .into_iter()
                .filter_map(|i| match i.addr {
                    if_addrs::IfAddr::V4(v4) => Some(v4.ip),
                    _ => None,
                })
                .collect(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// 注入 fetcher で resolver を組む。呼び出し回数を数えて TTL / 併合の挙動を検証する。
    struct Harness {
        resolver: Arc<SrcProcResolver>,
        table_calls: Arc<AtomicUsize>,
        name_calls: Arc<AtomicUsize>,
    }

    fn harness(table: TcpTable, host_addrs: Vec<Ipv4Addr>) -> Harness {
        let table_calls = Arc::new(AtomicUsize::new(0));
        let name_calls = Arc::new(AtomicUsize::new(0));
        let tc = Arc::clone(&table_calls);
        let nc = Arc::clone(&name_calls);
        let resolver = Arc::new(SrcProcResolver::with_fetchers(
            Arc::new(move || {
                tc.fetch_add(1, Ordering::SeqCst);
                Some(table.clone())
            }),
            Arc::new(move |pid| {
                nc.fetch_add(1, Ordering::SeqCst);
                Some(format!("proc-{pid}.exe"))
            }),
            Arc::new(move || Some(host_addrs.clone())),
        ));
        Harness {
            resolver,
            table_calls,
            name_calls,
        }
    }

    fn peer(ip: [u8; 4], port: u16) -> SocketAddr {
        SocketAddr::new(IpAddr::V4(Ipv4Addr::from(ip)), port)
    }

    fn table_of(entries: &[((Ipv4Addr, u16), u32)]) -> TcpTable {
        entries.iter().copied().collect()
    }

    /// ホスト発 (loopback) + 行あり → プロセス名。TTL 内の連続 resolve はスナップショットを
    /// 共有し、テーブル取得は 1 回に留まる (負荷設計)。
    #[tokio::test(start_paused = true)]
    async fn resolves_loopback_peer_and_shares_snapshot() {
        let ip = Ipv4Addr::new(127, 0, 0, 1);
        let h = harness(table_of(&[((ip, 50000), 42), ((ip, 50001), 43)]), vec![]);
        assert_eq!(
            h.resolver.resolve(peer([127, 0, 0, 1], 50000)).await,
            Some("proc-42.exe".into())
        );
        assert_eq!(
            h.resolver.resolve(peer([127, 0, 0, 1], 50001)).await,
            Some("proc-43.exe".into())
        );
        assert_eq!(
            h.table_calls.load(Ordering::SeqCst),
            1,
            "TTL 内はスナップショット共有 (テーブル取得 1 回)"
        );
    }

    /// 非ホスト発 (WSL ゲスト等) は lookup 自体をスキップして None。
    #[tokio::test(start_paused = true)]
    async fn non_host_peer_skips_lookup() {
        let guest = peer([172, 28, 72, 31], 53786);
        let h = harness(
            table_of(&[((Ipv4Addr::new(172, 28, 72, 31), 53786), 42)]),
            vec![Ipv4Addr::new(172, 28, 64, 1)],
        );
        assert_eq!(h.resolver.resolve(guest).await, None);
        assert_eq!(
            h.table_calls.load(Ordering::SeqCst),
            0,
            "非ホスト発ではテーブルを引かない (無駄撃ち回避)"
        );
    }

    /// 自アダプタアドレス (vEthernet ホスト側 IP) はホスト発として解決する。
    #[tokio::test(start_paused = true)]
    async fn host_adapter_addr_resolves() {
        let host_ip = Ipv4Addr::new(172, 28, 64, 1);
        let h = harness(table_of(&[((host_ip, 60000), 7)]), vec![host_ip]);
        assert_eq!(
            h.resolver.resolve(peer([172, 28, 64, 1], 60000)).await,
            Some("proc-7.exe".into())
        );
    }

    /// ホスト発だが行なし (即 RST で消えた等) は None。resolve 開始後に自分で取得した
    /// スナップショットでのミスは確定として、それ以上取り直さない。
    #[tokio::test(start_paused = true)]
    async fn missing_row_on_fresh_snapshot_is_none_without_refetch() {
        let h = harness(table_of(&[]), vec![]);
        assert_eq!(h.resolver.resolve(peer([127, 0, 0, 1], 50000)).await, None);
        assert_eq!(
            h.table_calls.load(Ordering::SeqCst),
            1,
            "resolve 開始後の取得でのミスは確定 (再取得しない)"
        );
    }

    /// TTL 内スナップショットでのミスは floor 到達まで待って取り直し、スナップショットより
    /// 後に確立した接続も解決する (スモーク実測: 待たずに None へ落とすと直前取得から
    /// floor 以内の連続接続が全て未帰属になる)。取得レートは 1/floor に束ねられる。
    #[tokio::test(start_paused = true)]
    async fn miss_within_floor_waits_then_resolves_late_connection() {
        let ip = Ipv4Addr::new(127, 0, 0, 1);
        let table_calls = Arc::new(AtomicUsize::new(0));
        let tc = Arc::clone(&table_calls);
        let resolver = SrcProcResolver::with_fetchers(
            Arc::new(move || {
                let n = tc.fetch_add(1, Ordering::SeqCst);
                // 1 回目の取得は port 50000 のみ。2 回目以降は遅れて確立した 50001 も載る。
                let mut t = TcpTable::new();
                t.insert((ip, 50000), 42);
                if n >= 1 {
                    t.insert((ip, 50001), 43);
                }
                Some(t)
            }),
            Arc::new(|pid| Some(format!("proc-{pid}.exe"))),
            Arc::new(|| Some(vec![])),
        );
        // 1 回目でスナップショット確立 (取得 #1)。
        assert_eq!(
            resolver.resolve(peer([127, 0, 0, 1], 50000)).await,
            Some("proc-42.exe".into())
        );
        // 直後 (floor 内) に確立した接続: ミス → floor まで待って取り直し (取得 #2) → 解決。
        assert_eq!(
            resolver.resolve(peer([127, 0, 0, 1], 50001)).await,
            Some("proc-43.exe".into()),
            "スナップショットより後に確立した接続を待ち + 再取得で解決する"
        );
        assert_eq!(table_calls.load(Ordering::SeqCst), 2);
    }

    /// 古いスナップショットでのミスは 1 回だけ取り直して再検索する (スナップショットより後に
    /// 確立した接続の取りこぼし対策)。
    #[tokio::test(start_paused = true)]
    async fn miss_on_stale_snapshot_refetches_once() {
        let ip = Ipv4Addr::new(127, 0, 0, 1);
        let h = harness(table_of(&[((ip, 50000), 42)]), vec![]);
        // 1 回目でスナップショット確立。
        assert!(
            h.resolver
                .resolve(peer([127, 0, 0, 1], 50000))
                .await
                .is_some()
        );
        // floor は超えたが TTL 内の年齢へ進める → ミスで再取得が走る。
        tokio::time::advance(MISS_REFRESH_FLOOR + Duration::from_millis(50)).await;
        assert_eq!(h.resolver.resolve(peer([127, 0, 0, 1], 50001)).await, None);
        assert_eq!(
            h.table_calls.load(Ordering::SeqCst),
            2,
            "古いスナップショットのミスは 1 回取り直す"
        );
    }

    /// TTL 超過で resolve するとスナップショットを取り直す。
    #[tokio::test(start_paused = true)]
    async fn snapshot_expires_after_ttl() {
        let ip = Ipv4Addr::new(127, 0, 0, 1);
        let h = harness(table_of(&[((ip, 50000), 42)]), vec![]);
        assert!(
            h.resolver
                .resolve(peer([127, 0, 0, 1], 50000))
                .await
                .is_some()
        );
        tokio::time::advance(SNAPSHOT_TTL + Duration::from_millis(1)).await;
        assert!(
            h.resolver
                .resolve(peer([127, 0, 0, 1], 50000))
                .await
                .is_some()
        );
        assert_eq!(h.table_calls.load(Ordering::SeqCst), 2);
    }

    /// プロセス名は PID 単位で TTL キャッシュされる (QueryFullProcessImageName 連打の回避)。
    #[tokio::test(start_paused = true)]
    async fn process_name_is_cached_per_pid() {
        let ip = Ipv4Addr::new(127, 0, 0, 1);
        let h = harness(table_of(&[((ip, 50000), 42), ((ip, 50001), 42)]), vec![]);
        let _ = h.resolver.resolve(peer([127, 0, 0, 1], 50000)).await;
        let _ = h.resolver.resolve(peer([127, 0, 0, 1], 50001)).await;
        assert_eq!(
            h.name_calls.load(Ordering::SeqCst),
            1,
            "同一 PID の名前取得は 1 回"
        );
        tokio::time::advance(NAME_CACHE_TTL + Duration::from_millis(1)).await;
        let _ = h.resolver.resolve(peer([127, 0, 0, 1], 50000)).await;
        assert_eq!(h.name_calls.load(Ordering::SeqCst), 2, "TTL 超過で取り直す");
    }

    /// テーブル取得失敗 (fetch=None) は None へ縮退し、エラーにしない (best-effort)。
    #[tokio::test(start_paused = true)]
    async fn fetch_failure_degrades_to_none() {
        let resolver = SrcProcResolver::with_fetchers(
            Arc::new(|| None),
            Arc::new(|_| Some("x.exe".into())),
            Arc::new(|| Some(vec![])),
        );
        assert_eq!(resolver.resolve(peer([127, 0, 0, 1], 1)).await, None);
    }

    /// IPv6 peer は防御的に None (proxy は IPv6 接続元を受けないが型上は来得る)。
    #[tokio::test(start_paused = true)]
    async fn ipv6_peer_is_none() {
        let h = harness(table_of(&[]), vec![]);
        let v6 = SocketAddr::new(IpAddr::V6(std::net::Ipv6Addr::LOCALHOST), 1);
        assert_eq!(h.resolver.resolve(v6).await, None);
        assert_eq!(h.table_calls.load(Ordering::SeqCst), 0);
    }

    /// 名前取得失敗 (開けない PID) も None を返しキャッシュされる (OpenProcess 連打回避)。
    #[tokio::test(start_paused = true)]
    async fn unresolvable_name_is_cached_none() {
        let ip = Ipv4Addr::new(127, 0, 0, 1);
        let name_calls = Arc::new(AtomicUsize::new(0));
        let nc = Arc::clone(&name_calls);
        let table = table_of(&[((ip, 50000), 42)]);
        let resolver = SrcProcResolver::with_fetchers(
            Arc::new(move || Some(table.clone())),
            Arc::new(move |_| {
                nc.fetch_add(1, Ordering::SeqCst);
                None
            }),
            Arc::new(|| Some(vec![])),
        );
        assert_eq!(resolver.resolve(peer([127, 0, 0, 1], 50000)).await, None);
        assert_eq!(resolver.resolve(peer([127, 0, 0, 1], 50000)).await, None);
        assert_eq!(
            name_calls.load(Ordering::SeqCst),
            1,
            "失敗もキャッシュして連打しない"
        );
    }
}
