//! ライブトラフィック (FR-D)。
//!
//! 「WSL が今どこと話しているか」をリアルタイム可視化するローカル Web ビュー。
//! daemon (GUI バイナリ) 内の tokio task として動く**手書きのミニ HTTP/SSE サーバ**で、
//! ルートは GET 5 つだけ (`/` = 同梱テンプレート、`/events` = SSE、`/report` = 接続ログレポートの
//! テンプレート、`/report/data` = そのデータ部、`/report/export` = データ内蔵の
//! 自己完結 HTML)。tap 基盤
//! ([`ConnTap`] broadcast) を購読し、`Finished` は整形済み接続ログ行 (FR-L1 v=1) を無加工で
//! `data:` に載せる (スキーマの二重定義なし)。集計・描画はテンプレートのクライアント JS が
//! 担う (report と同方針。データ源が Base64 埋め込み → SSE に変わったライブ版)。
//!
//! セキュリティ (FR-D8): bind は `127.0.0.1` **ハードコード**、全ルートで 128bit ランダム
//! トークン必須 (不一致 403・本文なし)、`Host` ヘッダ検査 (DNS rebinding 対策)、応答は
//! `Cache-Control: no-store` + 最小 CSP。認証前を含む同時接続数は `Semaphore` (`MAX_CONNECTIONS`)
//! で上限化し、トークン非保持プロセスの slow connection 大量張りによる資源枯渇を受理段で遮断する。
//! **既定 ON** (opt-out。`live_traffic = false` で無効化)。
//!
//! 停止 (FR-D5, ADR-0012): listener は **proxy epoch ではなくプロセス寿命**。
//! daemon の `ensure_live_traffic` が有効時に起動し、停止・再起動は daemon 終了時と
//! 「設定変更 / bind 失敗後の restart 再試行」だけ。pause / proxy の bind 失敗 (`BindError`)
//! では畳まれない — トラブルシュート時にこそ `/report` が生きていることを保証する。
//! serve は防御として **stop の send と sender drop の双方を stop と同義**に扱い、listener を
//! 孤児として残さない。SSE は閉じても失うデータがなく再接続で snapshot から復元できるため
//! drain せず即 close する。

use crate::app::AppState;
use crate::logging::{EventFields, EventLogLevel, LogManager};
use crate::tap::{ConnTap, TapEvent};
use std::net::Ipv4Addr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Semaphore, broadcast, watch};
use tokio::time::timeout;

/// SSE keep-alive の comment 行 (`: ping`) 間隔 (FR-D3)。
const PING_INTERVAL: Duration = Duration::from_secs(15);
/// アクティブ接続のライブ転送量 (`stats` イベント) の送出間隔 (FR-D3 ⑥)。アクティブ接続が
/// 1 本以上あるときのみ送る (アイドル時は ping 以外を流さない)。
const STATS_INTERVAL: Duration = Duration::from_secs(1);
/// 要求 head (`\r\n\r\n` まで) の読取 deadline。loopback 限定でも送信停止した相手を
/// 無期限に待たない (ipc の read deadline と同方針)。
const HEAD_READ_TIMEOUT: Duration = Duration::from_secs(5);
/// 要求 head の上限バイト。GET + 少数ヘッダには十分で、過大 head は不正要求として切る。
const MAX_HEAD_BYTES: usize = 8 * 1024;
/// 応答 / SSE の各 write の上限。詰まったクライアント 1 つに write を占有させない。
const WRITE_TIMEOUT: Duration = Duration::from_secs(10);
/// 認証前を含む同時接続数の上限 (admission control, FR-D8 ⑥)。`read_head` の deadline は 5s で
/// Host / トークン検査はその後のため、**トークンを知らないローカル / WSL プロセス** (Mirrored
/// では loopback に届く) でも slow connection を大量に張れば task・ソケット (fd)・メモリを
/// 枯渇させ、proxy 本体へ波及させうる (既定 ON。proxy とは別 listener のため `max_connections`
/// は効かない)。SSE は 1 タブ 1 本で長寿命だが、ローカル診断ビューの想定同時タブ数 + 再接続
/// (FR-D4 の指数バックオフ) の重なりに対して十分な余裕がある値。上限到達時は応答せず即 close する。
const MAX_CONNECTIONS: usize = 64;

/// ビルド時に同梱するライブトラフィック HTML (FR-D4)。完全自己完結 (vanilla JS・インライン
/// CSS・外部参照ゼロ)。
///
/// 取り込むのは `build.rs` が `OUT_DIR` へ書いた**展開後**で、`templates/live_traffic.html` が
/// `<link rel="stylesheet" href="shared/*.css">` で参照する 2 画面共有の CSS がインライン
/// `<style>` へ畳まれている (ADR-0016)。展開漏れは `build.rs` がビルドごと止める。
const TEMPLATE: &str = include_str!(concat!(env!("OUT_DIR"), "/live_traffic.html"));

/// live_traffic の応答に必ず付ける CSP (FR-D8 ④)。`connect-src 'self'` は同一オリジンの
/// SSE (`EventSource`) 接続に、`img-src data:` はテンプレート埋め込みのブランドロゴ
/// (base64 data URI。外部フェッチは発生しない) に必要 (無いと `default-src 'none'` に
/// 落ちてブロックされる)。
const CSP: &str = "default-src 'none'; img-src data:; style-src 'unsafe-inline'; \
     script-src 'unsafe-inline'; connect-src 'self'";

/// daemon がプロセス寿命で保持する live_traffic の共有状態。
///
/// - `token`: 起動時生成の 128bit ランダム hex (FR-D7。プロセス生存中は不変)。
/// - `remembered_port`: 初回 bind で確定した実ポートの記憶 (FR-D6。listener を再起動する経路
///   = bind 失敗後の restart 再試行・config 変更で同一ポートへ再 bind し、URL の安定と
///   ブラウザの自動再接続による無操作復帰を保つ)。
/// - `conn_log`: `/report` 系の入力 = 実効接続ログパスの現在値 (daemon が sink
///   reconfigure のたびに更新し、handler が要求ごとに解決する)。
/// - `url`: 現在の URL。listener 稼働中のみ `Some` (StatusResponse / トレイへ露出)。
/// - `state` / `listen` / `since_ms`: SSE snapshot 用。`state`・`listen` は daemon の
///   `publish_status` が更新し、`since_ms` は bind 時刻 (現 listener の稼働開始) を持つ。
pub struct LiveTrafficCtx {
    token: String,
    /// OS CSPRNG が使えず縮退乱数で token を生成したか (発生しない想定の防御)。無音に
    /// しないため `serve` が初回起動時に 1 回だけ動作ログへ warn 相当を残す。
    token_degraded: bool,
    /// `token_degraded` の通知を 1 回に間引くフラグ (pause→start の再 serve で繰り返さない)。
    token_degraded_notified: std::sync::atomic::AtomicBool,
    remembered_port: Mutex<u16>,
    url: Mutex<Option<String>>,
    /// 有効なのに listener を起動できない理由 (bind 失敗等)。`StatusResponse::live_traffic_error`
    /// へ載せ、トレイが「無効 (未設定)」と誤案内せず実原因を示す。
    /// bind 成功でクリアする。
    last_error: Mutex<Option<String>>,
    /// `/report` 系の入力パスの現在値。listener がプロセス寿命のため spawn 時固定に
    /// せず、daemon の sink reconfigure と同期するここを要求ごとに読む (FR-D2/FR-R7)。
    conn_log: Mutex<Option<PathBuf>>,
    state: AtomicU8,
    listen: Mutex<Option<String>>,
    since_ms: AtomicU64,
}

impl LiveTrafficCtx {
    pub fn new() -> Self {
        let (token, token_degraded) = generate_token();
        LiveTrafficCtx {
            token,
            token_degraded,
            token_degraded_notified: std::sync::atomic::AtomicBool::new(false),
            remembered_port: Mutex::new(0),
            url: Mutex::new(None),
            last_error: Mutex::new(None),
            conn_log: Mutex::new(None),
            state: AtomicU8::new(0),
            listen: Mutex::new(None),
            since_ms: AtomicU64::new(0),
        }
    }

    /// 現在の URL (listener 稼働中のみ `Some`)。`StatusResponse::live_traffic_url` へ載せる。
    pub fn url(&self) -> Option<String> {
        self.url.lock().ok().and_then(|g| g.clone())
    }

    /// 有効なのに listener を起動できない理由 (bind 失敗等。`StatusResponse::live_traffic_error`)。
    pub fn last_error(&self) -> Option<String> {
        self.last_error.lock().ok().and_then(|g| g.clone())
    }

    fn set_last_error(&self, e: Option<String>) {
        if let Ok(mut g) = self.last_error.lock() {
            *g = e;
        }
    }

    /// listener 状態 (URL / bind エラー) のリセット。listener を
    /// (再) 起動する直前と、無効化・停止で落とすときに daemon の `ensure_live_traffic` /
    /// `stop_live_traffic` が呼ぶ。(a) bind 失敗後に設定を直して restart したとき古いエラーを
    /// 「起動中」窓へ持ち越さない、(b) `live_traffic = false` へ変更したとき古い bind エラーと
    /// URL を永続させない。`remembered_port` (FR-D6) と `token` (FR-D7) はプロセス寿命で保持する
    /// ため触らない (`state` / `listen` は `publish_status` が管理)。
    pub fn reset_listener_state(&self) {
        if let Ok(mut g) = self.url.lock() {
            *g = None;
        }
        self.set_last_error(None);
    }

    /// `/report` 系の入力 = 実効接続ログパスの現在値。handler が要求ごとに解決する。
    pub(crate) fn conn_log(&self) -> Option<PathBuf> {
        self.conn_log.lock().ok().and_then(|g| g.clone())
    }

    /// 実効接続ログパスの更新。daemon が初期化時と sink reconfigure のたびに呼ぶ (FR-D2 の
    /// 「要求ごとに現在値を解決」の書き込み側。status の FR-R7 と同じ値を渡すこと)。
    /// 書き手は crate 内 (daemon) のみ — 読み手の `conn_log()` と可視性を揃える。
    pub(crate) fn set_conn_log(&self, p: Option<PathBuf>) {
        if let Ok(mut g) = self.conn_log.lock() {
            *g = p;
        }
    }

    /// snapshot 用の現在状態 (AppState の u8)。daemon の `publish_status` が書く。
    pub fn set_state(&self, state: u8) {
        self.state.store(state, Ordering::Relaxed);
    }

    /// snapshot 用の proxy listen アドレス (`addr:port`)。daemon の `publish_status` が書く。
    pub fn set_listen(&self, listen: Option<String>) {
        if let Ok(mut g) = self.listen.lock() {
            *g = listen;
        }
    }
}

impl Default for LiveTrafficCtx {
    fn default() -> Self {
        LiveTrafficCtx::new()
    }
}

/// live_traffic listener を起動して stop 信号まで accept する (FR-D2/D5/D6)。
///
/// **プロセス寿命**: daemon の `ensure_live_traffic` が有効時に spawn し、listener 専用の
/// stop channel を渡す (proxy epoch とは独立 — pause / proxy の bind 失敗では畳まれない)。停止・
/// 再起動は daemon 終了時と「設定変更 / bind 失敗後の restart 再試行」のみ。bind 失敗は proxy を
/// 巻き込まず、動作ログへ理由を残して live_traffic のみ不提供とする (FR-D5)。
///
/// `/report` 系の入力パスは `ctx` の共有セルから**要求ごとに現在値を解決**する (spawn 時固定に
/// しない — config 再読込で `log_dir` が変わっても稼働中の listener が古いパスを読み続けない。
/// FR-D2/FR-R7)。`None` = stdout 縮退等でファイル sink が無い (`/report` は理由を返すエラー応答)。
pub async fn serve(
    ctx: Arc<LiveTrafficCtx>,
    config_port: u16,
    tap: Arc<ConnTap>,
    mut stop_rx: watch::Receiver<bool>,
    logs: Arc<LogManager>,
) {
    // token 生成が縮退経路を通っていたら、無音にしないため初回だけ動作ログへ残す
    // (FR-D7。ProcessPrng は実質失敗しないため発生しない想定の防御)。
    if ctx.token_degraded
        && !ctx
            .token_degraded_notified
            .swap(true, std::sync::atomic::Ordering::Relaxed)
    {
        logs.event(
            EventLogLevel::Info,
            false,
            "live_traffic.token_degraded",
            None,
            "OS の乱数源を利用できず、縮退乱数でライブトラフィック token を生成しました \
             (ホスト環境の劣化の可能性があります)",
            EventFields::new(),
        );
    }
    let listener = match bind(&ctx, config_port).await {
        Ok(l) => l,
        Err(e) => {
            let msg = format!("ライブトラフィック listener の bind に失敗しました: {e}");
            // 「有効なのに起動できない」を status で判別可能にする (live_traffic_error, FR-D5)。
            ctx.set_last_error(Some(format!(
                "{msg} (live_traffic_port = {config_port} が使用中でないか確認してください)"
            )));
            logs.event(
                EventLogLevel::Info,
                false,
                "live_traffic.bind_error",
                None,
                &msg,
                EventFields::new().with("port", u64::from(config_port)),
            );
            return;
        }
    };
    let port = match listener.local_addr() {
        Ok(a) => a.port(),
        Err(e) => {
            let msg = format!("ライブトラフィックの実ポートを取得できません: {e}");
            ctx.set_last_error(Some(msg.clone()));
            logs.event(
                EventLogLevel::Info,
                false,
                "live_traffic.bind_error",
                None,
                &msg,
                EventFields::new(),
            );
            return;
        }
    };
    // 起動成功 = 直近の失敗理由は解消 (live_traffic_error をクリアする)。
    ctx.set_last_error(None);
    // 実ポートをプロセス寿命で記憶する (FR-D6。listener を再起動する経路 = config 変更 /
    // bind 失敗後の restart 再試行での再 bind で明示指定する)。
    if let Ok(mut g) = ctx.remembered_port.lock() {
        *g = port;
    }
    ctx.since_ms.store(now_epoch_ms(), Ordering::Relaxed);
    if let Ok(mut g) = ctx.url.lock() {
        *g = Some(format!("http://127.0.0.1:{port}/live?token={}", ctx.token));
    }
    // URL (token 含む) はログへ出さない。露出経路はトレイからの既定ブラウザ起動のみ (FR-D7)。
    logs.event(
        EventLogLevel::Info,
        false,
        "live_traffic.started",
        None,
        "ライブトラフィック listener を開始しました",
        EventFields::new().with("listen", format!("127.0.0.1:{port}")),
    );

    // accept 連続失敗の診断間引き用カウンタ (fd 枯渇等の恒常失敗を無音にしない。初回 +
    // 一定回数ごとに 1 行残す)。成功で 0 に戻す。
    let mut accept_failures: u64 = 0;
    const ACCEPT_ERR_LOG_THROTTLE: u64 = 100;
    // 認証前を含む同時接続数の admission control (FR-D8 ⑥)。permit を接続 task へ move し、接続
    // close で task ごと drop されて返却される。取れない = 上限到達で応答せず即 close する。
    let conn_sem = Arc::new(Semaphore::new(MAX_CONNECTIONS));
    // 上限拒否の診断間引き用カウンタ (枯渇攻撃中のログ氾濫を避けつつ無音にしない)。
    let mut over_capacity: u64 = 0;
    const OVER_CAPACITY_LOG_THROTTLE: u64 = 100;
    loop {
        tokio::select! {
            biased;
            changed = stop_rx.changed() => {
                // send(true) だけでなく sender drop (`Err`) も stop と同義に扱う防御 (FR-D5)。
                // 通常停止も BindError 経路も daemon 側は明示 stop を送るが、万一 sender が send
                // なしで drop されても孤児化しない。値は見ずに終了する。
                let _ = changed;
                break;
            }
            accepted = listener.accept() => {
                match accepted {
                    Ok((stream, _peer)) => {
                        accept_failures = 0;
                        // admission control: permit が取れない = 同時接続上限。slow-loris 等の
                        // 認証前枯渇を受理段で遮断する。取れないソケットは応答せず即 close する
                        // (ブラウザ EventSource は自前バックオフで再接続する。FR-D4)。
                        let permit = match Arc::clone(&conn_sem).try_acquire_owned() {
                            Ok(p) => p,
                            Err(_) => {
                                over_capacity += 1;
                                if over_capacity == 1
                                    || over_capacity.is_multiple_of(OVER_CAPACITY_LOG_THROTTLE)
                                {
                                    logs.event(
                                        EventLogLevel::Info,
                                        false,
                                        "live_traffic.over_capacity",
                                        None,
                                        &format!(
                                            "ライブトラフィックの同時接続が上限 \
                                             ({MAX_CONNECTIONS}) に達し新規接続を拒否しました \
                                             ({over_capacity} 回目)"
                                        ),
                                        EventFields::new()
                                            .with("max_connections", MAX_CONNECTIONS as u64),
                                    );
                                }
                                drop(stream);
                                continue;
                            }
                        };
                        let ctx = Arc::clone(&ctx);
                        let tap = Arc::clone(&tap);
                        let conn_stop = stop_rx.clone();
                        // 1 接続の失敗 (不正要求 / 途中切断) は他接続へ波及させない (NFR-2)。
                        tokio::spawn(async move {
                            // permit は接続 task 終了 (close) で drop され上限へ返却される。
                            let _permit = permit;
                            let _ = handle_conn(stream, ctx, tap, conn_stop).await;
                        });
                    }
                    // accept の一過性失敗で tight loop にしない (proxy と同方針の小 backoff)。
                    // 恒常失敗 (EMFILE 等) を診断可能にするため、初回 + N 回ごとに間引いて残す。
                    Err(e) => {
                        accept_failures += 1;
                        if accept_failures == 1
                            || accept_failures.is_multiple_of(ACCEPT_ERR_LOG_THROTTLE)
                        {
                            logs.event(
                                EventLogLevel::Info,
                                false,
                                "live_traffic.accept_error",
                                None,
                                &format!(
                                    "ライブトラフィックの接続受付に失敗しました \
                                     ({accept_failures} 回目): {e}"
                                ),
                                EventFields::new().with("attempt", accept_failures),
                            );
                        }
                        tokio::time::sleep(Duration::from_millis(100)).await;
                    }
                }
            }
        }
    }

    if let Ok(mut g) = ctx.url.lock() {
        *g = None;
    }
    logs.event(
        EventLogLevel::Info,
        false,
        "live_traffic.stopped",
        None,
        "ライブトラフィック listener を停止しました",
        EventFields::new(),
    );
}

/// bind 先の決定 (FR-D6/D8)。アドレスは `127.0.0.1` ハードコード (設定不可)。ポートは
/// config 固定値 > プロセス寿命の記憶ポート > 0 (ephemeral)。記憶ポートが塞がっていた
/// 場合 (稀) は ephemeral へフォールバックする (config 固定値の失敗はフォールバックしない
/// = 利用者の明示指定を黙って別ポートにしない)。
async fn bind(ctx: &LiveTrafficCtx, config_port: u16) -> std::io::Result<TcpListener> {
    let remembered = ctx.remembered_port.lock().map(|g| *g).unwrap_or(0);
    let preferred = if config_port != 0 {
        config_port
    } else {
        remembered
    };
    match TcpListener::bind((Ipv4Addr::LOCALHOST, preferred)).await {
        Ok(l) => Ok(l),
        Err(_) if config_port == 0 && preferred != 0 => {
            TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await
        }
        Err(e) => Err(e),
    }
}

/// ルーティング結果 (純関数 [`route`] の出力)。
#[derive(Debug, PartialEq, Eq)]
enum Route {
    Html,
    Events,
    /// 接続ログレポートの同一オリジン配信 (FR-D2 `GET /report`)。テンプレートだけを
    /// 即座に返し、データは `ReportData` を待つ。
    Report,
    /// レポートのデータ部 (FR-D2 `GET /report/data`)。重い生成はこちらに閉じる。
    ReportData,
    /// エクスポート (FR-D2 `GET /report/export`)。データ内蔵の自己完結 HTML を添付で返す。
    ReportExport,
    /// Host 不一致 / トークン欠落・不一致 (FR-D8 ②③)。本文なし 403。
    Forbidden,
    /// 未知パス / GET 以外 (FR-D2)。本文なし 404。
    NotFound,
}

/// 要求 1 件をルーティングする純関数 (FR-D2/D8)。判定順: ① Host 検査 (DNS rebinding 対策)
/// → ② トークン検査 (全ルート必須) → ③ メソッド/パス。①②のどちらかで弾かれた要求は
/// パスの存在有無を漏らさない (常に 403)。
fn route(method: &str, target: &str, host: Option<&str>, token: &str) -> Route {
    if !host_allowed(host) {
        return Route::Forbidden;
    }
    let (path, query) = match target.split_once('?') {
        Some((p, q)) => (p, Some(q)),
        None => (target, None),
    };
    if !token_matches(query, token) {
        return Route::Forbidden;
    }
    if method != "GET" {
        return Route::NotFound;
    }
    // ライブ (`/live/*`) とレポート (`/report/*`) の 2 名前空間で対称に持つ (ADR-0017)。
    // かつて根に座っていた `/` は別名もリダイレクトも置かず未知パス = 404 にした — URL は
    // トークンがプロセス寿命なので保存・共有される類ではなく、救う対象が実在しない。
    match path {
        "/live" => Route::Html,
        "/live/events" => Route::Events,
        "/report" => Route::Report,
        "/report/data" => Route::ReportData,
        "/report/export" => Route::ReportExport,
        _ => Route::NotFound,
    }
}

/// `Host` ヘッダが `127.0.0.1[:port]` / `localhost[:port]` か (FR-D8 ③)。それ以外
/// (欠落含む) は DNS rebinding の疑いとして 403 にする。
fn host_allowed(host: Option<&str>) -> bool {
    let Some(h) = host else { return false };
    let h = h.trim();
    // `:port` を剥がす (port 部が数字列のときのみ。IPv6 リテラルは loopback v4 限定の
    // 本サーバでは正当な Host にならないため考慮しない)。
    let name = match h.rsplit_once(':') {
        Some((n, p)) if !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()) => n,
        _ => h,
    };
    name == "127.0.0.1" || name.eq_ignore_ascii_case("localhost")
}

/// target の query 文字列から名前付きパラメータの値を取り出す (`since`/`until`)。
/// percent-decode はしない — 受ける書式 (`YYYY-MM-DD` / 整数日数) に予約文字が無く、
/// token (照合のみ) と同じ素通し扱いで足りる。復号が要る値を将来受けるときはここを見直す。
fn query_param(target: &str, name: &str) -> Option<String> {
    let (_, query) = target.split_once('?')?;
    query
        .split('&')
        .find_map(|pair| {
            pair.strip_prefix(name)
                .and_then(|rest| rest.strip_prefix('='))
        })
        .map(str::to_string)
}

/// query 文字列から `token` パラメータを取り出して照合する (FR-D8 ②)。
fn token_matches(query: Option<&str>, expected: &str) -> bool {
    let Some(q) = query else { return false };
    q.split('&')
        .find_map(|pair| pair.strip_prefix("token="))
        .is_some_and(|got| constant_time_eq(got.as_bytes(), expected.as_bytes()))
}

/// 短絡しないバイト列比較。トークン照合をタイミング差で総当たりされにくくする
/// (loopback 限定だが Mirrored では WSL/他プロセスも届く前提で守る, FR-D8 ②)。
fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// 要求 head (`\r\n\r\n` まで) を読む。deadline / サイズ上限つき (http.rs の head 読取
/// パターンの簡易版)。不正・過大・timeout は `None` (応答せず close してよい)。
async fn read_head(stream: &mut TcpStream) -> Option<Vec<u8>> {
    let mut buf: Vec<u8> = Vec::with_capacity(1024);
    let mut chunk = [0u8; 2048];
    let read_all = async {
        loop {
            let n = stream.read(&mut chunk).await.ok()?;
            if n == 0 {
                return None;
            }
            buf.extend_from_slice(&chunk[..n]);
            if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                return Some(());
            }
            if buf.len() > MAX_HEAD_BYTES {
                return None;
            }
        }
    };
    match timeout(HEAD_READ_TIMEOUT, read_all).await {
        Ok(Some(())) => Some(buf),
        _ => None,
    }
}

/// head から (method, request-target, Host) を取り出す。壊れた要求は `None`。
fn parse_head(head: &[u8]) -> Option<(String, String, Option<String>)> {
    let text = std::str::from_utf8(head).ok()?;
    let mut lines = text.split("\r\n");
    let request_line = lines.next()?;
    let mut parts = request_line.split_ascii_whitespace();
    let method = parts.next()?.to_string();
    let target = parts.next()?.to_string();
    let host = lines.take_while(|l| !l.is_empty()).find_map(|l| {
        let (name, value) = l.split_once(':')?;
        name.trim()
            .eq_ignore_ascii_case("host")
            .then(|| value.trim().to_string())
    });
    Some((method, target, host))
}

/// 1 接続を処理する: head 読取 → ルーティング → 応答。SSE (`/events`) だけは
/// stop 信号まで開きっぱなしにする。
async fn handle_conn(
    mut stream: TcpStream,
    ctx: Arc<LiveTrafficCtx>,
    tap: Arc<ConnTap>,
    stop_rx: watch::Receiver<bool>,
) -> std::io::Result<()> {
    let Some(head) = read_head(&mut stream).await else {
        return Ok(());
    };
    let Some((method, target, host)) = parse_head(&head) else {
        return Ok(());
    };
    match route(&method, &target, host.as_deref(), &ctx.token) {
        Route::Html => write_html(&mut stream, TEMPLATE.as_bytes()).await,
        Route::Events => serve_events(stream, ctx, tap, stop_rx).await,
        // レポートのテンプレートは接続ログを読まずに返せる。生成待ちは `/report/data`。
        Route::Report => write_html(&mut stream, crate::report::shell_html().as_bytes()).await,
        Route::ReportData => {
            // 期間パラメータ。値の検証は report 側に委ねる (ここでは取り出すだけ)。
            // 入力パスは要求時点の現在値 (listener がプロセス寿命のため spawn 時固定にしない)。
            let since = query_param(&target, "since");
            let until = query_param(&target, "until");
            serve_report_data(stream, ctx.conn_log(), since, until).await
        }
        Route::ReportExport => {
            // 範囲パラメータ・入力パスはデータ部と同じ扱い。
            let since = query_param(&target, "since");
            let until = query_param(&target, "until");
            serve_report_export(stream, ctx.conn_log(), since, until).await
        }
        Route::Forbidden => write_status(&mut stream, "403 Forbidden").await,
        Route::NotFound => write_status(&mut stream, "404 Not Found").await,
    }
}

/// 全応答共通の組み立て (FR-D8 ④): status 行 + ルート固有ヘッダ (`extra` = Content-Type /
/// Content-Encoding / Content-Disposition / CSP。各行 `\r\n` 終端) + 共通尾部 (Content-Length /
/// no-store / nosniff / close) + 本文。共通ヘッダを 1 箇所に持つことで、ルート追加時に
/// セキュリティヘッダの一部だけ欠ける事故を構造的に塞ぐ。
async fn write_response(
    stream: &mut TcpStream,
    status: &str,
    extra: &str,
    body: &[u8],
) -> std::io::Result<()> {
    let header = format!(
        "HTTP/1.1 {status}\r\n\
         {extra}\
         Content-Length: {}\r\n\
         Cache-Control: no-store\r\n\
         X-Content-Type-Options: nosniff\r\n\
         Connection: close\r\n\r\n",
        body.len()
    );
    write_bounded(stream, header.as_bytes()).await?;
    if !body.is_empty() {
        write_bounded(stream, body).await?;
    }
    stream.flush().await
}

/// HTML ページ 1 枚の 200 応答 (FR-D8 ④ のヘッダ一式つき)。同梱テンプレート 2 枚と動的生成した
/// レポートで同じヘッダを使う (ヘッダの取り違えを構造的に無くす)。
async fn write_html(stream: &mut TcpStream, body: &[u8]) -> std::io::Result<()> {
    let extra = format!(
        "Content-Type: text/html; charset=utf-8\r\n\
         Content-Security-Policy: {CSP}\r\n"
    );
    write_response(stream, "200 OK", &extra, body).await
}

/// `GET /report/data` (FR-D2): 接続ログレポートの**データ部**をアクセス時点のスナップ
/// ショットで生成し、「1 行目 = meta JSON・以降 = 正規化 NDJSON」を gzip した本文を
/// `Content-Encoding: gzip` で返す (Base64 を挟まない — 展開はブラウザ fetch の透過展開に
/// 委ね、ページ側の `atob` / `DecompressionStream` を不要にする)。集計・世代横断読込 (FR-R9) は
/// エクスポート (`/report/export`) と `report::build_wire` で共有し、読込 + gzip (設計上限 〜30 万行) は
/// **`spawn_blocking` へ隔離**して proxy と同居する tokio ワーカを塞がない (NFR-2 / FR-L3。
/// FR-R6 の例外条項)。同時生成数は accept 段の admission control (FR-D8 ⑥) が抑える。実効パス
/// 未確定 (stdout 縮退等)・読込失敗・0 件は理由を本文へ載せた 503 で返す (無音にしない, FR-A12。
/// ページはこの本文をそのままエラー枠へ出す)。要求単位の動作ログは出さない (既存ルートと同方針)。
///
/// 重い工程がこのルートに閉じているぶん、`GET /report` (テンプレート) は待たずに返せる —
/// ページはプレースホルダを描いた状態でこの応答を待つ。
///
/// `since` / `until` は URL クエリから素通しで受け、指定時のみ期間フィルタとして適用する
/// (書式は `report::parse_bound` が定義する。解釈も `report` 側で行い、不正値は理由付きエラー応答に
/// なる)。既定 (未指定) は従来どおり全期間 = 挙動不変。
async fn serve_report_data(
    mut stream: TcpStream,
    conn_log: Option<PathBuf>,
    since: Option<String>,
    until: Option<String>,
) -> std::io::Result<()> {
    match build_report_blocking(conn_log, since, until, |opts| {
        crate::report::build_wire(opts)
    })
    .await
    {
        Ok(wire) => write_report_wire(&mut stream, &wire.gz).await,
        Err(reason) => write_report_error(&mut stream, &reason).await,
    }
}

/// `/report/data`・`/report/export` 共通の生成前半: 実効パス未確定の
/// 検出、`ReportOptions` の組み立て (既定 = 全期間。件数を絞る口は持たない,
/// FR-D2。`since`/`until` は指定時のみ適用 — 書式検証は report 側が行い
/// 不正値は理由付きエラーへ)、`spawn_blocking` 隔離、JoinError の写像までを 1 箇所に持つ。
/// ルートごとに違うのは生成関数 (`build_wire` / `build_html`) と成功時の writer だけ。
/// JoinError (panic / runtime shutdown) は panic 詳細を載せない — 内部状態の露出を避け、
/// 詳細は標準の panic 出力に任せる。
async fn build_report_blocking<T: Send + 'static>(
    conn_log: Option<PathBuf>,
    since: Option<String>,
    until: Option<String>,
    build: impl FnOnce(&crate::report::ReportOptions) -> Result<T, String> + Send + 'static,
) -> Result<T, String> {
    let Some(input) = conn_log else {
        return Err("接続ログの実効パスが未確定のためレポートを生成できません \
             (ログ出力が stdout へ縮退しているか、ファイル sink が構成されていません)"
            .to_string());
    };
    let opts = crate::report::ReportOptions {
        input,
        since,
        until,
    };
    match tokio::task::spawn_blocking(move || build(&opts)).await {
        Ok(r) => r,
        Err(_) => Err("レポート生成タスクが異常終了しました".to_string()),
    }
}

/// `GET /report/export` (FR-D2): **データ内蔵の自己完結 HTML** (旧静的生成物と同一物 =
/// `report::build_html`) を添付ダウンロードで返す。可搬性 (レポートを人に渡す・保管する) の
/// 担保で、静的生成経路の撤去 (ADR-0013) 後も成果物の同一性が保たれる。入力解決・`spawn_blocking`
/// 隔離・エラー応答の意味論は [`serve_report_data`] と同一。`since` / `until` も同じく
/// 適用可。ファイル名は旧静的生成の既定出力名と同一規約 ([`crate::report::ReportHtml::filename`]
/// が生成時点由来の名前を運ぶ)。
async fn serve_report_export(
    mut stream: TcpStream,
    conn_log: Option<PathBuf>,
    since: Option<String>,
    until: Option<String>,
) -> std::io::Result<()> {
    match build_report_blocking(conn_log, since, until, |opts| {
        crate::report::build_html(opts)
    })
    .await
    {
        Ok(html) => write_export(&mut stream, &html.filename, html.html.as_bytes()).await,
        Err(reason) => write_report_error(&mut stream, &reason).await,
    }
}

/// `GET /report/export` の 200 応答: データ内蔵 HTML を添付ダウンロードとして返す。
/// ファイル名は旧静的生成の既定と同一規約 (ASCII 固定形式のためヘッダへの直接埋め込みで安全)。
/// セキュリティヘッダは HTML 応答と同一 (FR-D8 ④) + `Content-Disposition`。
async fn write_export(stream: &mut TcpStream, filename: &str, body: &[u8]) -> std::io::Result<()> {
    // filename は ReportHtml が運ぶ生成時点由来の値 ([`crate::report::ReportHtml::filename`]。
    // ASCII 固定形式のためヘッダへの直接埋め込みで安全)。ここで現在時刻を読み直さない —
    // UTC 日跨ぎ生成で meta の生成時刻とファイル名の日付がズレる。
    let extra = format!(
        "Content-Type: text/html; charset=utf-8\r\n\
         Content-Disposition: attachment; filename=\"{filename}\"\r\n\
         Content-Security-Policy: {CSP}\r\n"
    );
    write_response(stream, "200 OK", &extra, body).await
}

/// `GET /report/data` の 200 応答: gzip 済み本文 (1 行目 = meta JSON、以降 = NDJSON) を
/// `Content-Encoding: gzip` で返す。fetch が透過展開するため、ページは text を行で割るだけで
/// よい。セキュリティヘッダは HTML と同一 (FR-D8 ④)。
async fn write_report_wire(stream: &mut TcpStream, gz: &[u8]) -> std::io::Result<()> {
    let extra = format!(
        "Content-Type: application/x-ndjson; charset=utf-8\r\n\
         Content-Encoding: gzip\r\n\
         Content-Security-Policy: {CSP}\r\n"
    );
    write_response(stream, "200 OK", &extra, gz).await
}

/// `GET /report/data` のエラー応答 (503 + text/plain の理由本文)。トークン検査通過後にのみ到達
/// するため、理由 (入力パス・読込失敗の内訳等) の露出はレポート本文と同格で問題ない (FR-D8 ⑤)。
async fn write_report_error(stream: &mut TcpStream, reason: &str) -> std::io::Result<()> {
    let body = format!("レポートを生成できません: {reason}\n");
    write_response(
        stream,
        "503 Service Unavailable",
        "Content-Type: text/plain; charset=utf-8\r\n",
        body.as_bytes(),
    )
    .await
}

/// 本文なしの status 応答 (403 / 404)。
async fn write_status(stream: &mut TcpStream, status: &str) -> std::io::Result<()> {
    write_response(stream, status, "", b"").await
}

/// write を `WRITE_TIMEOUT` で包む。詰まった / 消えたクライアントに write を無期限占有
/// させない (超過はエラーとして呼び出し側が接続を畳む)。
async fn write_bounded(stream: &mut TcpStream, bytes: &[u8]) -> std::io::Result<()> {
    match timeout(WRITE_TIMEOUT, stream.write_all(bytes)).await {
        Ok(r) => r,
        Err(_) => Err(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "live_traffic 応答の write がタイムアウトしました",
        )),
    }
}

/// SSE 1 本のイベントを書く (`data: <json>\n\n`)。`data` は 1 行 JSON 前提
/// (接続ログ行・自前 JSON とも改行を含まない)。
async fn write_event(stream: &mut TcpStream, data: &str) -> std::io::Result<()> {
    let mut buf = String::with_capacity(data.len() + 8);
    buf.push_str("data: ");
    buf.push_str(data);
    buf.push_str("\n\n");
    write_bounded(stream, buf.as_bytes()).await
}

/// SSE ストリーム (FR-D3)。snapshot 1 件 → TapEvent 転送 (+15s ping、アクティブ接続が
/// ある間は 1s ごとの stats = ライブ転送量, FR-D3 ⑥)。stop 信号
/// (send / sender drop) で write ループを抜けソケットを close する (drain しない)。
async fn serve_events(
    mut stream: TcpStream,
    ctx: Arc<LiveTrafficCtx>,
    tap: Arc<ConnTap>,
    mut stop_rx: watch::Receiver<bool>,
) -> std::io::Result<()> {
    // snapshot 算出より先に購読を開始する (間隙のイベントを取りこぼす側ではなく、
    // 重複して届く側に倒す。ライブビューの意味論として許容)。
    let mut rx = tap.subscribe();
    let header = "HTTP/1.1 200 OK\r\n\
         Content-Type: text/event-stream\r\n\
         Cache-Control: no-store\r\n\
         X-Content-Type-Options: nosniff\r\n\
         Connection: close\r\n\r\n";
    write_bounded(&mut stream, header.as_bytes()).await?;

    // アクティブ接続の現在一覧。購読開始「後」に読むため、以後のイベントとの間で
    // 接続を取りこぼさない (重複して届く側に倒し、クライアントは conn_id で冪等に統合する)。
    // active は conns と同じ 1 回読みから導出する (stats / lagged と同じ整合)。
    let conns = active_conns_json(&tap);
    let snapshot = serde_json::json!({
        "type": "snapshot",
        "state": AppState::from_u8(ctx.state.load(Ordering::Relaxed)).label(),
        "listen": ctx.listen.lock().ok().and_then(|g| g.clone()),
        "active": conns.len() as u64,
        "conns": conns,
        "since_ms": ctx.since_ms.load(Ordering::Relaxed),
    });
    write_event(&mut stream, &snapshot.to_string()).await?;

    let mut ping = tokio::time::interval(PING_INTERVAL);
    ping.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    ping.tick().await; // interval の初回 tick は即時発火のためここで消化する。
    let mut stats = tokio::time::interval(STATS_INTERVAL);
    stats.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    stats.tick().await; // 同上 (初回即時発火の消化)。

    loop {
        tokio::select! {
            biased;
            changed = stop_rx.changed() => {
                // stop の send も sender drop も終了 (FR-D5)。
                let _ = changed;
                break;
            }
            ev = rx.recv() => match ev {
                // Finished は整形済み接続ログ行 (FR-L1 v=1) を無加工で転送する (FR-D3)。
                Ok(TapEvent::Finished(line)) => write_event(&mut stream, &line).await?,
                Ok(TapEvent::Opened { conn_id, ts_ms, client, src_process }) => {
                    // `active` を相乗りさせ、クライアント側ゲージのドリフトを抑える。
                    // src_process はホスト発接続のみ確定する (非ホスト発は null)。
                    let j = serde_json::json!({
                        "type": "opened",
                        "conn_id": conn_id,
                        "ts_ms": ts_ms,
                        "client": client.to_string(),
                        "src_process": src_process.as_deref(),
                        "active": tap.active() as u64,
                    });
                    write_event(&mut stream, &j.to_string()).await?;
                }
                // 宛先確定。アクティブ接続一覧の「接続中…」を host:port へ更新する。
                // ua は head 解析完了点で確定した User-Agent の相乗り (FR-D3)。
                Ok(TapEvent::Dest { conn_id, dest, method, ua }) => {
                    let j = serde_json::json!({
                        "type": "dest",
                        "conn_id": conn_id,
                        "dest": &*dest,
                        "method": method,
                        "ua": ua.as_deref(),
                    });
                    write_event(&mut stream, &j.to_string()).await?;
                }
                // 遅い購読者の取りこぼしは無音にしない (FR-D3 ④)。継続する。取りこぼしに
                // Finished が含まれるとクライアントのアクティブ一覧/ゲージへ終了済み接続が
                // 残留するため、現在の正 (active / conns) を相乗りさせて再同期させる
                // (累計カウンタ / フィードの過少はバナーが示す)。
                Err(broadcast::error::RecvError::Lagged(n)) => {
                    write_event(&mut stream, &lagged_event_json(n, &tap)).await?;
                }
                Err(broadcast::error::RecvError::Closed) => break,
            },
            _ = stats.tick() => {
                // アクティブ接続のライブ転送量 (FR-D3 ⑥)。アクティブ 0 本では沈黙する
                // (アイドル時に 1 Hz のノイズを流さない。一覧の削除は Finished が担う)。
                if tap.active() > 0 {
                    write_event(&mut stream, &stats_event_json(&tap)).await?;
                }
            }
            _ = ping.tick() => {
                // comment 行の keep-alive (FR-D3 ③)。中間装置は無い前提だが、切断検知を
                // 早める (write 失敗で dead クライアントの task を回収する)。
                write_bounded(&mut stream, b": ping\n\n").await?;
            }
        }
    }
    Ok(())
}

/// アクティブ接続一覧の JSON 配列 (FR-D3。snapshot と lagged 再同期で同形を共用する)。
/// ライブ転送量 (bytes_up/bytes_down) は Relaxed 読みの現在値 (FR-D3 ⑥)。
fn active_conns_json(tap: &ConnTap) -> Vec<serde_json::Value> {
    tap.active_conns()
        .into_iter()
        .map(|c| {
            serde_json::json!({
                "conn_id": c.conn_id,
                "ts_ms": c.ts_ms,
                "client": c.client.to_string(),
                "dest": c.dest(),
                "method": c.method(),
                "ua": c.ua(),
                "src_process": c.src_process(),
                "bytes_up": c.bytes.up(),
                "bytes_down": c.bytes.down(),
            })
        })
        .collect()
}

/// `stats` イベント (FR-D3 ⑥) の SSE ペイロード。アクティブ接続ごとのライブ転送量と現在の
/// `active` (ゲージの定期再同期を相乗り) を運ぶ。一覧の増減は opened/dest/Finished が担うため、
/// ここは conn_id とバイト数だけの最小形にする。`active` は現在集合の 1 回読みから導出し、
/// カウンタと一覧を別々に読んで `{active:1, conns:[]}` のような不整合ペイロードを出さない。
fn stats_event_json(tap: &ConnTap) -> String {
    let conns = tap.active_conns();
    serde_json::json!({
        "type": "stats",
        "active": conns.len() as u64,
        "conns": conns
            .into_iter()
            .map(|c| {
                serde_json::json!({
                    "conn_id": c.conn_id,
                    "bytes_up": c.bytes.up(),
                    "bytes_down": c.bytes.down(),
                })
            })
            .collect::<Vec<_>>(),
    })
    .to_string()
}

/// `Lagged(n)` 通知の SSE ペイロード (FR-D3 ④)。取りこぼし件数に現在の正 (active=ゲージ /
/// conns=一覧) を相乗りさせ、クライアントがゲージと一覧を再同期して自己修復できるようにする:
/// 取りこぼした `Finished` による一覧/ゲージの残留 (および catch-up 中のゲージの一時的な過少)
/// を server-truth で上書きする。累計カウンタ / フィードは取りこぼし分を補正できず、その過少は
/// バナーで示す。`active` は conns と同じ 1 回読みから導出する:
/// 再同期の server-truth がゲージと一覧で食い違わない (snapshot / stats と同じ整合)。
fn lagged_event_json(count: u64, tap: &ConnTap) -> String {
    let conns = active_conns_json(tap);
    serde_json::json!({
        "type": "lagged",
        "count": count,
        "active": conns.len() as u64,
        "conns": conns,
    })
    .to_string()
}

/// URL が自前生成のライブトラフィック URL (`http://127.0.0.1:<port><path>?token=<hex32>`) に
/// 厳格一致するか判定する。
///
/// 制御 IPC の撤去 (ADR-0015) で URL 源はプロセス内に閉じ、named-pipe squatting で攻撃者制御の
/// 文字列が `live_traffic_url` へ載る経路は消滅した。**それでも判定は残す** — 将来の変更で
/// 外部由来の文字列が混ざっても壊れないための多層防御で、コストはこの純関数 1 つ (FR-D7)。
///
/// prefix 一致では末尾に cmd メタ文字 (`&` `|` `^`) や別パスを混入できてしまうため、末尾まで
/// 含めて構造を固定する: port は 1〜5 桁 10 進で u16 に収まる値、パスは [`OPENABLE_PATHS`] の
/// 固定 allowlist (`/live` = ライブ画面 / `/report` = 接続ログレポート)、token は
/// `generate_token` と同形の**小文字** hex ちょうど 32 桁。
fn is_own_live_traffic_url(url: &str) -> bool {
    let Some(rest) = url.strip_prefix("http://127.0.0.1:") else {
        return false;
    };
    // `?token=` の手前までが `<port><path>`。token は 32 桁 hex 固定なので、`?` を含む値は
    // 後段の token_ok で落ちる (先頭の split_once で切っても曖昧さが残らない)。
    let Some((authority_path, token)) = rest.split_once("?token=") else {
        return false;
    };
    let Some(slash) = authority_path.find('/') else {
        return false;
    };
    let (port, path) = authority_path.split_at(slash);
    let port_ok = (1..=5).contains(&port.len())
        && port.bytes().all(|b| b.is_ascii_digit())
        && port.parse::<u16>().is_ok();
    let path_ok = OPENABLE_PATHS.contains(&path);
    let token_ok = token.len() == 32
        && token
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
    port_ok && path_ok && token_ok
}

/// トレイから開いてよいパスの **固定 allowlist**。ライブ画面 (`/live`) と
/// 接続ログレポート (`/report`) の 2 値のみ。任意パスを許すと ADR-0010 の「末尾まで構造を
/// 固定する」という防御の前提が崩れるため、値を増やすときは同 ADR の判断ごと見直すこと
/// (`/` → `/live` の入れ替えは ADR-0017。値の数も性質も変えていない)。
const OPENABLE_PATHS: [&str; 2] = ["/live", "/report"];

/// ライブ画面の URL から**接続ログレポート (`/report`) の URL** を導く (ADR-0013)。
///
/// トレイ「接続ログレポート」は「ライブトラフィック」と同じ `StatusResponse::live_traffic_url`
/// を使い、パスだけを差し替えて開く。差し替えを呼び出し側の文字列連結にせずここへ閉じるのは、
/// ①`open_url` と同じ厳格判定を**入力側にも**通してから組み立てる、②URL の形を知る場所を
/// live_traffic 内に 1 つに保つ、の 2 点のため。形式に合わない入力は `None` を返し、
/// 呼び出し側は理由を surface する。
pub fn report_url(live_url: &str) -> Option<String> {
    if !is_own_live_traffic_url(live_url) {
        return None;
    }
    let rest = live_url.strip_prefix("http://127.0.0.1:")?;
    let (port, token) = rest.split_once("/live?token=")?;
    Some(format!("http://127.0.0.1:{port}/report?token={token}"))
}

/// URL を既定ブラウザで開く (トレイからの「ライブトラフィック」「接続ログレポート」共用)。
///
/// **防御 (SEC)**: ①自前生成形式へ厳格一致 (`is_own_live_traffic_url`) するときだけ
/// 受理し、②起動はシェル (`cmd /c start`) を通さず URL を単一の非再解釈引数として OS の
/// シェル関連付け API (Windows: `ShellExecuteW`、その他: `xdg-open`) へ渡す。①②の二重で
/// cmd メタ文字経由のコマンドインジェクションを構造的に排除する (ADR-0010)。
/// URL 源は ADR-0015 (制御 IPC 撤去) 以降プロセス内に閉じたが、**多層防御としてどちらも残す**
/// — 外部由来の文字列が将来混ざっても壊れないようにするためで、費やすのは判定 1 つと
/// 非シェル起動だけ (`is_own_live_traffic_url` の説明も参照)。
pub fn open_url(url: &str) -> Result<(), String> {
    if !is_own_live_traffic_url(url) {
        return Err(format!("想定外のライブトラフィック URL です: {url}"));
    }
    #[cfg(windows)]
    {
        open_url_windows(url)
    }
    #[cfg(not(windows))]
    {
        std::process::Command::new("xdg-open")
            .arg(url)
            .spawn()
            .map(|_| ())
            .map_err(|e| format!("ブラウザ起動に失敗: {e}"))
    }
}

/// Windows で URL を既定ブラウザへ渡す。`ShellExecuteW` は URL を単一引数として
/// シェル関連付けへ委ね、`cmd.exe` のメタ文字再解釈を経由しない (report の
/// `cmd /c start` パターンと異なり untrusted 入力の再解釈経路を持たない)。
#[cfg(windows)]
fn open_url_windows(url: &str) -> Result<(), String> {
    use windows_sys::Win32::UI::Shell::ShellExecuteW;
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

    let to_wide = |s: &str| -> Vec<u16> { s.encode_utf16().chain(std::iter::once(0)).collect() };
    let verb = to_wide("open");
    let target = to_wide(url);
    // SAFETY: verb/target は null 終端 UTF-16。hwnd / parameters / directory は null。
    // 起動は非同期で、戻り値は起動可否のみ (ハンドルは所有しない)。
    let hinst = unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            verb.as_ptr(),
            target.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            SW_SHOWNORMAL,
        )
    };
    // レガシー規約: 戻り値 (擬似 HINSTANCE) が 32 以下はエラーコード。
    let code = hinst as isize;
    if code > 32 {
        Ok(())
    } else {
        Err(format!("ブラウザ起動に失敗 (ShellExecute code {code})"))
    }
}

/// 128bit ランダム hex トークンを生成する (FR-D7)。乱数源は OS CSPRNG
/// (Windows: `ProcessPrng`、その他: `/dev/urandom`)。取得できない場合は起動を
/// 失敗させず、`RandomState` (OS エントロピー種別の SipHash 鍵) から導出する
/// 縮退経路で満たす (発生しない想定の防御)。戻り値 2 つ目は縮退経路を通ったか
/// (無音にしないため `serve` 開始時に 1 回ログへ出す)。
fn generate_token() -> (String, bool) {
    let mut buf = [0u8; 16];
    let degraded = !fill_os_random(&mut buf);
    if degraded {
        fill_fallback_random(&mut buf);
    }
    let mut s = String::with_capacity(32);
    for b in buf {
        use std::fmt::Write as _;
        let _ = write!(s, "{b:02x}");
    }
    (s, degraded)
}

#[cfg(windows)]
fn fill_os_random(buf: &mut [u8]) -> bool {
    // ProcessPrng は Windows 10+ の CNG 由来 CSPRNG (Rust std の乱数源と同じ)。
    // SAFETY: 出力バッファへ len バイト書くだけの単純呼び出し。
    unsafe {
        windows_sys::Win32::Security::Cryptography::ProcessPrng(buf.as_mut_ptr(), buf.len()) != 0
    }
}

#[cfg(not(windows))]
fn fill_os_random(buf: &mut [u8]) -> bool {
    use std::io::Read as _;
    std::fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(buf))
        .is_ok()
}

/// OS 乱数が取れないときの縮退経路。`RandomState` の SipHash 鍵は OS エントロピー由来の
/// ためプロセス外から推測できない。カウンタ入力のハッシュ列で 16 byte を埋める。
fn fill_fallback_random(buf: &mut [u8]) {
    use std::hash::{BuildHasher as _, Hasher as _};
    let rs = std::collections::hash_map::RandomState::new();
    for (i, chunk) in (0_u64..).zip(buf.chunks_mut(8)) {
        let mut h = rs.build_hasher();
        h.write_u64(i);
        h.write_u64(std::process::id() as u64);
        let v = h.finish().to_le_bytes();
        chunk.copy_from_slice(&v[..chunk.len()]);
    }
}

/// UNIX epoch ミリ秒 (tap.rs と同じ丸め)。
fn now_epoch_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    // --- 純関数 (ルーティング / Host / トークン) ---

    #[test]
    fn token_is_128bit_hex_and_unique() {
        let (a, a_degraded) = generate_token();
        let (b, _) = generate_token();
        assert_eq!(a.len(), 32, "128bit hex = 32 文字: {a}");
        assert!(a.bytes().all(|c| c.is_ascii_hexdigit()));
        assert_ne!(a, b, "生成ごとに異なる");
        assert!(!a_degraded, "この環境で OS CSPRNG が縮退することはない");
    }

    #[test]
    fn route_requires_host_then_token_then_path() {
        let t = "deadbeef";
        // 正常系。
        assert_eq!(
            route("GET", "/live?token=deadbeef", Some("127.0.0.1:9000"), t),
            Route::Html
        );
        assert_eq!(
            route("GET", "/live/events?token=deadbeef", Some("localhost"), t),
            Route::Events
        );
        assert_eq!(
            route("GET", "/report?token=deadbeef", Some("127.0.0.1:9000"), t),
            Route::Report
        );
        assert_eq!(
            route(
                "GET",
                "/report/data?token=deadbeef",
                Some("127.0.0.1:9000"),
                t
            ),
            Route::ReportData
        );
        // Host 不一致 / 欠落は 403 (トークンが合っていても弾く。FR-D8 ③)。
        assert_eq!(
            route("GET", "/live?token=deadbeef", Some("evil.example"), t),
            Route::Forbidden
        );
        assert_eq!(
            route("GET", "/live?token=deadbeef", None, t),
            Route::Forbidden
        );
        // トークン欠落 / 不一致は 403 (未知パスでもパス存在を漏らさない。FR-D8 ②)。
        assert_eq!(
            route("GET", "/live", Some("127.0.0.1"), t),
            Route::Forbidden
        );
        assert_eq!(
            route("GET", "/live?token=wrong", Some("127.0.0.1"), t),
            Route::Forbidden
        );
        assert_eq!(
            route("GET", "/report?token=wrong", Some("127.0.0.1"), t),
            Route::Forbidden
        );
        assert_eq!(
            route("GET", "/report", Some("127.0.0.1"), t),
            Route::Forbidden
        );
        assert_eq!(
            route("GET", "/report/data", Some("127.0.0.1"), t),
            Route::Forbidden
        );
        // `/report` / `/live` の前方一致で下位ルート以外を拾わない (未知パスは 404)。
        assert_eq!(
            route("GET", "/report/nope?token=deadbeef", Some("127.0.0.1"), t),
            Route::NotFound
        );
        assert_eq!(
            route("GET", "/live/nope?token=deadbeef", Some("127.0.0.1"), t),
            Route::NotFound
        );
        // 廃止した `/` は別名でもリダイレクトでもなく未知パス = 404 (ADR-0017)。
        assert_eq!(
            route("GET", "/?token=deadbeef", Some("127.0.0.1"), t),
            Route::NotFound
        );
        // 旧 SSE パスも同様に消えている (別名を残していない)。
        assert_eq!(
            route("GET", "/events?token=deadbeef", Some("127.0.0.1"), t),
            Route::NotFound
        );
        assert_eq!(
            route("GET", "/nope", Some("127.0.0.1"), t),
            Route::Forbidden
        );
        // トークン一致 + 未知パス / 非 GET は 404 (FR-D2)。
        assert_eq!(
            route("GET", "/nope?token=deadbeef", Some("127.0.0.1"), t),
            Route::NotFound
        );
        assert_eq!(
            route("POST", "/live?token=deadbeef", Some("127.0.0.1"), t),
            Route::NotFound
        );
        assert_eq!(
            route("POST", "/report?token=deadbeef", Some("127.0.0.1"), t),
            Route::NotFound
        );
    }

    #[test]
    fn host_allowed_accepts_loopback_names_only() {
        assert!(host_allowed(Some("127.0.0.1")));
        assert!(host_allowed(Some("127.0.0.1:9310")));
        assert!(host_allowed(Some("localhost")));
        assert!(host_allowed(Some("LocalHost:80")));
        assert!(!host_allowed(Some("attacker.example")));
        assert!(!host_allowed(Some("attacker.example:9310")));
        // DNS rebinding の典型: 攻撃者ドメインのサブドメインに loopback 風の名前。
        assert!(!host_allowed(Some("127.0.0.1.evil.example")));
        assert!(!host_allowed(Some("localhost.evil.example")));
        assert!(!host_allowed(None));
    }

    #[test]
    fn token_matches_finds_param_and_rejects_prefix() {
        assert!(token_matches(Some("token=abc"), "abc"));
        assert!(token_matches(Some("x=1&token=abc"), "abc"));
        assert!(
            !token_matches(Some("token=abcd"), "abc"),
            "前方一致で通さない"
        );
        assert!(!token_matches(Some("token=ab"), "abc"));
        assert!(!token_matches(Some("tok=abc"), "abc"));
        assert!(!token_matches(None, "abc"));
    }

    #[test]
    fn parse_head_extracts_method_target_host() {
        let head =
            b"GET /live/events?token=x HTTP/1.1\r\nAccept: */*\r\nHost: 127.0.0.1:9310\r\n\r\n";
        let (m, t, h) = parse_head(head).unwrap();
        assert_eq!(m, "GET");
        assert_eq!(t, "/live/events?token=x");
        assert_eq!(h.as_deref(), Some("127.0.0.1:9310"));
        // Host 無し。
        let head = b"GET / HTTP/1.1\r\n\r\n";
        let (_, _, h) = parse_head(head).unwrap();
        assert_eq!(h, None);
    }

    // --- listener 統合テスト (実ソケット) ---

    struct TestServer {
        ctx: Arc<LiveTrafficCtx>,
        tap: Arc<ConnTap>,
        stop_tx: watch::Sender<bool>,
        join: tokio::task::JoinHandle<()>,
        port: u16,
    }

    /// serve を ephemeral port で起動し、URL が立つまで待って返す。
    async fn start_server(ctx: Arc<LiveTrafficCtx>, config_port: u16) -> TestServer {
        start_server_with_log(ctx, config_port, None).await
    }

    /// `start_server` の `/report` 入力パス (`conn_log`) 指定版。パスは
    /// serve の引数ではなく ctx の共有セル経由 (要求ごとの現在値解決)。
    async fn start_server_with_log(
        ctx: Arc<LiveTrafficCtx>,
        config_port: u16,
        conn_log: Option<PathBuf>,
    ) -> TestServer {
        ctx.set_conn_log(conn_log);
        let tap = Arc::new(ConnTap::new());
        let (stop_tx, stop_rx) = watch::channel(false);
        let logs = Arc::new(LogManager::stdout());
        let join = tokio::spawn(serve(
            Arc::clone(&ctx),
            config_port,
            Arc::clone(&tap),
            stop_rx,
            logs,
        ));
        // bind 完了 (url セット) を待つ。
        for _ in 0..200 {
            if ctx.url().is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let url = ctx.url().expect("live_traffic が bind しませんでした");
        let port: u16 = url
            .strip_prefix("http://127.0.0.1:")
            .and_then(|r| r.split('/').next())
            .and_then(|p| p.parse().ok())
            .unwrap();
        TestServer {
            ctx,
            tap,
            stop_tx,
            join,
            port,
        }
    }

    /// 要求 1 本を送り、応答をサーバ側 close まで読み切って返す。
    async fn request(port: u16, raw: &str) -> String {
        String::from_utf8_lossy(&request_bytes(port, raw).await).into_owned()
    }

    /// 応答を生バイトで受ける版。`/report/data` の本文は gzip バイナリで、lossy 文字列化を
    /// 経ると壊れるため。
    async fn request_bytes(port: u16, raw: &str) -> Vec<u8> {
        let mut s = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        s.write_all(raw.as_bytes()).await.unwrap();
        let mut buf = Vec::new();
        let _ = timeout(Duration::from_secs(5), s.read_to_end(&mut buf)).await;
        buf
    }

    /// 応答ストリームから次の `data: ...` 行を 1 つ読む (SSE 用)。
    async fn read_data_line(s: &mut TcpStream, acc: &mut String) -> String {
        let mut chunk = [0u8; 4096];
        loop {
            if let Some(pos) = acc.find("data: ")
                && let Some(end) = acc[pos..].find("\n\n")
            {
                let line = acc[pos + 6..pos + end].to_string();
                acc.replace_range(..pos + end + 2, "");
                return line;
            }
            let n = timeout(Duration::from_secs(5), s.read(&mut chunk))
                .await
                .expect("SSE 読取タイムアウト")
                .unwrap();
            assert!(n > 0, "SSE が予期せず close されました");
            acc.push_str(&String::from_utf8_lossy(&chunk[..n]));
        }
    }

    #[tokio::test]
    async fn html_route_serves_template_with_security_headers() {
        let srv = start_server(Arc::new(LiveTrafficCtx::new()), 0).await;
        let resp = request(
            srv.port,
            &format!(
                "GET /live?token={} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\n\r\n",
                srv.ctx.token, srv.port
            ),
        )
        .await;
        assert!(resp.starts_with("HTTP/1.1 200 OK"), "{resp}");
        assert!(resp.contains("Cache-Control: no-store"), "{resp}");
        assert!(resp.contains("Content-Security-Policy:"), "{resp}");
        assert!(
            resp.contains("connect-src 'self'"),
            "SSE 用 connect-src: {resp}"
        );
        assert!(
            resp.contains("img-src data:"),
            "埋め込みロゴ (data URI) 用 img-src: {resp}"
        );
        assert!(resp.contains("<!doctype html>"), "テンプレート本文が載る");
        drop(srv.stop_tx);
        let _ = srv.join.await;
    }

    // --- /report (同一オリジン配信 / FR-D2 / AC-D7) ---

    /// `/report` 用の一時接続ログを作る (pid + タグで隔離。テスト末尾で dir ごと削除する)。
    fn write_report_input(tag: &str, body: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("wslproxy-lt-report-{}-{tag}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("connections.jsonl");
        std::fs::write(&path, body).unwrap();
        path
    }

    /// 新スキーマの接続ログ 1 行 (report.rs のテストヘルパと同形の最小値)。
    fn conn_line(ts: i64, dest: &str) -> String {
        let timestamp = crate::logging::format_timestamp_ms(ts);
        format!(
            "{{\"v\":1,\"timestamp\":\"{timestamp}\",\"type\":\"connection\",\"conn_id\":{ts},\
             \"client\":\"127.0.0.1:1\",\"method\":\"CONNECT\",\"dest\":\"{dest}\",\"ua\":\"x\",\
             \"outcome\":\"ok\",\"status\":200,\"reason\":null,\"bytes_up\":1,\
             \"bytes_down\":2,\"duration_ms\":3,\"error\":null}}"
        )
    }

    /// `/report` は**接続ログを読まずに**テンプレートだけを返す: クリックから遷移までを
    /// 待たせないことが役割なので、データ生成が数秒かかる条件でも・生成が失敗する条件
    /// (`conn_log` 未確定 = `/report/data` が 503 になる構成) でも 200 でページを返す。
    #[tokio::test]
    async fn report_route_serves_template_without_reading_conn_log() {
        let srv = start_server(Arc::new(LiveTrafficCtx::new()), 0).await;
        let resp = request(
            srv.port,
            &format!(
                "GET /report?token={} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\n\r\n",
                srv.ctx.token, srv.port
            ),
        )
        .await;
        assert!(resp.starts_with("HTTP/1.1 200 OK"), "{}", head_of(&resp));
        assert!(
            resp.contains("Cache-Control: no-store"),
            "{}",
            head_of(&resp)
        );
        assert!(
            resp.contains("Content-Security-Policy:"),
            "{}",
            head_of(&resp)
        );
        assert!(
            resp.contains("X-Content-Type-Options: nosniff"),
            "{}",
            head_of(&resp)
        );
        assert!(resp.contains("<!doctype html>"), "レポート本文が載る");
        // placeholder は空へ置換済み (= データ未内蔵。ページはこれを見て /report/data を取りに行く)。
        assert!(
            !resp.contains("__WSLPROXY_META_JSON__") && !resp.contains("__WSLPROXY_LOGDATA__"),
            "placeholder が置換済み"
        );
        assert!(
            resp.contains("<script id=\"logdata\" type=\"text/plain\"></script>"),
            "データ枠は空 (サーバ配信モードの合図)"
        );
        // token 不一致は 403 本文なし (FR-D8 ②。パス存在を漏らさない)。
        let resp = request(
            srv.port,
            &format!(
                "GET /report?token=wrong HTTP/1.1\r\nHost: 127.0.0.1:{}\r\n\r\n",
                srv.port
            ),
        )
        .await;
        assert!(resp.starts_with("HTTP/1.1 403 Forbidden"), "{resp}");
        drop(srv.stop_tx);
        let _ = srv.join.await;
    }

    /// `/report/data` (AC-D7) はデータ部を gzip 転送で返す。ページは透過展開後の
    /// 本文の 1 行目 (meta) と以降 (NDJSON) を取り込んでプレースホルダを実データへ差し替える。
    #[tokio::test]
    async fn report_data_route_serves_payload_with_security_headers() {
        let input = write_report_input(
            "ok",
            &format!(
                "{}\n{}\n",
                conn_line(1_000_000_000_000, "example.com:443"),
                conn_line(1_000_000_100_000, "example.net:443"),
            ),
        );
        let srv =
            start_server_with_log(Arc::new(LiveTrafficCtx::new()), 0, Some(input.clone())).await;
        let resp = request_bytes(
            srv.port,
            &format!(
                "GET /report/data?token={} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\n\r\n",
                srv.ctx.token, srv.port
            ),
        )
        .await;
        let sep = resp
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .expect("ヘッダ終端がある");
        let head = String::from_utf8_lossy(&resp[..sep]).into_owned();
        let body = &resp[sep + 4..];
        assert!(head.starts_with("HTTP/1.1 200 OK"), "{head}");
        assert!(
            head.contains("Content-Type: application/x-ndjson; charset=utf-8"),
            "{head}"
        );
        assert!(head.contains("Content-Encoding: gzip"), "{head}");
        assert!(head.contains("Cache-Control: no-store"), "{head}");
        assert!(head.contains("X-Content-Type-Options: nosniff"), "{head}");
        // 本文は gzip バイト列 (Base64 を挟まない)。展開すると 1 行目 = meta JSON、以降 =
        // 正規化済み接続レコードの NDJSON。
        let mut text = String::new();
        {
            use std::io::Read as _;
            flate2::read::GzDecoder::new(body)
                .read_to_string(&mut text)
                .expect("本文は gzip として展開できる");
        }
        let (meta_line, ndjson) = text.split_once('\n').expect("meta 行と本文がある");
        let meta: serde_json::Value = serde_json::from_str(meta_line).expect("1 行目は meta JSON");
        assert_eq!(
            meta["source"].as_str(),
            Some("connections.jsonl"),
            "meta が載る: {meta_line:.200}"
        );
        let recs: Vec<serde_json::Value> = ndjson
            .lines()
            .map(|l| serde_json::from_str(l).expect("レコード行は JSON"))
            .collect();
        assert_eq!(recs.len(), 2, "レコードが全件載る: {ndjson:.400}");
        assert!(
            recs.iter()
                .any(|r| r["dest"].as_str() == Some("example.com:443")),
            "{ndjson:.400}"
        );
        // token 不一致は 403 本文なし (FR-D8 ②)。
        let resp = request(
            srv.port,
            &format!(
                "GET /report/data?token=wrong HTTP/1.1\r\nHost: 127.0.0.1:{}\r\n\r\n",
                srv.port
            ),
        )
        .await;
        assert!(resp.starts_with("HTTP/1.1 403 Forbidden"), "{resp}");
        drop(srv.stop_tx);
        let _ = srv.join.await;
        let _ = std::fs::remove_dir_all(input.parent().unwrap());
    }

    /// `/report/data` 応答 (バイト列) の本文を gunzip し、meta 行を除いた NDJSON を返す
    /// (`/report/data` のワイヤ形式)。
    fn gunzip_ndjson(resp: &[u8]) -> String {
        let sep = resp
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .expect("ヘッダ終端がある");
        let mut text = String::new();
        {
            use std::io::Read as _;
            flate2::read::GzDecoder::new(&resp[sep + 4..])
                .read_to_string(&mut text)
                .expect("本文は gzip として展開できる");
        }
        text.split_once('\n').expect("meta 行がある").1.to_string()
    }

    /// `/report/data` の期間パラメータ (B1)。指定時のみ適用され、**未指定は全期間 =
    /// 挙動不変** (既定期間は導入しない — 保持はサイズ基準で既に有界)。
    /// 不正値は理由を本文に載せたエラー応答になる (report 側の検証を共有)。
    #[tokio::test]
    async fn report_data_route_applies_since_until_params() {
        let input = write_report_input(
            "range",
            &format!(
                "{}\n{}\n",
                conn_line(1_000_000_000_000, "old.example:443"), // 2001-09-09 UTC
                conn_line(1_600_000_000_000, "new.example:443"), // 2020-09-13 UTC
            ),
        );
        let srv =
            start_server_with_log(Arc::new(LiveTrafficCtx::new()), 0, Some(input.clone())).await;
        // since は境界より古いレコードを除外する。
        let resp = request_bytes(
            srv.port,
            &format!(
                "GET /report/data?token={}&since=2010-01-01 HTTP/1.1\r\nHost: 127.0.0.1:{}\r\n\r\n",
                srv.ctx.token, srv.port
            ),
        )
        .await;
        let ndjson = gunzip_ndjson(&resp);
        assert!(
            ndjson.contains("new.example:443") && !ndjson.contains("old.example:443"),
            "since が適用される: {ndjson:.400}"
        );
        // until は境界より新しいレコードを除外する (YYYY-MM-DD はその日の末まで含む)。
        let resp = request_bytes(
            srv.port,
            &format!(
                "GET /report/data?token={}&until=2010-01-01 HTTP/1.1\r\nHost: 127.0.0.1:{}\r\n\r\n",
                srv.ctx.token, srv.port
            ),
        )
        .await;
        let ndjson = gunzip_ndjson(&resp);
        assert!(
            ndjson.contains("old.example:443") && !ndjson.contains("new.example:443"),
            "until が適用される: {ndjson:.400}"
        );
        // 未指定は全期間 (挙動不変)。
        let resp = request_bytes(
            srv.port,
            &format!(
                "GET /report/data?token={} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\n\r\n",
                srv.ctx.token, srv.port
            ),
        )
        .await;
        let ndjson = gunzip_ndjson(&resp);
        assert!(
            ndjson.contains("old.example:443") && ndjson.contains("new.example:443"),
            "未指定は全期間: {ndjson:.400}"
        );
        // 不正値は理由付きエラー応答 (無音にしない, FR-A12)。
        let resp = request(
            srv.port,
            &format!(
                "GET /report/data?token={}&since=bogus HTTP/1.1\r\nHost: 127.0.0.1:{}\r\n\r\n",
                srv.ctx.token, srv.port
            ),
        )
        .await;
        assert!(
            resp.starts_with("HTTP/1.1 503"),
            "不正値はエラー応答: {}",
            head_of(&resp)
        );
        assert!(resp.contains("解釈に失敗"), "理由が本文に載る: {resp:.300}");
        drop(srv.stop_tx);
        let _ = srv.join.await;
        let _ = std::fs::remove_dir_all(input.parent().unwrap());
    }

    /// `/report/export` (AC-D8) はデータ内蔵の自己完結 HTML を添付ダウンロードで返す。
    /// 出力は旧静的生成物と同一物 (`build_html` を共有) で、ファイル名も同一規約。
    #[tokio::test]
    async fn report_export_route_serves_selfcontained_html_attachment() {
        let input = write_report_input(
            "export",
            &format!("{}\n", conn_line(1_000_000_000_000, "example.com:443")),
        );
        let srv =
            start_server_with_log(Arc::new(LiveTrafficCtx::new()), 0, Some(input.clone())).await;
        let resp = request(
            srv.port,
            &format!(
                "GET /report/export?token={} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\n\r\n",
                srv.ctx.token, srv.port
            ),
        )
        .await;
        assert!(resp.starts_with("HTTP/1.1 200 OK"), "{}", head_of(&resp));
        assert!(
            resp.contains("Content-Type: text/html; charset=utf-8"),
            "{}",
            head_of(&resp)
        );
        assert!(
            resp.contains("Content-Disposition: attachment; filename=\"conn-report-")
                && resp.contains(".html\""),
            "静的生成と同一規約のファイル名: {}",
            head_of(&resp)
        );
        // データ内蔵 = `#logdata` が空でない (シェル配信と違い、保存物単体で完結する)。
        let body = resp.split_once("\r\n\r\n").expect("本文がある").1;
        let logdata = body
            .split_once("<script id=\"logdata\" type=\"text/plain\">")
            .expect("logdata 枠がある")
            .1;
        let logdata = &logdata[..logdata.find("</script>").expect("閉じタグがある")];
        assert!(!logdata.trim().is_empty(), "データが内蔵されている");
        // token 不一致は 403 本文なし (FR-D8 ②)。
        let resp = request(
            srv.port,
            &format!(
                "GET /report/export?token=wrong HTTP/1.1\r\nHost: 127.0.0.1:{}\r\n\r\n",
                srv.port
            ),
        )
        .await;
        assert!(resp.starts_with("HTTP/1.1 403 Forbidden"), "{resp:.120}");
        drop(srv.stop_tx);
        let _ = srv.join.await;
        let _ = std::fs::remove_dir_all(input.parent().unwrap());
    }

    /// `/report/export` の期間パラメータとエラー経路。
    /// データ部と同じ適用・検証を共有し、適用値は生成物の meta (`since_ms`/`until_ms`)
    /// に記録される — 範囲つきエクスポート成果物を単体で「全期間」と誤認させない (AC-D8)。
    #[tokio::test]
    async fn report_export_route_applies_since_until_and_records_range() {
        let input = write_report_input(
            "export-range",
            &format!(
                "{}\n{}\n",
                conn_line(1_000_000_000_000, "old.example:443"), // 2001-09-09 UTC
                conn_line(1_600_000_000_000, "new.example:443"), // 2020-09-13 UTC
            ),
        );
        let srv =
            start_server_with_log(Arc::new(LiveTrafficCtx::new()), 0, Some(input.clone())).await;
        let resp = request(
            srv.port,
            &format!(
                "GET /report/export?token={}&since=2010-01-01 HTTP/1.1\r\nHost: 127.0.0.1:{}\r\n\r\n",
                srv.ctx.token, srv.port
            ),
        )
        .await;
        assert!(resp.starts_with("HTTP/1.1 200 OK"), "{}", head_of(&resp));
        let body = resp.split_once("\r\n\r\n").expect("本文がある").1;
        // 適用値が meta に残る (`</`→`<\/` 退避は JSON 上等価なので戻してから parse する)。
        let meta = body
            .split_once("<script id=\"meta\" type=\"application/json\">")
            .expect("meta 枠がある")
            .1;
        let meta = &meta[..meta.find("</script>").expect("閉じタグがある")];
        let meta: serde_json::Value =
            serde_json::from_str(&meta.replace("<\\/", "</")).expect("meta は JSON");
        assert!(
            meta["since_ms"].is_i64(),
            "適用した since が meta に残る: {meta}"
        );
        assert!(meta["until_ms"].is_null(), "未指定側は null: {meta}");
        // 不正値はデータ部と同じ理由付き 503 (経路中立の文言 = CLI フラグ名を出さない)。
        let resp = request(
            srv.port,
            &format!(
                "GET /report/export?token={}&since=nope HTTP/1.1\r\nHost: 127.0.0.1:{}\r\n\r\n",
                srv.ctx.token, srv.port
            ),
        )
        .await;
        assert!(resp.starts_with("HTTP/1.1 503"), "{}", head_of(&resp));
        assert!(
            resp.contains("since の解釈に失敗") && !resp.contains("--since"),
            "{resp:.300}"
        );
        drop(srv.stop_tx);
        let _ = srv.join.await;
        let _ = std::fs::remove_dir_all(input.parent().unwrap());

        // 実効パス未確定 (conn_log なし) も理由付き 503 (data と共有する
        // `build_report_blocking` の経路が export でも効くことの固定)。
        let srv = start_server(Arc::new(LiveTrafficCtx::new()), 0).await;
        let resp = request(
            srv.port,
            &format!(
                "GET /report/export?token={} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\n\r\n",
                srv.ctx.token, srv.port
            ),
        )
        .await;
        assert!(resp.starts_with("HTTP/1.1 503"), "{}", head_of(&resp));
        assert!(resp.contains("実効パスが未確定"), "{resp:.300}");
        drop(srv.stop_tx);
        let _ = srv.join.await;
    }

    /// `/report` 系の入力パスは要求ごとに現在値を解決する (FR-D2)。config 再読込
    /// (log_dir 変更) を模して共有セルを差し替えると、**稼働中の listener を再起動せずに**
    /// 新しいパスが読まれる。
    #[tokio::test]
    async fn report_data_follows_conn_log_updates() {
        let input_a = write_report_input(
            "cl-a",
            &format!("{}\n", conn_line(1_000_000_000_000, "old-dir.example:443")),
        );
        let input_b = write_report_input(
            "cl-b",
            &format!("{}\n", conn_line(1_000_000_000_000, "new-dir.example:443")),
        );
        let srv =
            start_server_with_log(Arc::new(LiveTrafficCtx::new()), 0, Some(input_a.clone())).await;
        let req = format!(
            "GET /report/data?token={} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\n\r\n",
            srv.ctx.token, srv.port
        );
        let ndjson = gunzip_ndjson(&request_bytes(srv.port, &req).await);
        assert!(ndjson.contains("old-dir.example:443"), "{ndjson:.200}");
        // 差し替え (listener は再起動しない = 同一 task が新パスを読む)。
        srv.ctx.set_conn_log(Some(input_b.clone()));
        let ndjson = gunzip_ndjson(&request_bytes(srv.port, &req).await);
        assert!(
            ndjson.contains("new-dir.example:443") && !ndjson.contains("old-dir.example:443"),
            "稼働中の listener が新パスを読む: {ndjson:.200}"
        );
        drop(srv.stop_tx);
        let _ = srv.join.await;
        let _ = std::fs::remove_dir_all(input_a.parent().unwrap());
        let _ = std::fs::remove_dir_all(input_b.parent().unwrap());
    }

    /// データ後追いの導線が両端でつながっていること。テンプレート側の取得先とサーバ側の
    /// ルートは別ファイルにあり、片方だけ書き換えると**レポートがプレースホルダのまま止まる**
    /// (自動テストでは 2 つとも個別には通る) ため、対であることを静的に固定する。
    #[test]
    fn report_template_fetches_the_data_route() {
        assert!(
            crate::report::shell_html().contains("fetch(\"/report/data\""),
            "レポートのテンプレートは /report/data からデータを取りに行く"
        );
        // エクスポート導線も同じ理由で対を静的に固定する (AC-D8)。
        assert!(
            crate::report::shell_html().contains("\"/report/export\""),
            "レポートのテンプレートはエクスポート導線を /report/export に向ける"
        );
        assert!(
            TEMPLATE.contains("\"/report?token=\""),
            "ライブトラフィックの REPORT タブは /report を指す"
        );
        // 相互ナビの逆向きと SSE も同じ理由で対を固定する (ADR-0017)。ルータだけ
        // `/live` へ移してテンプレートを直し忘れると、**タブは 404・画面は永久に SYNCING**
        // になるが、ルータ側もテンプレート側も個別のテストは通ってしまう。
        assert!(
            crate::report::shell_html().contains("\"/live?token=\""),
            "レポートの LIVE タブは /live を指す"
        );
        assert!(
            TEMPLATE.contains("EventSource(\"/live/events?token=\""),
            "ライブトラフィックの SSE は /live/events を購読する"
        );
        // テンプレートは即応が要件なので、データ枠が空であることを合図に使う (空でなければ
        // 内蔵データとして扱われ fetch されない = エクスポート成果物と同じ経路に落ちる)。
        assert!(
            crate::report::shell_html()
                .contains("<script id=\"logdata\" type=\"text/plain\"></script>"),
            "shell_html のデータ枠は空"
        );
    }

    /// 共有 CSS 部品 (ADR-0016) が展開されていて、外部リソース参照が 1 つも残っていない。
    ///
    /// 展開漏れは `build.rs` が止めるが、通り抜けると CSP (FR-D8 ④ の `default-src 'none'`) に
    /// 弾かれて**無スタイルの画面が出る**。応答に CSP を付ける側でも押さえる。
    #[test]
    fn shared_css_is_inlined_and_no_external_refs_remain() {
        for line in TEMPLATE.lines() {
            let tag = line.trim_start();
            assert!(
                !tag.starts_with("<link") || tag.contains("href=\"data:"),
                "自己完結を崩す外部リソース参照が残っている: {tag}"
            );
            // 共有 JS も同じ関門を通す。展開漏れは CSP (script-src) に弾かれて
            // **画面が無反応になる**。
            assert!(
                !tag.starts_with("<script src"),
                "展開されなかったスクリプト参照が残っている: {tag}"
            );
        }
        assert!(
            TEMPLATE.contains("function hlRanges("),
            "shared/highlight.js が展開されている"
        );
        // **展開されているだけでは足りない**。`hlRanges` を共有部品へ切り出した当初、
        // 移行したのは report 側だけで live は `hlPaint` 内の自前走査を残していた — 共有部品を
        // 出荷しながら一度も呼ばない = ADR-0016 が撤去したはずの二重実装がそのまま残る状態。
        // 定義 1 + 呼び出し 1 以上を数えて「使っている」ことまで固定する。
        assert!(
            TEMPLATE.matches("hlRanges(").count() >= 2,
            "hlRanges が定義されるだけで呼ばれていない (走査の二重実装が復活している)"
        );
        assert!(
            TEMPLATE.contains("function splitBytes("),
            "shared/format.js が展開されている"
        );
        assert!(
            TEMPLATE.contains("--brand:#9255fb"),
            "shared/tokens.css が展開されている"
        );
        assert!(
            TEMPLATE.contains(".vtabs{display:inline-flex"),
            "shared/vtabs.css が展開されている"
        );
    }

    #[tokio::test]
    async fn report_data_route_returns_reason_when_unavailable() {
        // conn_log 未確定 (stdout 縮退相当) → 503 + 理由本文 (FR-D2 / FR-A12。無音にしない)。
        let srv = start_server(Arc::new(LiveTrafficCtx::new()), 0).await;
        let resp = request(
            srv.port,
            &format!(
                "GET /report/data?token={} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\n\r\n",
                srv.ctx.token, srv.port
            ),
        )
        .await;
        assert!(
            resp.starts_with("HTTP/1.1 503 Service Unavailable"),
            "{resp}"
        );
        assert!(
            resp.contains("実効パスが未確定"),
            "理由が本文に載る: {resp}"
        );
        drop(srv.stop_tx);
        let _ = srv.join.await;

        // 有効レコード 0 件 (空ログ) → 503 + 理由本文。
        let input = write_report_input("empty", "");
        let srv =
            start_server_with_log(Arc::new(LiveTrafficCtx::new()), 0, Some(input.clone())).await;
        let resp = request(
            srv.port,
            &format!(
                "GET /report/data?token={} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\n\r\n",
                srv.ctx.token, srv.port
            ),
        )
        .await;
        assert!(
            resp.starts_with("HTTP/1.1 503 Service Unavailable"),
            "{resp}"
        );
        assert!(
            resp.contains("有効な接続レコードがありません"),
            "0 件の理由が本文に載る: {resp}"
        );
        drop(srv.stop_tx);
        let _ = srv.join.await;
        let _ = std::fs::remove_dir_all(input.parent().unwrap());
    }

    /// アサート失敗表示用にヘッダ部 (先頭 ~400 バイト) だけ切り出す (レポート本文は数百 KB あり
    /// そのまま埋めると失敗出力が読めない)。UTF-8 境界へ丸めて slice panic を避ける。
    fn head_of(resp: &str) -> &str {
        let mut end = resp.len().min(400);
        while !resp.is_char_boundary(end) {
            end -= 1;
        }
        &resp[..end]
    }

    #[tokio::test]
    async fn rejects_missing_token_bad_host_and_unknown_path() {
        // AC-D2: トークン無し / 不一致・Host 不一致は 403 (本文なし)、未知パスは 404。
        let srv = start_server(Arc::new(LiveTrafficCtx::new()), 0).await;
        let host = format!("Host: 127.0.0.1:{}", srv.port);
        let cases = [
            (format!("GET /live HTTP/1.1\r\n{host}\r\n\r\n"), "403"),
            (
                format!("GET /live?token=wrong HTTP/1.1\r\n{host}\r\n\r\n"),
                "403",
            ),
            (
                format!(
                    "GET /live?token={} HTTP/1.1\r\nHost: evil.example\r\n\r\n",
                    srv.ctx.token
                ),
                "403",
            ),
            // 廃止した `/` と旧 SSE パスも未知パス扱い (ADR-0017。別名も
            // リダイレクトも置いていない)。トークンと Host は正しいので 403 では落ちない。
            (
                format!("GET /?token={} HTTP/1.1\r\n{host}\r\n\r\n", srv.ctx.token),
                "404",
            ),
            (
                format!(
                    "GET /events?token={} HTTP/1.1\r\n{host}\r\n\r\n",
                    srv.ctx.token
                ),
                "404",
            ),
            (
                format!(
                    "GET /nope?token={} HTTP/1.1\r\n{host}\r\n\r\n",
                    srv.ctx.token
                ),
                "404",
            ),
        ];
        for (raw, code) in cases {
            let resp = request(srv.port, &raw).await;
            assert!(
                resp.starts_with(&format!("HTTP/1.1 {code}")),
                "{raw}: {resp}"
            );
            assert!(resp.contains("Content-Length: 0"), "本文なし: {resp}");
        }
        drop(srv.stop_tx);
        let _ = srv.join.await;
    }

    #[tokio::test]
    async fn sse_sends_snapshot_then_forwards_tap_events() {
        // FR-D3: 接続直後に snapshot (アクティブ接続一覧 conns 込み)、以後 Finished は接続ログ
        // 行を無加工転送、Opened / Dest は小 JSON。
        let ctx = Arc::new(LiveTrafficCtx::new());
        ctx.set_state(crate::app::AppState::Running.to_u8());
        ctx.set_listen(Some("127.0.0.1:3128".into()));
        let srv = start_server(ctx, 0).await;
        // SSE 接続前から生きているアクティブ接続 (dest 確定済み) が snapshot に載る。
        let pre = srv
            .tap
            .opened(3, "127.0.0.1:45601".parse().unwrap(), Some("svchost.exe"));
        srv.tap
            .dest_known(3, "pre.example:443", "CONNECT", Some("curl/8.5.0"));
        pre.bytes().add_up(11);
        pre.bytes().add_down(222);
        let mut s = TcpStream::connect(("127.0.0.1", srv.port)).await.unwrap();
        s.write_all(
            format!(
                "GET /live/events?token={} HTTP/1.1\r\nHost: localhost:{}\r\n\r\n",
                srv.ctx.token, srv.port
            )
            .as_bytes(),
        )
        .await
        .unwrap();
        let mut acc = String::new();
        let snap = read_data_line(&mut s, &mut acc).await;
        let v: serde_json::Value = serde_json::from_str(&snap).unwrap();
        assert_eq!(v["type"], "snapshot");
        assert_eq!(v["state"], "実行中");
        assert_eq!(v["listen"], "127.0.0.1:3128");
        assert_eq!(v["active"], 1);
        let conns = v["conns"].as_array().unwrap();
        assert_eq!(conns.len(), 1, "途中参加でも既存アクティブ接続が載る");
        assert_eq!(conns[0]["conn_id"], 3);
        assert_eq!(conns[0]["dest"], "pre.example:443");
        assert_eq!(conns[0]["method"], "CONNECT");
        assert_eq!(
            conns[0]["ua"], "curl/8.5.0",
            "snapshot に ua が載る (FR-D3)"
        );
        assert_eq!(conns[0]["bytes_up"], 11, "ライブ転送量が載る (FR-D3 ⑥)");
        assert_eq!(conns[0]["bytes_down"], 222);
        assert_eq!(
            conns[0]["src_process"], "svchost.exe",
            "snapshot に接続元プロセス名が載る"
        );

        // アクティブ接続がある間は 1 秒間隔の stats (FR-D3 ⑥) が割り込みうるため、
        // 以降の読み取りは stats を読み飛ばして対象イベントを取り出す。
        async fn read_non_stats(s: &mut TcpStream, acc: &mut String) -> String {
            loop {
                let line = read_data_line(s, acc).await;
                let is_stats = serde_json::from_str::<serde_json::Value>(&line)
                    .is_ok_and(|v| v["type"] == "stats");
                if !is_stats {
                    return line;
                }
            }
        }

        // subscribe 済みになったのを snapshot 受信で確認してから発行する。
        let line = r#"{"v":1,"type":"connection","conn_id":7,"outcome":"ok"}"#;
        srv.tap.finished(line);
        let got = read_non_stats(&mut s, &mut acc).await;
        assert_eq!(got, line, "Finished はログ行を byte 不変で転送する");

        let _g = srv
            .tap
            .opened(8, "127.0.0.1:45608".parse().unwrap(), Some("claude.exe"));
        let got = read_non_stats(&mut s, &mut acc).await;
        let v: serde_json::Value = serde_json::from_str(&got).unwrap();
        assert_eq!(v["type"], "opened");
        assert_eq!(v["conn_id"], 8);
        assert_eq!(v["active"], 2);
        assert_eq!(
            v["src_process"], "claude.exe",
            "opened に接続元プロセス名が相乗りする"
        );

        // 宛先確定は dest イベントとして転送される。ua も相乗りする (FR-D3)。
        srv.tap
            .dest_known(8, "example.com:443", "CONNECT", Some("wget/1.21"));
        let got = read_non_stats(&mut s, &mut acc).await;
        let v: serde_json::Value = serde_json::from_str(&got).unwrap();
        assert_eq!(v["type"], "dest");
        assert_eq!(v["conn_id"], 8);
        assert_eq!(v["dest"], "example.com:443");
        assert_eq!(v["method"], "CONNECT");
        assert_eq!(v["ua"], "wget/1.21");

        drop(srv.stop_tx);
        let _ = srv.join.await;
    }

    #[tokio::test]
    async fn sse_sends_stats_while_connections_active() {
        // FR-D3 ⑥: アクティブ接続がある間は 1 秒間隔で stats (conn_id ごとのライブ転送量 +
        // active) が届く。転送ループの加算 (ConnBytes) が SSE まで配線されていることを固定する。
        let srv = start_server(Arc::new(LiveTrafficCtx::new()), 0).await;
        let g = srv.tap.opened(21, "127.0.0.1:45621".parse().unwrap(), None);
        g.bytes().add_up(1024);
        g.bytes().add_down(4096);
        let mut s = TcpStream::connect(("127.0.0.1", srv.port)).await.unwrap();
        s.write_all(
            format!(
                "GET /live/events?token={} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\n\r\n",
                srv.ctx.token, srv.port
            )
            .as_bytes(),
        )
        .await
        .unwrap();
        let mut acc = String::new();
        let _snap = read_data_line(&mut s, &mut acc).await;
        // 次の data 行は stats (1 秒間隔)。ping は comment 行のため data には現れない。
        let got = read_data_line(&mut s, &mut acc).await;
        let v: serde_json::Value = serde_json::from_str(&got).unwrap();
        assert_eq!(v["type"], "stats", "{got}");
        assert_eq!(v["active"], 1);
        let conns = v["conns"].as_array().unwrap();
        assert_eq!(conns.len(), 1);
        assert_eq!(conns[0]["conn_id"], 21);
        assert_eq!(conns[0]["bytes_up"], 1024);
        assert_eq!(conns[0]["bytes_down"], 4096);

        drop(g);
        drop(srv.stop_tx);
        let _ = srv.join.await;
    }

    #[tokio::test]
    async fn sse_stays_silent_without_active_connections() {
        // FR-D3 ⑥ の否定側: アクティブ 0 本では stats を流さない (アイドル時は ping 以外の
        // data を流さない)。ガード `active() > 0` を外す/反転する回帰をここで検出する。
        let srv = start_server(Arc::new(LiveTrafficCtx::new()), 0).await;
        let mut s = TcpStream::connect(("127.0.0.1", srv.port)).await.unwrap();
        s.write_all(
            format!(
                "GET /live/events?token={} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\n\r\n",
                srv.ctx.token, srv.port
            )
            .as_bytes(),
        )
        .await
        .unwrap();
        let mut acc = String::new();
        let _snap = read_data_line(&mut s, &mut acc).await;
        // STATS_INTERVAL (1s) を十分超えて待っても data 行が来ない (ping は comment 行で
        // data には現れない)。read_data_line は 5s の内部 timeout で panic するため、外側
        // 2.5s の timeout が先に切れる = data 未着 が期待動作。
        let waited = timeout(
            Duration::from_millis(2500),
            read_data_line(&mut s, &mut acc),
        )
        .await;
        assert!(
            waited.is_err(),
            "アクティブ 0 本で data 行が届いた: {waited:?}"
        );

        drop(srv.stop_tx);
        let _ = srv.join.await;
    }

    #[tokio::test]
    async fn stop_signal_closes_accept_loop_and_sse() {
        // FR-D5: stop の send で accept ループと SSE が終了し、URL がクリアされる。
        let srv = start_server(Arc::new(LiveTrafficCtx::new()), 0).await;
        let mut s = TcpStream::connect(("127.0.0.1", srv.port)).await.unwrap();
        s.write_all(
            format!(
                "GET /live/events?token={} HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n",
                srv.ctx.token
            )
            .as_bytes(),
        )
        .await
        .unwrap();
        let mut acc = String::new();
        let _snap = read_data_line(&mut s, &mut acc).await;

        srv.stop_tx.send(true).unwrap();
        srv.join.await.unwrap();
        assert_eq!(srv.ctx.url(), None, "停止で URL がクリアされる");
        // SSE ソケットも close される (read が 0 = FIN を返す)。
        let mut chunk = [0u8; 256];
        let n = timeout(Duration::from_secs(5), s.read(&mut chunk))
            .await
            .expect("SSE close 待ちタイムアウト")
            .unwrap_or(0);
        assert_eq!(n, 0, "SSE 接続が FIN で閉じる");
    }

    #[tokio::test]
    async fn watch_sender_drop_terminates_server() {
        // AC-D4 (FR-D5): 防御として、send なしで sender が drop されても serve は終了する
        // (accept ループ + 確立済み SSE 接続の双方)。BindError 経路は現在 daemon 側が明示 stop を
        // 送るが、sender-drop 単独でも孤児化しないことを固定する。
        let srv = start_server(Arc::new(LiveTrafficCtx::new()), 0).await;
        // SSE を 1 本確立し snapshot まで受信しておく (send(true) 経路の
        // stop_signal_closes_accept_loop_and_sse と対に、sender drop でも SSE が FIN で閉じることを固定)。
        let mut s = TcpStream::connect(("127.0.0.1", srv.port)).await.unwrap();
        s.write_all(
            format!(
                "GET /live/events?token={} HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n",
                srv.ctx.token
            )
            .as_bytes(),
        )
        .await
        .unwrap();
        let mut acc = String::new();
        let _snap = read_data_line(&mut s, &mut acc).await;

        drop(srv.stop_tx);
        timeout(Duration::from_secs(5), srv.join)
            .await
            .expect("sender drop で serve が終了しない")
            .unwrap();
        assert_eq!(srv.ctx.url(), None);
        // SSE ソケットも close される (read が 0 = FIN を返す)。全 Receiver が sender drop を
        // stop と解釈するため、SSE 接続 task も畳まれる。
        let mut chunk = [0u8; 256];
        let n = timeout(Duration::from_secs(5), s.read(&mut chunk))
            .await
            .expect("SSE close 待ちタイムアウト (sender drop)")
            .unwrap_or(0);
        assert_eq!(n, 0, "sender drop でも SSE 接続が FIN で閉じる");
    }

    #[tokio::test]
    async fn lagged_event_carries_resync_state() {
        // FR-D3 ④: Lagged 通知は件数に加えて現在の正 (active / conns) を
        // 相乗りし、取りこぼした Finished で一覧/ゲージに残留した終了済み接続をクライアントが
        // 再同期で掃けるようにする。conns は snapshot と同形。
        let tap = Arc::new(ConnTap::new());
        let _g = tap.opened(5, "127.0.0.1:45605".parse().unwrap(), None);
        tap.dest_known(5, "keep.example:443", "CONNECT", None);
        {
            // 既に終了した接続 (ガード drop 済み) は再同期ペイロードに現れない。
            let g2 = tap.opened(6, "127.0.0.1:45606".parse().unwrap(), None);
            drop(g2);
        }
        let v: serde_json::Value = serde_json::from_str(&lagged_event_json(42, &tap)).unwrap();
        assert_eq!(v["type"], "lagged");
        assert_eq!(v["count"], 42);
        assert_eq!(v["active"], 1);
        let conns = v["conns"].as_array().unwrap();
        assert_eq!(conns.len(), 1, "終了済み接続は載らない");
        assert_eq!(conns[0]["conn_id"], 5);
        assert_eq!(conns[0]["dest"], "keep.example:443");
    }

    #[tokio::test]
    async fn bind_failure_surfaces_live_traffic_error() {
        // FR-D5: 固定ポートの bind 失敗は url=None のまま last_error に
        // 理由が載り、「無効 (未設定)」と区別できる。次の成功でクリアされる。
        let ctx = Arc::new(LiveTrafficCtx::new());
        // ポートを先に占有して bind を確実に失敗させる (固定ポート指定はフォールバックしない)。
        let blocker = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let busy_port = blocker.local_addr().unwrap().port();
        let (_stop_tx, stop_rx) = watch::channel(false);
        serve(
            Arc::clone(&ctx),
            busy_port,
            Arc::new(ConnTap::new()),
            stop_rx,
            Arc::new(LogManager::stdout()),
        )
        .await;
        assert_eq!(ctx.url(), None);
        let err = ctx.last_error().expect("bind 失敗理由が載る");
        assert!(err.contains("bind"), "{err}");
        assert!(
            err.contains(&busy_port.to_string()),
            "対象ポートを示す: {err}"
        );

        // 占有を解いて再 serve (start 相当) すると成功し、エラーはクリアされる。
        drop(blocker);
        let srv = start_server(Arc::clone(&ctx), busy_port).await;
        assert_eq!(srv.ctx.last_error(), None, "成功でクリア");
        drop(srv.stop_tx);
        let _ = srv.join.await;
    }

    #[tokio::test]
    async fn remembered_port_is_reused_across_listener_restarts() {
        // AC-D4 (FR-D6): 同一 ctx での再 serve (config 変更 / bind 失敗後の restart 再試行に
        // 相当。pause→start では再 bind 自体が起きない) は初回の実ポートへ
        // 再 bind する。
        let ctx = Arc::new(LiveTrafficCtx::new());
        let srv1 = start_server(Arc::clone(&ctx), 0).await;
        let port1 = srv1.port;
        srv1.stop_tx.send(true).unwrap();
        srv1.join.await.unwrap();

        let srv2 = start_server(ctx, 0).await;
        assert_eq!(srv2.port, port1, "記憶ポートへ再 bind する");
        drop(srv2.stop_tx);
        let _ = srv2.join.await;
    }

    #[tokio::test]
    async fn refuses_connections_beyond_cap() {
        // FR-D8 ⑥: 認証前を含む同時接続が MAX_CONNECTIONS に達すると、超過接続は応答なしで
        // 即 close される。上限まで長寿命 SSE 接続を張って permit を占有させる: SSE は stop まで
        // 開き続けるため permit は接続 lifetime の間保持され、read_head の 5s timeout に依存せず
        // (遅い CI で held が途中解放されて偽陰性になることがない)。
        let srv = start_server(Arc::new(LiveTrafficCtx::new()), 0).await;
        let mut held = Vec::new();
        for _ in 0..MAX_CONNECTIONS {
            let mut s = TcpStream::connect(("127.0.0.1", srv.port)).await.unwrap();
            s.write_all(
                format!(
                    "GET /live/events?token={} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\n\r\n",
                    srv.ctx.token, srv.port
                )
                .as_bytes(),
            )
            .await
            .unwrap();
            // snapshot 応答を受けて「accept→permit 取得→SSE 確立」まで進んだことを確定する。
            let mut acc = String::new();
            let _snap = read_data_line(&mut s, &mut acc).await;
            held.push(s);
        }
        // 上限超過の 1 本は応答なしで即 close (read が 0 = FIN)。
        let mut over = TcpStream::connect(("127.0.0.1", srv.port)).await.unwrap();
        let mut b = [0u8; 16];
        let n = timeout(Duration::from_secs(5), over.read(&mut b))
            .await
            .expect("over-cap 接続 close 待ちタイムアウト")
            .unwrap();
        assert_eq!(n, 0, "上限超過の接続は応答なしで close される");
        drop(srv.stop_tx);
        let _ = srv.join.await;
    }

    #[test]
    fn open_url_accepts_only_own_form() {
        // 自前生成形式 (`http://127.0.0.1:<port><path>?token=<hex32>`) だけを受理する。
        let tok = "00ff00ff00ff00ff00ff00ff00ff00ff"; // 小文字 hex 32 桁
        assert!(is_own_live_traffic_url(&format!(
            "http://127.0.0.1:49500/live?token={tok}"
        )));
        assert!(is_own_live_traffic_url(&format!(
            "http://127.0.0.1:1/live?token={tok}"
        )));
        assert!(is_own_live_traffic_url(&format!(
            "http://127.0.0.1:65535/live?token={tok}"
        )));
        // トレイ「接続ログレポート」が開く `/report` も allowlist に入る。
        assert!(is_own_live_traffic_url(&format!(
            "http://127.0.0.1:49500/report?token={tok}"
        )));
    }

    #[test]
    fn report_url_swaps_path_only() {
        // ライブ URL の path だけを `/report` へ差し替える (port / token は不変)。
        let tok = "00ff00ff00ff00ff00ff00ff00ff00ff";
        assert_eq!(
            report_url(&format!("http://127.0.0.1:49500/live?token={tok}")),
            Some(format!("http://127.0.0.1:49500/report?token={tok}"))
        );
        // 組み立て結果は open_url の厳格判定をそのまま通る。
        let u = report_url(&format!("http://127.0.0.1:1/live?token={tok}")).unwrap();
        assert!(is_own_live_traffic_url(&u));
        // 形式に合わない入力からは組み立てない (多層防御。`report_url` の doc を参照)。
        assert_eq!(report_url("http://127.0.0.1:1/x&calc.exe&"), None);
        assert_eq!(
            report_url(&format!("http://evil.test:1/?token={tok}")),
            None
        );
        // 既に `/report` の URL は「ライブ URL」ではないので変換対象にしない。
        assert_eq!(
            report_url(&format!("http://127.0.0.1:1/report?token={tok}")),
            None
        );
    }

    #[test]
    fn open_url_rejects_command_injection_and_malformed() {
        let tok = "00ff00ff00ff00ff00ff00ff00ff00ff";
        let bad = [
            // cmd メタ文字混入 (旧 prefix チェックを通り抜けていた RCE 経路)。
            "http://127.0.0.1:1/x&calc.exe&",
            &format!("http://127.0.0.1:49500/live?token={tok}&calc.exe"),
            "http://127.0.0.1:1/?token=x|calc",
            "http://127.0.0.1:1/?token=x^a",
            // 別ホスト / 別スキーム / 別パス。
            "http://127.0.0.1.evil.test:1/?token=x",
            "https://127.0.0.1:1/?token=x",
            "http://127.0.0.1:80/other",
            // port / token 形式不正 (パスは正しい /live に固定して token だけを不正にする —
            // ここでパスまで外すと「token 検査が効いている」ことの検証にならない)。
            "http://127.0.0.1:/live?token=00ff00ff00ff00ff00ff00ff00ff00ff",
            "http://127.0.0.1:99999/live?token=00ff00ff00ff00ff00ff00ff00ff00ff",
            "http://127.0.0.1:1/live?token=00FF00FF00FF00FF00FF00FF00FF00FF", // 大文字 hex
            "http://127.0.0.1:1/live?token=00ff00ff00ff00ff00ff00ff00ff00f",  // 31 桁
            "http://127.0.0.1:1/live?token=00ff00ff00ff00ff00ff00ff00ff00fff", // 33 桁
            "http://127.0.0.1:1/live?token=zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz", // 非 hex
            // パスは allowlist の 2 値だけ。前方一致・下位パス・他ルートは
            // 受理しない。廃止した `/` と、ブラウザで開く対象ではない SSE も含む。
            &format!("http://127.0.0.1:1/reportx?token={tok}"),
            &format!("http://127.0.0.1:1/report/export?token={tok}"),
            &format!("http://127.0.0.1:1/report/?token={tok}"),
            &format!("http://127.0.0.1:1/livex?token={tok}"),
            &format!("http://127.0.0.1:1/live/events?token={tok}"),
            &format!("http://127.0.0.1:1/live/?token={tok}"),
            &format!("http://127.0.0.1:1/?token={tok}"),
            &format!("http://127.0.0.1:1/events?token={tok}"),
            &format!("http://127.0.0.1:1?token={tok}"), // パスなし
        ];
        for u in bad {
            assert!(!is_own_live_traffic_url(u), "受理してはならない: {u}");
        }
        // 公開 API 経由でもエラーになる (メッセージに URL を含む)。
        assert!(open_url("http://127.0.0.1:1/x&calc.exe&").is_err());
    }

    #[test]
    fn reset_listener_state_clears_url_and_error_but_keeps_remembered_port() {
        // listener (再) 起動・無効化時の reset は URL / bind エラーを
        // 捨てるが、記憶ポート (FR-D6) は保持する (再起動経路の同一ポート再 bind を壊さない)。
        let ctx = LiveTrafficCtx::new();
        *ctx.remembered_port.lock().unwrap() = 9310;
        ctx.set_last_error(Some("bind 失敗".into()));
        *ctx.url.lock().unwrap() = Some("http://127.0.0.1:9310/?token=x".into());
        ctx.reset_listener_state();
        assert_eq!(ctx.url(), None);
        assert_eq!(ctx.last_error(), None);
        assert_eq!(
            *ctx.remembered_port.lock().unwrap(),
            9310,
            "FR-D6 記憶ポートは保持"
        );
    }
}
