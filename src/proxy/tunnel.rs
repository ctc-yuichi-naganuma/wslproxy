use super::*;
use std::collections::VecDeque;

/// CONNECT トンネルを確立し中継する。`prefix` はヘッダ終端後に併合された先読みバイト
/// (TLS ClientHello 等)。200 応答後・中継開始前に upstream へ先行転送する。
pub(super) async fn handle_connect(
    shared: &Arc<Shared>,
    mut client_stream: TcpStream,
    ctx: &mut ConnContext,
    prefix: &[u8],
    mut shutdown: watch::Receiver<bool>,
) {
    // 拒否/確立応答の write は write_timeout_ms と shutdown に競合させる (NFR-5)。
    let write_timeout = Duration::from_millis(shared.config.write_timeout_ms);
    let (host, port) = match split_host_port(&ctx.dest) {
        Ok(v) => v,
        Err(e) => {
            ctx.reject(
                &shared.logs,
                &mut client_stream,
                e,
                write_timeout,
                &mut shutdown,
            )
            .await;
            return;
        }
    };

    let mut upstream = match establish_upstream(shared, ctx.conn_id, &host, port).await {
        Ok(s) => s,
        Err(e) => {
            ctx.reject(
                &shared.logs,
                &mut client_stream,
                e,
                write_timeout,
                &mut shutdown,
            )
            .await;
            return;
        }
    };

    // 200 応答 → prefix 先行転送。順序は「upstream 確立 → 200 を client へ →
    // prefix を upstream へ → relay」。
    if send_connect_established(
        shared,
        &mut client_stream,
        ctx,
        write_timeout,
        &mut shutdown,
    )
    .await
    .is_err()
    {
        return;
    }

    let Ok(prefix_up) = forward_connect_prefix(
        shared,
        &mut client_stream,
        &mut upstream,
        ctx,
        prefix,
        write_timeout,
        &mut shutdown,
    )
    .await
    else {
        return;
    };

    // 200 応答は送信済みなので status=200 を保持したまま中継し、接続ログを確定する。
    relay_and_finish(
        shared,
        client_stream,
        upstream,
        ctx,
        Some(200),
        prefix_up,
        shutdown,
    )
    .await;
}

/// upstream 確立後の双方向中継と接続ログ確定 (HTTP CONNECT / SOCKS5 CONNECT 共通。FR-P9)。
///
/// `status` は接続ログへ載せる HTTP ステータス (HTTP CONNECT=`Some(200)` / SOCKS5=`None`。
/// SOCKS5 は HTTP ステータスを持たない。FR-L1)。`prefix_up` は relay 開始前に upstream へ
/// 先行転送済みの上りバイト数 (CONNECT の先読み分。SOCKS5 は 0)。peer reset/abort は
/// `outcome=closed`、その他の中継失敗は `reason=relay_error`、正規終端
/// (both_eof / idle / shutdown) は `ok`。両受け口で終了分類を単一実装に揃える (ADR-0009)。
pub(super) async fn relay_and_finish(
    shared: &Arc<Shared>,
    client_stream: TcpStream,
    upstream: TcpStream,
    ctx: &ConnContext,
    status: Option<u16>,
    prefix_up: u64,
    shutdown: watch::Receiver<bool>,
) {
    let idle = Duration::from_millis(shared.config.connect_idle_timeout_ms);
    let write_timeout = Duration::from_millis(shared.config.write_timeout_ms);
    if shared.logs.event_enabled(EventLogLevel::Debug) {
        shared.event(
            EventLogLevel::Debug,
            false,
            "relay.started",
            Some(ctx.conn_id),
            "双方向 relay を開始",
            EventFields::new().with("dest", ctx.dest.clone()),
        );
    }
    let (up, down, end) = relay(
        client_stream,
        upstream,
        idle,
        write_timeout,
        shutdown,
        ctx.live_bytes(),
    )
    .await;
    if shared.logs.event_enabled(EventLogLevel::Debug) {
        shared.event(
            EventLogLevel::Debug,
            false,
            "relay.closed",
            Some(ctx.conn_id),
            "relay を終了",
            EventFields::new()
                .with("bytes_up", prefix_up + up)
                .with("bytes_down", down)
                .with("outcome", end.outcome().as_str())
                .with("end_reason", end.end_reason()),
        );
    }
    match end {
        RelayEnd::Closed(reason, detail) => ctx.finish_fault(
            &shared.logs,
            ConnFault::closed(reason, detail),
            status,
            prefix_up + up,
            down,
        ),
        RelayEnd::Error(e) => ctx.finish_fault(
            &shared.logs,
            ConnFault::error(Reason::RelayError, e),
            status,
            prefix_up + up,
            down,
        ),
        RelayEnd::BothEof | RelayEnd::IdleTimeout | RelayEnd::Shutdown => {
            ctx.finish_ok(&shared.logs, status, prefix_up + up, down)
        }
    }
}

/// CONNECT の `200 Connection Established` を client へ返す (FR-P2)。送信失敗 / timeout /
/// shutdown 中断は reason=connect_response_failed で接続ログを確定し `Err(())` を返す
/// (`status` は FR-L1 のとおり status line 到達で判定: 部分送信でも status line 終端まで
/// 送信できていれば Some(200)、未達は None)。write は `write_timeout` と shutdown に
/// 競合させる (NFR-5)。
async fn send_connect_established(
    shared: &Arc<Shared>,
    client_stream: &mut TcpStream,
    ctx: &ConnContext,
    write_timeout: Duration,
    shutdown: &mut watch::Receiver<bool>,
) -> Result<(), ()> {
    const RESP: &[u8] = b"HTTP/1.1 200 Connection Established\r\n\r\n";
    let (sent, res) = write_all_bounded(client_stream, RESP, write_timeout, shutdown).await;
    match res {
        BoundedWrite::Done => {}
        other => {
            let status = status_line_sent(RESP, sent).then_some(200);
            ctx.finish_fault(
                &shared.logs,
                ConnFault::error(
                    Reason::ConnectResponseFailed,
                    bounded_write_reason(other, "200 応答の書き込み"),
                ),
                status,
                0,
                0,
            );
            return Err(());
        }
    }
    if shared.logs.event_enabled(EventLogLevel::Debug) {
        shared.event(
            EventLogLevel::Debug,
            false,
            "connect.established",
            Some(ctx.conn_id),
            "200 Connection Established を送信",
            EventFields::new().with("dest", ctx.dest.clone()),
        );
    }
    Ok(())
}

/// ヘッダ終端後に併合された先読みバイト (TLS ClientHello 等) を relay 開始前に upstream へ
/// 先行転送する。戻り値は転送済み上りバイト数。失敗は両 half を閉じて接続ログを確定し
/// `Err(())` を返す (200 送信済みのため status=200 を保持し、失敗は outcome/reason で表す)。
async fn forward_connect_prefix(
    shared: &Arc<Shared>,
    client_stream: &mut TcpStream,
    upstream: &mut TcpStream,
    ctx: &ConnContext,
    prefix: &[u8],
    write_timeout: Duration,
    shutdown: &mut watch::Receiver<bool>,
) -> Result<u64, ()> {
    if prefix.is_empty() {
        return Ok(0);
    }
    let (sent, res) = write_all_bounded(upstream, prefix, write_timeout, shutdown).await;
    // ライブ転送量 (FR-D3 ⑥)。先行転送分も relay 本体と同じ計上器へ載せる (部分書込を含め
    // 実送信分を計上する)。
    ctx.live_bytes().add_up(sent);
    match res {
        BoundedWrite::Done => Ok(sent),
        other => {
            // teardown 経路。両 half を閉じてから理由をログ。200 送信済み = トンネル確立後の
            // ため、upstream の reset/abort は outcome=closed、それ以外は relay_error。
            let _ = upstream.shutdown().await;
            let _ = client_stream.shutdown().await;
            let fault = match other {
                BoundedWrite::Err(e) => {
                    let kind = e.kind();
                    let detail =
                        bounded_write_reason(BoundedWrite::Err(e), "先読みデータの upstream 転送");
                    match closed_reason_for(RelayPeer::Upstream, kind) {
                        Some(reason) => ConnFault::closed(reason, detail),
                        None => ConnFault::error(Reason::RelayError, detail),
                    }
                }
                other => ConnFault::error(
                    Reason::RelayError,
                    bounded_write_reason(other, "先読みデータの upstream 転送"),
                ),
            };
            ctx.finish_fault(&shared.logs, fault, Some(200), sent, 0);
            Err(())
        }
    }
}

/// `filter_candidates` の結果。`allowed` は接続を試みる IP (family インターリーブ済み・cap 適用後)、
/// `rejected` は内部宛先フィルタで落ちた IP の**全件** (cap で打ち切られない)、`had_internal` は
/// 1 つ以上が内部レンジで拒否されたか。呼び出し側の `dns.resolved` event (accepted/rejected fields)
/// と `allowed.is_empty()` 時の 403/502 分岐に使う。
struct FilterOutcome {
    allowed: Vec<IpAddr>,
    rejected: Vec<IpAddr>,
    had_internal: bool,
}

/// 解決済み候補 IP を **IPv4 先頭の family インターリーブ順** (v4, v6, v4, v6 …) へ並べ替える
/// (FR-P8)。RFC 8305 Section 4 の簡易版だが**先頭 family は IPv4 に固定**する。純粋関数 (I/O 無し)。
///
/// family 内の順序は入力 (Windows の getaddrinfo は RFC 6724 で並べ替え済み) を保存する。単一
/// family / IP リテラルでは入力と同一列を返す (挙動不変)。
///
/// **`filter_candidates` が許可済み候補に対して適用し、その後で cap を切る**。cap
/// (`max_resolved_ips_to_try`) は先頭から数えるため、AAAA が先行する dual-stack 宛先では並べ替え
/// 無しだと cap が IPv6 だけで埋まり、IPv4 候補が 1 つも試行されない (ADR-0011)。
///
/// 並べ替えを**判定の後段**に置くのが load-bearing: 判定の前段に置くと、
/// 拒否される IPv4 が先行した場合 (`private-v4, v6, private-v4, v6, public-v4` 等) に許可済みの
/// IPv6 だけで cap が埋まり、後方の公開 IPv4 が未評価のまま落ちる。「SEC-7/8 を迂回しない」ことと
/// 「cap 内に両 family が残る」ことは別の性質であり、後者は**許可済み集合に対して**並べ替えと cap を
/// 適用して初めて成立する。per-IP 判定は順序非依存なので、後段化しても判定結果は変わらない。
/// なお両 family が残るのは `max_resolved_ips_to_try >= 2` かつ両 family に許可済み候補がある場合
/// (`cap=1` では候補が 1 つしか残らないため IPv4 のみ。SPEC FR-P8 / ADR-0011)。
///
/// # なぜリゾルバ順 (RFC 8305 Section 4) ではなく IPv4 固定先頭か
/// 中継装置が先に TCP を終端すると、宛先への接続に失敗しても次候補を試せない。
/// IPv6 側だけが接続成立後に切断されるケースを避けるため、IPv4 から試す (ADR-0011)。
fn interleave_by_family(candidates: Vec<IpAddr>) -> Vec<IpAddr> {
    let (mut v6, mut v4): (VecDeque<IpAddr>, VecDeque<IpAddr>) =
        candidates.into_iter().partition(|ip| ip.is_ipv6());
    let mut out = Vec::with_capacity(v6.len() + v4.len());
    let mut prefer_v4 = true;
    while !v6.is_empty() && !v4.is_empty() {
        let picked = if prefer_v4 {
            v4.pop_front()
        } else {
            v6.pop_front()
        };
        out.push(picked.expect("非空側から pop するため必ず Some"));
        prefer_v4 = !prefer_v4;
    }
    // 交互に取り切った残り (多い側の family) は順序を保存して後ろへ連結する。
    out.extend(v4);
    out.extend(v6);
    out
}

/// 解決済み候補 IP を内部宛先フィルタ (SEC-7/8) で振り分け、許可済み候補を family インターリーブ
/// して `max_resolved_ips_to_try` cap を適用する。純粋関数 (I/O 無し)。`establish_upstream` の
/// 候補分類ループの抽出。`dns.resolved` event と `allowed.is_empty()` の 403/502 分岐は呼び出し側に
/// 残す (seam は分類と順序決定のみ)。
///
/// 判定 → 並べ替え → cap の順序が load-bearing (`interleave_by_family` の doc 参照)。**cap は判定
/// ループでは打ち切らない**: 打ち切ると拒否 IP が先行したときに cap が片方の family で埋まり、
/// `rejected` / `had_internal` も評価済みの範囲しか反映しなくなる。全候補を判定してから許可済み集合
/// だけを切り詰めることで、cap と安全性判定を独立させる。
///
/// cap 適用と順序決定をこの関数に閉じることで、「`connect_candidates` へ渡してよいのは
/// `FilterOutcome.allowed` だけ」という SEC-7/8 の呼び出し規約が 1 箇所で守られる (uncapped な
/// 許可済み集合を呼び出し側へ露出しない)。
fn filter_candidates<T: Into<IpAddr>>(
    policy: &InternalDestPolicy,
    host_exempt: bool,
    max_resolved_ips_to_try: usize,
    candidates: Vec<T>,
) -> FilterOutcome {
    let mut allowed: Vec<IpAddr> = Vec::new();
    let mut rejected: Vec<IpAddr> = Vec::new();
    let mut had_internal = false;
    for ip in candidates {
        let ip = ip.into();
        if host_exempt || policy.is_allowed(ip) {
            allowed.push(ip);
        } else {
            had_internal = true;
            rejected.push(ip);
        }
    }
    let mut allowed = interleave_by_family(allowed);
    allowed.truncate(max_resolved_ips_to_try);
    FilterOutcome {
        allowed,
        rejected,
        had_internal,
    }
}

/// `connect_candidates` の時間予算 (NFR-8)。3 値の関係が要点なので個別引数にせず束ねる。
#[derive(Clone, Copy)]
struct ConnectBudget {
    /// 1 試行の上限 (`connect_timeout_ms`)。patient ラウンドの ceiling。
    per_attempt: Duration,
    /// probe ラウンド 1 試行の上限 (`connect_probe_timeout_ms`)。候補 2 つ以上のときだけ使う。
    /// **上限としてのみ使い、等分枠の下限には使わない** (理由は `connect_candidates` 内のコメント)。
    probe: Duration,
    /// 全候補・全ラウンドの合計上限 (`connect_attempt_total_timeout_ms`)。
    total: Duration,
}

impl ConnectBudget {
    /// 解決済み config から予算を組み立てる。**3 つの config キーと 3 つのフィールドの対応**を
    /// ここ 1 箇所に閉じ、`budget_from_config_maps_each_key` で固定する (対応を取り違えると
    /// 例えば probe ラウンドが 1 候補あたり 10s を与える = IPv4 未試行の再発になるが、`ConnectBudget` を
    /// 直接組むテストでは検出できないため)。
    ///
    /// `probe <= per_attempt` は `Config::resolve` のクランプが保証する (config 側が唯一の
    /// 構築口)。ここで再クランプはしないが、破れると probe ラウンドが per-attempt 上限を
    /// 超えるため、`Config` 側の検証を外す場合はこの前提を移すこと。
    fn from_config(config: &Config) -> Self {
        Self {
            per_attempt: Duration::from_millis(config.connect_timeout_ms),
            probe: Duration::from_millis(config.connect_probe_timeout_ms),
            total: Duration::from_millis(config.connect_attempt_total_timeout_ms),
        }
    }
}

/// `targets` へ per-attempt / total deadline 予算内で接続を試みる (NFR-8, AC-25/53)。
/// `establish_upstream` の接続試行ループの抽出。`connect` を引数化してテストが実ソケットを
/// 排除した hermetic な connector (hang / 未呼び出し) を注入できるようにする。production は
/// `TcpStream::connect` をそのまま渡す。
///
/// # 予算配分
/// 候補が **2 つ以上**あるときは 2 ラウンド構成にする:
/// 1. **probe ラウンド** — 各候補を `probe` (既定 1s) 上限で一巡し、死んでいる family を早く捨てる。
/// 2. **patient ラウンド** — 上限を `per_attempt` へ引き上げてもう一巡し、「遅いが生きている」
///    宛先を取りこぼさない。
///
/// どちらのラウンドでも 1 試行の枠は「残予算 ÷ 残候補数」を超えない (下限は設けない)。
///
/// これは「先頭候補が `per_attempt` を丸ごと消費し、総予算切れで後続 family へ到達できない」
/// 事態を防ぐため。候補が **1 つのときは probe ラウンドを行わない**
/// (フォールバック先が無く早期打ち切りに利が無い)。このとき枠は `per_attempt.min(remaining)` に
/// 一致するため、**単一候補経路の挙動は従来と同一**。どのラウンドでも `total` は超えない。
///
/// # 適用範囲 (ADR-0011)
/// 中継装置が TCP を終端する構成では、宛先に到達する前に `connect` が成功しうる。
/// 接続成立**後**に相手が切断する経路は
/// この関数の射程外で、候補を張り直さない (確立済みトンネルの再接続は非冪等な通信を壊す)。
/// SPEC AC-53 に非保証として明記済み。
///
/// # SEC-7/8 呼び出し規約 (load-bearing)
/// `targets` は**無検証**で試行される。呼び出し側は必ず `filter_candidates` を通過した `allowed`
/// のみを `SocketAddr` 化して渡すこと。未フィルタ IP を渡すと内部宛先フィルタ (SEC-7/8) を回避する。
/// この seam は**モジュール private** とし、呼び出し元を `establish_upstream` (同一モジュール) の
/// 1 箇所に構造的に制限する (他モジュールからは呼べない)。第 2 の呼び出し元を足す場合は SEC レビュー必須。
///
/// `debug` は呼び出し側が接続 1 本の冒頭で 1 度だけ評価したスナップショットを渡す (再取得しない)。
/// これにより reconfigure でログレベルが動的変更されても 1 接続内の event 判定が一貫する (挙動不変)。
async fn connect_candidates<F, Fut>(
    shared: &Arc<Shared>,
    conn_id: u64,
    targets: Vec<SocketAddr>,
    budget: ConnectBudget,
    debug: bool,
    connect: F,
) -> Result<TcpStream, ProxyError>
where
    F: Fn(SocketAddr) -> Fut,
    Fut: std::future::Future<Output = std::io::Result<TcpStream>>,
{
    let ConnectBudget {
        per_attempt,
        probe,
        total,
    } = budget;
    // 総予算の deadline は `timeout` と同じ tokio 時計で持つ (production では std::time::Instant と
    // 同一挙動。`start_paused` のテストで予算配分を実時間ゼロで駆動できるようにするため)。
    let deadline = tokio::time::Instant::now() + total;
    let mut last_err = String::from("全候補への接続に失敗しました");
    let mut timed_out = false;

    // (ラウンド名, 1 試行の上限)。候補 1 つでは probe ラウンドを飛ばし、従来どおり per_attempt の
    // 1 巡だけにする。
    let rounds: &[(&str, Duration)] = if targets.len() >= 2 {
        &[("probe", probe), ("full", per_attempt)]
    } else {
        &[("full", per_attempt)]
    };

    'rounds: for &(round, ceiling) in rounds {
        // 残予算を残候補数で等分した枠。速く失敗した候補の余りは後続候補へ自動的に再配分される。
        //
        // **等分枠に下限を置かない**のが load-bearing: 下限 (probe) を置くと
        // 総予算が厳しい設定で先頭候補が残予算を独占し、後続候補が 1 度も試行されない
        // 事態が再発する。実測した破れ方は 2 つとも「下限が等分枠を上回る」領域で起きていた:
        //   - probe ラウンド: total=1s / probe=1s / 2 候補 → 先頭が 1s 全部を消費し 1 件のみ
        //   - patient ラウンド: total=6s / probe=1s / 4 候補 → 残 2s を先頭 2 件が 1s ずつ消費
        // 「probe で既に与えた時間より短い枠で再試行しても無駄」という下限の動機も成立しない:
        // probe ラウンド自体も等分するため、実際に与えた時間は probe 未満でありうる。
        //
        // 下限が無いので `fair_share <= remaining` が常に成り立ち (`left >= 1`)、候補 i は必ず
        // 後続へ予算を残す = `total` を超えない (別途 `.min(remaining)` でクランプする必要もない)。
        // ただしこの保証は**予算配分上のもの**で、実時間ではタイマ粒度により 1 試行が枠を数 ms
        // 超えうる。総予算が候補数 × タイマ粒度を下回る極小設定では全候補に届かない。
        let mut left = targets.len();
        for addr in &targets {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                timed_out = true;
                break 'rounds;
            }
            let attempt = ceiling.min(remaining / left as u32);
            left -= 1;
            if debug {
                shared.event(
                    EventLogLevel::Debug,
                    false,
                    "upstream.connecting",
                    Some(conn_id),
                    "upstream へ接続を試みます",
                    EventFields::new()
                        .with("addr", addr.to_string())
                        .with("round", round),
                );
            }
            match timeout(attempt, connect(*addr)).await {
                Ok(Ok(s)) => {
                    if debug {
                        shared.event(
                            EventLogLevel::Debug,
                            false,
                            "upstream.connected",
                            Some(conn_id),
                            "upstream へ接続しました",
                            EventFields::new()
                                .with("addr", addr.to_string())
                                .with("round", round),
                        );
                    }
                    return Ok(s);
                }
                Ok(Err(e)) => last_err = format!("{addr} 接続失敗: {e}"),
                Err(_) => {
                    timed_out = true;
                    last_err = format!("{addr} 接続タイムアウト");
                }
            }
        }
    }

    if debug {
        shared.event(
            EventLogLevel::Debug,
            false,
            "upstream.failed",
            Some(conn_id),
            &last_err,
            EventFields::new().with("timed_out", timed_out),
        );
    }
    if timed_out {
        Err(ProxyError::error(
            STATUS_GATEWAY_TIMEOUT,
            Reason::UpstreamUnreachable,
            last_err,
        ))
    } else {
        Err(ProxyError::error(
            STATUS_BAD_GATEWAY,
            Reason::UpstreamUnreachable,
            last_err,
        ))
    }
}

/// 宛先 host:port を解決し、許可された IPv4/IPv6 候補へ接続する (CONNECT / HTTP 共通)。
pub(crate) async fn establish_upstream(
    shared: &Arc<Shared>,
    conn_id: u64,
    host: &str,
    port: u16,
) -> Result<TcpStream, ProxyError> {
    let debug = shared.logs.event_enabled(EventLogLevel::Debug);
    // 宛先ポート制限 (SEC-6, AC-13)。
    if !shared.config.dest_port_allowed(port) {
        return Err(ProxyError::rejected(
            STATUS_FORBIDDEN,
            Reason::InternalDestDenied,
            format!("許可外の宛先ポート: {port}"),
        ));
    }

    // DNS 名前解決を dns_timeout で包む。Windows リゾルバのハング時に permit を
    // 長時間占有させない。接続試行予算 (connect_attempt_total_timeout_ms) とは独立。
    let dns_timeout = Duration::from_millis(shared.config.dns_timeout_ms);
    if debug {
        shared.event(
            EventLogLevel::Debug,
            false,
            "dns.started",
            Some(conn_id),
            "DNS 解決を開始",
            EventFields::new().with("host", host.to_string()),
        );
    }
    let candidates = match resolve_within(dns_timeout, resolve_host(host, port)).await {
        Ok(c) => c,
        Err(e) => {
            // dns_timeout 超過は 504 (名前解決タイムアウト)。debug で dns.timeout を残し、
            // それ以外の DNS 失敗は dns.failed に詳細分類 (`kind`) を載せる。
            if debug {
                if e.reason == Reason::DnsError(DnsErrorKind::Timeout) {
                    shared.event(
                        EventLogLevel::Debug,
                        false,
                        "dns.timeout",
                        Some(conn_id),
                        "DNS 解決がタイムアウトしました",
                        EventFields::new().with("host", host.to_string()),
                    );
                } else if let Some(kind) = e.reason.dns_error_kind() {
                    shared.event(
                        EventLogLevel::Debug,
                        false,
                        "dns.failed",
                        Some(conn_id),
                        &e.message,
                        EventFields::new()
                            .with("host", host.to_string())
                            .with("kind", kind.as_str()),
                    );
                }
            }
            return Err(e);
        }
    };

    // 内部宛先フィルタ (SEC-7/8, AC-14/21)。ホスト名の明示例外がある場合はスキップ。
    // 通信内容は記録せず host までに留める (SEC)。判定根拠として採用/拒否 IP は記録する。
    let host_exempt = shared.config.private_dest_host_allowed(host);
    // 判定 → family インターリーブ → cap は filter_candidates に閉じている (FR-P8)。
    let outcome = filter_candidates(
        &shared.internal_policy,
        host_exempt,
        shared.config.max_resolved_ips_to_try,
        candidates,
    );
    if debug {
        shared.event(
            EventLogLevel::Debug,
            false,
            "dns.resolved",
            Some(conn_id),
            "DNS 解決完了",
            EventFields::new()
                .with("host", host.to_string())
                .with(
                    "accepted",
                    outcome
                        .allowed
                        .iter()
                        .map(|i| i.to_string())
                        .collect::<Vec<_>>(),
                )
                .with(
                    "rejected",
                    outcome
                        .rejected
                        .iter()
                        .map(|i| i.to_string())
                        .collect::<Vec<_>>(),
                )
                .with("host_exempt", host_exempt),
        );
    }
    if outcome.allowed.is_empty() {
        if outcome.had_internal {
            return Err(ProxyError::rejected(
                STATUS_FORBIDDEN,
                Reason::InternalDestDenied,
                "宛先が内部レンジに解決されました",
            ));
        }
        return Err(ProxyError::error(
            STATUS_BAD_GATEWAY,
            Reason::DnsError(DnsErrorKind::NoAddress),
            "接続可能な IP 宛先がありません",
        ));
    }

    // 候補へ順に接続。全体タイムアウトと候補数で上限 (NFR-8, AC-25/53)。
    let budget = ConnectBudget::from_config(&shared.config);
    let targets: Vec<SocketAddr> = outcome
        .allowed
        .iter()
        .map(|ip| SocketAddr::new(*ip, port))
        .collect();
    connect_candidates(
        shared,
        conn_id,
        targets,
        budget,
        debug,
        TcpStream::connect::<SocketAddr>,
    )
    .await
}

/// `host:port` をパースする。
fn split_host_port(target: &str) -> Result<(String, u16), ProxyError> {
    if target.starts_with('[') {
        let end = target.find(']').ok_or_else(|| {
            ProxyError::error(
                STATUS_BAD_REQUEST,
                Reason::RequestParseError,
                "IPv6 宛先の ] がありません",
            )
        })?;
        let host = &target[1..end];
        let port_str = target[end + 1..].strip_prefix(':').ok_or_else(|| {
            ProxyError::error(
                STATUS_BAD_REQUEST,
                Reason::RequestParseError,
                "CONNECT 先に port がありません",
            )
        })?;
        host.parse::<std::net::Ipv6Addr>().map_err(|_| {
            ProxyError::error(
                STATUS_BAD_REQUEST,
                Reason::RequestParseError,
                "不正な IPv6 宛先",
            )
        })?;
        let port = port_str.parse().map_err(|_| {
            ProxyError::error(
                STATUS_BAD_REQUEST,
                Reason::RequestParseError,
                format!("不正な port: {port_str}"),
            )
        })?;
        return Ok((host.to_string(), port));
    }
    let (host, port_str) = target.rsplit_once(':').ok_or_else(|| {
        ProxyError::error(
            STATUS_BAD_REQUEST,
            Reason::RequestParseError,
            "CONNECT 先に port がありません",
        )
    })?;
    if host.is_empty() {
        return Err(ProxyError::error(
            STATUS_BAD_REQUEST,
            Reason::RequestParseError,
            "CONNECT 先の host が空です",
        ));
    }
    let port: u16 = port_str.parse().map_err(|_| {
        ProxyError::error(
            STATUS_BAD_REQUEST,
            Reason::RequestParseError,
            format!("不正な port: {port_str}"),
        )
    })?;
    Ok((host.to_string(), port))
}

/// 名前解決 future を `dns_timeout` で包む。超過時は 504 + 「名前解決タイムアウト」。
/// 解決処理を future 引数で受けることで、テストから完了しない resolver を注入して
/// 実 DNS / 実時間に依存せずタイムアウト経路を検証できる (リテラル fast path は即時)。
pub(crate) async fn resolve_within<T>(
    dns_timeout: Duration,
    fut: impl std::future::Future<Output = Result<Vec<T>, ProxyError>>,
) -> Result<Vec<T>, ProxyError> {
    match timeout(dns_timeout, fut).await {
        Ok(r) => r,
        Err(_) => Err(ProxyError::error(
            STATUS_GATEWAY_TIMEOUT,
            Reason::DnsError(DnsErrorKind::Timeout),
            "名前解決タイムアウト",
        )),
    }
}

/// `lookup_host` の失敗を `dns_error_kind` へ分類する。Windows の getaddrinfo は
/// 否定応答 (NXDOMAIN 等) を `WSAHOST_NOT_FOUND` (11001) で返すため raw OS error で判定し、
/// それ以外 (`WSATRY_AGAIN` 等) は `resolver_error` に束ねる (OS resolver からは per-query の
/// 詳細が得られない制約。SPEC FR-L8)。
pub(crate) fn classify_lookup_error(e: &std::io::Error) -> DnsErrorKind {
    /// Windows Sockets の「そのホストは見つからない」(getaddrinfo の EAI_NONAME 相当)。
    const WSAHOST_NOT_FOUND: i32 = 11001;
    match e.raw_os_error() {
        Some(WSAHOST_NOT_FOUND) => DnsErrorKind::HostNotFound,
        _ => DnsErrorKind::ResolverError,
    }
}

/// host を IPv4/IPv6 アドレスへ解決する。Windows 側で 1 回解決する (SEC-7)。
pub(crate) async fn resolve_host(host: &str, port: u16) -> Result<Vec<IpAddr>, ProxyError> {
    if let Ok(ip) = host.parse::<IpAddr>() {
        return Ok(vec![ip]);
    }
    let iter = tokio::net::lookup_host((host, port)).await.map_err(|e| {
        ProxyError::error(
            STATUS_BAD_GATEWAY,
            Reason::DnsError(classify_lookup_error(&e)),
            format!("名前解決失敗: {e}"),
        )
    })?;
    let addrs: Vec<IpAddr> = iter.map(|sa| sa.ip()).collect();
    if addrs.is_empty() {
        return Err(ProxyError::error(
            STATUS_BAD_GATEWAY,
            Reason::DnsError(DnsErrorKind::NoAddress),
            "IP アドレスが見つかりません",
        ));
    }
    Ok(addrs)
}

/// 1 回の write の結果。
pub(crate) enum BoundedWrite {
    Done,
    Timeout,
    Shutdown,
    Err(std::io::Error),
}

/// `data` 全体の書き込みを `write_timeout` と `shutdown` に競合させる (NFR-5)。
///
/// 相手が読まず TCP backpressure がかかると `write_all().await` は無期限ブロックし、
/// idle timeout も shutdown も観測されず permit を占有する。これを防ぐため、書き込みを
/// `write_timeout` (idle とは独立した短い上限) と graceful shutdown 通知に競合させる。
/// timeout は呼び出し毎にリセットするため、フル stuck を `write_timeout` で打ち切る
/// (deadline は呼び出し全体で 1 つ。内部の write 単位では延長しない)。
///
/// 戻り値は (実際に送信できたバイト数, 終了理由)。`write_all` の一括 await ではなく明示的な
/// write ループにすることで、途中まで書けた後の timeout / shutdown / I/O 失敗でも既送信分を
/// 呼び出し側が `bytes_up`/`bytes_down`・ライブ転送量へ計上できる (
/// `Done` のとき送信バイト数 == `data.len()`)。
pub(crate) async fn write_all_bounded<W>(
    w: &mut W,
    data: &[u8],
    write_timeout: Duration,
    shutdown: &mut watch::Receiver<bool>,
) -> (u64, BoundedWrite)
where
    W: AsyncWriteExt + Unpin,
{
    let deadline = Instant::now() + write_timeout;
    let mut written: usize = 0;
    while written < data.len() {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return (written as u64, BoundedWrite::Timeout);
        }
        tokio::select! {
            biased;
            _ = shutdown.changed() => return (written as u64, BoundedWrite::Shutdown),
            r = timeout(remaining, w.write(&data[written..])) => match r {
                Err(_) => return (written as u64, BoundedWrite::Timeout),
                // write が 0 を返し続けると無限ループするため WriteZero として打ち切る
                // (`write_all` と同じ扱い)。
                Ok(Ok(0)) => {
                    return (
                        written as u64,
                        BoundedWrite::Err(std::io::ErrorKind::WriteZero.into()),
                    );
                }
                Ok(Ok(n)) => written += n,
                Ok(Err(e)) => return (written as u64, BoundedWrite::Err(e)),
            },
        }
    }
    (written as u64, BoundedWrite::Done)
}

/// `BoundedWrite` の非 Done をログ文言にする。proxy / http で共用する。
pub(crate) fn bounded_write_reason(outcome: BoundedWrite, what: &str) -> String {
    match outcome {
        BoundedWrite::Done => format!("{what}: 完了"),
        BoundedWrite::Timeout => format!("{what}が書き込みタイムアウトを超過しました"),
        BoundedWrite::Shutdown => format!("graceful shutdown 中に{what}を中断しました"),
        BoundedWrite::Err(e) => format!("{what}に失敗しました: {e}"),
    }
}

/// relay の終了分類。`relay.closed` event の `end_reason` と接続ログの
/// outcome/reason の両方をここから導出する (単一の正。文字列推測しない)。
#[derive(Debug)]
pub(crate) enum RelayEnd {
    /// 両側 EOF (正規終端。outcome=ok)。
    BothEof,
    /// idle timeout 満了 (正規終端扱い。outcome=ok)。
    IdleTimeout,
    /// graceful shutdown 通知による中断 (運用停止。outcome=ok)。
    Shutdown,
    /// peer の reset/abort。outcome=closed + reset/abort 系 reason。
    Closed(ClosedReason, String),
    /// その他の中継失敗。outcome=error / reason=relay_error。
    Error(String),
}

impl RelayEnd {
    /// `relay.closed` event の `end_reason` 安定文字列。
    pub(crate) fn end_reason(&self) -> &'static str {
        match self {
            RelayEnd::BothEof => "both_eof",
            RelayEnd::IdleTimeout => "idle_timeout",
            RelayEnd::Shutdown => "graceful_shutdown",
            RelayEnd::Closed(reason, _) => reason.as_str(),
            RelayEnd::Error(_) => "error",
        }
    }

    /// `relay.closed` event の `outcome` (接続ログの outcome と同じ分類)。
    pub(crate) fn outcome(&self) -> Outcome {
        match self {
            RelayEnd::BothEof | RelayEnd::IdleTimeout | RelayEnd::Shutdown => Outcome::Ok,
            RelayEnd::Closed(..) => Outcome::Closed,
            RelayEnd::Error(_) => Outcome::Error,
        }
    }
}

/// 中継 I/O 失敗の発生側 (どちらの socket で失敗したか)。`closed_reason_for` の分類キー。
#[derive(Debug, Clone, Copy)]
pub(crate) enum RelayPeer {
    Client,
    Upstream,
}

/// 中継 I/O 失敗のうち peer の reset/abort を `outcome=closed` の reason へ分類する。
/// 該当しない失敗 (write timeout・その他 I/O) は `None` (呼び出し側が relay_error にする)。
/// `io::ErrorKind` を発生源で直接判定し、`error` 文字列からの推測はしない (FR-L1)。
pub(crate) fn closed_reason_for(peer: RelayPeer, kind: std::io::ErrorKind) -> Option<ClosedReason> {
    use std::io::ErrorKind::{ConnectionAborted, ConnectionReset};
    match (peer, kind) {
        (RelayPeer::Client, ConnectionReset) => Some(ClosedReason::ClientReset),
        (RelayPeer::Client, ConnectionAborted) => Some(ClosedReason::ClientAborted),
        // upstream 側は reset / abort を区別せず upstream_reset に束ねる (ADR-0009 の語彙)。
        (RelayPeer::Upstream, ConnectionReset | ConnectionAborted) => {
            Some(ClosedReason::UpstreamReset)
        }
        _ => None,
    }
}

/// I/O 失敗 (`detail` は人間可読の文言) を `RelayEnd` へ分類する。reset/abort → `Closed`、
/// それ以外 → `Error` (relay_error)。
fn classify_relay_err(peer: RelayPeer, kind: std::io::ErrorKind, detail: String) -> RelayEnd {
    match closed_reason_for(peer, kind) {
        Some(reason) => RelayEnd::Closed(reason, detail),
        None => RelayEnd::Error(detail),
    }
}

/// `write_all_bounded` の非 Done・非 Shutdown (Timeout / Err) を `RelayEnd` へ分類する。
/// Err は `io::ErrorKind` で reset/abort を弁別し、文言は従来どおり `bounded_write_reason`。
fn classify_bounded_err(peer: RelayPeer, w: BoundedWrite, what: &str) -> RelayEnd {
    match w {
        BoundedWrite::Err(e) => {
            let kind = e.kind();
            classify_relay_err(peer, kind, bounded_write_reason(BoundedWrite::Err(e), what))
        }
        other => RelayEnd::Error(bounded_write_reason(other, what)),
    }
}

/// アイドルタイムアウトと shutdown を監視する双方向中継。
/// 戻り値は (上りバイト, 下りバイト, 終了分類 [`RelayEnd`])。各 write は `write_timeout` と
/// shutdown に競合させ、backpressure 詰まりを idle ではなく write_timeout で打ち切る。
/// 片側 EOF (half-close) では対応する peer の書込側のみ FIN を伝搬し、逆方向は自身の
/// EOF / idle / shutdown まで中継を継続する (half-close するプロトコルの
/// in-flight 応答を切り詰めない)。
/// `live` はライブ転送量カウンタ (FR-D3 ⑥)。chunk ごとの Relaxed 原子加算のみで、hot path に
/// ロック・I/O・購読者判定を持ち込まない。
async fn relay(
    client: TcpStream,
    upstream: TcpStream,
    idle: Duration,
    write_timeout: Duration,
    mut shutdown: watch::Receiver<bool>,
    live: Arc<crate::tap::ConnBytes>,
) -> (u64, u64, RelayEnd) {
    let (mut cr, mut cw) = client.into_split();
    let (mut ur, mut uw) = upstream.into_split();
    let mut up: u64 = 0;
    let mut down: u64 = 0;
    let mut cbuf = vec![0u8; RELAY_BUF_BYTES];
    let mut ubuf = vec![0u8; RELAY_BUF_BYTES];
    let mut end: Option<RelayEnd> = None;
    let mut deadline = Instant::now() + idle;
    let mut client_eof = false;
    let mut upstream_eof = false;

    while !(client_eof && upstream_eof) {
        let sleep = tokio::time::sleep_until(tokio::time::Instant::from_std(deadline));
        tokio::select! {
            biased;
            _ = shutdown.changed() => {
                end = Some(RelayEnd::Shutdown);
                break;
            }
            _ = sleep => {
                end = Some(RelayEnd::IdleTimeout);
                break;
            }
            r = cr.read(&mut cbuf), if !client_eof => {
                match r {
                    Ok(0) => {
                        // half-close: upstream へ FIN を伝搬し、下り方向の中継は継続する。
                        // FIN 伝搬失敗はソケット死を意味するので end に載せて打ち切る
                        // (無視すると idle 満了まで沈黙し outcome=ok で閉じてしまう)。
                        client_eof = true;
                        if let Err(e) = uw.shutdown().await {
                            end = Some(classify_relay_err(RelayPeer::Upstream, e.kind(),
                                format!("upstream への FIN 伝搬 (half-close) 失敗: {e}")));
                            break;
                        }
                        deadline = Instant::now() + idle;
                    }
                    Ok(n) => {
                        // 部分書込後の失敗でも既送信分を計上する (Done なら sent == n)。
                        let (sent, res) = write_all_bounded(&mut uw, &cbuf[..n], write_timeout, &mut shutdown).await;
                        up += sent;
                        live.add_up(sent);
                        match res {
                            BoundedWrite::Done => {}
                            BoundedWrite::Shutdown => { end = Some(RelayEnd::Shutdown); break; }
                            other => { end = Some(classify_bounded_err(RelayPeer::Upstream, other, "upstream への書き込み")); break; }
                        }
                        deadline = Instant::now() + idle;
                    }
                    Err(e) => {
                        end = Some(classify_relay_err(RelayPeer::Client, e.kind(),
                            format!("client 読み取り失敗: {e}")));
                        break;
                    }
                }
            }
            r = ur.read(&mut ubuf), if !upstream_eof => {
                match r {
                    Ok(0) => {
                        // half-close: client へ FIN を伝搬し、上り方向の中継は継続する。
                        upstream_eof = true;
                        if let Err(e) = cw.shutdown().await {
                            end = Some(classify_relay_err(RelayPeer::Client, e.kind(),
                                format!("client への FIN 伝搬 (half-close) 失敗: {e}")));
                            break;
                        }
                        deadline = Instant::now() + idle;
                    }
                    Ok(n) => {
                        // 部分書込後の失敗でも既送信分を計上する (Done なら sent == n)。
                        let (sent, res) = write_all_bounded(&mut cw, &ubuf[..n], write_timeout, &mut shutdown).await;
                        down += sent;
                        live.add_down(sent);
                        match res {
                            BoundedWrite::Done => {}
                            BoundedWrite::Shutdown => { end = Some(RelayEnd::Shutdown); break; }
                            other => { end = Some(classify_bounded_err(RelayPeer::Client, other, "client への書き込み")); break; }
                        }
                        deadline = Instant::now() + idle;
                    }
                    Err(e) => {
                        end = Some(classify_relay_err(RelayPeer::Upstream, e.kind(),
                            format!("upstream 読み取り失敗: {e}")));
                        break;
                    }
                }
            }
        }
    }

    let _ = cw.shutdown().await;
    let _ = uw.shutdown().await;
    (up, down, end.unwrap_or(RelayEnd::BothEof))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proxy::test_support::*;

    /// CONNECT 成功経路を実 upstream (echo) で駆動し、成功接続ログの 1 行を回収する。
    /// 拒否系の `run_conn_log_e2e` は loopback 内部拒否 + ephemeral ポート非許可で 200 まで
    /// 届かないため、127/8 と upstream ポートを許可した成功専用ハーネスを分ける。CONNECT 要求の
    /// 末尾に `prefix` を同梱し、`read_request_head` の over-read で `handle_connect` へ先行転送
    /// バイトを渡す。`reset_close=true` は echo 受領後に SO_LINGER=0 で client を閉じて RST を
    /// 送出させ、outcome=closed / reason=client_reset 経路を駆動する。event を debug で
    /// 出し、`relay.closed` (end_reason 付き) も併せて回収して返す。
    async fn run_connect_success_e2e(
        tag: &str,
        prefix: &[u8],
        reset_close: bool,
    ) -> (serde_json::Value, String, serde_json::Value) {
        use crate::config::{CliOverrides, FileConfig};

        // fake upstream: 受信バイトをそのまま返し、client EOF (proxy の write 半閉) で閉じる echo。
        let upstream = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let up_port = upstream.local_addr().unwrap().port();
        tokio::spawn(async move {
            if let Ok((mut sock, _)) = upstream.accept().await {
                let mut buf = [0u8; 1024];
                loop {
                    match sock.read(&mut buf).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            if sock.write_all(&buf[..n]).await.is_err() {
                                break;
                            }
                        }
                    }
                }
            }
        });

        let log = std::env::temp_dir().join(format!("wnp-e2e-{tag}.jsonl"));
        let _ = std::fs::remove_file(&log);
        let logs = Arc::new(
            LogManager::build(
                Some(&log),
                Some(&log),
                // relay.closed (debug) の end_reason も検証対象にするため debug で出す。
                EventLogLevel::Debug,
                false,
                crate::logging::RotationPolicy::off(),
            )
            .unwrap(),
        );
        // loopback upstream を成功させるため 127/8 と ephemeral upstream ポートを許可する。
        let mut cfg = Config::resolve(
            FileConfig {
                network_mode: Some("mirrored".into()),
                shutdown_timeout_ms: Some(300),
                allow_dest_ports: Some(vec![up_port]),
                allow_private_dest_cidrs: Some(vec!["127.0.0.0/8".into()]),
                ..Default::default()
            },
            CliOverrides::default(),
        )
        .unwrap();
        cfg.port = 0;

        let (stop_tx, stop_rx) = watch::channel(false);
        let (ev_tx, mut ev_rx) = mpsc::unbounded_channel();
        let server = tokio::spawn(serve(
            cfg,
            logs,
            Arc::new(crate::tap::ConnTap::new()),
            stop_rx,
            Some(ev_tx),
        ));

        let port = loop {
            match ev_rx.recv().await {
                Some(ProxyEvent::Listening { port, .. }) => break port,
                Some(_) => continue,
                None => panic!("listener が起動しませんでした"),
            }
        };

        let mut client = TcpStream::connect(format!("127.0.0.1:{port}"))
            .await
            .unwrap();
        let mut req = format!(
            "CONNECT 127.0.0.1:{up_port} HTTP/1.1\r\nHost: 127.0.0.1:{up_port}\r\nUser-Agent: test-agent/1.0\r\n\r\n"
        )
        .into_bytes();
        req.extend_from_slice(prefix);
        client.write_all(&req).await.unwrap();
        client.flush().await.unwrap();

        // 200 応答 + echo された prefix を読み切ってから閉じる。読み切らずに閉じると relay の
        // client 書込が失敗し outcome=error になり得るため、echo 到達を待ってから EOF を送る。
        let mut got = Vec::new();
        let mut buf = [0u8; 256];
        while prefix.is_empty() || !got.windows(prefix.len()).any(|w| w == prefix) {
            match client.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => got.extend_from_slice(&buf[..n]),
            }
        }
        // reset_close: SO_LINGER=0 で drop し FIN でなく RST を送出する (closed 経路。ADR-0009)。
        // それ以外は通常 close → 両側 EOF → relay 正常終了 → finish_ok。
        // set_linger の deprecation 理由 (drop 時のブロック) は timeout=0 の即時 RST では
        // 発生しないため、テスト専用の RST 注入手段として意図的に使う。
        #[allow(deprecated)]
        if reset_close {
            client.set_linger(Some(Duration::ZERO)).unwrap();
        }
        drop(client);

        // 接続ログと relay.closed event は別 sink・別 writer のため書込順序は非保証。
        // 両方が現れるまで polling する。
        let mut rec = None;
        let mut relay_closed = None;
        for _ in 0..50 {
            tokio::time::sleep(Duration::from_millis(40)).await;
            if let Ok(text) = std::fs::read_to_string(&log) {
                for line in text.lines() {
                    if let Ok(v) = serde_json::from_str::<serde_json::Value>(line) {
                        if v["type"] == "connection" {
                            rec = Some((v, line.to_string()));
                        } else if v["event"] == "relay.closed" {
                            relay_closed = Some(v);
                        }
                    }
                }
                if rec.is_some() && relay_closed.is_some() {
                    break;
                }
            }
        }

        let _ = stop_tx.send(true);
        let _ = server.await;
        let _ = std::fs::remove_file(&log);
        let (v, raw) = rec.expect("接続ログ (connection) が出るべき");
        let relay_closed = relay_closed.expect("relay.closed (debug) が出るべき");
        (v, raw, relay_closed)
    }

    /// CONNECT 成功の接続ログ不変を実 upstream で固定する。今回
    /// `handle_connect` の `finish_ok` と `prefix_up + up` の byte 計上を触ったため、
    /// status=200 / outcome=ok / reason=null / error=null と、prefix 先行転送を含む
    /// bytes_up / bytes_down を回帰から守る。
    #[tokio::test]
    async fn connect_success_logs_ok_with_prefix_bytes() {
        let prefix = b"CLIENTHELLO"; // CONNECT 要求末尾に同梱 → handle_connect の prefix (先行転送)。
        let (v, raw, relay_closed) = run_connect_success_e2e("connect-ok", prefix, false).await;
        // 正常終了の relay.closed は end_reason=both_eof / outcome=ok。
        assert_eq!(relay_closed["fields"]["end_reason"], "both_eof");
        assert_eq!(relay_closed["fields"]["outcome"], "ok");
        assert_eq!(v["method"], "CONNECT", "{raw}");
        assert_eq!(v["outcome"], "ok", "{raw}");
        assert_eq!(v["status"], 200, "{raw}");
        assert!(v["reason"].is_null(), "ok の reason は null: {raw}");
        assert!(v["error"].is_null(), "ok の error は null: {raw}");
        assert_eq!(v["ua"], "test-agent/1.0", "{raw}");
        // prefix を upstream へ先行転送した分が bytes_up に、echo された分が bytes_down に載る。
        assert_eq!(v["bytes_up"].as_u64(), Some(prefix.len() as u64), "{raw}");
        assert_eq!(v["bytes_down"].as_u64(), Some(prefix.len() as u64), "{raw}");
        // 矩形スキーマ: DNS 失敗以外でも dns_error_kind キーは null で常時出力する。
        assert!(v["dns_error_kind"].is_null(), "{raw}");
    }

    /// closed e2e (ADR-0009): CONNECT 確立後に client が RST (SO_LINGER=0 close) で切断すると、接続ログは
    /// outcome=closed / reason=client_reset / status=200 になる (error/relay_error ではない)。
    /// relay.closed event も end_reason=client_reset / outcome=closed を運ぶ。
    #[tokio::test]
    async fn connect_client_reset_logs_closed_client_reset() {
        let prefix = b"CLIENTHELLO";
        let (v, raw, relay_closed) = run_connect_success_e2e("connect-rst", prefix, true).await;
        assert_eq!(v["method"], "CONNECT", "{raw}");
        assert_eq!(v["outcome"], "closed", "{raw}");
        assert_eq!(v["status"], 200, "200 送信済みを保持: {raw}");
        assert_eq!(v["reason"], "client_reset", "{raw}");
        assert!(
            !v["error"].is_null(),
            "closed は人間可読の詳細を error に残す: {raw}"
        );
        assert!(v["dns_error_kind"].is_null(), "{raw}");
        assert_eq!(relay_closed["fields"]["end_reason"], "client_reset");
        assert_eq!(relay_closed["fields"]["outcome"], "closed");
    }

    // --- e2e 接続ログ配線 (通常 close / idle break / shutdown drain) ---

    /// CONNECT 成功の双方向 relay を実 echo upstream で駆動し、接続ログ 1 行を回収する。
    /// `run_connect_success_e2e` の兄弟だが (a) CONNECT 末尾に prefix を付けず `bytes_up` を
    /// 200 応答後の relay コピー腕由来のみに分離し、(b) echo バッファを >=16 KiB に広げて
    /// 多チャンク累積を通し、(c) `post200_up` の write と下り echo の受信を並行 task にして
    /// relay の backpressure 自滅を避ける。通常 close 経路 (drop→both-EOF)
    /// なので接続ログは serve() 稼働中に enqueue され、既存ハーネス同様 poll→stop で安全に読める。
    async fn run_connect_bidi_e2e(
        tag: &str,
        post200_up: &[u8],
        down_len: usize,
    ) -> (serde_json::Value, String) {
        use crate::config::{CliOverrides, FileConfig};

        // fake upstream: 受信バイトの先頭 down_len 分だけ echo で返し、残りは沈黙して drain する。
        // 非対称 (up>down) を実現するため echo を down_len で打ち切る。打ち切り後も入力を読み続けて
        // 上り全量を吸収しないと、relay の up 方向 write が backpressure で詰まり write_timeout →
        // outcome=error に化ける。多チャンク検証のためバッファは >=16 KiB。
        let upstream = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let up_port = upstream.local_addr().unwrap().port();
        let echo_budget = down_len;
        tokio::spawn(async move {
            if let Ok((mut sock, _)) = upstream.accept().await {
                let mut buf = vec![0u8; 32 * 1024];
                let mut echoed = 0usize;
                loop {
                    match sock.read(&mut buf).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            if echoed < echo_budget {
                                let take = n.min(echo_budget - echoed);
                                if sock.write_all(&buf[..take]).await.is_err() {
                                    break;
                                }
                                echoed += take;
                            }
                            // echo 予算超過分は読み捨てる (上り全量を drain し backpressure を解消)。
                        }
                    }
                }
            }
        });

        let log = std::env::temp_dir().join(format!("wnp-e2e-{tag}.jsonl"));
        let _ = std::fs::remove_file(&log);
        let logs = Arc::new(
            LogManager::build(
                Some(&log),
                Some(&log),
                EventLogLevel::Info,
                false,
                crate::logging::RotationPolicy::off(),
            )
            .unwrap(),
        );
        let mut cfg = Config::resolve(
            FileConfig {
                network_mode: Some("mirrored".into()),
                shutdown_timeout_ms: Some(1000),
                allow_dest_ports: Some(vec![up_port]),
                allow_private_dest_cidrs: Some(vec!["127.0.0.0/8".into()]),
                ..Default::default()
            },
            CliOverrides::default(),
        )
        .unwrap();
        cfg.port = 0;

        let (stop_tx, stop_rx) = watch::channel(false);
        let (ev_tx, mut ev_rx) = mpsc::unbounded_channel();
        let server = tokio::spawn(serve(
            cfg,
            logs,
            Arc::new(crate::tap::ConnTap::new()),
            stop_rx,
            Some(ev_tx),
        ));

        let port = loop {
            match ev_rx.recv().await {
                Some(ProxyEvent::Listening { port, .. }) => break port,
                Some(_) => continue,
                None => panic!("listener が起動しませんでした"),
            }
        };

        let client = TcpStream::connect(format!("127.0.0.1:{port}"))
            .await
            .unwrap();
        let (mut crd, mut cwr) = client.into_split();

        // (1) CONNECT head 送信 (prefix なし)。
        let head = format!(
            "CONNECT 127.0.0.1:{up_port} HTTP/1.1\r\nHost: 127.0.0.1:{up_port}\r\nUser-Agent: test-agent/1.0\r\n\r\n"
        )
        .into_bytes();
        cwr.write_all(&head).await.unwrap();
        cwr.flush().await.unwrap();

        // (2) `HTTP/1.1 200 Connection Established\r\n\r\n` を受信し切る。
        let expect_200 = b"HTTP/1.1 200 Connection Established\r\n\r\n";
        let mut resp = Vec::new();
        let mut buf = [0u8; 256];
        while !resp
            .windows(expect_200.len())
            .any(|w| w == expect_200.as_slice())
        {
            match crd.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => resp.extend_from_slice(&buf[..n]),
            }
        }
        assert!(
            resp.windows(expect_200.len())
                .any(|w| w == expect_200.as_slice()),
            "200 応答を受信できませんでした: {resp:?}"
        );

        // (3) 並行に post200_up を write (別 task) しつつ、下り echo を down_len まで読む。
        //     単一タスクで write-all→read すると relay の backpressure に対して自滅する。
        let up_payload = post200_up.to_vec();
        let writer = tokio::spawn(async move {
            cwr.write_all(&up_payload).await.unwrap();
            cwr
        });

        let mut got_down = Vec::with_capacity(down_len);
        while got_down.len() < down_len {
            match crd.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => got_down.extend_from_slice(&buf[..n]),
            }
        }
        let cwr = writer.await.unwrap();

        // (4) echo バイトの一致を assert。upstream は受信順に echo するので down は up の prefix。
        assert_eq!(
            got_down.len(),
            down_len,
            "下り echo が down_len に届いていない"
        );
        assert_eq!(
            &got_down[..],
            &post200_up[..down_len],
            "下り echo が上り payload と一致しない (方向取り違え / 破損)"
        );

        // (5) client を閉じて両側 EOF → relay 正常終了 → finish_ok。
        drop(cwr);
        drop(crd);

        // 通常 close: 接続ログは serve 稼働中に enqueue される。既存ハーネス同様に poll→stop。
        let mut rec = None;
        for _ in 0..50 {
            tokio::time::sleep(Duration::from_millis(40)).await;
            if let Ok(text) = std::fs::read_to_string(&log) {
                for line in text.lines() {
                    if let Ok(v) = serde_json::from_str::<serde_json::Value>(line)
                        && v["type"] == "connection"
                    {
                        rec = Some((v, line.to_string()));
                    }
                }
                if rec.is_some() {
                    break;
                }
            }
        }

        let _ = stop_tx.send(true);
        let _ = server.await;
        let _ = std::fs::remove_file(&log);
        rec.expect("接続ログ (connection) が出るべき")
    }

    /// 200 応答後の双方向コピーが接続ログの bytes_up/bytes_down に正しく載る。
    /// 非対称サイズ (up=40 KiB / down=32 KiB) で up/down 取り違えを殺し、>16 KiB で多チャンク
    /// 累積 (`+= n` の反復) を serve()/log 越しに固定する。
    #[tokio::test]
    async fn connect_success_bidi_logs_bytes() {
        let up_len = 40 * 1024usize;
        let down_len = 32 * 1024usize;
        let post200_up = vec![0x5Au8; up_len];
        let (v, raw) = run_connect_bidi_e2e("connect-bidi", &post200_up, down_len).await;
        assert_eq!(v["method"], "CONNECT", "{raw}");
        assert_eq!(v["outcome"], "ok", "{raw}");
        assert_eq!(v["status"], 200, "{raw}");
        assert!(v["reason"].is_null(), "ok の reason は null: {raw}");
        assert!(v["error"].is_null(), "ok の error は null: {raw}");
        // prefix を付けていないので bytes_up は 200 後の relay コピー腕由来のみ。
        assert_eq!(v["bytes_up"].as_u64(), Some(up_len as u64), "{raw}");
        assert_eq!(v["bytes_down"].as_u64(), Some(down_len as u64), "{raw}");
    }

    /// idle timeout 切断 → 接続ログ outcome=ok。relay は idle break でも err=None を返し
    /// (`sleep => break`)、`handle_connect` の終端 match が `finish_ok(Some(200), …)` に落ちる配線を
    /// serve() 越しで固定する。deadline は std::Instant の実時計アンカーなので paused clock は使わず
    /// 短い実 idle (400ms) を注入する。stop 契機ではないが drain 系に準じ flush guard を適用し、
    /// server.await 後に `logs_test.shutdown()`→1 read で行の durability を確実にする。
    #[tokio::test]
    async fn connect_idle_break_logs_ok() {
        use crate::config::{CliOverrides, FileConfig};

        let idle_ms = 400u64;

        // fake upstream: accept 後に沈黙 (echo も EOF も返さない)。idle を発火させる。
        let upstream = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let up_port = upstream.local_addr().unwrap().port();
        tokio::spawn(async move {
            if let Ok((sock, _)) = upstream.accept().await {
                // ソケットを保持したまま沈黙し続ける (drop すると EOF になり idle 経路を外れる)。
                let _keep = sock;
                std::future::pending::<()>().await;
            }
        });

        let log = std::env::temp_dir().join("wnp-e2e-connect-idle.jsonl");
        let _ = std::fs::remove_file(&log);
        let logs = Arc::new(
            LogManager::build(
                Some(&log),
                Some(&log),
                EventLogLevel::Info,
                false,
                crate::logging::RotationPolicy::off(),
            )
            .unwrap(),
        );
        // flush guard: writer を drain+join するためテスト側で logs のハンドルを保持する。
        let logs_test = Arc::clone(&logs);
        let mut cfg = Config::resolve(
            FileConfig {
                network_mode: Some("mirrored".into()),
                connect_idle_timeout_ms: Some(idle_ms),
                shutdown_timeout_ms: Some(1000),
                allow_dest_ports: Some(vec![up_port]),
                allow_private_dest_cidrs: Some(vec!["127.0.0.0/8".into()]),
                ..Default::default()
            },
            CliOverrides::default(),
        )
        .unwrap();
        cfg.port = 0;

        let (stop_tx, stop_rx) = watch::channel(false);
        let (ev_tx, mut ev_rx) = mpsc::unbounded_channel();
        let server = tokio::spawn(serve(
            cfg,
            logs,
            Arc::new(crate::tap::ConnTap::new()),
            stop_rx,
            Some(ev_tx),
        ));

        let port = loop {
            match ev_rx.recv().await {
                Some(ProxyEvent::Listening { port, .. }) => break port,
                Some(_) => continue,
                None => panic!("listener が起動しませんでした"),
            }
        };

        let mut client = TcpStream::connect(format!("127.0.0.1:{port}"))
            .await
            .unwrap();
        let head = format!(
            "CONNECT 127.0.0.1:{up_port} HTTP/1.1\r\nHost: 127.0.0.1:{up_port}\r\nUser-Agent: test-agent/1.0\r\n\r\n"
        )
        .into_bytes();
        client.write_all(&head).await.unwrap();
        client.flush().await.unwrap();

        // 200 を受信し切ってから沈黙する (以降 read も write も close もしない)。
        let expect_200 = b"HTTP/1.1 200 Connection Established\r\n\r\n";
        let mut resp = Vec::new();
        let mut buf = [0u8; 256];
        while !resp
            .windows(expect_200.len())
            .any(|w| w == expect_200.as_slice())
        {
            match client.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => resp.extend_from_slice(&buf[..n]),
            }
        }
        assert!(
            resp.windows(expect_200.len())
                .any(|w| w == expect_200.as_slice()),
            "200 応答を受信できませんでした: {resp:?}"
        );

        // client も upstream も沈黙 → idle (400ms) で relay が閉じ、接続ログが出る。
        // 行の出現をもって idle が実際にトンネルを閉じたことを確認する (poll→存在で判定)。
        let mut appeared = false;
        for _ in 0..50 {
            tokio::time::sleep(Duration::from_millis(40)).await;
            if let Ok(text) = std::fs::read_to_string(&log)
                && text.lines().any(|l| {
                    serde_json::from_str::<serde_json::Value>(l)
                        .map(|v| v["type"] == "connection")
                        .unwrap_or(false)
                })
            {
                appeared = true;
                break;
            }
        }
        assert!(appeared, "idle break で接続ログが出るべき");

        // flush guard: 停止 → server.await → shutdown()(writer drain+join) → 1 read。
        drop(client);
        let _ = stop_tx.send(true);
        let _ = server.await;
        logs_test.shutdown();
        assert_eq!(
            logs_test.stats().degraded_drop,
            0,
            "idle 経路で行欠落 (degraded_drop) が起きてはならない"
        );

        let text = std::fs::read_to_string(&log).unwrap();
        let _ = std::fs::remove_file(&log); // assert 失敗時もファイルを残さない (read 済みなので先に消す)。
        let (v, raw) = text
            .lines()
            .filter_map(|l| {
                serde_json::from_str::<serde_json::Value>(l)
                    .ok()
                    .filter(|v| v["type"] == "connection")
                    .map(|v| (v, l.to_string()))
            })
            .next_back()
            .expect("接続ログ (connection) が出るべき");

        assert_eq!(v["method"], "CONNECT", "{raw}");
        assert_eq!(v["outcome"], "ok", "{raw}");
        assert_eq!(v["status"], 200, "{raw}");
        assert!(v["reason"].is_null(), "idle break の reason は null: {raw}");
        assert!(v["error"].is_null(), "ok の error は null: {raw}");
        // duration_ms >= idle: idle 下限を持つ経路が実際に走ったことの証明 (F6)。
        assert!(
            v["duration_ms"].as_u64().unwrap_or(0) >= idle_ms,
            "duration_ms は idle 下限 ({idle_ms}ms) 以上であるべき: {raw}"
        );
    }

    /// graceful shutdown drain → 接続ログ outcome=ok。serve の shutdown watch が per-conn
    /// relay の `shutdown.changed() => break` へ伝播し、relay が err=None を返して finish_ok に落ちる
    /// drain 配線を固定する。接続ログは stop 契機で enqueue されるため flush guard は必須:
    /// stop → server.await → `logs_test.shutdown()`(writer drain+join) → 1 read (poll なし)。
    #[tokio::test]
    async fn connect_shutdown_drain_logs_ok() {
        use crate::config::{CliOverrides, FileConfig};

        // fake upstream: accept 後に沈黙。トンネルは開いたまま静穏。
        let upstream = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let up_port = upstream.local_addr().unwrap().port();
        tokio::spawn(async move {
            if let Ok((sock, _)) = upstream.accept().await {
                let _keep = sock;
                std::future::pending::<()>().await;
            }
        });

        let log = std::env::temp_dir().join("wnp-e2e-connect-shutdown.jsonl");
        let _ = std::fs::remove_file(&log);
        let logs = Arc::new(
            LogManager::build(
                Some(&log),
                Some(&log),
                EventLogLevel::Info,
                false,
                crate::logging::RotationPolicy::off(),
            )
            .unwrap(),
        );
        let logs_test = Arc::clone(&logs);
        // idle は既定 (30 分) のまま → idle は発火しない。終端要因を shutdown drain に一意化する。
        let mut cfg = Config::resolve(
            FileConfig {
                network_mode: Some("mirrored".into()),
                shutdown_timeout_ms: Some(1000),
                allow_dest_ports: Some(vec![up_port]),
                allow_private_dest_cidrs: Some(vec!["127.0.0.0/8".into()]),
                ..Default::default()
            },
            CliOverrides::default(),
        )
        .unwrap();
        cfg.port = 0;

        let (stop_tx, stop_rx) = watch::channel(false);
        let (ev_tx, mut ev_rx) = mpsc::unbounded_channel();
        let server = tokio::spawn(serve(
            cfg,
            logs,
            Arc::new(crate::tap::ConnTap::new()),
            stop_rx,
            Some(ev_tx),
        ));

        let port = loop {
            match ev_rx.recv().await {
                Some(ProxyEvent::Listening { port, .. }) => break port,
                Some(_) => continue,
                None => panic!("listener が起動しませんでした"),
            }
        };

        let mut client = TcpStream::connect(format!("127.0.0.1:{port}"))
            .await
            .unwrap();
        let head = format!(
            "CONNECT 127.0.0.1:{up_port} HTTP/1.1\r\nHost: 127.0.0.1:{up_port}\r\nUser-Agent: test-agent/1.0\r\n\r\n"
        )
        .into_bytes();
        client.write_all(&head).await.unwrap();
        client.flush().await.unwrap();

        // 200 を受信し切ってからトンネルを開いたまま静穏に保つ。
        let expect_200 = b"HTTP/1.1 200 Connection Established\r\n\r\n";
        let mut resp = Vec::new();
        let mut buf = [0u8; 256];
        while !resp
            .windows(expect_200.len())
            .any(|w| w == expect_200.as_slice())
        {
            match client.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => resp.extend_from_slice(&buf[..n]),
            }
        }
        assert!(
            resp.windows(expect_200.len())
                .any(|w| w == expect_200.as_slice()),
            "200 応答を受信できませんでした: {resp:?}"
        );

        // stop 契機で in-flight トンネルを drain → relay が shutdown break で err=None → finish_ok。
        // flush guard: stop → server.await → shutdown() (writer drain+join) → 1 read (poll なし)。
        let _ = stop_tx.send(true);
        let _ = server.await;
        // client はトンネル drain 完了まで開いたまま保持し、終端要因を shutdown drain に一意化する。
        drop(client);
        logs_test.shutdown();
        assert_eq!(
            logs_test.stats().degraded_drop,
            0,
            "shutdown drain 経路で行欠落 (degraded_drop) が起きてはならない"
        );

        let text = std::fs::read_to_string(&log).unwrap();
        let _ = std::fs::remove_file(&log); // assert 失敗時もファイルを残さない (read 済みなので先に消す)。
        let (v, raw) = text
            .lines()
            .filter_map(|l| {
                serde_json::from_str::<serde_json::Value>(l)
                    .ok()
                    .filter(|v| v["type"] == "connection")
                    .map(|v| (v, l.to_string()))
            })
            .next_back()
            .expect(
                "shutdown drain で接続ログ (connection) が出るべき (欠落なら serve の drain 配線の真の欠陥)",
            );

        assert_eq!(v["method"], "CONNECT", "{raw}");
        assert_eq!(v["outcome"], "ok", "{raw}");
        assert_eq!(v["status"], 200, "{raw}");
        assert!(
            v["reason"].is_null(),
            "shutdown drain の reason は null: {raw}"
        );
        assert!(v["error"].is_null(), "ok の error は null: {raw}");
    }

    #[test]
    fn splits_host_port() {
        let (h, p) = split_host_port("example.com:443").unwrap();
        assert_eq!(h, "example.com");
        assert_eq!(p, 443);
    }

    #[test]
    fn rejects_missing_port() {
        assert!(split_host_port("example.com").is_err());
    }

    #[test]
    fn parses_ipv6_literal_target() {
        let (host, port) = split_host_port("[2001:db8::1]:443").unwrap();
        assert_eq!(host, "2001:db8::1");
        assert_eq!(port, 443);
    }

    #[tokio::test]
    async fn resolves_ipv4_literal() {
        let v = resolve_host("93.184.216.34", 443).await.unwrap();
        assert_eq!(v, vec!["93.184.216.34".parse::<IpAddr>().unwrap()]);
    }

    #[tokio::test]
    async fn resolves_ipv6_literal_host() {
        assert_eq!(
            resolve_host("2001:db8::1", 443).await.unwrap(),
            vec!["2001:db8::1".parse::<IpAddr>().unwrap()]
        );
    }

    /// 常に Pending を返すライタ (backpressure stuck の模擬)。
    struct PendingWriter;
    impl tokio::io::AsyncWrite for PendingWriter {
        fn poll_write(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
            _buf: &[u8],
        ) -> std::task::Poll<std::io::Result<usize>> {
            std::task::Poll::Pending
        }
        fn poll_flush(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Pending
        }
        fn poll_shutdown(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Pending
        }
    }

    #[tokio::test]
    async fn write_all_bounded_delivers_data() {
        let (mut a, mut b) = connected_pair().await;
        let (_tx, mut rx) = watch::channel(false);
        let (sent, outcome) =
            write_all_bounded(&mut a, b"hello-prefix", Duration::from_secs(5), &mut rx).await;
        assert!(matches!(outcome, BoundedWrite::Done));
        assert_eq!(sent, 12, "Done は全バイト送信");
        let mut buf = vec![0u8; 12];
        b.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"hello-prefix");
    }

    #[tokio::test(start_paused = true)]
    async fn write_all_bounded_times_out_on_stuck_writer() {
        // 読まない相手 (常時 Pending) への write は write_timeout で打ち切られる。
        // start_paused でタイマを自動進行させ、実時間に依存せず決定論的に検証する。
        let mut w = PendingWriter;
        let (_tx, mut rx) = watch::channel(false);
        let (sent, outcome) =
            write_all_bounded(&mut w, b"data", Duration::from_millis(30_000), &mut rx).await;
        assert!(matches!(outcome, BoundedWrite::Timeout));
        assert_eq!(sent, 0, "1 バイトも書けていない");
    }

    #[tokio::test]
    async fn write_all_bounded_breaks_on_shutdown() {
        // 詰まった write 中でも shutdown 通知で中断する (NFR-9)。
        let mut w = PendingWriter;
        let (tx, mut rx) = watch::channel(false);
        tx.send(true).unwrap();
        let (sent, outcome) =
            write_all_bounded(&mut w, b"data", Duration::from_secs(60), &mut rx).await;
        assert!(matches!(outcome, BoundedWrite::Shutdown));
        assert_eq!(sent, 0);
    }

    /// 先頭 `cap` バイトだけ受け付け、以降は Pending になる writer (部分書込の決定論的注入)。
    struct PartialThenStuckWriter {
        cap: usize,
        accepted: usize,
    }

    impl tokio::io::AsyncWrite for PartialThenStuckWriter {
        fn poll_write(
            mut self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
            buf: &[u8],
        ) -> std::task::Poll<std::io::Result<usize>> {
            if self.accepted >= self.cap {
                return std::task::Poll::Pending;
            }
            let n = buf.len().min(self.cap - self.accepted);
            self.accepted += n;
            std::task::Poll::Ready(Ok(n))
        }
        fn poll_flush(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }
        fn poll_shutdown(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }
    }

    /// 回帰ガード: 部分書込後に timeout しても、既送信バイト数が
    /// 戻り値で報告される (呼び出し側が bytes_up/down・ライブ転送量へ計上できる)。
    #[tokio::test(start_paused = true)]
    async fn write_all_bounded_reports_partial_bytes_on_timeout() {
        let mut w = PartialThenStuckWriter {
            cap: 4,
            accepted: 0,
        };
        let (_tx, mut rx) = watch::channel(false);
        let (sent, outcome) = write_all_bounded(
            &mut w,
            b"0123456789",
            Duration::from_millis(30_000),
            &mut rx,
        )
        .await;
        assert!(matches!(outcome, BoundedWrite::Timeout));
        assert_eq!(sent, 4, "部分書込 4 バイトが計上される");
    }

    /// status line 到達判定。終端 CRLF ちょうどで true、
    /// 1 バイト手前と CRLF 無しは false。
    #[test]
    fn status_line_sent_boundaries() {
        let resp = b"HTTP/1.1 200 Connection Established\r\n\r\n";
        let line_end = 37u64; // "HTTP/1.1 200 Connection Established\r\n"
        assert!(status_line_sent(resp, line_end));
        assert!(!status_line_sent(resp, line_end - 1));
        assert!(status_line_sent(resp, resp.len() as u64));
        assert!(!status_line_sent(b"HTTP/1.1 200", 12)); // CRLF を含まない
        assert!(!status_line_sent(b"", 0));
    }

    /// 拒否応答が部分送信で打ち切られても、status line 終端まで届いて
    /// いれば write_status_logged は Some(code) を返す (FR-L1「client へ write した最終
    /// ステータス」)。status line 未達なら従来どおり None。
    #[tokio::test(start_paused = true)]
    async fn write_status_logged_partial_line_reports_status() {
        // "HTTP/1.1 403 Forbidden\r\n" = 24 バイト。status line ちょうどまで受けて詰まる writer。
        let mut w = PartialThenStuckWriter {
            cap: 24,
            accepted: 0,
        };
        let (_tx, mut rx) = watch::channel(false);
        let st = write_status_logged(
            &mut w,
            STATUS_FORBIDDEN,
            Duration::from_millis(30_000),
            &mut rx,
        )
        .await;
        assert_eq!(st, Some(403), "status line 到達済みなら Some(403)");

        // status line 未達 (10 バイトで詰まる) なら None。
        let mut w = PartialThenStuckWriter {
            cap: 10,
            accepted: 0,
        };
        let (_tx, mut rx) = watch::channel(false);
        let st = write_status_logged(
            &mut w,
            STATUS_FORBIDDEN,
            Duration::from_millis(30_000),
            &mut rx,
        )
        .await;
        assert_eq!(st, None, "status line 未達なら None");
    }

    // --- relay の half-close ---

    /// relay を起動し、(クライアント側リモート, upstream 側リモート, relay ハンドル,
    /// ライブ転送量カウンタ) を返す。カウンタは relay へ渡したものと同一 Arc で、テストが
    /// 戻り値 (up, down) との一致を読み戻して検証できる (FR-D3 ⑥ の計上値の正)。
    async fn spawn_relay_with_idle(
        idle: Duration,
    ) -> (
        TcpStream,
        TcpStream,
        tokio::task::JoinHandle<(u64, u64, RelayEnd)>,
        Arc<crate::tap::ConnBytes>,
    ) {
        let (client_remote, client_local) = connected_pair().await;
        let (upstream_local, upstream_remote) = connected_pair().await;
        let (tx, rx) = watch::channel(false);
        let live = Arc::new(crate::tap::ConnBytes::default());
        let live_relay = Arc::clone(&live);
        let handle = tokio::spawn(async move {
            let _keep = tx; // relay 終了まで shutdown チャネルを生かす
            relay(
                client_local,
                upstream_local,
                idle,
                Duration::from_secs(5),
                rx,
                live_relay,
            )
            .await
        });
        (client_remote, upstream_remote, handle, live)
    }

    async fn spawn_relay() -> (
        TcpStream,
        TcpStream,
        tokio::task::JoinHandle<(u64, u64, RelayEnd)>,
        Arc<crate::tap::ConnBytes>,
    ) {
        spawn_relay_with_idle(Duration::from_secs(30)).await
    }

    #[tokio::test]
    async fn relay_client_half_close_keeps_downstream() {
        // クライアントが送信後に write 側を half-close (FIN) しても、
        // upstream の in-flight 応答は切り詰められずクライアントへ中継される。
        let (client, upstream, handle, live) = spawn_relay().await;
        let (mut crd, mut cwr) = client.into_split();
        let (mut urd, mut uwr) = upstream.into_split();

        cwr.write_all(b"request").await.unwrap();
        cwr.shutdown().await.unwrap();

        // FIN が upstream へ伝搬する (read_to_end は FIN 到達で初めて完了する)。
        let mut got_req = Vec::new();
        urd.read_to_end(&mut got_req).await.unwrap();
        assert_eq!(got_req, b"request");

        // FIN 受信後に応答を返す。旧実装はここで relay が両方向を閉じており届かなかった。
        uwr.write_all(b"response!").await.unwrap();
        uwr.shutdown().await.unwrap();

        let mut got_resp = Vec::new();
        crd.read_to_end(&mut got_resp).await.unwrap();
        assert_eq!(got_resp, b"response!");

        let (up, down, end) = handle.await.unwrap();
        assert_eq!((up, down), (7, 9));
        assert!(matches!(end, RelayEnd::BothEof), "end = {end:?}");
        // ライブ転送量 (FR-D3 ⑥) は接続ログ用の戻り値 (up, down) と一致する
        // (方向の取り違え・計上漏れ・二重計上の回帰検出)。
        assert_eq!((live.up(), live.down()), (up, down));
    }

    #[tokio::test]
    async fn relay_upstream_half_close_keeps_upstream_direction() {
        // 対称ケース: upstream が先に EOF しても上り方向はクライアント EOF まで継続する。
        let (client, upstream, handle, live) = spawn_relay().await;
        let (mut crd, mut cwr) = client.into_split();
        let (mut urd, mut uwr) = upstream.into_split();

        uwr.write_all(b"early-data").await.unwrap();
        uwr.shutdown().await.unwrap();

        let mut got_down = Vec::new();
        crd.read_to_end(&mut got_down).await.unwrap();
        assert_eq!(got_down, b"early-data");

        cwr.write_all(b"late-upload").await.unwrap();
        cwr.shutdown().await.unwrap();

        let mut got_up = Vec::new();
        urd.read_to_end(&mut got_up).await.unwrap();
        assert_eq!(got_up, b"late-upload");

        let (up, down, end) = handle.await.unwrap();
        assert_eq!((up, down), (11, 10));
        assert!(matches!(end, RelayEnd::BothEof), "end = {end:?}");
        // up=11 / down=10 の非対称値で方向の取り違えも捕捉する (FR-D3 ⑥)。
        assert_eq!((live.up(), live.down()), (up, down));
    }

    #[tokio::test]
    async fn relay_half_closed_still_times_out_on_idle() {
        // half-close 後も deadline が再アームされ、生き残った方向が沈黙すれば idle で
        // relay が終了する (EOF 分岐が deadline を再設定し忘れるとリークになる回帰の検出)。
        // 実ソケット I/O と paused clock の併用は不安定なため、短い実時間 idle で検証する。
        let (client, upstream, handle, _live) =
            spawn_relay_with_idle(Duration::from_millis(200)).await;
        let (_crd, mut cwr) = client.into_split();
        let (mut urd, _uwr) = upstream.into_split();

        cwr.write_all(b"request").await.unwrap();
        cwr.shutdown().await.unwrap();

        // FIN 伝搬を観測してから upstream は沈黙し続ける (応答も EOF も返さない)。
        let mut got_req = Vec::new();
        urd.read_to_end(&mut got_req).await.unwrap();
        assert_eq!(got_req, b"request");

        // idle (200ms) 経過で relay が終了する。ハング回帰はここで検出する。
        let (up, down, end) = timeout(Duration::from_secs(10), handle)
            .await
            .expect("half-close 後の idle timeout で relay が終了するべき")
            .unwrap();
        assert_eq!((up, down), (7, 0));
        // idle timeout は正規終端 (outcome=ok) のまま、end_reason で区別できる。
        assert!(matches!(end, RelayEnd::IdleTimeout), "end = {end:?}");
        assert_eq!(end.end_reason(), "idle_timeout");
        assert_eq!(end.outcome(), Outcome::Ok);
    }

    #[tokio::test]
    async fn relay_finishes_after_both_eof() {
        // 両側 EOF で relay 自体が終了する (half-close 対応でループが残留しない)。
        let (client, upstream, handle, _live) = spawn_relay().await;
        drop(client);
        drop(upstream);
        let (up, down, end) = handle.await.unwrap();
        assert_eq!((up, down), (0, 0));
        assert!(matches!(end, RelayEnd::BothEof), "end = {end:?}");
        assert_eq!(end.end_reason(), "both_eof");
    }

    // --- peer reset/abort の closed 分類 ---

    #[test]
    fn closed_reason_maps_reset_abort_by_peer() {
        use std::io::ErrorKind;
        // client 側は reset / abort を弁別、upstream 側は upstream_reset に束ねる。
        assert_eq!(
            closed_reason_for(RelayPeer::Client, ErrorKind::ConnectionReset),
            Some(ClosedReason::ClientReset)
        );
        assert_eq!(
            closed_reason_for(RelayPeer::Client, ErrorKind::ConnectionAborted),
            Some(ClosedReason::ClientAborted)
        );
        assert_eq!(
            closed_reason_for(RelayPeer::Upstream, ErrorKind::ConnectionReset),
            Some(ClosedReason::UpstreamReset)
        );
        assert_eq!(
            closed_reason_for(RelayPeer::Upstream, ErrorKind::ConnectionAborted),
            Some(ClosedReason::UpstreamReset)
        );
        // reset/abort 以外は relay_error のまま (None)。
        assert_eq!(
            closed_reason_for(RelayPeer::Client, ErrorKind::TimedOut),
            None
        );
        assert_eq!(
            closed_reason_for(RelayPeer::Upstream, ErrorKind::BrokenPipe),
            None
        );
    }

    #[tokio::test]
    async fn relay_client_rst_ends_closed_client_reset() {
        // client が SO_LINGER=0 close で RST を送ると、relay は Closed(ClientReset) で終わる
        // (旧実装の Error("client 読み取り失敗") 相当を closed へ再分類する)。
        let (client, upstream, handle, _live) = spawn_relay().await;
        // timeout=0 の SO_LINGER は drop でブロックせず RST を送る (deprecation 理由は非該当)。
        #[allow(deprecated)]
        client.set_linger(Some(Duration::ZERO)).unwrap();
        drop(client);
        let (_, _, end) = timeout(Duration::from_secs(10), handle)
            .await
            .expect("client RST で relay が終了するべき")
            .unwrap();
        assert!(
            matches!(end, RelayEnd::Closed(ClosedReason::ClientReset, _)),
            "end = {end:?}"
        );
        assert_eq!(end.end_reason(), "client_reset");
        assert_eq!(end.outcome(), Outcome::Closed);
        drop(upstream);
    }

    #[tokio::test]
    async fn relay_upstream_rst_ends_closed_upstream_reset() {
        // 対称: upstream の RST は Closed(UpstreamReset)。
        let (client, upstream, handle, _live) = spawn_relay().await;
        // timeout=0 の SO_LINGER は drop でブロックせず RST を送る (deprecation 理由は非該当)。
        #[allow(deprecated)]
        upstream.set_linger(Some(Duration::ZERO)).unwrap();
        drop(upstream);
        let (_, _, end) = timeout(Duration::from_secs(10), handle)
            .await
            .expect("upstream RST で relay が終了するべき")
            .unwrap();
        assert!(
            matches!(end, RelayEnd::Closed(ClosedReason::UpstreamReset, _)),
            "end = {end:?}"
        );
        assert_eq!(end.end_reason(), "upstream_reset");
        assert_eq!(end.outcome(), Outcome::Closed);
        drop(client);
    }

    // --- relay 直接ユニット ---

    /// `spawn_relay_with_idle` の複製だが `tx` を task 内へ隠さず呼び出し側へ返す。
    /// これにより shutdown 分岐 ([1676] の `shutdown.changed() => break`) をテストから
    /// 駆動できる。idle=30s / write_timeout=5s なので、10s の外側 timeout 内で idle が
    /// shutdown と競合しない (終端要因を shutdown に一意化する)。`rx` は relay task が
    /// 保持するため、`tx` を返しても relay の生存中はチャネルが閉じない。
    async fn spawn_relay_with_shutdown() -> (
        TcpStream,
        TcpStream,
        watch::Sender<bool>,
        tokio::task::JoinHandle<(u64, u64, RelayEnd)>,
    ) {
        let (client_remote, client_local) = connected_pair().await;
        let (upstream_local, upstream_remote) = connected_pair().await;
        let (tx, rx) = watch::channel(false);
        let handle = tokio::spawn(async move {
            relay(
                client_local,
                upstream_local,
                Duration::from_secs(30),
                Duration::from_secs(5),
                rx,
                Arc::default(),
            )
            .await
        });
        (client_remote, upstream_remote, tx, handle)
    }

    #[tokio::test]
    async fn relay_breaks_on_shutdown() {
        // 機構: relay の shutdown 分岐 ([1676] `shutdown.changed() => break`)。
        // graceful shutdown での in-flight トンネル drain (NFR-9) を直接駆動する。
        let (client, upstream, tx, handle) = spawn_relay_with_shutdown().await;
        let (_crd, mut cwr) = client.into_split();
        let (mut urd, _uwr) = upstream.into_split();

        // client→upstream に 3B を流し、upstream 側で 3B 中継を観測する (バリア)。
        // read_exact 完了は「relay の write_all_bounded が 3B を配送し Done を返した」ことを示す。
        // write 成功→`up += n`→loop→top select! 再突入の間に .await は無いため、次に shutdown 腕
        // (`shutdown.changed() => break`, biased) が観測される時点では up==3 が確定している。
        // バリアなしに shutdown を送ると、配送前に top select! の shutdown 腕か、write 中の
        // `BoundedWrite::Shutdown` (`up += n` の手前) が勝ち、up が 0/3 で揺れる。
        cwr.write_all(b"abc").await.unwrap();
        let mut got = [0u8; 3];
        urd.read_exact(&mut got).await.unwrap();
        assert_eq!(&got, b"abc");

        // relay が select! に park している状態で shutdown を通知する。
        tx.send(true).unwrap();

        let (up, down, end) = timeout(Duration::from_secs(10), handle)
            .await
            .expect("shutdown 通知で relay が終了するべき")
            .unwrap();
        assert_eq!((up, down), (3, 0));
        // shutdown break は正規終端 (outcome=ok) のまま、end_reason で区別できる。
        assert!(matches!(end, RelayEnd::Shutdown), "end = {end:?}");
        assert_eq!(end.end_reason(), "graceful_shutdown");
        assert_eq!(end.outcome(), Outcome::Ok);

        // peer ソケットを assert 後まで生かし、終端要因が (30s idle も EOF もない中で)
        // shutdown であることを一意にする。
        drop(cwr);
        drop(urd);
    }

    #[tokio::test]
    async fn relay_counts_multichunk_payload() {
        // 機構: 16 KiB バッファ跨ぎの多チャンクで `up/down += n` の反復累積を固定する。
        // ⚠ デッドロック注意: 「全部 write してから read」を単一タスクで書くと
        // relay の片方向 write_all_bounded が backpressure で詰まり、逆方向を drain できず
        // write_timeout=5s 発火 → err=Some で失敗する。upstream drain+echo と client writer を
        // それぞれ並行 task にし、両側 shutdown で both-EOF 終了させる (idle 非依存)。
        let (client, upstream, handle, _live) = spawn_relay().await;
        let (mut crd, mut cwr) = client.into_split();
        let (mut urd, mut uwr) = upstream.into_split();

        let up_len: usize = 40 * 1024;
        let down_len: usize = 32 * 1024; // 非対称サイズ (up/down 取り違え検出の一助)
        let payload = vec![0xABu8; up_len];

        // upstream 側: 上りを total まで drain してから down_len の echo を返し FIN。
        let upstream_task = tokio::spawn(async move {
            let mut got = vec![0u8; up_len];
            urd.read_exact(&mut got).await.unwrap();
            assert_eq!(got, vec![0xABu8; up_len]);
            uwr.write_all(&vec![0xCDu8; down_len]).await.unwrap();
            uwr.shutdown().await.unwrap();
            got.len()
        });

        // client writer: payload を書き切って FIN。
        let writer_payload = payload.clone();
        let writer_task = tokio::spawn(async move {
            cwr.write_all(&writer_payload).await.unwrap();
            cwr.shutdown().await.unwrap();
        });

        // client 下り: echo を並行受信 (backpressure 回避)。
        let mut got_down = Vec::new();
        crd.read_to_end(&mut got_down).await.unwrap();
        assert_eq!(got_down, vec![0xCDu8; down_len]);

        let drained = upstream_task.await.unwrap();
        writer_task.await.unwrap();
        assert_eq!(drained, up_len);

        let (up, down, end) = timeout(Duration::from_secs(10), handle)
            .await
            .expect("両側 EOF で relay が終了するべき")
            .unwrap();
        assert_eq!(up, up_len as u64);
        assert_eq!(down, down_len as u64);
        assert!(matches!(end, RelayEnd::BothEof), "多チャンク中継: {end:?}");
    }

    #[tokio::test]
    async fn relay_idle_break_fully_open() {
        // 機構 backstop: 両側 open のまま沈黙する idle break ([1679] `sleep=>break`,
        // client_eof=false / upstream_eof=false)。既存の half-close idle テストは client_eof=true
        // 後の再アーム経路のみを固定するため、fully-open の初期 deadline 経路をここで埋める。
        // relay の deadline は std::Instant を from_std した実時計アンカーなので、paused clock は
        // 使わず短い実 idle (300ms) + 10s 外側 guard で決定論化する。
        let (client, upstream, handle, _live) =
            spawn_relay_with_idle(Duration::from_millis(300)).await;
        let (mut crd, mut cwr) = client.into_split();
        let (mut urd, mut uwr) = upstream.into_split();

        // 往復 1 回で deadline の起点を確定し、counts を非自明にする。half-close はしない。
        cwr.write_all(b"ping").await.unwrap();
        let mut got_up = [0u8; 4];
        urd.read_exact(&mut got_up).await.unwrap();
        assert_eq!(&got_up, b"ping");

        uwr.write_all(b"pong!").await.unwrap();
        let mut got_down = [0u8; 5];
        crd.read_exact(&mut got_down).await.unwrap();
        assert_eq!(&got_down, b"pong!");

        // 両側 open のまま沈黙 → idle (300ms) 経過で relay が終了する。
        let (up, down, end) = timeout(Duration::from_secs(10), handle)
            .await
            .expect("fully-open の idle timeout で relay が終了するべき")
            .unwrap();
        assert_eq!((up, down), (4, 5));
        assert!(
            matches!(end, RelayEnd::IdleTimeout),
            "fully-open idle break: {end:?}"
        );

        // 全ハーフを assert 後まで生かし、終端要因を idle に一意化する (EOF を送らない)。
        drop(crd);
        drop(cwr);
        drop(urd);
        drop(uwr);
    }

    // --- DNS timeout helper ---

    #[tokio::test(start_paused = true)]
    async fn resolve_within_times_out_on_slow_resolver() {
        // 完了しない resolver を注入し、dns_timeout 経過で 504 を返す (実 DNS 非依存)。
        let fut = std::future::pending::<Result<Vec<Ipv4Addr>, ProxyError>>();
        let err = resolve_within(Duration::from_millis(5_000), fut)
            .await
            .unwrap_err();
        assert_eq!(err.status, STATUS_GATEWAY_TIMEOUT);
        // DNS timeout と connect budget timeout はどちらも 504 だが reason が異なる
        // (DNS→DnsError [1563] / connect→UpstreamUnreachable [1503])。同 status・別 reason
        // の識別を閉じる。詳細分類は timeout。
        assert_eq!(err.reason, Reason::DnsError(DnsErrorKind::Timeout));
    }

    #[test]
    fn classifies_lookup_error_kinds() {
        // WSAHOST_NOT_FOUND (11001) は host_not_found、その他は resolver_error。
        let nx = std::io::Error::from_raw_os_error(11001);
        assert_eq!(classify_lookup_error(&nx), DnsErrorKind::HostNotFound);
        let other = std::io::Error::other("resolver down");
        assert_eq!(classify_lookup_error(&other), DnsErrorKind::ResolverError);
    }

    #[tokio::test]
    async fn resolve_within_passes_through_result() {
        let want = vec!["93.184.216.34".parse::<Ipv4Addr>().unwrap()];
        let want2 = want.clone();
        let got = resolve_within(Duration::from_secs(5), async move { Ok(want2) })
            .await
            .unwrap();
        assert_eq!(got, want);
    }

    // --- establish_upstream 直接ユニット (分岐結果) ---

    /// `test_shared` を範に、connect 予算・許可ポート・CIDR 免除を注入した `Arc<Shared>` を組む。
    /// `allow_cidrs` は文字列で受けて `FileConfig` へ渡し、`Config::resolve` が `Vec<Cidr>` へ
    /// パースする (config.rs:785)。`connect_ms` / `total_ms` は `resolve_timeout_ms` の 0ms→既定
    /// 丸め (config.rs:479) を避けるため >=1 を渡す。conn_id は呼び出し側で `1` を渡す。
    /// config の 3 キーが `ConnectBudget` の 3 フィールドへ正しく対応することを固定する
    /// (対応を入れ替えても他のテストは通るため、ここで固定する)。
    /// 取り違えると probe ラウンドが 1 候補あたり `connect_timeout_ms` を与える = IPv4 未試行の再発 (ADR-0011)。
    #[test]
    fn budget_from_config_maps_each_key() {
        use crate::config::{CliOverrides, FileConfig};
        // 既定と区別できるよう 3 キーを相異なる値にする。
        let file: FileConfig = toml::from_str(
            "network_mode = \"mirrored\"\n\
             connect_timeout_ms = 7000\n\
             connect_probe_timeout_ms = 300\n\
             connect_attempt_total_timeout_ms = 9000",
        )
        .unwrap();
        let cfg = Config::resolve(file, CliOverrides::default()).unwrap();
        let budget = ConnectBudget::from_config(&cfg);
        assert_eq!(budget.per_attempt, Duration::from_millis(7_000));
        assert_eq!(budget.probe, Duration::from_millis(300));
        assert_eq!(budget.total, Duration::from_millis(9_000));
        assert!(
            budget.probe <= budget.per_attempt,
            "config 側のクランプが probe <= per_attempt を保証する"
        );
    }

    /// テスト用 `ConnectBudget` の組み立て (ms 指定)。3 値の関係が読めるよう並びを固定する。
    fn budget_ms(per_attempt: u64, probe: u64, total: u64) -> ConnectBudget {
        ConnectBudget {
            per_attempt: Duration::from_millis(per_attempt),
            probe: Duration::from_millis(probe),
            total: Duration::from_millis(total),
        }
    }

    fn upstream_shared(
        tag: &str,
        allow_ports: Vec<u16>,
        allow_cidrs: Vec<String>,
        connect_ms: u64,
        total_ms: u64,
    ) -> Arc<Shared> {
        upstream_shared_at(
            tag,
            allow_ports,
            allow_cidrs,
            connect_ms,
            total_ms,
            EventLogLevel::Info,
        )
        .0
    }

    /// `upstream_shared` のイベントレベル可変版。event ログ (conn/event を単一ファイルへ) の
    /// 発行を検証するため log パスも返す。`event_level=Debug` にすると seam の debug イベントが
    /// 実ファイルへ落ち、`shutdown()`+read で回収できる。
    fn upstream_shared_at(
        tag: &str,
        allow_ports: Vec<u16>,
        allow_cidrs: Vec<String>,
        connect_ms: u64,
        total_ms: u64,
        event_level: EventLogLevel,
    ) -> (Arc<Shared>, std::path::PathBuf) {
        use crate::config::{CliOverrides, FileConfig};
        let log = std::env::temp_dir().join(format!("wnp-{tag}.jsonl"));
        let _ = std::fs::remove_file(&log);
        let logs = Arc::new(
            LogManager::build(
                Some(&log),
                Some(&log),
                event_level,
                false,
                crate::logging::RotationPolicy::off(),
            )
            .unwrap(),
        );
        let cfg = Config::resolve(
            FileConfig {
                network_mode: Some("mirrored".into()),
                allow_dest_ports: Some(allow_ports),
                allow_private_dest_cidrs: Some(allow_cidrs),
                connect_timeout_ms: Some(connect_ms),
                connect_attempt_total_timeout_ms: Some(total_ms),
                ..Default::default()
            },
            CliOverrides::default(),
        )
        .unwrap();
        let internal_policy = InternalDestPolicy::new(
            cfg.reject_private_destinations,
            InternalDestPolicy::collect_host_addrs().expect("test host address enumeration"),
            cfg.allow_private_dest_cidrs.clone(),
        );
        let shared = Arc::new(Shared {
            config: cfg,
            logs,
            internal_policy,
            tap: Arc::new(crate::tap::ConnTap::new()),
            src_proc: crate::srcproc::SrcProcResolver::new(),
            conn_seq: AtomicU64::new(1),
        });
        (shared, log)
    }

    /// 実 `127.0.0.1:0` listener を accept 待ちで spawn し、`establish_upstream` が
    /// `Ok(stream)` を返し peer_addr が listener と一致することを固定する (hermetic)。
    #[tokio::test]
    async fn establish_upstream_success() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let port = addr.port();
        // accept 側を完走させる。
        let accept = tokio::spawn(async move { listener.accept().await.map(|(s, _)| s) });

        let shared = upstream_shared(
            "estup-success",
            vec![port],
            vec!["127.0.0.0/8".into()],
            10_000,
            15_000,
        );
        let stream = establish_upstream(&shared, 1, "127.0.0.1", port)
            .await
            .expect("到達可能な loopback listener への接続は成功する");
        assert_eq!(stream.peer_addr().unwrap(), addr);

        let accepted = timeout(Duration::from_secs(10), accept)
            .await
            .expect("accept が完了する")
            .unwrap()
            .unwrap();
        drop(accepted);
        drop(stream);
    }

    /// closed port への connect が即 RST → 502 になることを固定する。
    ///
    /// bind→port 取得→drop で closed port を作るが、解放直後のポートを別テストの `127.0.0.1:0`
    /// bind が稀に奪う競合がある (本 suite は e2e echo upstream 等で
    /// `127.0.0.1:0` を並行に生かしている)。奪われると `establish_upstream` は Ok を返すので、その稀
    /// ケースは**別ポートで retry** し、**実際に refused になった接続に対してのみ** 502 を assert する。
    /// これで「解放ポート依存の偽陽性 panic」を無くす (16 回上限・closed loopback は即 RST なので通常
    /// 1 回で成立)。完全 hermetic 化には production の connect seam が要る。
    #[tokio::test]
    async fn establish_upstream_refused_is_502() {
        let mut refused = None;
        for _ in 0..16 {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            drop(listener); // closed port にする。
            let shared = upstream_shared(
                "estup-refused",
                vec![port],
                vec!["127.0.0.0/8".into()],
                10_000,
                15_000,
            );
            match establish_upstream(&shared, 1, "127.0.0.1", port).await {
                // 任意の Err で break してよい: closed loopback は即 RST → 502 に確定し、504 timeout
                // 変種 (connect 10s/total 15s) には届かない。万一 502 でない Err でも後段の
                // status==502 assert が弾くので、refused 経路の固定は保たれる。
                Err(e) => {
                    refused = Some(e);
                    break;
                }
                // 稀: 解放ポートを別 bind が奪い実接続した → 別ポートで retry。
                Ok(_) => continue,
            }
        }
        let err =
            refused.expect("closed ポートへの connect が 16 回とも refused にならなかった (異常)");
        assert_eq!(err.status, STATUS_BAD_GATEWAY);
        assert_eq!(err.reason, Reason::UpstreamUnreachable);
    }

    /// literal `10.0.0.1` (DNS 回避) + `reject_private_destinations` 既定 on + host 免除なし。
    /// port guard を通すためポートは許可するが CIDR 免除はしない → `allowed.is_empty() &&
    /// had_internal` → InternalDestDenied。コードは 403 Forbidden + InternalDestDenied を返す
    /// (proxy.rs:1428-1441 を実測して assert; hermetic)。
    #[tokio::test]
    async fn establish_upstream_private_dest_is_403() {
        // ポートは許可 (port guard 通過)。CIDR 免除は与えない (private 判定を残す)。
        let shared = upstream_shared("estup-private", vec![443], vec![], 10_000, 15_000);
        let err = establish_upstream(&shared, 1, "10.0.0.1", 443)
            .await
            .unwrap_err();
        assert_eq!(err.status, STATUS_FORBIDDEN);
        assert_eq!(err.reason, Reason::InternalDestDenied);
    }

    // --- seam ユニット (filter_candidates / connect_candidates) ---
    //
    // establish_upstream の候補フィルタ + 接続ループを seam へ切り出し、単一候補では到達不能な
    // 経路 (多 IP フォールバック継続 / 混在 private-public 部分フィルタ / max_resolved_ips_to_try
    // cap / hermetic per-attempt & total 予算) を決定論で固定する。旧 establish_upstream_connect_timeout_is_504
    // (#[ignore]・非 hermetic) は connect_candidates_per_attempt_timeout_is_504 が hermetic に後継。

    /// 混在 private/public を注入し、public を残して private を落とす部分フィルタ (SEC-7/8) を固定
    /// する。純粋関数・完全 hermetic。allowed の順序保存と had_internal も確認。
    #[test]
    fn filter_candidates_keeps_public_drops_private() {
        // reject on・host 免除なし・allow_cidrs 空。
        let policy = InternalDestPolicy::new(true, std::collections::HashSet::new(), vec![]);
        let candidates: Vec<Ipv4Addr> = vec![
            "10.0.0.5".parse().unwrap(),    // private → reject
            "8.8.8.8".parse().unwrap(),     // public  → allow
            "192.168.1.1".parse().unwrap(), // private → reject
            "1.1.1.1".parse().unwrap(),     // public  → allow
        ];
        let out = filter_candidates(&policy, false, 4, candidates);
        assert_eq!(
            out.allowed,
            vec![
                "8.8.8.8".parse::<Ipv4Addr>().unwrap(),
                "1.1.1.1".parse().unwrap()
            ],
        );
        assert_eq!(
            out.rejected,
            vec![
                "10.0.0.5".parse::<Ipv4Addr>().unwrap(),
                "192.168.1.1".parse().unwrap()
            ],
        );
        assert!(out.had_internal);
    }

    #[test]
    fn filter_candidates_handles_mixed_ipv4_ipv6() {
        let policy = InternalDestPolicy::new(true, std::collections::HashSet::new(), vec![]);
        let candidates = vec![
            "10.0.0.1".parse::<IpAddr>().unwrap(),
            "2606:4700:4700::1111".parse().unwrap(),
            "fd00::1".parse().unwrap(),
            "8.8.8.8".parse().unwrap(),
        ];
        let out = filter_candidates(&policy, false, 4, candidates);
        // 許可済み候補は IPv4 先頭へ並べ替えられる (FR-P8)。
        assert_eq!(
            out.allowed,
            vec![
                "8.8.8.8".parse::<IpAddr>().unwrap(),
                "2606:4700:4700::1111".parse().unwrap(),
            ]
        );
        assert_eq!(out.rejected.len(), 2);
    }

    /// 拒否される IPv4 が先行しても cap 内に公開 IPv4 が残ることを固定する (FR-P8 / AC-53a)。
    /// 回帰: 並べ替えと cap を**判定の前段**に置くと、インターリーブ後が
    /// `private-v4, v6, private-v4, v6, public-v4` になり、許可済み IPv6 2 件で cap が埋まって
    /// 後方の公開 IPv4 が未評価のまま落ちていた。純粋関数・完全 hermetic。
    #[test]
    fn filter_candidates_keeps_public_ipv4_behind_rejected_ipv4() {
        use std::collections::HashSet;
        let policy = InternalDestPolicy::new(true, HashSet::new(), vec![]);
        let ip = |s: &str| s.parse::<IpAddr>().unwrap();

        // 変種1: cap=2。private v4 が 2 つ先行し、公開 v4 は解決結果の最後尾。
        let resolved = vec![
            ip("10.0.0.1"),
            ip("10.0.0.2"),
            ip("8.8.8.8"),
            ip("2606:4700:4700::1111"),
            ip("2606:4700:4700::1112"),
        ];
        let out = filter_candidates(&policy, false, 2, resolved);
        assert_eq!(
            out.allowed,
            vec![ip("8.8.8.8"), ip("2606:4700:4700::1111")],
            "拒否 IPv4 が先行しても cap 内に公開 IPv4 が残る (FR-P8/AC-53a)"
        );
        assert_eq!(
            out.rejected,
            vec![ip("10.0.0.1"), ip("10.0.0.2")],
            "cap は許可済み候補にのみ効き、拒否 IP は全件記録される"
        );
        assert!(out.had_internal);

        // 変種2: 既定 cap=4 でも同じ (cap=2 固有の性質ではない)。private v4 ×4 が先行。
        let resolved2 = vec![
            ip("10.0.0.1"),
            ip("10.0.0.2"),
            ip("10.0.0.3"),
            ip("192.168.0.1"),
            ip("8.8.8.8"),
            ip("2606:4700:4700::1111"),
            ip("2606:4700:4700::1112"),
            ip("2606:4700:4700::1113"),
            ip("2606:4700:4700::1114"),
        ];
        let out2 = filter_candidates(&policy, false, 4, resolved2);
        assert_eq!(out2.allowed.len(), 4);
        assert_eq!(
            out2.allowed[0],
            ip("8.8.8.8"),
            "唯一の公開 IPv4 が cap 内の先頭に来る"
        );
        assert_eq!(out2.rejected.len(), 4);
    }

    /// `max_resolved_ips_to_try` の cap を 2 変種で固定する。cap は**許可済み候補だけ**を
    /// 切り詰め、安全性判定は cap と独立に全候補へ適用される (判定ループで
    /// 早期 break すると、cap break が private 到達前のとき had_internal が立たない)。
    /// 純粋関数・完全 hermetic。
    #[test]
    fn filter_candidates_caps_at_max_resolved() {
        use std::collections::HashSet;

        // 変種1: 全 public・cap=2 → allowed は先頭 2 件へ切り詰められる。
        let policy = InternalDestPolicy::new(true, HashSet::new(), vec![]);
        let all_public: Vec<Ipv4Addr> = vec![
            "8.8.8.8".parse().unwrap(),
            "1.1.1.1".parse().unwrap(),
            "9.9.9.9".parse().unwrap(),
            "208.67.222.222".parse().unwrap(),
            "4.4.4.4".parse().unwrap(),
        ];
        let out = filter_candidates(&policy, false, 2, all_public);
        assert_eq!(out.allowed.len(), 2);
        assert_eq!(
            out.allowed,
            vec![
                "8.8.8.8".parse::<Ipv4Addr>().unwrap(),
                "1.1.1.1".parse().unwrap()
            ],
        );
        assert!(!out.had_internal);

        // 変種2: private 混在・cap=1 → allowed は 1 件でも、判定は全候補に及ぶ。
        let policy2 = InternalDestPolicy::new(true, HashSet::new(), vec![]);
        let mixed: Vec<Ipv4Addr> = vec![
            "8.8.8.8".parse().unwrap(),  // allow (cap=1 なのでこれだけが残る)
            "10.0.0.1".parse().unwrap(), // private → cap に関わらず判定・記録される
            "1.1.1.1".parse().unwrap(),  // allow だが cap で切り詰め
        ];
        let out2 = filter_candidates(&policy2, false, 1, mixed);
        assert_eq!(out2.allowed, vec!["8.8.8.8".parse::<Ipv4Addr>().unwrap()]);
        assert_eq!(
            out2.rejected,
            vec!["10.0.0.1".parse::<Ipv4Addr>().unwrap()],
            "cap で打ち切られず rejected に載る"
        );
        assert!(
            out2.had_internal,
            "安全性判定は cap と独立 (cap=1 でも private を見落とさない)"
        );
    }

    /// family インターリーブの順序性質を固定する (FR-P8 / AC-53a)。純粋関数・完全 hermetic。
    #[test]
    fn interleave_by_family_leads_with_ipv4_and_preserves_family_order() {
        let ip = |s: &str| s.parse::<IpAddr>().unwrap();

        // 単一 family / 単一候補は入力そのまま (挙動不変)。
        let v4_only = vec![ip("8.8.8.8"), ip("1.1.1.1"), ip("9.9.9.9")];
        assert_eq!(interleave_by_family(v4_only.clone()), v4_only);
        let v6_only = vec![ip("2001:db8::1"), ip("2001:db8::2")];
        assert_eq!(interleave_by_family(v6_only.clone()), v6_only);
        let literal = vec![ip("2001:db8::1")];
        assert_eq!(interleave_by_family(literal.clone()), literal);
        assert!(interleave_by_family(vec![]).is_empty());

        // AAAA 先行 (Windows の getaddrinfo が GUA 保持時に返す並び) でも **IPv4 が先頭**になり、
        // 以降は交互。family 内の相対順序はリゾルバ順のまま保存する。
        let aaaa_first = vec![
            ip("2001:db8::1"),
            ip("2001:db8::2"),
            ip("2001:db8::3"),
            ip("8.8.8.8"),
            ip("1.1.1.1"),
        ];
        assert_eq!(
            interleave_by_family(aaaa_first),
            vec![
                ip("8.8.8.8"),
                ip("2001:db8::1"),
                ip("1.1.1.1"),
                ip("2001:db8::2"),
                ip("2001:db8::3"), // 交互に取り切った残りは順序保存で末尾へ
            ]
        );

        // A 先行の入力でも同じ結果 (先頭 family は入力順に依存しない)。
        let a_first = vec![ip("8.8.8.8"), ip("1.1.1.1"), ip("2001:db8::1")];
        assert_eq!(
            interleave_by_family(a_first),
            vec![ip("8.8.8.8"), ip("2001:db8::1"), ip("1.1.1.1")]
        );
    }

    /// cap が IPv6 だけで埋まらないことの回帰テスト (AC-53a / ADR-0011)。
    /// IPv6 候補が cap 件以上先行しても、`filter_candidates` が
    /// 「判定 → インターリーブ → cap」の順に処理することで、cap 内に両 family が残る
    /// (truncate をインターリーブより前に置くとこのテストが落ちる)。
    #[test]
    fn filter_then_interleave_keeps_ipv4_within_cap() {
        use std::collections::HashSet;
        let policy = InternalDestPolicy::new(true, HashSet::new(), vec![]);
        let ip = |s: &str| s.parse::<IpAddr>().unwrap();
        let resolved = vec![
            ip("2001:4860:4860::1"),
            ip("2001:4860:4860::2"),
            ip("2001:4860:4860::3"),
            ip("2001:4860:4860::4"),
            ip("2001:4860:4860::5"),
            ip("2001:4860:4860::6"),
            ip("8.8.8.8"),
            ip("8.8.4.4"),
        ];

        // 旧挙動 (並べ替え無しで先頭から cap) なら allowed は全て IPv6 になっていた。
        assert!(
            resolved.iter().take(4).all(|i| i.is_ipv6()),
            "前提: 解決結果の先頭 4 件は全て IPv6 (旧挙動が壊れる条件)"
        );

        let out = filter_candidates(&policy, false, 4, resolved);
        assert_eq!(out.allowed.len(), 4);
        assert_eq!(
            out.allowed.iter().filter(|i| i.is_ipv4()).count(),
            2,
            "cap=4 のうち 2 つが IPv4 になる (v4,v6,v4,v6)"
        );
        assert_eq!(out.allowed[0], ip("8.8.8.8"), "先頭は IPv4 (ADR-0011)");
        assert_eq!(out.allowed[1], ip("2001:4860:4860::1"));
    }

    /// 2 ラウンド予算の試行スケジュールを実時間ゼロで固定する (NFR-8 / AC-53)。
    /// 全候補 hang の connector で「どの候補にいつ・何秒の枠を与えたか」を記録し、旧実装
    /// (per_attempt を先頭が食い尽くし 2 候補目以降が `remaining.is_zero()` で未試行) との差を示す。
    #[tokio::test(start_paused = true)]
    async fn connect_candidates_probe_round_covers_every_candidate() {
        let shared = upstream_shared("cc-probe-schedule", vec![443], vec![], 10_000, 15_000);
        let start = tokio::time::Instant::now();
        let log = Arc::new(std::sync::Mutex::new(Vec::<(SocketAddr, u64)>::new()));
        let log2 = log.clone();
        let connector = move |a: SocketAddr| {
            let ms = start.elapsed().as_millis() as u64;
            log2.lock().unwrap().push((a, ms));
            std::future::pending::<std::io::Result<TcpStream>>()
        };
        let v6: SocketAddr = "[2001:db8::1]:443".parse().unwrap();
        let v4: SocketAddr = "192.0.2.1:443".parse().unwrap();
        let err = connect_candidates(
            &shared,
            1,
            vec![v6, v4],
            budget_ms(10_000, 1_000, 15_000),
            false,
            connector,
        )
        .await
        .unwrap_err();
        assert_eq!(err.status, STATUS_GATEWAY_TIMEOUT);

        // probe ラウンド: 1s ずつで両 family を一巡 (t=0, 1000)。
        // patient ラウンド: 残 13s を残候補数で等分した 6.5s ずつ (t=2000, 8500)。
        let calls = log.lock().unwrap().clone();
        assert_eq!(
            calls,
            vec![(v6, 0), (v4, 1_000), (v6, 2_000), (v4, 8_500)],
            "旧実装なら先頭候補が per_attempt=10s を食い、2 候補目は 5s で打ち切られ 3 回目以降は無い"
        );
    }

    /// 総予算が `probe * 候補数` より小さい fail-fast 設定でも、probe ラウンドが全候補を一巡する
    /// ことを固定する (NFR-8 / AC-53b の回帰)。probe ラウンドに等分枠の下限を
    /// 置いていた旧実装では、先頭候補が総予算 1s を丸ごと消費して 2 つ目の family が未試行になり、
    /// IPv4 未試行が正当な設定で再発していた。実時間ゼロ・完全 hermetic。
    #[tokio::test(start_paused = true)]
    async fn connect_candidates_probe_round_splits_tight_total_budget() {
        let shared = upstream_shared("cc-probe-tight", vec![443], vec![], 10_000, 1_000);
        let start = tokio::time::Instant::now();
        let log = Arc::new(std::sync::Mutex::new(Vec::<(SocketAddr, u64)>::new()));
        let log2 = log.clone();
        let connector = move |a: SocketAddr| {
            let ms = start.elapsed().as_millis() as u64;
            log2.lock().unwrap().push((a, ms));
            std::future::pending::<std::io::Result<TcpStream>>()
        };
        let v4: SocketAddr = "192.0.2.1:443".parse().unwrap();
        let v6: SocketAddr = "[2001:db8::1]:443".parse().unwrap();
        let err = connect_candidates(
            &shared,
            1,
            vec![v4, v6],
            // total(1s) < probe(1s) * 候補数(2)。config 検証でも排除されない正当な組み合わせ。
            budget_ms(10_000, 1_000, 1_000),
            false,
            connector,
        )
        .await
        .unwrap_err();
        assert_eq!(err.status, STATUS_GATEWAY_TIMEOUT);

        let calls = log.lock().unwrap().clone();
        assert_eq!(
            calls,
            vec![(v4, 0), (v6, 500)],
            "総予算を等分して両 family を試す (旧実装は先頭候補が 1s 全部を消費し 1 件のみ)"
        );
        assert_eq!(start.elapsed(), Duration::from_millis(1_000));
    }

    /// patient ラウンドも残予算を等分して全候補を一巡することを固定する (NFR-8)。
    /// probe ラウンドと同型の穴の回帰: 等分枠に下限 (probe) を
    /// 置いていた実装では、総予算 6s / probe 1s / 4 候補のとき patient ラウンドが残 2s を
    /// 先頭 2 件で 1s ずつ消費し、候補 3・4 が patient ラウンドで未試行になっていた。
    #[tokio::test(start_paused = true)]
    async fn connect_candidates_patient_round_splits_remaining_budget() {
        let shared = upstream_shared("cc-patient-fair", vec![443], vec![], 10_000, 6_000);
        let start = tokio::time::Instant::now();
        let log = Arc::new(std::sync::Mutex::new(Vec::<u64>::new()));
        let log2 = log.clone();
        let connector = move |_a: SocketAddr| {
            log2.lock()
                .unwrap()
                .push(start.elapsed().as_millis() as u64);
            std::future::pending::<std::io::Result<TcpStream>>()
        };
        let targets: Vec<SocketAddr> = vec![
            "192.0.2.1:443".parse().unwrap(),
            "[2001:db8::1]:443".parse().unwrap(),
            "192.0.2.2:443".parse().unwrap(),
            "[2001:db8::2]:443".parse().unwrap(),
        ];
        let err = connect_candidates(
            &shared,
            1,
            targets,
            budget_ms(10_000, 1_000, 6_000),
            false,
            connector,
        )
        .await
        .unwrap_err();
        assert_eq!(err.status, STATUS_GATEWAY_TIMEOUT);
        assert_eq!(
            log.lock().unwrap().as_slice(),
            // probe: 1s ずつ 4 件 (t=0..3000) → patient: 残 2s を 4 等分した 500ms ずつ。
            &[0, 1_000, 2_000, 3_000, 4_000, 4_500, 5_000, 5_500],
            "patient ラウンドも全候補へ等分する (下限を置くと先頭 2 件が残予算を独占していた)"
        );
    }

    /// 上と同じ性質を候補 4 件で固定する (2 件固有ではないことの証明)。総予算 2s / probe 1s なら
    /// 500ms ずつで 4 候補を一巡し、patient ラウンドは残予算 0 で不発になる。
    #[tokio::test(start_paused = true)]
    async fn connect_candidates_probe_round_splits_tight_total_across_four() {
        let shared = upstream_shared("cc-probe-tight4", vec![443], vec![], 10_000, 2_000);
        let start = tokio::time::Instant::now();
        let log = Arc::new(std::sync::Mutex::new(Vec::<u64>::new()));
        let log2 = log.clone();
        let connector = move |_a: SocketAddr| {
            log2.lock()
                .unwrap()
                .push(start.elapsed().as_millis() as u64);
            std::future::pending::<std::io::Result<TcpStream>>()
        };
        let targets: Vec<SocketAddr> = vec![
            "192.0.2.1:443".parse().unwrap(),
            "[2001:db8::1]:443".parse().unwrap(),
            "192.0.2.2:443".parse().unwrap(),
            "[2001:db8::2]:443".parse().unwrap(),
        ];
        let err = connect_candidates(
            &shared,
            1,
            targets,
            budget_ms(10_000, 1_000, 2_000),
            false,
            connector,
        )
        .await
        .unwrap_err();
        assert_eq!(err.status, STATUS_GATEWAY_TIMEOUT);
        assert_eq!(
            log.lock().unwrap().as_slice(),
            &[0, 500, 1_000, 1_500],
            "4 候補すべてが 500ms ずつの枠を得る (旧実装は先頭 2 件のみ 1s ずつ)"
        );
    }

    /// 候補が 1 つのときは probe ラウンドを行わない = 単一候補経路の挙動不変 (AC-53c)。
    /// probe(10ms) ではなく per_attempt(50ms) で 1 度だけ打ち切られることを時刻で示す。
    #[tokio::test(start_paused = true)]
    async fn connect_candidates_single_target_skips_probe_round() {
        let shared = upstream_shared("cc-probe-single", vec![443], vec![], 10_000, 15_000);
        let start = tokio::time::Instant::now();
        let calls = Arc::new(std::sync::Mutex::new(Vec::<u64>::new()));
        let calls2 = calls.clone();
        let connector = move |_a: SocketAddr| {
            calls2
                .lock()
                .unwrap()
                .push(start.elapsed().as_millis() as u64);
            std::future::pending::<std::io::Result<TcpStream>>()
        };
        let err = connect_candidates(
            &shared,
            1,
            vec!["192.0.2.1:443".parse().unwrap()],
            budget_ms(50, 10, 10_000), // probe(10ms) は単一候補では使われない
            false,
            connector,
        )
        .await
        .unwrap_err();
        assert_eq!(err.status, STATUS_GATEWAY_TIMEOUT);
        assert_eq!(calls.lock().unwrap().as_slice(), &[0], "試行は 1 度だけ");
        assert_eq!(
            start.elapsed(),
            Duration::from_millis(50),
            "probe(10ms) ではなく per_attempt(50ms) で打ち切られる"
        );
    }

    /// IPv6 候補が無応答でも IPv4 候補へフォールバックして接続が成立する (AC-53b)。
    /// v6 側は注入 connector で永久 hang させ (実ソケット不使用・OS の v6 経路に依存しない)、
    /// v4 側だけ実 loopback listener へ接続させる。probe を 100ms にして、旧実装なら
    /// per_attempt=10s を待たされるところが probe 相当で切り替わることを実時間で示す。
    #[tokio::test]
    async fn connect_candidates_falls_over_from_dead_ipv6_to_ipv4() {
        let shared = upstream_shared("cc-v6-fallover", vec![443], vec![], 10_000, 15_000);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let v4 = listener.local_addr().unwrap();
        let accept = tokio::spawn(async move { listener.accept().await.map(|(s, _)| s) });
        // 到達しない IPv6 候補 (documentation range)。connector が握り潰すので送信は発生しない。
        let v6: SocketAddr = "[2001:db8::1]:443".parse().unwrap();

        let start = Instant::now();
        let stream = connect_candidates(
            &shared,
            1,
            vec![v6, v4],
            budget_ms(10_000, 100, 15_000),
            false,
            move |a: SocketAddr| async move {
                if a.is_ipv6() {
                    std::future::pending::<std::io::Result<TcpStream>>().await
                } else {
                    TcpStream::connect(a).await
                }
            },
        )
        .await
        .expect("IPv4 候補へフォールバックして確立する");
        let elapsed = start.elapsed();

        assert_eq!(stream.peer_addr().unwrap(), v4);
        assert!(
            elapsed < Duration::from_secs(2),
            "probe ラウンドで v6 を切り上げる (実測 {elapsed:?}。旧実装は per_attempt=10s 待ち)"
        );
        let accepted = timeout(Duration::from_secs(10), accept)
            .await
            .expect("accept が完了する")
            .unwrap()
            .unwrap();
        drop(accepted);
        drop(stream);
    }

    /// 多 IP フォールバック継続: 1 番目 refuse → 2 番目 success (proxy.rs の `Ok(Err)` 継続を固定)。
    /// ephemeral port race は「Err なら再取得」でなく「peer2 への fall over が観測できる
    /// まで**テスト全体**を retry」で吸収する (drop した peer1 の port を別 bind が奪う偽陽性を排除)。
    #[tokio::test]
    async fn connect_candidates_falls_over_to_second() {
        let shared = upstream_shared("cc-fallover", vec![443], vec![], 10_000, 15_000);
        let mut observed = false;
        for _ in 0..16 {
            // peer1: closed port (refuse)。peer2 を bind した**後**に drop して port 衝突を避ける。
            let l1 = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let peer1 = l1.local_addr().unwrap();
            let l2 = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let peer2 = l2.local_addr().unwrap();
            drop(l1);
            let accept = tokio::spawn(async move { l2.accept().await.map(|(s, _)| s) });

            let res = connect_candidates(
                &shared,
                1,
                vec![peer1, peer2],
                budget_ms(5_000, 1_000, 15_000),
                false,
                TcpStream::connect::<SocketAddr>,
            )
            .await;

            match res {
                Ok(s) if s.peer_addr().map(|p| p == peer2).unwrap_or(false) => {
                    assert_eq!(s.peer_addr().unwrap(), peer2);
                    let accepted = timeout(Duration::from_secs(10), accept)
                        .await
                        .expect("accept が完了する")
                        .unwrap()
                        .unwrap();
                    drop(accepted);
                    drop(s);
                    observed = true;
                    break;
                }
                // peer1 の解放 port を別 bind が奪い実接続した等 → 取り直して retry。
                _ => {
                    accept.abort();
                    continue;
                }
            }
        }
        assert!(
            observed,
            "16 回で peer2 への fall over を観測できなかった (異常)"
        );
    }

    /// per-attempt connect timeout → 504 (旧 #[ignore] の hermetic 後継)。connect を永久 hang する
    /// connector に差し替え実ソケットを排除、`start_paused` で per-attempt `timeout` を tokio 時計で
    /// 決定論発火させる。単一候補のため total 予算経路は駆動されず per-attempt→504 を示す。
    #[tokio::test(start_paused = true)]
    async fn connect_candidates_per_attempt_timeout_is_504() {
        let shared = upstream_shared("cc-per-attempt", vec![443], vec![], 10_000, 15_000);
        let addr_a: SocketAddr = "127.0.0.1:9".parse().unwrap();
        let err = connect_candidates(
            &shared,
            1,
            vec![addr_a],
            // per_attempt(50ms) が先に発火。probe は単一候補では使われない。total は十分大。
            budget_ms(50, 10, 10_000),
            false,
            |_a| std::future::pending::<std::io::Result<TcpStream>>(),
        )
        .await
        .unwrap_err();
        assert_eq!(err.status, STATUS_GATEWAY_TIMEOUT);
        assert_eq!(err.reason, Reason::UpstreamUnreachable);
    }

    /// total 接続予算切れ → 504。`total = Duration::ZERO` を seam へ直接注入し、
    /// 1 候補目冒頭の `remaining.is_zero()` 分岐を per-attempt (別行) と分離して単独駆動する。connector
    /// が一度も呼ばれないことを AtomicBool で明示 assert (= is_zero 経路の証拠)。実時間ゼロで hermetic。
    #[tokio::test]
    async fn connect_candidates_total_budget_is_504() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let shared = upstream_shared("cc-total", vec![443], vec![], 10_000, 15_000);
        let called = Arc::new(AtomicBool::new(false));
        let called2 = called.clone();
        // 呼ばれたらフラグを立てる (期待: 予算切れで呼ばれない)。呼ばれても hang するだけ。
        let connector = move |_a: SocketAddr| {
            called2.store(true, Ordering::SeqCst);
            std::future::pending::<std::io::Result<TcpStream>>()
        };
        let targets: Vec<SocketAddr> = vec![
            "127.0.0.1:9".parse().unwrap(),
            "127.0.0.1:10".parse().unwrap(),
        ];
        let err = connect_candidates(
            &shared,
            1,
            targets,
            // total = 0 → 1 候補目冒頭で remaining.is_zero() (per_attempt/probe より先に効く)。
            budget_ms(10_000, 1, 0),
            false,
            connector,
        )
        .await
        .unwrap_err();
        assert_eq!(err.status, STATUS_GATEWAY_TIMEOUT);
        assert_eq!(err.reason, Reason::UpstreamUnreachable);
        assert!(
            !called.load(Ordering::SeqCst),
            "予算切れなら connector は一度も呼ばれない (is_zero 経路の単独駆動)"
        );
    }

    /// `debug=true` の event 発行経路を hermetic に固定する。
    /// 本リファクタが唯一「挙動を触れた」箇所が `debug` の接続冒頭 1 回スナップショット化であり、
    /// その `if debug` ガード + event key + `timed_out` フィールドの発行を検証する。`timed_out=true`
    /// の発行は seam 固有ロジックで `event()` 側テストの射程外。`total=Duration::ZERO` で `is_zero`
    /// break → `upstream.failed(timed_out=true)` を出させ、writer を drain+join してから 1 read で
    /// 決定論的に回収する (メモリ: LogManager は serve 終了時に flush しない)。`degraded_drop==0` の
    /// assert が「行の無音欠落なし」を担保する load-bearing な検証なので削除しないこと。
    #[tokio::test]
    async fn connect_candidates_debug_emits_upstream_failed_timed_out() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let (shared, log) = upstream_shared_at(
            "cc-debug-failed",
            vec![443],
            vec![],
            10_000,
            15_000,
            EventLogLevel::Debug,
        );
        let called = Arc::new(AtomicBool::new(false));
        let called2 = called.clone();
        let connector = move |_a: SocketAddr| {
            called2.store(true, Ordering::SeqCst);
            std::future::pending::<std::io::Result<TcpStream>>()
        };
        let err = connect_candidates(
            &shared,
            1,
            vec!["127.0.0.1:9".parse().unwrap()],
            // total=0 の is_zero break → connector 未到達・upstream.failed(timed_out=true)。
            budget_ms(10_000, 1, 0),
            true, // debug
            connector,
        )
        .await
        .unwrap_err();
        assert_eq!(err.status, STATUS_GATEWAY_TIMEOUT);
        assert!(!called.load(Ordering::SeqCst));

        // writer スレッドを drain+join してから 1 read (行の durability を決定論化)。
        shared.logs.shutdown();
        assert_eq!(
            shared.logs.stats().degraded_drop,
            0,
            "event 行の取り逃し (degraded_drop) が起きてはならない"
        );
        let text = std::fs::read_to_string(&log).unwrap();
        let failed = text
            .lines()
            .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
            .find(|v| v["event"] == "upstream.failed")
            .expect("debug=true では upstream.failed イベントが発行される");
        assert_eq!(failed["conn_id"], 1);
        assert_eq!(failed["fields"]["timed_out"], true);
        assert_eq!(failed["level"], "debug");
    }

    /// `debug=true` の成功系イベント (`upstream.connecting` / `upstream.connected`) を hermetic に
    /// 固定する。`total=ZERO` の failed 経路 (上のテスト) は connecting
    /// ガード到達前に break するため connecting/connected ガードを通らない。ここは実 loopback フォールバック
    /// (`falls_over_to_second` と同構成・16 回 retry で ephemeral port race 吸収) を `debug=true` で駆動し、
    /// peer2 への接続で発行される 2 イベントそれぞれの key / `addr` フィールド / `conn_id` / level を assert する。
    /// これで当初指摘の 4 検証対象 (connecting/connected/failed/timed_out。実体は 3 発行点 + `failed` の
    /// `timed_out` フィールド) を完全に閉じる。addr 一致で照合するため稀な retry で前反復のイベントが
    /// 混ざっても偽陽性にならない。
    #[tokio::test]
    async fn connect_candidates_debug_emits_connecting_and_connected() {
        let (shared, log) = upstream_shared_at(
            "cc-debug-connected",
            vec![443],
            vec![],
            10_000,
            15_000,
            EventLogLevel::Debug,
        );
        let mut observed_peer2 = None;
        for _ in 0..16 {
            let l1 = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let peer1 = l1.local_addr().unwrap();
            let l2 = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let peer2 = l2.local_addr().unwrap();
            drop(l1);
            let accept = tokio::spawn(async move { l2.accept().await.map(|(s, _)| s) });

            let res = connect_candidates(
                &shared,
                1,
                vec![peer1, peer2],
                budget_ms(5_000, 1_000, 15_000),
                true, // debug
                TcpStream::connect::<SocketAddr>,
            )
            .await;

            match res {
                Ok(s) if s.peer_addr().map(|p| p == peer2).unwrap_or(false) => {
                    let accepted = timeout(Duration::from_secs(10), accept)
                        .await
                        .expect("accept が完了する")
                        .unwrap()
                        .unwrap();
                    drop(accepted);
                    drop(s);
                    observed_peer2 = Some(peer2);
                    break;
                }
                _ => {
                    accept.abort();
                    continue;
                }
            }
        }
        let peer2 = observed_peer2.expect("16 回で peer2 への fall over を観測できなかった (異常)");

        // writer スレッドを drain+join してから 1 read。degraded_drop==0 で行の無音欠落なしを担保。
        shared.logs.shutdown();
        assert_eq!(
            shared.logs.stats().degraded_drop,
            0,
            "event 行の取り逃し (degraded_drop) が起きてはならない"
        );
        let text = std::fs::read_to_string(&log).unwrap();
        let events: Vec<serde_json::Value> = text
            .lines()
            .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
            .collect();

        // upstream.connecting(addr=peer2) が発行される (peer2 への接続試行前)。connected と対称に
        // conn_id / level も照合する。
        let connecting = events
            .iter()
            .find(|v| {
                v["event"] == "upstream.connecting" && v["fields"]["addr"] == peer2.to_string()
            })
            .expect("debug=true では upstream.connecting(addr=peer2) が発行される");
        assert_eq!(connecting["conn_id"], 1);
        assert_eq!(connecting["level"], "debug");
        // upstream.connected(addr=peer2) が発行される (peer2 への接続成功)。addr 照合で retry 混入を排除。
        let connected = events
            .iter()
            .find(|v| {
                v["event"] == "upstream.connected" && v["fields"]["addr"] == peer2.to_string()
            })
            .expect("debug=true では upstream.connected(addr=peer2) が発行される");
        assert_eq!(connected["conn_id"], 1);
        assert_eq!(connected["level"], "debug");
    }
}
