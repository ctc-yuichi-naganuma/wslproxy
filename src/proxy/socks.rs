//! SOCKS5 CONNECT 受け口 (FR-P9)。RFC 1928 の **CONNECT サブセット**のみ実装する。
//!
//! greeting (認証なし) → CONNECT request (ATYP=IPv4 / DOMAINNAME / IPv6) をハンドシェイクし、
//! (host, port) を確定したら **HTTP CONNECT と同じ [`establish_upstream`] (SEC-6/7/8・DNS・
//! 候補接続) と同じ双方向中継 [`relay_and_finish`]** に合流する。BIND / UDP ASSOCIATE と
//! ユーザ認証は非対応で明示拒否する (認証は接続元フィルタ SEC-3 で代替)。TLS は終端せず、
//! 記録粒度は host:port まで (SEC)。
//!
//! ハンドシェイクは `handle_connection` が確定した request フェーズ総 deadline
//! (`header_total_timeout_ms`) の残り時間で打ち切り、不完全なハンドシェイクで接続を保持し
//! 続けない (FR-P6 と対称)。**方針拒否 (認証必須 / 非対応 CMD) は request 全体を読み切って
//! から応答する**: 未読バイトを残したまま close すると OS が FIN でなく RST を送り、直前に
//! 返した拒否応答が client へ届く前に破棄され得るため、ATYP ごとに残長が既知であることを
//! 利用して全読取後に応答し、drain 待ちのヒューリスティクスに依存しない。

use super::*;

/// SOCKS プロトコルバージョン (RFC 1928)。`sniff_protocol` の先頭バイト判定にも使う
/// (SOCKS5 greeting は `VER=0x05` で始まり、HTTP メソッドの ASCII 英大文字と衝突しない)。
pub(super) const SOCKS5_VERSION: u8 = 0x05;
/// 認証方式: 認証なし。
const AUTH_NONE: u8 = 0x00;
/// 認証方式: 受理可能な方式なし (greeting への拒否応答)。
const AUTH_NO_ACCEPTABLE: u8 = 0xFF;
/// コマンド: CONNECT (唯一の対応コマンド)。
const CMD_CONNECT: u8 = 0x01;
/// アドレス種別: IPv4。
const ATYP_IPV4: u8 = 0x01;
/// アドレス種別: ドメイン名。
const ATYP_DOMAIN: u8 = 0x03;
/// アドレス種別: IPv6 (宛先 dual-stack は FR-P8 で対応済みのため受理する)。
const ATYP_IPV6: u8 = 0x04;

// REP コード (server → client の応答結果。RFC 1928 Section 6)。
const REP_SUCCEEDED: u8 = 0x00;
const REP_GENERAL_FAILURE: u8 = 0x01;
const REP_NOT_ALLOWED: u8 = 0x02;
const REP_HOST_UNREACHABLE: u8 = 0x04;
const REP_CMD_NOT_SUPPORTED: u8 = 0x07;
const REP_ATYP_NOT_SUPPORTED: u8 = 0x08;

/// SOCKS5 接続 1 本を処理する (`handle_connection` から dispatch)。ctx は呼び出し側で
/// `method=Socks5` を確定済み。`deadline` は request フェーズ総 deadline (`sniff_protocol` /
/// HTTP ヘッダ読取と共有)。ハンドシェイク成立で HTTP CONNECT と同じ upstream 経路へ合流する。
pub(super) async fn handle_socks5(
    shared: &Arc<Shared>,
    mut stream: TcpStream,
    ctx: &mut ConnContext,
    deadline: Instant,
    mut shutdown: watch::Receiver<bool>,
) {
    let write_timeout = Duration::from_millis(shared.config.write_timeout_ms);
    let (host, port) =
        match socks5_handshake(&mut stream, ctx, &shared.config, deadline, &mut shutdown).await {
            Ok(target) => target,
            // ハンドシェイク中に確定した拒否/エラー。該当する SOCKS 応答は handshake 内で送信済みで、
            // 方針拒否は request 全体を読み切ってから応答しているため close-RST で失われない
            // (timeout / EOF は応答を送れる段階か不明のため SOCKS 応答を送らずに切る)。
            Err(fault) => {
                ctx.finish_fault(&shared.logs, fault, None, 0, 0);
                return;
            }
        };

    // --- upstream 確立 (HTTP CONNECT と同一経路: 宛先ポート制限・内部宛先フィルタ・DNS・候補接続) ---
    let upstream = match establish_upstream(shared, ctx.conn_id, &host, port).await {
        Ok(s) => s,
        Err(e) => {
            // 失敗を SOCKS REP へ射影して返す (best-effort)。接続ログは元の reason で確定する。
            // request は全読取済みのため close-RST で REP は失われない。
            let _ = send_reply(
                &mut stream,
                rep_for_reason(e.reason),
                write_timeout,
                &mut shutdown,
            )
            .await;
            ctx.finish_fault(&shared.logs, ConnFault::from(&e), None, 0, 0);
            return;
        }
    };

    // --- 成功 REP (HTTP CONNECT の 200 相当)。送信失敗は connect_response_failed ---
    match send_reply(&mut stream, REP_SUCCEEDED, write_timeout, &mut shutdown).await {
        BoundedWrite::Done => {}
        other => {
            ctx.finish_fault(
                &shared.logs,
                ConnFault::error(
                    Reason::ConnectResponseFailed,
                    bounded_write_reason(other, "SOCKS5 成功応答の書き込み"),
                ),
                None,
                0,
                0,
            );
            return;
        }
    }
    if shared.logs.event_enabled(EventLogLevel::Debug) {
        shared.event(
            EventLogLevel::Debug,
            false,
            "socks.established",
            Some(ctx.conn_id),
            "SOCKS5 CONNECT を確立",
            EventFields::new().with("dest", ctx.dest.clone()),
        );
    }

    // SOCKS5 は HTTP ステータスを持たないため status=None (FR-L1)。client は成功 REP を
    // 受けてから送信を始めるプロトコルのため、CONNECT のような先読み prefix は無い (prefix_up=0)。
    relay_and_finish(shared, stream, upstream, ctx, None, 0, shutdown).await;
}

/// SOCKS5 の greeting → CONNECT request を読み、(host, port) を返す。拒否/エラーの各経路は、
/// 該当する SOCKS 応答 (method 選択 `0xFF` / REP コード) を送信してから `ConnFault` を返す
/// (呼び出し側が接続ログを確定する)。**方針上の拒否** (認証必須クライアント / 非対応 CMD) は
/// `outcome="rejected"` / `reason=socks_unsupported`、**プロトコル不正** (version / RSV 不一致 /
/// 不正 ATYP / 不正 DOMAINNAME) は `outcome="error"` / `reason=request_parse_error` に分類する。
/// 読取は per-read 沈黙検知 (`header_timeout_ms`) と総 `deadline` の二層で打ち切り
/// (`read_exact_buf`。総 deadline だけだと 1 バイトずつの遅延送信で総 deadline まで permit を
/// 保持できる)、書き込みは `write_timeout_ms` と shutdown に競合させる
/// (NFR-5)。
async fn socks5_handshake(
    stream: &mut TcpStream,
    ctx: &mut ConnContext,
    config: &Config,
    deadline: Instant,
    shutdown: &mut watch::Receiver<bool>,
) -> Result<(String, u16), ConnFault> {
    let per_read = Duration::from_millis(config.header_timeout_ms);
    let write_timeout = Duration::from_millis(config.write_timeout_ms);

    // --- greeting: VER, NMETHODS, METHODS ---
    // 先頭バイトが 0x05 であることは sniff_protocol が確認済み (version 不一致はここへ来ない)。
    let head = read_exact_buf(stream, 2, per_read, deadline).await?;
    debug_assert_eq!(head[0], SOCKS5_VERSION, "sniff_protocol が 0x05 を保証する");
    let nmethods = head[1] as usize;
    let methods = read_exact_buf(stream, nmethods, per_read, deadline).await?;
    if !methods.contains(&AUTH_NONE) {
        // 認証必須クライアント。ユーザ認証は実装せず接続元フィルタ (SEC-3) で代替する。
        // greeting は全読取済みで、client は method 選択を見るまで request を送らないため、
        // 0xFF を返して close しても未読バイト起因の RST にはならない。
        let _ = send_method(stream, AUTH_NO_ACCEPTABLE, write_timeout, shutdown).await;
        return Err(ConnFault::rejected(
            Reason::SocksUnsupported,
            "SOCKS5 認証なし (0x00) を提示しないクライアント: ユーザ認証は未対応 (接続元フィルタで代替)",
        ));
    }
    match send_method(stream, AUTH_NONE, write_timeout, shutdown).await {
        BoundedWrite::Done => {}
        other => {
            return Err(ConnFault::error(
                Reason::ConnectResponseFailed,
                bounded_write_reason(other, "SOCKS5 method 選択応答の書き込み"),
            ));
        }
    }

    // --- request: VER, CMD, RSV, ATYP, DST.ADDR, DST.PORT ---
    let req = read_exact_buf(stream, 4, per_read, deadline).await?;
    if req[0] != SOCKS5_VERSION {
        return Err(ConnFault::error(
            Reason::RequestParseError,
            format!("SOCKS5 request の version が不正: 0x{:02x}", req[0]),
        ));
    }
    let cmd = req[1];
    // CMD / RSV 判定より先に ATYP に応じた DST.ADDR / DST.PORT を読み切る。残長は
    // ATYP から決定できるため、拒否 REP を全読取後に返せる (close-RST 回避)。
    let (host, port, dest) = match req[3] {
        ATYP_IPV4 => {
            let b = read_exact_buf(stream, 4 + 2, per_read, deadline).await?;
            let ip = Ipv4Addr::new(b[0], b[1], b[2], b[3]);
            let port = u16::from_be_bytes([b[4], b[5]]);
            (ip.to_string(), port, format!("{ip}:{port}"))
        }
        ATYP_DOMAIN => {
            let len = read_exact_buf(stream, 1, per_read, deadline).await?[0] as usize;
            let b = read_exact_buf(stream, len + 2, per_read, deadline).await?;
            let port = u16::from_be_bytes([b[len], b[len + 1]]);
            match std::str::from_utf8(&b[..len]) {
                Ok(h) if !h.is_empty() => {
                    let dest = format!("{h}:{port}");
                    (h.to_string(), port, dest)
                }
                _ => {
                    // request は全読取済み。長さ 0 / 非 UTF-8 はプロトコル不正として拒否する。
                    let _ = send_reply(stream, REP_GENERAL_FAILURE, write_timeout, shutdown).await;
                    return Err(ConnFault::error(
                        Reason::RequestParseError,
                        "SOCKS5 DOMAINNAME が不正です (長さ 0 または非 UTF-8)",
                    ));
                }
            }
        }
        ATYP_IPV6 => {
            let b = read_exact_buf(stream, 16 + 2, per_read, deadline).await?;
            let mut oct = [0u8; 16];
            oct.copy_from_slice(&b[..16]);
            let ip = std::net::Ipv6Addr::from(oct);
            let port = u16::from_be_bytes([b[16], b[17]]);
            // dest は FR-L1 の IPv6 リテラル規約 `[addr]:port`。establish_upstream へは
            // リテラルのまま渡す (resolve_host が IpAddr として DNS なしで即時解決する)。
            (ip.to_string(), port, format!("[{ip}]:{port}"))
        }
        other => {
            // 残長を決定できない不正 ATYP。この経路のみ全読取できずに応答するが、RFC 1928 に
            // ない値を送るのはプロトコル不正であり、応答の到達は best-effort とする。
            let _ = send_reply(stream, REP_ATYP_NOT_SUPPORTED, write_timeout, shutdown).await;
            return Err(ConnFault::error(
                Reason::RequestParseError,
                format!("SOCKS5 ATYP が不正: 0x{other:02x}"),
            ));
        }
    };

    // dest 確定 (tap の Dest 発行点)。RSV / CMD 拒否経路でも宛先を接続ログへ残す (FR-L1:
    // 宛先が判明した上での拒否は dest を記録する)。記録粒度は host:port まで (SEC)。
    ctx.set_dest(&dest);

    // RSV は必ず 0x00 (RFC 1928 Section 4)。非 0 はプロトコル不正として upstream 確立へ進めない。
    // CMD 判定より先に検査する (プロトコル妥当性 → コマンド意味論の順)。
    if req[2] != 0x00 {
        let _ = send_reply(stream, REP_GENERAL_FAILURE, write_timeout, shutdown).await;
        return Err(ConnFault::error(
            Reason::RequestParseError,
            format!("SOCKS5 request の RSV が不正 (0x00 のみ): 0x{:02x}", req[2]),
        ));
    }

    if cmd != CMD_CONNECT {
        // BIND / UDP ASSOCIATE は非対応。request 全体を読み切ってから REP を返す。
        let _ = send_reply(stream, REP_CMD_NOT_SUPPORTED, write_timeout, shutdown).await;
        return Err(ConnFault::rejected(
            Reason::SocksUnsupported,
            format!("SOCKS5 CMD 非対応 (CONNECT=0x01 のみ対応): 0x{cmd:02x}"),
        ));
    }
    Ok((host, port))
}

/// `n` バイトを確実に読む (n=0 は即 Ok)。`read_request_head` と同じ二層で打ち切る (NFR-5):
/// 各 read は `min(per_read, 残り総 deadline)` の沈黙検知で待ち、
/// 総 deadline 超過・per-read 沈黙・切り詰め (EOF) は HTTP のヘッダ読取と同じ `header_timeout`、
/// その他の I/O 失敗は `header_read_error` に分類し、受け口間で reason の意味を揃える
/// (FR-P6 対称)。総 deadline のみだと 1 バイトずつの遅延送信で総 deadline まで保持できてしまう。
async fn read_exact_buf(
    stream: &mut TcpStream,
    n: usize,
    per_read: Duration,
    deadline: Instant,
) -> Result<Vec<u8>, ConnFault> {
    let mut buf = vec![0u8; n];
    let mut filled = 0;
    while filled < n {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(ConnFault::error(
                Reason::HeaderTimeout,
                "SOCKS5 ハンドシェイク総読み取り時間を超過しました",
            ));
        }
        match timeout(per_read.min(remaining), stream.read(&mut buf[filled..])).await {
            Err(_) => {
                // 総 deadline 超過か per-read 沈黙かを切り分ける (どちらも header_timeout)。
                let msg = if deadline.saturating_duration_since(Instant::now()).is_zero() {
                    "SOCKS5 ハンドシェイク総読み取り時間を超過しました"
                } else {
                    "SOCKS5 ハンドシェイク読み取りタイムアウト"
                };
                return Err(ConnFault::error(Reason::HeaderTimeout, msg));
            }
            Ok(Ok(0)) => {
                return Err(ConnFault::error(
                    Reason::HeaderTimeout,
                    "SOCKS5 ハンドシェイク受信中に接続が閉じられました",
                ));
            }
            Ok(Ok(m)) => filled += m,
            Ok(Err(e)) => {
                return Err(ConnFault::error(
                    Reason::HeaderReadError,
                    format!("SOCKS5 ハンドシェイクの読み取りに失敗しました: {e}"),
                ));
            }
        }
    }
    Ok(buf)
}

/// method 選択応答 (`VER METHOD`) を返す。書き込みは HTTP 経路の中継と同じく
/// `write_timeout_ms` と shutdown に競合させる (NFR-5)。
async fn send_method(
    stream: &mut TcpStream,
    method: u8,
    write_timeout: Duration,
    shutdown: &mut watch::Receiver<bool>,
) -> BoundedWrite {
    write_all_bounded(stream, &[SOCKS5_VERSION, method], write_timeout, shutdown)
        .await
        .1
}

/// CONNECT 応答 (`VER REP RSV ATYP BND.ADDR BND.PORT`) を返す。BND は `0.0.0.0:0` を用いる
/// (transparent proxy と同様の慣行。client は CONNECT で BND を使わない)。書き込みは
/// `write_timeout_ms` と shutdown に競合させる (NFR-5)。
async fn send_reply(
    stream: &mut TcpStream,
    rep: u8,
    write_timeout: Duration,
    shutdown: &mut watch::Receiver<bool>,
) -> BoundedWrite {
    write_all_bounded(
        stream,
        &[SOCKS5_VERSION, rep, 0x00, ATYP_IPV4, 0, 0, 0, 0, 0, 0],
        write_timeout,
        shutdown,
    )
    .await
    .1
}

/// upstream 確立失敗の `Reason` を SOCKS5 REP コードへ射影する (RFC 1928 Section 6)。
fn rep_for_reason(reason: Reason) -> u8 {
    match reason {
        // 宛先ポート制限 (SEC-6) / 内部宛先拒否 (SEC-7/8) = ruleset による拒否。
        Reason::InternalDestDenied => REP_NOT_ALLOWED,
        // 名前解決失敗 / upstream 到達不可 (接続失敗・タイムアウト)。
        Reason::UpstreamUnreachable | Reason::DnsError(_) => REP_HOST_UNREACHABLE,
        _ => REP_GENERAL_FAILURE,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{CliOverrides, FileConfig};
    use crate::logging::RotationPolicy;
    use serde_json::Value;
    use std::path::PathBuf;

    #[test]
    fn rep_for_reason_maps_failures() {
        assert_eq!(rep_for_reason(Reason::InternalDestDenied), REP_NOT_ALLOWED);
        assert_eq!(
            rep_for_reason(Reason::UpstreamUnreachable),
            REP_HOST_UNREACHABLE
        );
        assert_eq!(
            rep_for_reason(Reason::DnsError(crate::logging::DnsErrorKind::HostNotFound)),
            REP_HOST_UNREACHABLE
        );
        assert_eq!(
            rep_for_reason(Reason::ConnectResponseFailed),
            REP_GENERAL_FAILURE
        );
    }

    /// SOCKS5 e2e 用の serve ハンドル。
    struct SocksServer {
        port: u16,
        stop_tx: watch::Sender<bool>,
        server: tokio::task::JoinHandle<Result<(), String>>,
        log: PathBuf,
    }

    /// mirrored / loopback / port=0 で serve を起動する (`mutate` で FileConfig を調整)。
    async fn start_socks_server_with(
        tag: &str,
        mutate: impl FnOnce(&mut FileConfig),
    ) -> SocksServer {
        let log = std::env::temp_dir().join(format!("wnp-socks-{tag}.jsonl"));
        let _ = std::fs::remove_file(&log);
        let logs = Arc::new(
            LogManager::build(
                Some(&log),
                Some(&log),
                EventLogLevel::Info,
                false,
                RotationPolicy::off(),
            )
            .unwrap(),
        );
        let mut file = FileConfig {
            network_mode: Some("mirrored".into()),
            shutdown_timeout_ms: Some(500),
            ..Default::default()
        };
        mutate(&mut file);
        // テストはエフェメラルポート (127.0.0.1:0) に bind する。本番では port=0 は
        // resolve で拒否されるため、resolve 後に直接差し替える。
        let mut cfg = Config::resolve(file, CliOverrides::default()).unwrap();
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
        SocksServer {
            port,
            stop_tx,
            server,
            log,
        }
    }

    /// `allow_ports` で宛先ポート許可・`allow_cidrs` で内部宛先例外を調整した serve を起動し、
    /// SEC-6 / SEC-7/8 の経路を実接続で駆動する。
    async fn start_socks_server(
        tag: &str,
        allow_ports: Vec<u16>,
        allow_cidrs: Vec<String>,
    ) -> SocksServer {
        start_socks_server_with(tag, move |file| {
            if !allow_ports.is_empty() {
                file.allow_dest_ports = Some(allow_ports);
            }
            if !allow_cidrs.is_empty() {
                file.allow_private_dest_cidrs = Some(allow_cidrs);
            }
        })
        .await
    }

    /// 接続ログ (type="connection") が現れるまで polling し、最初の 1 レコードを返して
    /// server を停止する。上限 ~5 秒 (DNS 失敗系は resolver の応答時間に依存するため余裕を持つ)。
    async fn first_conn_log(ts: SocksServer) -> Value {
        let mut rec = None;
        for _ in 0..100 {
            tokio::time::sleep(Duration::from_millis(50)).await;
            if let Ok(text) = std::fs::read_to_string(&ts.log) {
                for line in text.lines() {
                    if let Ok(v) = serde_json::from_str::<Value>(line)
                        && v["type"] == "connection"
                    {
                        rec = Some(v);
                        break;
                    }
                }
                if rec.is_some() {
                    break;
                }
            }
        }
        let _ = ts.stop_tx.send(true);
        let _ = ts.server.await;
        let _ = std::fs::remove_file(&ts.log);
        rec.expect("接続ログ (connection) が出るべき")
    }

    /// greeting (認証なし) を送り method 選択応答を読む。
    async fn greet_noauth(c: &mut TcpStream) -> [u8; 2] {
        c.write_all(&[0x05, 0x01, 0x00]).await.unwrap();
        c.flush().await.unwrap();
        let mut r = [0u8; 2];
        c.read_exact(&mut r).await.unwrap();
        r
    }

    /// CONNECT request (IPv4 ATYP) を送り 10 バイトの REP 応答を読む。
    async fn request_ipv4(c: &mut TcpStream, ip: [u8; 4], port: u16, cmd: u8) -> [u8; 10] {
        let p = port.to_be_bytes();
        c.write_all(&[
            0x05, cmd, 0x00, ATYP_IPV4, ip[0], ip[1], ip[2], ip[3], p[0], p[1],
        ])
        .await
        .unwrap();
        c.flush().await.unwrap();
        let mut r = [0u8; 10];
        c.read_exact(&mut r).await.unwrap();
        r
    }

    /// CONNECT request (DOMAINNAME ATYP) を送り 10 バイトの REP 応答を読む。
    async fn request_domain(c: &mut TcpStream, host: &str, port: u16) -> [u8; 10] {
        let p = port.to_be_bytes();
        let mut req = vec![0x05, CMD_CONNECT, 0x00, ATYP_DOMAIN, host.len() as u8];
        req.extend_from_slice(host.as_bytes());
        req.extend_from_slice(&p);
        c.write_all(&req).await.unwrap();
        c.flush().await.unwrap();
        let mut r = [0u8; 10];
        c.read_exact(&mut r).await.unwrap();
        r
    }

    /// CONNECT request (IPv6 ATYP) を送り 10 バイトの REP 応答を読む。
    async fn request_ipv6(c: &mut TcpStream, ip: std::net::Ipv6Addr, port: u16) -> [u8; 10] {
        let mut req = vec![0x05, CMD_CONNECT, 0x00, ATYP_IPV6];
        req.extend_from_slice(&ip.octets());
        req.extend_from_slice(&port.to_be_bytes());
        c.write_all(&req).await.unwrap();
        c.flush().await.unwrap();
        let mut r = [0u8; 10];
        c.read_exact(&mut r).await.unwrap();
        r
    }

    /// 受信をそのまま返す echo upstream を `bind_addr` に spawn し、その port を返す。
    async fn spawn_echo_upstream(bind_addr: &str) -> u16 {
        let upstream = TcpListener::bind(bind_addr).await.unwrap();
        let port = upstream.local_addr().unwrap().port();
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
        port
    }

    /// AC-49: SOCKS5 CONNECT (IPv4 ATYP) 成功。REP=0x00 → echo 疎通 → 接続ログ
    /// method=SOCKS5 / ua="-" / status=null / outcome=ok / dest=ip:port。
    #[tokio::test]
    async fn socks5_connect_ipv4_success() {
        let up_port = spawn_echo_upstream("127.0.0.1:0").await;
        let ts = start_socks_server("ok-v4", vec![up_port], vec!["127.0.0.0/8".into()]).await;

        let mut c = TcpStream::connect(format!("127.0.0.1:{}", ts.port))
            .await
            .unwrap();
        assert_eq!(greet_noauth(&mut c).await, [0x05, 0x00], "method=no-auth");
        let rep = request_ipv4(&mut c, [127, 0, 0, 1], up_port, CMD_CONNECT).await;
        assert_eq!(rep[0], 0x05);
        assert_eq!(rep[1], REP_SUCCEEDED, "REP=succeeded");

        // echo 疎通 (トンネル確立の確認)。
        c.write_all(b"PING").await.unwrap();
        c.flush().await.unwrap();
        let mut got = [0u8; 4];
        c.read_exact(&mut got).await.unwrap();
        assert_eq!(&got, b"PING");
        drop(c);

        let v = first_conn_log(ts).await;
        assert_eq!(v["method"], "SOCKS5");
        assert_eq!(v["ua"], "-");
        assert!(v["status"].is_null(), "SOCKS5 は status=null: {v}");
        assert_eq!(v["outcome"], "ok");
        assert_eq!(v["dest"], format!("127.0.0.1:{up_port}"));
    }

    /// AC-49: SOCKS5 CONNECT (DOMAINNAME ATYP) 成功。DOMAINNAME に IP リテラルを渡し DNS を
    /// 使わず解決し、dest に解決前のホスト名:port を記録する (`--socks5-hostname` 相当)。
    #[tokio::test]
    async fn socks5_connect_domain_success() {
        let up_port = spawn_echo_upstream("127.0.0.1:0").await;
        let ts = start_socks_server("ok-domain", vec![up_port], vec!["127.0.0.0/8".into()]).await;
        let mut c = TcpStream::connect(format!("127.0.0.1:{}", ts.port))
            .await
            .unwrap();
        assert_eq!(greet_noauth(&mut c).await, [0x05, 0x00]);
        let rep = request_domain(&mut c, "127.0.0.1", up_port).await;
        assert_eq!(rep[1], REP_SUCCEEDED, "REP=succeeded");
        c.write_all(b"HI").await.unwrap();
        c.flush().await.unwrap();
        let mut got = [0u8; 2];
        c.read_exact(&mut got).await.unwrap();
        assert_eq!(&got, b"HI");
        drop(c);

        let v = first_conn_log(ts).await;
        assert_eq!(v["method"], "SOCKS5");
        assert_eq!(v["outcome"], "ok");
        assert_eq!(v["dest"], format!("127.0.0.1:{up_port}"));
    }

    /// AC-49/AC-50: SOCKS5 CONNECT (IPv6 ATYP) 成功。FR-P8 の宛先 dual-stack を SOCKS 経路
    /// でも同一パイプラインで通し、dest は FR-L1 の `[addr]:port` 規約で記録する。
    #[tokio::test]
    async fn socks5_connect_ipv6_success() {
        let up_port = spawn_echo_upstream("[::1]:0").await;
        let ts = start_socks_server("ok-v6", vec![up_port], vec!["::1/128".into()]).await;
        let mut c = TcpStream::connect(format!("127.0.0.1:{}", ts.port))
            .await
            .unwrap();
        assert_eq!(greet_noauth(&mut c).await, [0x05, 0x00]);
        let rep = request_ipv6(&mut c, std::net::Ipv6Addr::LOCALHOST, up_port).await;
        assert_eq!(rep[1], REP_SUCCEEDED, "REP=succeeded");
        c.write_all(b"V6").await.unwrap();
        c.flush().await.unwrap();
        let mut got = [0u8; 2];
        c.read_exact(&mut got).await.unwrap();
        assert_eq!(&got, b"V6");
        drop(c);

        let v = first_conn_log(ts).await;
        assert_eq!(v["method"], "SOCKS5");
        assert_eq!(v["outcome"], "ok");
        assert_eq!(v["dest"], format!("[::1]:{up_port}"));
    }

    /// AC-50: 許可外ポートは REP=0x02、接続ログ rejected / internal_dest_denied (SEC-6)。
    #[tokio::test]
    async fn socks5_disallowed_port_rejected() {
        // allow_ports は既定 (80/443) のまま。:22 は許可外。
        let ts = start_socks_server("bad-port", vec![], vec!["127.0.0.0/8".into()]).await;
        let mut c = TcpStream::connect(format!("127.0.0.1:{}", ts.port))
            .await
            .unwrap();
        greet_noauth(&mut c).await;
        let rep = request_ipv4(&mut c, [127, 0, 0, 1], 22, CMD_CONNECT).await;
        assert_eq!(rep[1], REP_NOT_ALLOWED, "許可外ポートは REP=0x02");
        drop(c);

        let v = first_conn_log(ts).await;
        assert_eq!(v["method"], "SOCKS5");
        assert_eq!(v["outcome"], "rejected");
        assert_eq!(v["reason"], "internal_dest_denied");
        assert_eq!(v["dest"], "127.0.0.1:22");
    }

    /// AC-50: 内部宛先 (127.0.0.1) は許可ポートでも REP=0x02 / internal_dest_denied (SEC-7/8)。
    #[tokio::test]
    async fn socks5_internal_dest_rejected() {
        // 443 は既定許可。127.0.0.0/8 を例外に入れないので内部宛先拒否される。
        let ts = start_socks_server("internal", vec![], vec![]).await;
        let mut c = TcpStream::connect(format!("127.0.0.1:{}", ts.port))
            .await
            .unwrap();
        greet_noauth(&mut c).await;
        let rep = request_ipv4(&mut c, [127, 0, 0, 1], 443, CMD_CONNECT).await;
        assert_eq!(rep[1], REP_NOT_ALLOWED, "内部宛先は REP=0x02");
        drop(c);

        let v = first_conn_log(ts).await;
        assert_eq!(v["outcome"], "rejected");
        assert_eq!(v["reason"], "internal_dest_denied");
    }

    /// AC-51 (a): 認証必須クライアント (greeting に 0x00 なし) は 05 FF で切断し
    /// rejected / socks_unsupported。認証段階の拒否は dest 未確定 ("-")。
    #[tokio::test]
    async fn socks5_auth_required_rejected() {
        let ts = start_socks_server("auth", vec![], vec![]).await;
        let mut c = TcpStream::connect(format!("127.0.0.1:{}", ts.port))
            .await
            .unwrap();
        // method 一覧に 0x02 (user/pass) のみを提示 (0x00 を含めない)。
        c.write_all(&[0x05, 0x01, 0x02]).await.unwrap();
        c.flush().await.unwrap();
        let mut r = [0u8; 2];
        c.read_exact(&mut r).await.unwrap();
        assert_eq!(r, [0x05, AUTH_NO_ACCEPTABLE], "05 FF で拒否");
        drop(c);

        let v = first_conn_log(ts).await;
        assert_eq!(v["method"], "SOCKS5");
        assert_eq!(v["outcome"], "rejected");
        assert_eq!(v["reason"], "socks_unsupported");
        assert_eq!(v["dest"], "-", "認証段階の拒否は dest 未確定");
    }

    /// AC-51 (b): UDP ASSOCIATE (CMD=0x03) は request 全体 (DST.ADDR/PORT 込み) を読み切って
    /// から REP=0x07 で拒否し、rejected / socks_unsupported。宛先は判明しているため dest に残る。
    #[tokio::test]
    async fn socks5_udp_associate_rejected() {
        let ts = start_socks_server("udp", vec![], vec!["127.0.0.0/8".into()]).await;
        let mut c = TcpStream::connect(format!("127.0.0.1:{}", ts.port))
            .await
            .unwrap();
        greet_noauth(&mut c).await;
        let rep = request_ipv4(&mut c, [127, 0, 0, 1], 443, 0x03).await;
        assert_eq!(rep[1], REP_CMD_NOT_SUPPORTED, "UDP ASSOCIATE は REP=0x07");
        drop(c);

        let v = first_conn_log(ts).await;
        assert_eq!(v["outcome"], "rejected");
        assert_eq!(v["reason"], "socks_unsupported");
        assert_eq!(v["dest"], "127.0.0.1:443", "CMD 拒否でも宛先は記録する");
    }

    /// AC-51: greeting 後に request を送らず沈黙すると、request フェーズ総 deadline
    /// (`header_total_timeout_ms`) で打ち切られ header_timeout で確定する (接続を保持し続けない)。
    #[tokio::test]
    async fn socks5_stalled_handshake_times_out() {
        let ts = start_socks_server_with("stall", |file| {
            file.header_timeout_ms = Some(100);
            file.header_total_timeout_ms = Some(300);
        })
        .await;
        let mut c = TcpStream::connect(format!("127.0.0.1:{}", ts.port))
            .await
            .unwrap();
        // greeting だけ送って request を送らない (接続は開いたまま保持)。
        assert_eq!(greet_noauth(&mut c).await, [0x05, 0x00]);

        let v = first_conn_log(ts).await;
        assert_eq!(v["method"], "SOCKS5");
        assert_eq!(v["outcome"], "error");
        assert_eq!(v["reason"], "header_timeout");
        drop(c);
    }

    /// 回帰ガード: 総 deadline を長く (10s) 取っても、request 途中で
    /// 沈黙するクライアントは per-read 沈黙検知 (`header_timeout_ms`) で速やかに切られる。
    /// duration_ms が総 deadline よりはるかに小さいことで per-read の発火を証明する
    /// (per-read を撤去して総 deadline だけに戻すとこのテストは 10 秒保持で落ちる)。
    #[tokio::test]
    async fn socks5_slow_drip_is_cut_by_per_read_timeout() {
        let ts = start_socks_server_with("drip", |file| {
            file.header_timeout_ms = Some(100);
            file.header_total_timeout_ms = Some(10_000);
        })
        .await;
        let mut c = TcpStream::connect(format!("127.0.0.1:{}", ts.port))
            .await
            .unwrap();
        assert_eq!(greet_noauth(&mut c).await, [0x05, 0x00]);
        // request の先頭 2 バイトだけ送って沈黙する (残りを送らない遅延送信クライアント)。
        c.write_all(&[0x05, 0x01]).await.unwrap();
        c.flush().await.unwrap();

        let v = first_conn_log(ts).await;
        assert_eq!(v["outcome"], "error");
        assert_eq!(v["reason"], "header_timeout");
        let dur = v["duration_ms"].as_u64().unwrap();
        assert!(dur < 5_000, "per-read で切られるべき (duration_ms={dur})");
        drop(c);
    }

    /// request 途中で接続を閉じる (切り詰めハンドシェイク) と
    /// header_timeout で確定する (EOF 分岐)。
    #[tokio::test]
    async fn socks5_truncated_request_is_header_timeout() {
        let ts = start_socks_server_with("trunc", |file| {
            file.header_timeout_ms = Some(100);
            file.header_total_timeout_ms = Some(10_000);
        })
        .await;
        let mut c = TcpStream::connect(format!("127.0.0.1:{}", ts.port))
            .await
            .unwrap();
        assert_eq!(greet_noauth(&mut c).await, [0x05, 0x00]);
        c.write_all(&[0x05, 0x01]).await.unwrap();
        c.flush().await.unwrap();
        drop(c); // request 途中で close → read_exact_buf の EOF 分岐。

        let v = first_conn_log(ts).await;
        assert_eq!(v["outcome"], "error");
        assert_eq!(v["reason"], "header_timeout");
    }

    /// RSV != 0x00 はプロトコル不正。REP=0x01 を返し
    /// request_parse_error で確定し、upstream 確立へ進めない (宛先は読取済みのため dest に残る)。
    #[tokio::test]
    async fn socks5_nonzero_rsv_rejected() {
        let ts = start_socks_server("rsv", vec![], vec!["127.0.0.0/8".into()]).await;
        let mut c = TcpStream::connect(format!("127.0.0.1:{}", ts.port))
            .await
            .unwrap();
        greet_noauth(&mut c).await;
        // RSV=0xff の CONNECT request (IPv4 ATYP)。
        let p = 443u16.to_be_bytes();
        c.write_all(&[0x05, CMD_CONNECT, 0xff, ATYP_IPV4, 127, 0, 0, 1, p[0], p[1]])
            .await
            .unwrap();
        c.flush().await.unwrap();
        let mut r = [0u8; 10];
        c.read_exact(&mut r).await.unwrap();
        assert_eq!(r[1], REP_GENERAL_FAILURE, "RSV 不正は REP=0x01");
        drop(c);

        let v = first_conn_log(ts).await;
        assert_eq!(v["outcome"], "error");
        assert_eq!(v["reason"], "request_parse_error");
        assert_eq!(v["dest"], "127.0.0.1:443");
    }

    /// AC-51 (b): BIND (CMD=0x02) も UDP ASSOCIATE と同じく REP=0x07 / socks_unsupported。
    #[tokio::test]
    async fn socks5_bind_rejected() {
        let ts = start_socks_server("bind", vec![], vec!["127.0.0.0/8".into()]).await;
        let mut c = TcpStream::connect(format!("127.0.0.1:{}", ts.port))
            .await
            .unwrap();
        greet_noauth(&mut c).await;
        let rep = request_ipv4(&mut c, [127, 0, 0, 1], 443, 0x02).await;
        assert_eq!(rep[1], REP_CMD_NOT_SUPPORTED, "BIND は REP=0x07");
        drop(c);

        let v = first_conn_log(ts).await;
        assert_eq!(v["outcome"], "rejected");
        assert_eq!(v["reason"], "socks_unsupported");
    }

    /// AC-50: DOMAINNAME の名前解決失敗は REP=0x04 (host unreachable) / reason=dns_error。
    /// `.invalid` は RFC 6761 で解決されない予約 TLD (否定応答か resolver 失敗かは環境依存の
    /// ため dns_error_kind までは固定しない)。
    #[tokio::test]
    async fn socks5_dns_failure_rep_host_unreachable() {
        let ts = start_socks_server_with("dns-fail", |file| {
            file.dns_timeout_ms = Some(3_000);
        })
        .await;
        let mut c = TcpStream::connect(format!("127.0.0.1:{}", ts.port))
            .await
            .unwrap();
        greet_noauth(&mut c).await;
        let rep = request_domain(&mut c, "wnp-no-such-host.invalid", 443).await;
        assert_eq!(rep[1], REP_HOST_UNREACHABLE, "名前解決失敗は REP=0x04");
        drop(c);

        let v = first_conn_log(ts).await;
        assert_eq!(v["outcome"], "error");
        assert_eq!(v["reason"], "dns_error");
        assert_eq!(v["dest"], "wnp-no-such-host.invalid:443");
    }

    /// AC-50: upstream 接続失敗 (listen していないポートへの接続拒否) は REP=0x04 /
    /// reason=upstream_unreachable。
    #[tokio::test]
    async fn socks5_upstream_refused_rep_host_unreachable() {
        // 一瞬 bind して即クローズしたポート = ほぼ確実に closed。
        let closed_port = {
            let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
            l.local_addr().unwrap().port()
        };
        let ts = start_socks_server("refused", vec![closed_port], vec!["127.0.0.0/8".into()]).await;
        let mut c = TcpStream::connect(format!("127.0.0.1:{}", ts.port))
            .await
            .unwrap();
        greet_noauth(&mut c).await;
        let rep = request_ipv4(&mut c, [127, 0, 0, 1], closed_port, CMD_CONNECT).await;
        assert_eq!(rep[1], REP_HOST_UNREACHABLE, "接続拒否は REP=0x04");
        drop(c);

        let v = first_conn_log(ts).await;
        assert_eq!(v["outcome"], "error");
        assert_eq!(v["reason"], "upstream_unreachable");
    }

    /// AC-49: 確立 (成功 REP 送信) 後に client が RST で切断すると、HTTP CONNECT と同じ
    /// 共有中継の分類で outcome=closed / reason=client_reset になる。
    #[tokio::test]
    async fn socks5_client_rst_after_establish_is_closed() {
        let up_port = spawn_echo_upstream("127.0.0.1:0").await;
        let ts = start_socks_server("rst", vec![up_port], vec!["127.0.0.0/8".into()]).await;
        let mut c = TcpStream::connect(format!("127.0.0.1:{}", ts.port))
            .await
            .unwrap();
        greet_noauth(&mut c).await;
        let rep = request_ipv4(&mut c, [127, 0, 0, 1], up_port, CMD_CONNECT).await;
        assert_eq!(rep[1], REP_SUCCEEDED);
        // timeout=0 の SO_LINGER は drop でブロックせず RST を送る (tunnel.rs の RST テストと同じ)。
        #[allow(deprecated)]
        c.set_linger(Some(Duration::ZERO)).unwrap();
        drop(c);

        let v = first_conn_log(ts).await;
        assert_eq!(v["method"], "SOCKS5");
        assert_eq!(v["outcome"], "closed");
        assert_eq!(v["reason"], "client_reset");
        assert!(v["status"].is_null(), "SOCKS5 は closed でも status=null");
    }

    /// bounded SOCKS 応答の Shutdown 分類を直接駆動する。greeting 応答を
    /// 受けてから graceful shutdown を通知すると、ハンドシェイク読取と upstream 確立は完走し
    /// (request フェーズは shutdown 非監視)、成功 REP の write (`write_all_bounded`) が
    /// biased select で Shutdown を踏んで connect_response_failed で確定する。
    /// (Timeout / Err 分類の直接駆動は、実 TcpStream で 10 バイトの write を決定論的に詰まらせる
    /// 手段がないため見送り。write_all_bounded 自体の Timeout/Err/partial は単体テスト済みで、
    /// SOCKS 側の分類は全域 match の総当たり写像。)
    #[tokio::test]
    async fn socks5_success_reply_yields_to_shutdown() {
        let up_port = spawn_echo_upstream("127.0.0.1:0").await;
        let ts =
            start_socks_server("shutdown-rep", vec![up_port], vec!["127.0.0.0/8".into()]).await;
        let mut c = TcpStream::connect(format!("127.0.0.1:{}", ts.port))
            .await
            .unwrap();
        // method 選択応答まで受信してから stop を送る (それ以前だと 05 00 の write が先に
        // Shutdown を踏む)。
        assert_eq!(greet_noauth(&mut c).await, [0x05, 0x00]);
        ts.stop_tx.send(true).unwrap();
        // request 送信。読取・upstream 確立は完走し、成功 REP の write だけが Shutdown を踏む。
        let p = up_port.to_be_bytes();
        c.write_all(&[0x05, CMD_CONNECT, 0x00, ATYP_IPV4, 127, 0, 0, 1, p[0], p[1]])
            .await
            .unwrap();
        c.flush().await.unwrap();

        let v = first_conn_log(ts).await;
        assert_eq!(v["method"], "SOCKS5");
        assert_eq!(v["outcome"], "error");
        assert_eq!(v["reason"], "connect_response_failed");
        assert!(
            v["error"].as_str().unwrap().contains("graceful shutdown"),
            "{v}"
        );
        drop(c);
    }

    /// AC-52 回帰: SOCKS5 受け口を持つ同一 listener で HTTP CONNECT が従来どおり動く
    /// (先頭バイト sniff の振り分け)。許可外ポートへの CONNECT は 403 を返し、
    /// 接続ログは method=CONNECT で残る。
    #[tokio::test]
    async fn http_connect_on_same_listener_still_works() {
        let ts = start_socks_server("http-regress", vec![], vec![]).await;
        let mut c = TcpStream::connect(format!("127.0.0.1:{}", ts.port))
            .await
            .unwrap();
        c.write_all(b"CONNECT example.com:22 HTTP/1.1\r\nHost: example.com:22\r\n\r\n")
            .await
            .unwrap();
        c.flush().await.unwrap();
        let mut buf = vec![0u8; 256];
        let n = c.read(&mut buf).await.unwrap();
        let resp = String::from_utf8_lossy(&buf[..n]);
        assert!(resp.starts_with("HTTP/1.1 403"), "resp = {resp}");
        drop(c);

        let v = first_conn_log(ts).await;
        assert_eq!(v["method"], "CONNECT");
        assert_eq!(v["outcome"], "rejected");
        assert_eq!(v["dest"], "example.com:22");
    }
}
