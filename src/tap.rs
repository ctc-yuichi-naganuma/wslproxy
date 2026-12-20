//! 接続イベントのリアルタイム tap 基盤。ライブトラフィック /
//! トレイ活動表示が共有する「接続イベントの購読」を 1 箇所で提供する。
//!
//! `ConnTap` は app が生成して proxy へ `Arc<ConnTap>` で渡す (`logs: Arc<LogManager>` と同じ
//! 配り方)。発行は常に非ブロッキング (`broadcast::send` は受信者 0 なら `Err` を無視するだけ) で、
//! ロギングパイプラインの「hot path は try_send のみ」原則 (FR-L3) を踏襲する。遅い購読者は
//! `RecvError::Lagged` で自分だけ取りこぼし、proxy には波及しない。Lagged の扱い (取りこぼし
//! 件数の表示) は各消費者の責務。
//!
//! [`TapEvent::Finished`] は接続ログの整形済み行 (FR-L1 スキーマ v=1 の JSONL 1 行) を単一の正と
//! してそのまま運ぶ (新しい直列化スキーマを作らない)。ライブトラフィックの SSE はこの行を無加工で
//! 転送でき、top は `serde_json` でパースする。発行点は `ConnContext` の finish choke point
//! (全接続ログ行 = 1 Finished)。このため接続元フィルタ拒否や overload 拒否では `Opened` を
//! 伴わない `Finished` が届き得る (`Opened` はフィルタ通過後のみ)。

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::broadcast;

/// broadcast channel の容量。超過した遅い購読者は `RecvError::Lagged` で取りこぼす。
pub const TAP_CHANNEL_CAPACITY: usize = 1024;

/// tap が運ぶ接続イベント。
#[derive(Debug, Clone)]
pub enum TapEvent {
    /// 接続受付 (接続元フィルタ通過後)。ログには出ない軽量イベント。
    Opened {
        conn_id: u64,
        /// UNIX epoch ミリ秒 (受付時刻)。
        ts_ms: u64,
        /// 接続元。接続ログの `client` と同形 (`ip:port`) で表示側の対称性を保つ。
        client: SocketAddr,
        /// 接続元プロセス名。ホスト発接続のみ best-effort で確定する (accept 直後に
        /// 解決済みのため `Opened` に相乗りする)。非ホスト発・取得不能は `None`。
        src_process: Option<Arc<str>>,
    },
    /// 宛先確定 (`ConnContext::set_dest` 発行点)。`Opened` 時点では head 未読で dest が
    /// 不明のため、確定を別イベントで届ける (ライブトラフィックのアクティブ接続一覧が
    /// 「接続中…」→ host:port へ更新する)。粒度は接続ログと同じ host:port + UA まで (SEC)。
    Dest {
        conn_id: u64,
        dest: Arc<str>,
        /// `ConnMethod::as_str()` の安定文字列 (`CONNECT` / `HTTP` / `UNKNOWN`)。
        method: &'static str,
        /// head 抽出済みの User-Agent (FR-D3。dest と同じ head 解析完了点で確定する)。
        /// UA ヘッダ欠落は `None`。
        ua: Option<Arc<str>>,
    },
    /// 接続完了。整形済み接続ログ行 (終端改行なしの JSONL 1 行) をそのまま運ぶ。
    /// sink へ enqueue されるのと同一の整形結果のため、ログファイルに載る行とは byte 単位で
    /// 一致する (単一の正)。sink 側で行が drop された場合 (queue 満杯 / reconfigure / shutdown 窓。
    /// FR-L8 非保証) はファイルに載らないが tap へは届く = tap は logging 劣化に巻き込まれない。
    Finished(Arc<str>),
}

/// アクティブ接続 1 本のライブ転送量 (FR-D3 ⑥)。CONNECT relay / 平文 HTTP のボディ転送
/// ループが read/write のたびに `fetch_add(Relaxed)` するだけの計上器で、hot path にロック・
/// I/O・購読者判定を持ち込まない (FR-L3 と両立)。読み手はいずれも live_traffic task 側
/// (snapshot / 1 Hz stats / lagged 再同期) で低頻度。方向は接続ログの `bytes_up` /
/// `bytes_down` と同じ (up = client→upstream)。
///
/// フィールドは private: 変異は `add_up`/`add_down` の 2 メソッドに閉じ「単調増加」を構造で
/// 保証し、`Ordering` の選択 (Relaxed で足りる: 単調増加カウンタの表示用読取に happens-before
/// 不要) を消費側へ漏らさない。
#[derive(Debug, Default)]
pub struct ConnBytes {
    up: AtomicU64,
    down: AtomicU64,
}

impl ConnBytes {
    /// 上り (client→upstream) の転送量を加算する。
    pub(crate) fn add_up(&self, n: u64) {
        self.up.fetch_add(n, Ordering::Relaxed);
    }

    /// 下り (upstream→client) の転送量を加算する。
    pub(crate) fn add_down(&self, n: u64) {
        self.down.fetch_add(n, Ordering::Relaxed);
    }

    /// 上り累計の現在値 (表示用 snapshot)。
    pub fn up(&self) -> u64 {
        self.up.load(Ordering::Relaxed)
    }

    /// 下り累計の現在値 (表示用 snapshot)。
    pub fn down(&self) -> u64 {
        self.down.load(Ordering::Relaxed)
    }
}

/// アクティブ接続 1 本の現在情報。途中参加の購読者 (ライブトラフィックの SSE snapshot) が
/// 「今処理中の接続」を一覧できるよう、[`ConnTap`] がイベントと並行して現在集合を保持する。
#[derive(Debug, Clone)]
pub struct ActiveConn {
    pub conn_id: u64,
    /// UNIX epoch ミリ秒 (受付時刻)。
    pub ts_ms: u64,
    /// 接続元。接続ログの `client` と同形 (`ip:port`)。
    pub client: SocketAddr,
    /// 確定済みの宛先と method (host:port + `CONNECT`/`HTTP`)。head 解析前は `None`
    /// (表示側は「接続中…」)。dest と method は `set_dest` 発行点で**常に同時確定**するため
    /// 1 つの `Option` に束ね、「片側だけ確定」を型で排除する (姉妹 [`TapEvent::Dest`] と対称)。
    pub target: Option<(Arc<str>, &'static str)>,
    /// head 抽出済みの User-Agent (`dest_known` で確定。UA ヘッダ欠落・head 解析前は `None`)。
    pub ua: Option<Arc<str>>,
    /// 接続元プロセス名 (`opened` 時点で確定済み。非ホスト発・取得不能は `None`)。
    pub src_process: Option<Arc<str>>,
    /// ライブ転送量 (FR-D3 ⑥)。`opened` が生成し、relay / HTTP 転送ループと共有する。
    pub bytes: Arc<ConnBytes>,
}

impl ActiveConn {
    /// 確定済み宛先 (未確定は `None`)。
    pub fn dest(&self) -> Option<&str> {
        self.target.as_ref().map(|(d, _)| d.as_ref())
    }

    /// 確定済み method (未確定は `None`)。
    pub fn method(&self) -> Option<&'static str> {
        self.target.as_ref().map(|(_, m)| *m)
    }

    /// 確定済み User-Agent (未確定・欠落は `None`)。
    pub fn ua(&self) -> Option<&str> {
        self.ua.as_deref()
    }

    /// 接続元プロセス名 (非ホスト発・取得不能は `None`)。
    pub fn src_process(&self) -> Option<&str> {
        self.src_process.as_deref()
    }
}

/// 接続イベントの broadcast tap + アクティブ接続数カウンタ。
///
/// 途中参加の購読者は Opened/Finished の差分から現在値を再構成できないため、`AtomicUsize` の
/// 現在値カウンタを併設する ([`ConnTap::active`])。increment は `Opened` 発行点、decrement は
/// 接続 task 終了時に RAII ガード ([`ActiveGuard`]) が行う (panic 経路でも漏れない)。
/// 現在値は `StatusResponse::active_connections` としてトレイの「状態」ダイアログへ露出する。
pub struct ConnTap {
    tx: broadcast::Sender<TapEvent>,
    active: AtomicUsize,
    /// アクティブ接続の現在集合。SSE snapshot (途中参加) 用で、`opened` で insert・
    /// `Dest` 確定で update・ガード drop で remove する。broadcast (受信者 0 でスキップ) と
    /// 異なり購読者の有無に関わらず維持する (snapshot は購読開始「後」に読むため)。
    /// lock は O(1) 操作のみで I/O を跨がず、要素数は `max_connections` (proxy の同時接続上限。
    /// semaphore permit と 1:1) で有界のため hot path 非ブロッキング原則 (FR-L3) と実質両立する。
    /// poison は `into_inner` で回復する (単発 panic で一覧機能を brick させない)。
    active_conns: Mutex<HashMap<u64, ActiveConn>>,
}

impl ConnTap {
    pub fn new() -> Self {
        let (tx, _) = broadcast::channel(TAP_CHANNEL_CAPACITY);
        ConnTap {
            tx,
            active: AtomicUsize::new(0),
            active_conns: Mutex::new(HashMap::new()),
        }
    }

    /// イベント購読を開始する。購読開始以降のイベントのみ届く (リプレイなし)。
    pub fn subscribe(&self) -> broadcast::Receiver<TapEvent> {
        self.tx.subscribe()
    }

    /// 現在のアクティブ接続数 (接続元フィルタ通過済みで処理中の接続)。
    pub fn active(&self) -> usize {
        self.active.load(Ordering::Relaxed)
    }

    /// アクティブ接続の現在一覧のスナップショット (ライブトラフィックの SSE snapshot 用)。
    /// 受付時刻昇順 (長く生きている接続が先頭)。
    pub fn active_conns(&self) -> Vec<ActiveConn> {
        let mut v: Vec<ActiveConn> = self
            .active_conns
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .cloned()
            .collect();
        v.sort_by_key(|c| (c.ts_ms, c.conn_id));
        v
    }

    /// 接続受付 (フィルタ通過直後) の発行点。アクティブ数を +1 し現在集合へ登録、`Opened` を
    /// 発行して、接続 task 終了時に -1 + 登録解除する RAII ガードを返す。ガードは
    /// `handle_connection` のスコープで保持し、早期 return / panic を含む全終了経路で
    /// decrement する。
    pub(crate) fn opened(
        self: &Arc<Self>,
        conn_id: u64,
        client: SocketAddr,
        src_process: Option<&str>,
    ) -> ActiveGuard {
        let ts_ms = now_epoch_ms();
        let bytes = Arc::new(ConnBytes::default());
        let src_process: Option<Arc<str>> = src_process.map(Arc::from);
        self.active.fetch_add(1, Ordering::Relaxed);
        self.active_conns
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(
                conn_id,
                ActiveConn {
                    conn_id,
                    ts_ms,
                    client,
                    target: None,
                    ua: None,
                    src_process: src_process.clone(),
                    bytes: Arc::clone(&bytes),
                },
            );
        if self.tx.receiver_count() > 0 {
            let _ = self.tx.send(TapEvent::Opened {
                conn_id,
                ts_ms,
                client,
                src_process,
            });
        }
        ActiveGuard {
            tap: Arc::clone(self),
            conn_id,
            bytes,
        }
    }

    /// 宛先確定の発行点 (`ConnContext::set_dest` から呼ぶ)。現在集合を更新し `Dest` を
    /// 発行する。`ua` は同じ head 解析完了点で確定済みの User-Agent を相乗りさせる (FR-D3)。
    /// `Opened` を経ていない接続 (接続元フィルタ拒否は set_dest に到達しない想定だが
    /// 防御) は集合へ insert しない (ガードが無く remove されないままのリークを作らない)。
    pub(crate) fn dest_known(
        &self,
        conn_id: u64,
        dest: &str,
        method: &'static str,
        ua: Option<&str>,
    ) {
        // 現在集合の更新は購読者の有無に関わらず行う (snapshot 用)。ただし `Arc<str>` の確保は
        // 実際に使うとき (entry あり or 購読者あり) だけにし、`finished()` の「受信者 0 なら
        // Arc 確保ごとスキップ」規律に揃える (entry 無し + 購読者 0 = 無負荷で return)。
        let mut guard = self.active_conns.lock().unwrap_or_else(|e| e.into_inner());
        let has_receivers = self.tx.receiver_count() > 0;
        let entry = guard.get_mut(&conn_id);
        if entry.is_none() && !has_receivers {
            return;
        }
        let dest: Arc<str> = Arc::from(dest);
        let ua: Option<Arc<str>> = ua.map(Arc::from);
        if let Some(entry) = entry {
            entry.target = Some((Arc::clone(&dest), method));
            entry.ua = ua.clone();
        }
        drop(guard); // send 前に lock を解放する (broadcast は lock 外)。
        if has_receivers {
            let _ = self.tx.send(TapEvent::Dest {
                conn_id,
                dest,
                method,
                ua,
            });
        }
    }

    /// 接続完了の発行点。整形済み接続ログ行 (終端改行なし) を `Finished` で共有する。
    /// 受信者 0 なら `Arc<str>` の確保ごとスキップする (hot path 無負荷)。
    pub(crate) fn finished(&self, line: &str) {
        if self.tx.receiver_count() > 0 {
            let _ = self.tx.send(TapEvent::Finished(Arc::from(line)));
        }
    }
}

impl Default for ConnTap {
    fn default() -> Self {
        ConnTap::new()
    }
}

/// アクティブ接続数の RAII decrement ガード ([`ConnTap::opened`] が返す)。drop で現在集合
/// からも登録解除する (panic 経路でも一覧に残留しない)。
#[must_use = "ガードを束縛せず捨てると即 drop され、active が一瞬で +1→-1 になる (接続スコープで保持すること)"]
pub(crate) struct ActiveGuard {
    tap: Arc<ConnTap>,
    conn_id: u64,
    /// この接続のライブ転送量 (現在集合のエントリと同一 Arc)。転送ループへ配るための取り出し口。
    bytes: Arc<ConnBytes>,
}

impl ActiveGuard {
    /// ライブ転送量カウンタの共有ハンドル (FR-D3 ⑥)。`ConnContext` 経由で relay / HTTP
    /// 転送ループへ渡す。
    pub(crate) fn bytes(&self) -> Arc<ConnBytes> {
        Arc::clone(&self.bytes)
    }
}

impl Drop for ActiveGuard {
    fn drop(&mut self) {
        self.tap.active.fetch_sub(1, Ordering::Relaxed);
        self.tap
            .active_conns
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.conn_id);
    }
}

/// UNIX epoch ミリ秒。epoch 以前のシステム時計 (発生しない想定) は 0 に丸める。
fn now_epoch_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    fn client() -> SocketAddr {
        SocketAddr::from((Ipv4Addr::new(127, 0, 0, 1), 45678))
    }

    /// 受付→完了 (ガード drop) で active が 0 に戻る (AC)。
    #[test]
    fn active_returns_to_zero_on_drop() {
        let tap = Arc::new(ConnTap::new());
        assert_eq!(tap.active(), 0);
        let g1 = tap.opened(1, client(), None);
        let g2 = tap.opened(2, client(), None);
        assert_eq!(tap.active(), 2);
        drop(g1);
        assert_eq!(tap.active(), 1);
        drop(g2);
        assert_eq!(tap.active(), 0);
    }

    /// panic 経路 (unwind) でもガード drop で active が 0 に戻る (AC)。
    #[test]
    fn active_returns_to_zero_on_panic() {
        let tap = Arc::new(ConnTap::new());
        let tap2 = Arc::clone(&tap);
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            let _g = tap2.opened(1, client(), None);
            panic!("injected");
        }));
        assert!(result.is_err());
        assert_eq!(tap.active(), 0);
        // ガード drop で現在集合からも消える (active カウンタと一覧の長さは常に一致する不変条件)。
        assert!(tap.active_conns().is_empty());
        assert_eq!(tap.active(), tap.active_conns().len());
    }

    /// Opened は conn_id / client / epoch ms / src_process を運ぶ。
    #[tokio::test]
    async fn opened_event_carries_conn_id_and_client() {
        let tap = Arc::new(ConnTap::new());
        let mut rx = tap.subscribe();
        let _g = tap.opened(42, client(), Some("svchost.exe"));
        match rx.try_recv().unwrap() {
            TapEvent::Opened {
                conn_id,
                ts_ms,
                client: c,
                src_process,
            } => {
                assert_eq!(conn_id, 42);
                assert_eq!(c, client());
                assert!(ts_ms > 0, "epoch ms が入る");
                assert_eq!(
                    src_process.as_deref(),
                    Some("svchost.exe"),
                    "接続元プロセス名が相乗りする"
                );
            }
            other => panic!("Opened のはず: {other:?}"),
        }
        // 現在集合にも同じ値が載る (snapshot 用)。
        assert_eq!(tap.active_conns()[0].src_process(), Some("svchost.exe"));
    }

    /// Finished は渡した行を byte 不変で運ぶ。購読者間の共有は Arc の refcount のみ (clone-free)。
    #[tokio::test]
    async fn finished_event_carries_line_verbatim() {
        let tap = Arc::new(ConnTap::new());
        let mut rx = tap.subscribe();
        let line = r#"{"v":1,"type":"connection","conn_id":7}"#;
        tap.finished(line);
        match rx.try_recv().unwrap() {
            TapEvent::Finished(l) => assert_eq!(&*l, line),
            other => panic!("Finished のはず: {other:?}"),
        }
    }

    /// 遅い購読者は容量超過で `Lagged` になり自分だけ取りこぼす。発行側は容量に関係なく
    /// 非ブロッキングで完了する (proxy へ波及しない)。
    #[tokio::test]
    async fn slow_subscriber_lags_without_blocking_publisher() {
        let tap = Arc::new(ConnTap::new());
        let mut rx = tap.subscribe();
        for i in 0..(TAP_CHANNEL_CAPACITY + 10) {
            tap.finished(&format!("line{i}"));
        }
        match rx.recv().await {
            Err(broadcast::error::RecvError::Lagged(n)) => {
                assert!(n >= 10, "取りこぼし件数が伝わる: {n}")
            }
            other => panic!("Lagged のはず: {other:?}"),
        }
    }

    /// アクティブ接続の現在集合: opened で登録 (dest 未確定 = None)、dest_known で
    /// 更新、ガード drop で登録解除。途中参加の snapshot 消費者はこの一覧で現状を再構成する。
    #[tokio::test]
    async fn active_conns_tracks_open_dest_and_close() {
        let tap = Arc::new(ConnTap::new());
        assert!(tap.active_conns().is_empty());
        let g1 = tap.opened(1, client(), None);
        let _g2 = tap.opened(2, client(), None);
        let list = tap.active_conns();
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].conn_id, 1, "受付時刻昇順 (同時刻は conn_id 順)");
        assert_eq!(list[0].dest(), None, "head 解析前は dest 未確定");
        assert_eq!(list[0].method(), None);

        tap.dest_known(1, "example.com:443", "CONNECT", Some("curl/8.5.0"));
        let list = tap.active_conns();
        let c1 = list.iter().find(|c| c.conn_id == 1).unwrap();
        assert_eq!(c1.dest(), Some("example.com:443"));
        assert_eq!(c1.method(), Some("CONNECT"));
        assert_eq!(c1.ua(), Some("curl/8.5.0"), "ua も dest_known で確定する");
        assert_eq!(c1.bytes.up(), 0, "転送前は 0");

        drop(g1);
        let list = tap.active_conns();
        assert_eq!(list.len(), 1, "ガード drop で一覧から消える");
        assert_eq!(list[0].conn_id, 2);
    }

    /// ソートは受付時刻 (`ts_ms`) を第一キーにする。同一 ts で conn_id が逆順に入っても
    /// 昇順へ整列し、かつ ts が新しい方が後ろに来る (conn_id 単独ソートでは区別できない
    /// 「古い ts + 大きい conn_id が先」を固定する)。
    #[test]
    fn active_conns_sorted_by_ts_then_conn_id() {
        let tap = Arc::new(ConnTap::new());
        // ts を明示制御するため直接集合へ投入する (opened は now を使うため区別できない)。
        {
            let mut g = tap.active_conns.lock().unwrap();
            for (conn_id, ts_ms) in [(5u64, 100u64), (3, 100), (9, 50)] {
                g.insert(
                    conn_id,
                    ActiveConn {
                        conn_id,
                        ts_ms,
                        client: client(),
                        target: None,
                        ua: None,
                        src_process: None,
                        bytes: Arc::default(),
                    },
                );
            }
        }
        let ids: Vec<u64> = tap.active_conns().iter().map(|c| c.conn_id).collect();
        // ts=50 の 9 が先頭 (conn_id 最大なのに先 = ts が第一キー)、次に ts=100 内で 3→5。
        assert_eq!(ids, vec![9, 3, 5]);
    }

    /// dest_known は購読者へ `Dest` イベントを発行する。Opened を経ていない conn_id (防御) は
    /// 集合へ insert しない (リーク防止) がイベントは流す。
    #[tokio::test]
    async fn dest_known_broadcasts_dest_event() {
        let tap = Arc::new(ConnTap::new());
        let mut rx = tap.subscribe();
        let _g = tap.opened(7, client(), None);
        let _ = rx.try_recv(); // Opened を読み捨てる。
        tap.dest_known(7, "h:443", "HTTP", Some("test-ua/1.0"));
        match rx.try_recv().unwrap() {
            TapEvent::Dest {
                conn_id,
                dest,
                method,
                ua,
            } => {
                assert_eq!(conn_id, 7);
                assert_eq!(&*dest, "h:443");
                assert_eq!(method, "HTTP");
                assert_eq!(ua.as_deref(), Some("test-ua/1.0"));
            }
            other => panic!("Dest のはず: {other:?}"),
        }
        // 未 opened の conn_id は集合に入らない (ガードが無く remove されないため)。
        tap.dest_known(99, "x:80", "HTTP", None);
        assert!(!tap.active_conns().iter().any(|c| c.conn_id == 99));
    }

    /// 受信者 0 での発行は無害 (Err 無視・ブロックしない)。購読開始前のイベントは届かない。
    #[tokio::test]
    async fn publish_without_subscribers_is_noop() {
        let tap = Arc::new(ConnTap::new());
        tap.finished("dropped");
        let _g = tap.opened(1, client(), None);
        assert_eq!(tap.active(), 1);
        // 後から購読しても past イベントは届かない (リプレイなし)。
        let mut rx = tap.subscribe();
        assert!(rx.try_recv().is_err());
    }
}
