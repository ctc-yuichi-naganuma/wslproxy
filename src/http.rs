//! v2: 平文 HTTP 転送 (FR-P4 / FR-P7 / NFR-7)。
//!
//! 当面は **1 接続 1 リクエスト** とし、処理後に close する。`Proxy-Connection` は
//! 転送先へ送らず、`Connection` は hop-by-hop として扱い、`Connection` に列挙された
//! 拡張ヘッダも転送しない。宛先 host は absolute-form URI を優先し、origin-form では
//! `Host` ヘッダから決める。ボディは `Content-Length` が明示された場合のみストリーム
//! 転送する。`Transfer-Encoding`、`Expect: 100-continue`、複数/不正な `Content-Length`、
//! HTTP/1.1 で `Host` 欠落、Upgrade/HTTP2 以降は定義済み応答で拒否する。

use crate::logging::{EventFields, EventLogLevel, LogManager, Reason};
use crate::proxy::{
    self, ConnContext, ConnFault, ProxyError, STATUS_BAD_REQUEST, STATUS_EXPECTATION_FAILED,
    STATUS_NOT_IMPLEMENTED, STATUS_PAYLOAD_TOO_LARGE, Shared,
};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::watch;
use tokio::time::timeout;
use url::Url;

/// upstream への書き込み失敗の reason 分類。graceful shutdown 中断は
/// 運用停止であり upstream 到達性の信号ではないため `relay_error`、timeout / I/O 失敗は
/// `upstream_unreachable` に分ける (FR-L1 の契約。`error` 文字列からの推測はしない)。
fn upstream_write_reason(w: &proxy::BoundedWrite) -> Reason {
    match w {
        proxy::BoundedWrite::Shutdown => Reason::RelayError,
        _ => Reason::UpstreamUnreachable,
    }
}

/// 標準的な hop-by-hop ヘッダ (RFC 7230 + Proxy-Connection)。転送先へ送らない。
const HOP_BY_HOP: &[&str] = &[
    "connection",
    "proxy-connection",
    "keep-alive",
    "proxy-authenticate",
    "proxy-authorization",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
];

/// 平文 HTTP リクエストを 1 件転送する (1 接続 1 リクエスト)。
/// parse フェーズ → upstream 確立 → forward フェーズ (リクエスト送信 / レスポンス転送) の
/// 順で進み、各フェーズが失敗時のログ確定まで持つ。
pub(crate) async fn handle_plain_http(
    shared: &Arc<Shared>,
    mut client: TcpStream,
    head: &[u8],
    header_end: usize,
    ctx: &mut ConnContext,
    mut shutdown: watch::Receiver<bool>,
) {
    // 拒否応答の write は write_timeout_ms と shutdown に競合させる (NFR-5)。
    let write_timeout = Duration::from_millis(shared.config.write_timeout_ms);

    // --- parse フェーズ ---
    let Some(parsed) = parse_checked_request(
        shared,
        &mut client,
        head,
        header_end,
        ctx,
        write_timeout,
        &mut shutdown,
    )
    .await
    else {
        return;
    };

    // 宛先ポート/内部宛先フィルタ + upstream 接続 (SEC-6/7, AC-13 平文版)。
    let mut upstream =
        match proxy::establish_upstream(shared, ctx.conn_id(), &parsed.host, parsed.port).await {
            Ok(s) => s,
            Err(e) => {
                ctx.reject(&shared.logs, &mut client, e, write_timeout, &mut shutdown)
                    .await;
                return;
            }
        };

    // --- forward フェーズ ---
    let Ok(bytes_up) = send_request_upstream(
        shared,
        &mut client,
        &mut upstream,
        &parsed,
        head,
        ctx,
        &mut shutdown,
    )
    .await
    else {
        return;
    };
    let _ = upstream.flush().await;
    deliver_response(
        shared,
        &mut client,
        &mut upstream,
        ctx,
        bytes_up,
        &mut shutdown,
    )
    .await;
}

/// parse フェーズ: リクエスト head を解析し、dest 確定とボディ上限 (NFR-7) 検査まで行う。
/// 失敗はここで拒否応答 + 接続ログ確定まで済ませ `None` を返す (拒否応答の write は
/// `write_timeout` と shutdown に競合させる。NFR-5)。
async fn parse_checked_request(
    shared: &Arc<Shared>,
    client: &mut TcpStream,
    head: &[u8],
    header_end: usize,
    ctx: &mut ConnContext,
    write_timeout: Duration,
    shutdown: &mut watch::Receiver<bool>,
) -> Option<ParsedRequest> {
    let parsed = match parse_request(head, header_end) {
        Ok(p) => p,
        Err(e) => {
            // host 判明済みの拒否 (非対応スキーム https 等) は dest=host:port を残す (Part A)。
            // 宛先未確定経路は従来どおり `-` (reject が e.dest を dest へ反映する)。
            ctx.reject(&shared.logs, client, e, write_timeout, shutdown)
                .await;
            return None;
        }
    };

    let dest = format_dest(&parsed.host, parsed.port);
    ctx.set_dest(&dest);

    // ボディ上限 (NFR-7)。Content-Length が分かっている時点で先に弾く。
    if let Some(len) = parsed.content_length
        && len > shared.config.max_body_bytes
    {
        ctx.reject(
            &shared.logs,
            client,
            ProxyError::rejected(
                STATUS_PAYLOAD_TOO_LARGE,
                Reason::BodyTooLarge,
                format!(
                    "ボディ {len} が max_body_bytes {} を超過",
                    shared.config.max_body_bytes
                ),
            )
            .with_dest(dest),
            write_timeout,
            shutdown,
        )
        .await;
        return None;
    }
    Some(parsed)
}

/// forward フェーズ前半: リクエスト head + ボディを upstream へ送る。戻り値は上りバイト数。
/// 失敗はここで接続ログ確定まで済ませ `Err(())` を返す (応答未送出 → status=None)。
async fn send_request_upstream(
    shared: &Arc<Shared>,
    client: &mut TcpStream,
    upstream: &mut TcpStream,
    parsed: &ParsedRequest,
    head: &[u8],
    ctx: &mut ConnContext,
    shutdown: &mut watch::Receiver<bool>,
) -> Result<u64, ()> {
    let conn_id = ctx.conn_id();
    // 中継 / 応答の各 write の上限。backpressure 詰まりを idle ではなく
    // write_timeout で打ち切る。
    let write_timeout = Duration::from_millis(shared.config.write_timeout_ms);
    // ライブ転送量カウンタ (FR-D3 ⑥)。head / ボディの上り転送を chunk ごとに計上する。
    let live = ctx.live_bytes();

    let debug = shared.logs.event_enabled(EventLogLevel::Debug);

    // upstream へリクエスト head を送る (write_timeout / shutdown と競合)。
    // 部分書込後の失敗でも既送信分を bytes_up / ライブ転送量へ計上する。
    let (head_sent, res) =
        proxy::write_all_bounded(upstream, &parsed.upstream_head, write_timeout, shutdown).await;
    live.add_up(head_sent);
    match res {
        proxy::BoundedWrite::Done => {}
        other => {
            // request を upstream へ送れず応答前。client へは応答未送出 → status=None。
            ctx.finish_fault(
                &shared.logs,
                ConnFault::error(
                    upstream_write_reason(&other),
                    proxy::bounded_write_reason(other, "upstream へのリクエスト送信"),
                ),
                None,
                head_sent,
                0,
            );
            return Err(());
        }
    }
    if debug {
        shared.logs.event(
            EventLogLevel::Debug,
            false,
            "http.request_head_sent",
            Some(conn_id),
            "リクエスト head を upstream へ転送",
            EventFields::new().with("dest", format_dest(&parsed.host, parsed.port)),
        );
    }

    // ボディをストリーム転送 (Content-Length バイトのみ, NFR-7)。
    let body_idle = Duration::from_millis(shared.config.http_idle_timeout_ms);
    let mut bytes_up = parsed.upstream_head.len() as u64;
    if let Some(total) = parsed.content_length
        && total > 0
    {
        match stream_body(
            client,
            upstream,
            &head[parsed.body_start..],
            total,
            body_idle,
            write_timeout,
            &live,
            shutdown,
        )
        .await
        {
            Ok(n) => {
                bytes_up += n;
                if debug {
                    shared.logs.event(
                        EventLogLevel::Debug,
                        false,
                        "http.body_forwarded",
                        Some(conn_id),
                        "リクエストボディ転送完了",
                        EventFields::new().with("bytes", n),
                    );
                }
            }
            Err((body_sent, reason, detail)) => {
                // request body 転送失敗・応答前 → status=None。reason は発生源 (stream_body) が
                // 所有する分類をそのまま使う (client 読取失敗 / upstream 書込失敗 / shutdown 中断)。
                // 途中まで送れたボディ (部分書込含む) も bytes_up へ計上する。
                ctx.finish_fault(
                    &shared.logs,
                    ConnFault::error(reason, format!("リクエストボディ転送失敗: {detail}")),
                    None,
                    bytes_up + body_sent,
                    0,
                );
                return Err(());
            }
        }
    }
    Ok(bytes_up)
}

/// forward フェーズ後半: upstream レスポンスを client へ転送し、接続ログを確定する。
async fn deliver_response(
    shared: &Arc<Shared>,
    client: &mut TcpStream,
    upstream: &mut TcpStream,
    ctx: &mut ConnContext,
    bytes_up: u64,
    shutdown: &mut watch::Receiver<bool>,
) {
    let body_idle = Duration::from_millis(shared.config.http_idle_timeout_ms);
    let write_timeout = Duration::from_millis(shared.config.write_timeout_ms);

    // レスポンスをクライアントへ転送 (Content-Length で完了判定; AC-26)。
    match forward_response(
        &shared.logs,
        ctx.conn_id(),
        upstream,
        client,
        body_idle,
        write_timeout,
        &ctx.live_bytes(),
        shutdown,
    )
    .await
    {
        Ok((status, down)) => {
            let _ = client.shutdown().await;
            ctx.finish_ok(&shared.logs, Some(status), bytes_up, down);
        }
        Err((status, down, reason, e)) => {
            let _ = client.shutdown().await;
            // 応答開始後の失敗は既に返した upstream status を保持、応答未開始は None。
            // reason は forward_response (発生源) が分類を持つ (応答未開始 upstream 起因は
            // upstream_unreachable / shutdown 中断・head 書込失敗・応答開始後は relay_error。FR-L1)。
            ctx.finish_fault(
                &shared.logs,
                ConnFault::error(reason, e),
                status,
                bytes_up,
                down,
            );
        }
    }
}

/// 解析済みリクエスト。
#[derive(Debug)]
struct ParsedRequest {
    host: String,
    port: u16,
    /// upstream へ送るリクエスト head (origin-form, Connection: close 付き)。
    upstream_head: Vec<u8>,
    /// Content-Length (明示時のみ)。
    content_length: Option<u64>,
    /// `head` 内でボディが始まるインデックス (= header_end)。
    body_start: usize,
}

/// リクエスト head を解析し、転送用 head を組み立てる。
fn parse_request(head: &[u8], header_end: usize) -> Result<ParsedRequest, ProxyError> {
    // HTTP/2 / HTTP/3 のリクエスト行は明示的に拒否 (FR-P7)。
    if let Some(line_end) = head.windows(2).position(|w| w == b"\r\n") {
        let line = String::from_utf8_lossy(&head[..line_end]);
        if line.contains("HTTP/2") || line.contains("HTTP/3") {
            return Err(ProxyError::error(
                STATUS_NOT_IMPLEMENTED,
                Reason::SchemeUnsupported,
                "HTTP/2 以降は非対応です (HTTP/1.x のみ)",
            ));
        }
    }

    let mut headers = [httparse::EMPTY_HEADER; 64];
    let mut req = httparse::Request::new(&mut headers);
    match req.parse(head) {
        Ok(httparse::Status::Complete(_)) => {}
        Ok(httparse::Status::Partial) => {
            return Err(ProxyError::error(
                STATUS_BAD_REQUEST,
                Reason::RequestParseError,
                "リクエストヘッダが不完全です",
            ));
        }
        Err(e) => {
            return Err(ProxyError::error(
                STATUS_BAD_REQUEST,
                Reason::RequestParseError,
                format!("リクエスト解析エラー: {e}"),
            ));
        }
    }

    let method = req.method.ok_or_else(|| {
        ProxyError::error(
            STATUS_BAD_REQUEST,
            Reason::RequestParseError,
            "method がありません",
        )
    })?;
    let raw_target = req.path.ok_or_else(|| {
        ProxyError::error(
            STATUS_BAD_REQUEST,
            Reason::RequestParseError,
            "request-target がありません",
        )
    })?;
    // HTTP/1.0 (0) / HTTP/1.1 (1) のみ対応 (FR-P7)。
    let version = req.version.unwrap_or(1);
    if version > 1 {
        return Err(ProxyError::error(
            STATUS_NOT_IMPLEMENTED,
            Reason::SchemeUnsupported,
            "HTTP/1.x のみ対応です",
        ));
    }

    // --- hop-by-hop の収集 (Connection に列挙された拡張ヘッダも除外) ---
    let mut strip: Vec<String> = HOP_BY_HOP.iter().map(|s| s.to_string()).collect();
    let mut has_upgrade = false;
    let mut te_present = false;
    let mut expect_continue = false;
    let mut content_lengths: Vec<u64> = Vec::new();
    let mut cl_invalid = false;
    let mut host_header: Option<String> = None;

    for h in req.headers.iter() {
        let name = h.name.to_ascii_lowercase();
        let value = String::from_utf8_lossy(h.value);
        match name.as_str() {
            "connection" => {
                for tok in value.split(',') {
                    let t = tok.trim().to_ascii_lowercase();
                    if t == "upgrade" {
                        has_upgrade = true;
                    }
                    if !t.is_empty() {
                        strip.push(t);
                    }
                }
            }
            "upgrade" => has_upgrade = true,
            "transfer-encoding" => te_present = true,
            "expect" => {
                if value.to_ascii_lowercase().contains("100-continue") {
                    expect_continue = true;
                }
            }
            "content-length" => match value.trim().parse::<u64>() {
                Ok(n) => content_lengths.push(n),
                Err(_) => cl_invalid = true,
            },
            "host" => host_header = Some(value.trim().to_string()),
            _ => {}
        }
    }

    // --- 未対応機能の拒否 (`docs/spec/proxy.md` の応答コード表) ---
    if has_upgrade {
        return Err(ProxyError::error(
            STATUS_NOT_IMPLEMENTED,
            Reason::SchemeUnsupported,
            "Upgrade は非対応です",
        ));
    }
    if te_present {
        return Err(ProxyError::error(
            STATUS_NOT_IMPLEMENTED,
            Reason::SchemeUnsupported,
            "Transfer-Encoding (chunked) リクエストボディは非対応です",
        ));
    }
    if expect_continue {
        return Err(ProxyError::error(
            STATUS_EXPECTATION_FAILED,
            Reason::RequestParseError,
            "Expect: 100-continue は非対応です",
        ));
    }
    if cl_invalid {
        return Err(ProxyError::error(
            STATUS_BAD_REQUEST,
            Reason::RequestParseError,
            "不正な Content-Length",
        ));
    }
    // 複数の異なる Content-Length は拒否 (request smuggling 対策)。
    let content_length = match content_lengths.as_slice() {
        [] => None,
        [one] => Some(*one),
        many => {
            if many.iter().all(|v| v == &many[0]) {
                Some(many[0])
            } else {
                return Err(ProxyError::error(
                    STATUS_BAD_REQUEST,
                    Reason::RequestParseError,
                    "複数の Content-Length",
                ));
            }
        }
    };

    // --- 宛先 host/port/path の決定 (absolute-form 優先) ---
    // absolute-form 判定は request-target 先頭の `scheme://` のみで行い、origin-form の
    // path/query 内に現れる `://` (例: `/r?url=http://example.com`) を誤判定しない (AC-31)。
    let (host, port, origin_target, host_authority) = if is_absolute_form(raw_target) {
        // absolute-form。url で host/port/path を厳密に解析する。
        let url = Url::parse(raw_target).map_err(|e| {
            ProxyError::error(
                STATUS_BAD_REQUEST,
                Reason::RequestParseError,
                format!("不正な URI: {e}"),
            )
        })?;
        if url.scheme() != "http" {
            // 非 HTTP スキーム (https/ftp/ws/wss/... 全て) は拒否するが、host が判明し
            // port が確定する (Domain/IPv4 + 既知/明示 port) ときは接続ログ用に
            // dest=host:port を載せる (Part A)。IPv6 リテラル・既定 port を持たない未知
            // スキームは dest=None (=`-`) 維持。記録粒度は host:port まで (生 URL /
            // path / query には触れない。SEC)。
            let mut err = ProxyError::error(
                STATUS_BAD_REQUEST,
                Reason::SchemeUnsupported,
                format!("非対応スキーム: {}", url.scheme()),
            );
            if let (Some(host), Some(port)) = (url.host(), url.port_or_known_default()) {
                match host {
                    url::Host::Domain(d) => err = err.with_dest(format!("{d}:{port}")),
                    url::Host::Ipv4(v4) => err = err.with_dest(format!("{v4}:{port}")),
                    url::Host::Ipv6(v6) => err = err.with_dest(format!("[{v6}]:{port}")),
                }
            }
            return Err(err);
        }
        let host = match url.host().ok_or_else(|| {
            ProxyError::error(
                STATUS_BAD_REQUEST,
                Reason::RequestParseError,
                "URI に host がありません",
            )
        })? {
            url::Host::Domain(domain) => domain.to_string(),
            url::Host::Ipv4(v4) => v4.to_string(),
            url::Host::Ipv6(v6) => v6.to_string(),
        };
        let port = url.port().unwrap_or(80);
        let mut origin = url.path().to_string();
        if origin.is_empty() {
            origin.push('/');
        }
        if let Some(q) = url.query() {
            origin.push('?');
            origin.push_str(q);
        }
        let authority_host = format_host(&host);
        let authority = if port == 80 {
            authority_host
        } else {
            format!("{authority_host}:{port}")
        };
        (host, port, origin, authority)
    } else {
        // origin-form。Host ヘッダ必須 (HTTP/1.1)。
        let Some(hh) = host_header.clone() else {
            return Err(ProxyError::error(
                STATUS_BAD_REQUEST,
                Reason::RequestParseError,
                "Host ヘッダがありません (origin-form)",
            ));
        };
        let (host, port) = parse_authority(&hh)?;
        (host, port, raw_target.to_string(), hh)
    };

    // --- upstream へ送る head を組み立てる ---
    let mut out = Vec::with_capacity(head.len());
    out.extend_from_slice(method.as_bytes());
    out.push(b' ');
    out.extend_from_slice(origin_target.as_bytes());
    out.extend_from_slice(b" HTTP/1.1\r\n");
    // Host は authority で 1 つだけ送る。
    out.extend_from_slice(format!("Host: {host_authority}\r\n").as_bytes());
    for h in req.headers.iter() {
        let name = h.name.to_ascii_lowercase();
        if name == "host" {
            continue; // 上で再構築済み。
        }
        if strip.iter().any(|s| s == &name) {
            continue; // hop-by-hop / Connection 列挙ヘッダは送らない。
        }
        out.extend_from_slice(h.name.as_bytes());
        out.extend_from_slice(b": ");
        out.extend_from_slice(h.value);
        out.extend_from_slice(b"\r\n");
    }
    // upstream には Connection: close を送る。
    out.extend_from_slice(b"Connection: close\r\n\r\n");

    Ok(ParsedRequest {
        host,
        port,
        upstream_head: out,
        content_length,
        body_start: header_end,
    })
}

/// host を HTTP authority / 監査ログ向けに整形する。IPv6 リテラルだけを bracket で囲む。
fn format_host(host: &str) -> String {
    if host.parse::<std::net::Ipv6Addr>().is_ok() {
        format!("[{host}]")
    } else {
        host.to_string()
    }
}

fn format_dest(host: &str, port: u16) -> String {
    format!("{}:{port}", format_host(host))
}

/// `host:port` / `host` をパースする (port 既定 80)。IPv6 は bracketed authority を要求する。
fn parse_authority(s: &str) -> Result<(String, u16), ProxyError> {
    let s = s.trim();
    // bare empty host (`Host: ` など) を absolute/origin の host 欠落と同じ分類で拒否する。
    // `Host: :80` は下の `host:port` 分岐で host 空として拒否される。
    if s.is_empty() {
        return Err(ProxyError::error(
            STATUS_BAD_REQUEST,
            Reason::RequestParseError,
            "host が空です",
        ));
    }
    if s.starts_with('[') {
        let end = s.find(']').ok_or_else(|| {
            ProxyError::error(
                STATUS_BAD_REQUEST,
                Reason::RequestParseError,
                "IPv6 宛先の ] がありません",
            )
        })?;
        let host = &s[1..end];
        host.parse::<std::net::Ipv6Addr>().map_err(|_| {
            ProxyError::error(
                STATUS_BAD_REQUEST,
                Reason::RequestParseError,
                "不正な IPv6 宛先",
            )
        })?;
        let port = match &s[end + 1..] {
            "" => 80,
            rest => rest
                .strip_prefix(':')
                .ok_or_else(|| {
                    ProxyError::error(
                        STATUS_BAD_REQUEST,
                        Reason::RequestParseError,
                        "不正な IPv6 authority",
                    )
                })?
                .parse::<u16>()
                .map_err(|_| {
                    ProxyError::error(STATUS_BAD_REQUEST, Reason::RequestParseError, "不正な port")
                })?,
        };
        return Ok((host.to_string(), port));
    }
    match s.rsplit_once(':') {
        Some((host, port_str)) => {
            if host.contains(':') {
                return Err(ProxyError::error(
                    STATUS_BAD_REQUEST,
                    Reason::RequestParseError,
                    "IPv6 リテラルは [addr]:port 形式で指定してください",
                ));
            }
            let port = port_str.parse::<u16>().map_err(|_| {
                ProxyError::error(
                    STATUS_BAD_REQUEST,
                    Reason::RequestParseError,
                    format!("不正な port: {port_str}"),
                )
            })?;
            if host.is_empty() {
                return Err(ProxyError::error(
                    STATUS_BAD_REQUEST,
                    Reason::RequestParseError,
                    "host が空です",
                ));
            }
            Ok((host.to_string(), port))
        }
        None => Ok((s.to_string(), 80)),
    }
}

/// request-target が absolute-form (`scheme://...`) か判定する (AC-31)。
///
/// RFC 3986 の scheme 形式 `ALPHA *( ALPHA / DIGIT / "+" / "-" / "." )` に `://`
/// が続く先頭一致 (`^[A-Za-z][A-Za-z0-9+.-]*://`) のみを absolute-form とみなす。
/// origin-form (`/...`) や asterisk-form (`*`) は先頭が scheme でないため `false`。
fn is_absolute_form(target: &str) -> bool {
    let bytes = target.as_bytes();
    let Some(&first) = bytes.first() else {
        return false;
    };
    if !first.is_ascii_alphabetic() {
        return false;
    }
    let mut i = 1;
    while i < bytes.len() {
        let c = bytes[i];
        if c.is_ascii_alphanumeric() || matches!(c, b'+' | b'-' | b'.') {
            i += 1;
        } else {
            break;
        }
    }
    target[i..].starts_with("://")
}

/// リクエストボディを `total` バイトだけ upstream へストリーム転送する。
/// 戻り値は転送したバイト数。`prefix` は head 読み取り時に先読みしたボディ先頭。失敗は
/// `(送信済みバイト数, Reason, 詳細文字列)` を返し、発生源が直接 reason を所有する (`error`
/// 文字列からの推測を避け、client 側読取失敗 (`ClientReadError`) と upstream 書込失敗
/// (`UpstreamUnreachable`) を区別する。graceful shutdown 中断は upstream 到達性の信号では
/// ないため `RelayError`)。送信済みバイト数は部分書込を含む実送信分で、呼び出し側が
/// `bytes_up` へ計上する。
#[allow(clippy::too_many_arguments)]
async fn stream_body(
    client: &mut TcpStream,
    upstream: &mut TcpStream,
    prefix: &[u8],
    total: u64,
    idle: Duration,
    write_timeout: Duration,
    live: &crate::tap::ConnBytes,
    shutdown: &mut watch::Receiver<bool>,
) -> Result<u64, (u64, Reason, String)> {
    let mut sent: u64 = 0;
    // 先読み済みボディを先に送る (write_timeout / shutdown と競合)。
    if !prefix.is_empty() {
        let take = (prefix.len() as u64).min(total) as usize;
        let (w, res) =
            proxy::write_all_bounded(upstream, &prefix[..take], write_timeout, shutdown).await;
        sent += w;
        live.add_up(w);
        match res {
            proxy::BoundedWrite::Done => {}
            other => {
                return Err((
                    sent,
                    upstream_write_reason(&other),
                    proxy::bounded_write_reason(other, "upstream への先読みボディ書き込み"),
                ));
            }
        }
    }
    let mut buf = vec![0u8; proxy::RELAY_BUF_BYTES];
    while sent < total {
        let want = ((total - sent).min(buf.len() as u64)) as usize;
        // 長時間のボディ転送中でも graceful shutdown 通知に反応する (NFR-9/AC-32)。
        let n = tokio::select! {
            biased;
            _ = shutdown.changed() => {
                return Err((
                    sent,
                    Reason::RelayError,
                    "graceful shutdown 中にリクエストボディ転送を中断".to_string(),
                ));
            }
            r = timeout(idle, client.read(&mut buf[..want])) => match r {
                Err(_) => return Err((
                    sent,
                    Reason::ClientReadError,
                    "リクエストボディ読み取りタイムアウト".to_string(),
                )),
                Ok(Ok(0)) => return Err((
                    sent,
                    Reason::ClientReadError,
                    "ボディ受信中に接続が閉じられました".to_string(),
                )),
                Ok(Ok(n)) => n,
                Ok(Err(e)) => return Err((
                    sent,
                    Reason::ClientReadError,
                    format!("client 読み取り失敗: {e}"),
                )),
            },
        };
        // upstream への書き込みも write_timeout / shutdown と競合させる。
        let (w, res) = proxy::write_all_bounded(upstream, &buf[..n], write_timeout, shutdown).await;
        sent += w;
        live.add_up(w);
        match res {
            proxy::BoundedWrite::Done => {}
            other => {
                return Err((
                    sent,
                    upstream_write_reason(&other),
                    proxy::bounded_write_reason(other, "upstream へのボディ書き込み"),
                ));
            }
        }
    }
    Ok(sent)
}

/// upstream レスポンスをクライアントへ転送する。`Content-Length` があればその
/// バイト数で完了判定し、無ければ EOF または idle まで転送する (AC-26)。
///
/// 戻り値: 成功は `(client へ返した upstream status, 下りバイト数)`。失敗は
/// `(status, 下りバイト数, 理由)` で、`status` は **client へ status line を write できたか**で決まる
/// (応答開始後は `Some(code)`、応答未開始 / status line 未達は `None`)。
#[allow(clippy::too_many_arguments)]
async fn forward_response(
    logs: &LogManager,
    conn_id: u64,
    upstream: &mut TcpStream,
    client: &mut TcpStream,
    idle: Duration,
    write_timeout: Duration,
    live: &crate::tap::ConnBytes,
    shutdown: &mut watch::Receiver<bool>,
) -> Result<(u16, u64), (Option<u16>, u64, Reason, String)> {
    // レスポンス head を読む。ここでの失敗は応答未開始 → status=None。
    let buf = read_response_head(logs, conn_id, upstream, idle, shutdown)
        .await
        .map_err(|(reason, msg)| (None, 0, reason, msg))?;
    let header_end = buf.header_end;
    let buf = buf.bytes;

    // レスポンスの status コードを解析 (接続ログ `status` 用)。解析不能 = upstream からまともな応答が
    // 得られない → upstream_unreachable (応答未開始の upstream 起因。FR-L1)。
    let resp_status = parse_response_status(&buf[..header_end]).ok_or((
        None,
        0,
        Reason::UpstreamUnreachable,
        "レスポンス status 行を解析できません".to_string(),
    ))?;
    // レスポンスの Content-Length を解析 (完了判定用)。
    let resp_cl = parse_response_content_length(&buf[..header_end]);

    // head + 先読みボディをクライアントへ送る。write 失敗の status は FR-L1 のとおり
    // status line 到達で判定する (部分送信でも status line 終端まで届いていれば Some、
    // 未達は None)。client への中継書込失敗なので relay_error (FR-L1 注記)。
    let mut down: u64 = 0;
    write_client(client, &buf, &mut down, live, write_timeout, shutdown)
        .await
        .map_err(|(d, m)| {
            // down は 0 起点でこの write のみ計上済み = d はこの write の実送信バイト数。
            let st = proxy::status_line_sent(&buf, d).then_some(resp_status);
            (st, d, Reason::RelayError, m)
        })?;
    // ここから client は status line を受領済み。以後の失敗は既に返した status を保持する。
    let body_forwarded = (buf.len() - header_end) as u64;

    forward_response_body(
        upstream,
        client,
        resp_status,
        resp_cl,
        body_forwarded,
        &mut down,
        idle,
        write_timeout,
        live,
        shutdown,
    )
    .await?;
    Ok((resp_status, down))
}

/// `read_response_head` の結果。`bytes` はレスポンス head + 同一 read へ併合された先読み
/// ボディ、`header_end` は head の終端 (`\r\n\r\n` の直後)。
struct ResponseHead {
    bytes: Vec<u8>,
    header_end: usize,
}

/// レスポンス head を `\r\n\r\n` まで読む。失敗は `(Reason, 詳細)` を返し、呼び出し側が
/// 応答未開始 (status=None) として扱う。reason は発生源が分類を持つ (FR-L1「発生源が直接
/// 持つ」)。応答未開始の upstream 起因 (timeout / EOF / I/O / 過大) は `upstream_unreachable`、
/// graceful shutdown 中断は `relay_error` (中継経路の失敗。SPEC FR-L1 の relay_error 注記)。
async fn read_response_head(
    logs: &LogManager,
    conn_id: u64,
    upstream: &mut TcpStream,
    idle: Duration,
    shutdown: &mut watch::Receiver<bool>,
) -> Result<ResponseHead, (Reason, String)> {
    let mut buf: Vec<u8> = Vec::with_capacity(4096);
    let mut chunk = [0u8; 8192];
    let header_end = loop {
        // レスポンスヘッダ待ちでも shutdown 通知に反応する (NFR-9/AC-32)。
        let n = tokio::select! {
            biased;
            _ = shutdown.changed() => {
                return Err((Reason::RelayError, "graceful shutdown 中にレスポンス受信を中断".into()));
            }
            r = timeout(idle, upstream.read(&mut chunk)) => match r {
                Err(_) => return Err((Reason::UpstreamUnreachable, "レスポンスヘッダ読み取りタイムアウト".into())),
                Ok(Ok(0)) => return Err((Reason::UpstreamUnreachable, "レスポンス受信前に upstream が閉じました".into())),
                Ok(Ok(n)) => n,
                Ok(Err(e)) => return Err((Reason::UpstreamUnreachable, format!("upstream 読み取り失敗: {e}"))),
            },
        };
        buf.extend_from_slice(&chunk[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
        if buf.len() > 64 * 1024 {
            return Err((
                Reason::UpstreamUnreachable,
                "レスポンスヘッダが大きすぎます".into(),
            ));
        }
    };
    if logs.event_enabled(EventLogLevel::Debug) {
        logs.event(
            EventLogLevel::Debug,
            false,
            "http.response_head_received",
            Some(conn_id),
            "upstream レスポンス head を受信",
            EventFields::new().with("head_bytes", header_end as u64),
        );
    }
    Ok(ResponseHead {
        bytes: buf,
        header_end,
    })
}

/// レスポンスボディを client へ転送する。status line 送出済み前提のため、失敗はすべて
/// `Some(resp_status)` を保持した `relay_error` になる。`body_forwarded` は head と
/// 同時に受信済み・転送済みのボディバイト数。
#[allow(clippy::too_many_arguments)]
async fn forward_response_body(
    upstream: &mut TcpStream,
    client: &mut TcpStream,
    resp_status: u16,
    resp_cl: Option<u64>,
    mut body_forwarded: u64,
    down: &mut u64,
    idle: Duration,
    write_timeout: Duration,
    live: &crate::tap::ConnBytes,
    shutdown: &mut watch::Receiver<bool>,
) -> Result<(), (Option<u16>, u64, Reason, String)> {
    let mut chunk = [0u8; 8192];
    match resp_cl {
        Some(total) => {
            let mut shutdown_break = false;
            while body_forwarded < total {
                // 長時間のレスポンス転送中でも shutdown 通知で打ち切る (NFR-9/AC-32)。
                let n = tokio::select! {
                    biased;
                    _ = shutdown.changed() => {
                        shutdown_break = true;
                        break;
                    }
                    r = timeout(idle, upstream.read(&mut chunk)) => match r {
                        Err(_) => break, // idle 超過で打ち切り。
                        Ok(Ok(0)) => break,
                        Ok(Ok(n)) => n,
                        Ok(Err(e)) => {
                            return Err((Some(resp_status), *down, Reason::RelayError, format!("upstream 読み取り失敗: {e}")));
                        }
                    },
                };
                let take = ((total - body_forwarded).min(n as u64)) as usize;
                write_client(client, &chunk[..take], down, live, write_timeout, shutdown)
                    .await
                    .map_err(|(d, m)| (Some(resp_status), d, Reason::RelayError, m))?;
                body_forwarded += take as u64;
            }
            // Content-Length 未達で終了したら、部分レスポンスを ok と記録しない (ログ信頼性)。
            // graceful shutdown は通常の運用停止と区別できる文言にする。
            if body_forwarded < total {
                let reason = if shutdown_break {
                    format!(
                        "graceful shutdown 中にレスポンス転送を中断 ({body_forwarded}/{total} バイト)"
                    )
                } else {
                    format!(
                        "レスポンスボディが Content-Length 未達で終了 ({body_forwarded}/{total} バイト)"
                    )
                };
                return Err((Some(resp_status), *down, Reason::RelayError, reason));
            }
        }
        None => {
            // Content-Length 無し: EOF または idle まで転送 (upstream は Connection: close)。
            let mut shutdown_break = false;
            loop {
                let n = tokio::select! {
                    biased;
                    _ = shutdown.changed() => {
                        shutdown_break = true;
                        break;
                    }
                    r = timeout(idle, upstream.read(&mut chunk)) => match r {
                        Err(_) => break,
                        Ok(Ok(0)) => break,
                        Ok(Ok(n)) => n,
                        Ok(Err(e)) => {
                            return Err((Some(resp_status), *down, Reason::RelayError, format!("upstream 読み取り失敗: {e}")));
                        }
                    },
                };
                write_client(client, &chunk[..n], down, live, write_timeout, shutdown)
                    .await
                    .map_err(|(d, m)| (Some(resp_status), d, Reason::RelayError, m))?;
            }
            // graceful shutdown による中断は正規終端 (EOF/idle) と区別して error 記録する。
            // CL 無しでは EOF/idle が正規終端なのでそれらは ok のまま。
            if shutdown_break {
                return Err((
                    Some(resp_status),
                    *down,
                    Reason::RelayError,
                    format!(
                        "graceful shutdown 中にレスポンス転送を中断 ({} バイト転送済み)",
                        *down
                    ),
                ));
            }
        }
    }
    Ok(())
}

async fn write_client(
    client: &mut TcpStream,
    data: &[u8],
    down: &mut u64,
    live: &crate::tap::ConnBytes,
    write_timeout: Duration,
    shutdown: &mut watch::Receiver<bool>,
) -> Result<(), (u64, String)> {
    // client への書き込みも write_timeout / shutdown と競合させる。
    // 部分書込後の失敗でも既送信分を bytes_down / ライブ転送量へ計上する。
    let (sent, res) = proxy::write_all_bounded(client, data, write_timeout, shutdown).await;
    *down += sent;
    // ライブ転送量 (FR-D3 ⑥)。下り全バイトはこの choke point を通る。
    live.add_down(sent);
    match res {
        proxy::BoundedWrite::Done => Ok(()),
        other => Err((
            *down,
            proxy::bounded_write_reason(other, "client への書き込み"),
        )),
    }
}

/// レスポンス head から status コードを取り出す (接続ログ `status` 用)。status 行を
/// 解析できなければ `None` (呼び出し側は upstream_unreachable 扱いにする。応答未開始の upstream 起因)。
fn parse_response_status(head: &[u8]) -> Option<u16> {
    let mut headers = [httparse::EMPTY_HEADER; 64];
    let mut resp = httparse::Response::new(&mut headers);
    resp.parse(head).ok()?;
    resp.code
}

/// レスポンス head から Content-Length を取り出す。chunked など TE があれば None。
fn parse_response_content_length(head: &[u8]) -> Option<u64> {
    let mut headers = [httparse::EMPTY_HEADER; 64];
    let mut resp = httparse::Response::new(&mut headers);
    if resp.parse(head).is_err() {
        return None;
    }
    let mut te_present = false;
    let mut cl = None;
    for h in resp.headers.iter() {
        let name = h.name.to_ascii_lowercase();
        if name == "transfer-encoding" {
            te_present = true;
        } else if name == "content-length" {
            cl = String::from_utf8_lossy(h.value).trim().parse::<u64>().ok();
        }
    }
    if te_present { None } else { cl }
}

/// 接続ログ用に要求 `User-Agent` を抽出する (Part B)。**httparse は使わず** tolerant な
/// ヘッダ行スキャンで、request line が破損・非 UTF-8 でも UA を拾える。
///
/// 引数 `header` は**ヘッダ部のみ** (`&head[..header_end]`)。呼び出し側が body / TLS
/// prefix を渡さないことで、関数は構造的に body 内の `User-Agent:` 様文字列を見ない
/// (記録境界の死守。SEC)。走査は byte-wise (ヘッダ部を一括 UTF-8 変換しない) で、CRLF
/// 分割・ヘッダ名比較は byte、値のみ `from_utf8_lossy` する。これにより非 UTF-8 な
/// request line を含む head でも失敗しない。最初の一致値を trim → 256 文字 truncate
/// (char 境界) して返す。欠落・空値は `None` (呼び出し側で `"-"`)。
pub(crate) fn extract_user_agent(header: &[u8]) -> Option<String> {
    // `\n` 区切りで行へ分割。先頭行 (request line) は UA 判定対象外。
    let mut lines = header.split(|&b| b == b'\n');
    lines.next();
    for line in lines {
        // split は `\n` 区切りのため行末の `\r` が残る。除いてから処理する。
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        let Some(colon) = line.iter().position(|&b| b == b':') else {
            continue;
        };
        let (name, rest) = line.split_at(colon);
        if name.eq_ignore_ascii_case(b"user-agent") {
            // `rest` は先頭が `:`。値のみ lossy 変換し trim → 256 文字 truncate。
            let value = String::from_utf8_lossy(&rest[1..]);
            let trimmed = value.trim();
            if trimmed.is_empty() {
                return None;
            }
            return Some(trimmed.chars().take(256).collect());
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(head: &[u8]) -> Result<ParsedRequest, ProxyError> {
        let end = head.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
        parse_request(head, end)
    }

    /// 回帰ガード: upstream 書込失敗の reason 分類。graceful shutdown
    /// 中断は運用停止 (relay_error) で、timeout / I/O 失敗だけが upstream_unreachable になる
    /// (FR-L1: shutdown 中断は upstream 到達性の信号ではない)。
    #[test]
    fn upstream_write_reason_separates_shutdown_from_unreachable() {
        assert_eq!(
            upstream_write_reason(&proxy::BoundedWrite::Shutdown),
            Reason::RelayError
        );
        assert_eq!(
            upstream_write_reason(&proxy::BoundedWrite::Timeout),
            Reason::UpstreamUnreachable
        );
        assert_eq!(
            upstream_write_reason(&proxy::BoundedWrite::Err(
                std::io::ErrorKind::BrokenPipe.into()
            )),
            Reason::UpstreamUnreachable
        );
    }

    #[test]
    fn parses_absolute_form_get() {
        let p = parse(b"GET http://example.com/path?q=1 HTTP/1.1\r\nHost: example.com\r\nUser-Agent: x\r\n\r\n").unwrap();
        assert_eq!(p.host, "example.com");
        assert_eq!(p.port, 80);
        let head = String::from_utf8(p.upstream_head.clone()).unwrap();
        assert!(head.starts_with("GET /path?q=1 HTTP/1.1\r\n"));
        assert!(head.contains("Host: example.com\r\n"));
        assert!(head.contains("Connection: close\r\n"));
        assert!(head.contains("User-Agent: x\r\n"));
    }

    #[test]
    fn parses_absolute_form_with_port() {
        let p = parse(b"GET http://example.com:8080/ HTTP/1.1\r\nHost: example.com:8080\r\n\r\n")
            .unwrap();
        assert_eq!(p.port, 8080);
        let head = String::from_utf8(p.upstream_head).unwrap();
        assert!(head.contains("Host: example.com:8080\r\n"));
    }

    #[test]
    fn origin_form_uses_host_header() {
        let p = parse(b"GET /path HTTP/1.1\r\nHost: example.com:81\r\n\r\n").unwrap();
        assert_eq!(p.host, "example.com");
        assert_eq!(p.port, 81);
        let head = String::from_utf8(p.upstream_head).unwrap();
        assert!(head.starts_with("GET /path HTTP/1.1\r\n"));
    }

    #[test]
    fn origin_form_with_url_in_query_not_misdetected() {
        // path/query 内の `://` を absolute-form と誤判定せず Host ヘッダを使う (AC-31)。
        let p = parse(
            b"GET /r?url=http://evil.example.com/x HTTP/1.1\r\nHost: real.example.com\r\n\r\n",
        )
        .unwrap();
        assert_eq!(p.host, "real.example.com");
        assert_eq!(p.port, 80);
        let head = String::from_utf8(p.upstream_head).unwrap();
        assert!(head.starts_with("GET /r?url=http://evil.example.com/x HTTP/1.1\r\n"));
        assert!(head.contains("Host: real.example.com\r\n"));
    }

    #[test]
    fn is_absolute_form_classifies_targets() {
        assert!(is_absolute_form("http://example.com/path"));
        assert!(is_absolute_form("https://example.com"));
        assert!(is_absolute_form("ftp://h/x"));
        // origin-form / asterisk-form / 空。
        assert!(!is_absolute_form("/r?url=http://example.com"));
        assert!(!is_absolute_form("/path"));
        assert!(!is_absolute_form("*"));
        assert!(!is_absolute_form(""));
        // scheme 先頭が英字でない / `://` を伴わない。
        assert!(!is_absolute_form("1http://x"));
        assert!(!is_absolute_form("http:/x"));
    }

    #[test]
    fn origin_form_missing_host_fails() {
        let err = parse(b"GET /path HTTP/1.1\r\nUser-Agent: x\r\n\r\n").unwrap_err();
        assert_eq!(err.status, STATUS_BAD_REQUEST);
    }

    #[test]
    fn strips_hop_by_hop_and_connection_listed() {
        let p = parse(b"GET http://h/ HTTP/1.1\r\nHost: h\r\nProxy-Connection: keep-alive\r\nConnection: close, X-Foo\r\nX-Foo: secret\r\nX-Keep: ok\r\n\r\n").unwrap();
        let head = String::from_utf8(p.upstream_head).unwrap();
        assert!(!head.contains("Proxy-Connection"));
        assert!(!head.to_lowercase().contains("x-foo"));
        assert!(head.contains("X-Keep: ok"));
    }

    #[test]
    fn rejects_chunked_request_body() {
        let err =
            parse(b"POST http://h/ HTTP/1.1\r\nHost: h\r\nTransfer-Encoding: chunked\r\n\r\n")
                .unwrap_err();
        assert_eq!(err.status, STATUS_NOT_IMPLEMENTED);
    }

    #[test]
    fn rejects_expect_continue() {
        let err = parse(b"POST http://h/ HTTP/1.1\r\nHost: h\r\nExpect: 100-continue\r\nContent-Length: 3\r\n\r\n").unwrap_err();
        assert_eq!(err.status, STATUS_EXPECTATION_FAILED);
    }

    #[test]
    fn rejects_upgrade() {
        let err = parse(b"GET http://h/ HTTP/1.1\r\nHost: h\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\r\n").unwrap_err();
        assert_eq!(err.status, STATUS_NOT_IMPLEMENTED);
    }

    #[test]
    fn rejects_http2() {
        let err = parse(b"PRI * HTTP/2.0\r\n\r\n").unwrap_err();
        assert_eq!(err.status, STATUS_NOT_IMPLEMENTED);
    }

    #[test]
    fn rejects_conflicting_content_length() {
        let err = parse(
            b"POST http://h/ HTTP/1.1\r\nHost: h\r\nContent-Length: 3\r\nContent-Length: 5\r\n\r\n",
        )
        .unwrap_err();
        assert_eq!(err.status, STATUS_BAD_REQUEST);
    }

    #[test]
    fn accepts_content_length() {
        let p =
            parse(b"POST http://h/ HTTP/1.1\r\nHost: h\r\nContent-Length: 5\r\n\r\nhello").unwrap();
        assert_eq!(p.content_length, Some(5));
    }

    // --- Part A: 非対応スキーム拒否時の dest 充填 ---

    #[test]
    fn unsupported_scheme_https_carries_host_dest() {
        // 主目的: absolute-form の https 拒否で dest=host:port を残す。path/query は載せない。
        let err = parse(
            b"GET https://example.com/secret?token=abc HTTP/1.1\r\nHost: example.com\r\nUser-Agent: x\r\n\r\n",
        )
        .unwrap_err();
        assert_eq!(err.status, STATUS_BAD_REQUEST);
        assert!(
            err.message.contains("非対応スキーム: https"),
            "{}",
            err.message
        );
        assert_eq!(err.dest.as_deref(), Some("example.com:443"));
        // SEC: dest に path/query を含めない。
        let dest = err.dest.unwrap();
        assert!(!dest.contains("secret"), "{dest}");
        assert!(!dest.contains("token"), "{dest}");
    }

    #[test]
    fn unsupported_scheme_explicit_port() {
        let err =
            parse(b"GET https://example.com:8443/ HTTP/1.1\r\nHost: example.com:8443\r\n\r\n")
                .unwrap_err();
        assert_eq!(err.dest.as_deref(), Some("example.com:8443"));
    }

    #[test]
    fn rejects_non_http_scheme() {
        // 全非 HTTP スキーム対象: ftp は既知既定 port 21 で dest を充填する。
        let err = parse(b"GET ftp://h/x HTTP/1.1\r\nHost: h\r\n\r\n").unwrap_err();
        assert_eq!(err.status, STATUS_BAD_REQUEST);
        assert_eq!(err.dest.as_deref(), Some("h:21"));
    }

    #[test]
    fn unsupported_scheme_unknown_port_is_dash() {
        // 既定 port を持たない未知スキーム + port 不定 → dest=None (`-` 維持)。
        let err = parse(b"GET foo://h/x HTTP/1.1\r\nHost: h\r\n\r\n").unwrap_err();
        assert_eq!(err.status, STATUS_BAD_REQUEST);
        assert_eq!(err.dest, None);
    }

    #[test]
    fn unsupported_scheme_explicit_port_carries_dest() {
        // 未知スキームでも明示 port があれば dest を充填する (port 確定なら scheme 不問)。
        let err = parse(b"GET foo://h:123/x HTTP/1.1\r\nHost: h\r\n\r\n").unwrap_err();
        assert_eq!(err.dest.as_deref(), Some("h:123"));
    }

    #[test]
    fn unsupported_scheme_ipv6_has_bracketed_dest() {
        // IPv6 リテラルは曖昧さのない bracketed authority で記録する。
        let err = parse(b"GET https://[::1]/ HTTP/1.1\r\nHost: [::1]\r\n\r\n").unwrap_err();
        assert_eq!(err.status, STATUS_BAD_REQUEST);
        assert_eq!(err.dest.as_deref(), Some("[::1]:443"));
    }

    #[test]
    fn host_unknown_rejections_keep_dest_none() {
        // host 判明前拒否は dest=None のまま (chunked / Upgrade / Expect)。
        for head in [
            b"POST http://h/ HTTP/1.1\r\nHost: h\r\nTransfer-Encoding: chunked\r\n\r\n".as_slice(),
            b"GET http://h/ HTTP/1.1\r\nHost: h\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\r\n",
        ] {
            assert_eq!(parse(head).unwrap_err().dest, None);
        }
    }

    // --- Part B: User-Agent 抽出 ---

    #[test]
    fn extract_user_agent_basic() {
        assert_eq!(
            extract_user_agent(b"GET / HTTP/1.1\r\nUser-Agent: curl/8.0\r\n\r\n").as_deref(),
            Some("curl/8.0")
        );
        // case-insensitive ヘッダ名。
        assert_eq!(
            extract_user_agent(b"GET / HTTP/1.1\r\nuser-agent: curl/8.0\r\n\r\n").as_deref(),
            Some("curl/8.0")
        );
    }

    #[test]
    fn extract_user_agent_absent_is_none() {
        assert_eq!(
            extract_user_agent(b"GET / HTTP/1.1\r\nHost: h\r\n\r\n"),
            None
        );
    }

    #[test]
    fn extract_user_agent_truncates() {
        // 256 文字超の UA は 256 文字へ truncate (char 境界)。
        let long = "a".repeat(300);
        let head = format!("GET / HTTP/1.1\r\nUser-Agent: {long}\r\n\r\n");
        let ua = extract_user_agent(head.as_bytes()).unwrap();
        assert_eq!(ua.chars().count(), 256);
        // マルチバイト境界でも panic しない (全角文字 300 個 → 256 個)。
        let multi = "あ".repeat(300);
        let head2 = format!("GET / HTTP/1.1\r\nUser-Agent: {multi}\r\n\r\n");
        let ua2 = extract_user_agent(head2.as_bytes()).unwrap();
        assert_eq!(ua2.chars().count(), 256);
    }

    #[test]
    fn extract_user_agent_malformed_request_line() {
        // (a) 不正な request line (トークン構造破損) でも tolerant scan で UA を拾う。
        assert_eq!(
            extract_user_agent(b"GARBAGE\r\nUser-Agent: test-agent/1.0\r\n\r\n").as_deref(),
            Some("test-agent/1.0")
        );
        // (b) 非 UTF-8 バイトを含む request line (byte-wise 処理で失敗しない)。
        let mut head = Vec::new();
        head.extend_from_slice(b"GET /\xff\xfe HTTP/1.1\r\n");
        head.extend_from_slice(b"User-Agent: test-agent/1.0\r\n\r\n");
        assert_eq!(extract_user_agent(&head).as_deref(), Some("test-agent/1.0"));
    }

    #[test]
    fn extract_user_agent_ignores_body_after_header() {
        // SEC 境界: header_end 後の body / prefix に置いた UA 様文字列は拾わない。
        let head = b"GET / HTTP/1.1\r\nHost: h\r\n\r\nUser-Agent: secret\r\n";
        let header_end = head.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
        assert_eq!(extract_user_agent(&head[..header_end]), None);
    }

    #[test]
    fn response_content_length_parsed() {
        let head = b"HTTP/1.1 200 OK\r\nContent-Length: 42\r\n\r\n";
        assert_eq!(parse_response_content_length(head), Some(42));
    }

    #[test]
    fn response_chunked_is_none() {
        let head = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n";
        assert_eq!(parse_response_content_length(head), None);
    }

    #[test]
    fn origin_form_bare_empty_host_is_bad_request() {
        // `Host: ` (空値) は名前解決失敗ではなく 400 として分類する。
        let err = parse(b"GET / HTTP/1.1\r\nHost: \r\n\r\n").unwrap_err();
        assert_eq!(err.status, STATUS_BAD_REQUEST);
    }

    #[test]
    fn origin_form_host_colon_port_only_is_bad_request() {
        // `Host: :80` は host 空として 400 (既存挙動の回帰テスト)。
        let err = parse(b"GET / HTTP/1.1\r\nHost: :80\r\n\r\n").unwrap_err();
        assert_eq!(err.status, STATUS_BAD_REQUEST);
    }

    #[test]
    fn parse_authority_rejects_empty() {
        assert!(parse_authority("").is_err());
        assert!(parse_authority("   ").is_err());
        assert!(parse_authority(":80").is_err());
    }

    #[test]
    fn parse_authority_accepts_bracketed_ipv6() {
        assert_eq!(
            parse_authority("[2001:db8::1]:8080").unwrap(),
            ("2001:db8::1".to_string(), 8080)
        );
        assert_eq!(
            parse_authority("[2001:db8::1]").unwrap(),
            ("2001:db8::1".to_string(), 80)
        );
        assert!(parse_authority("2001:db8::1").is_err());
    }

    #[test]
    fn absolute_form_ipv6_normalizes_host_and_authority() {
        let parsed =
            parse(b"GET http://[2001:db8::1]:8080/path HTTP/1.1\r\nHost: ignored.example\r\n\r\n")
                .unwrap();
        assert_eq!(parsed.host, "2001:db8::1");
        assert_eq!(parsed.port, 8080);
        assert!(
            String::from_utf8(parsed.upstream_head)
                .unwrap()
                .contains("Host: [2001:db8::1]:8080\r\n")
        );
        assert_eq!(format_dest(&parsed.host, parsed.port), "[2001:db8::1]:8080");
    }

    #[test]
    fn origin_form_ipv6_dest_is_bracketed() {
        let parsed = parse(b"GET / HTTP/1.1\r\nHost: [2001:db8::1]:8080\r\n\r\n").unwrap();
        assert_eq!(format_dest(&parsed.host, parsed.port), "[2001:db8::1]:8080");
    }

    async fn connected_pair() -> (TcpStream, TcpStream) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let a = TcpStream::connect(addr).await.unwrap();
        let (b, _) = listener.accept().await.unwrap();
        (a, b)
    }

    /// upstream の部分レスポンス→close を `forward_response` に流し、結果とライブ転送量
    /// カウンタ (FR-D3 ⑥。`forward_response` へ渡したものと同一) を返す。
    async fn run_forward(
        response: &[u8],
    ) -> (
        Result<(u16, u64), (Option<u16>, u64, Reason, String)>,
        crate::tap::ConnBytes,
    ) {
        let (mut fake_server, mut upstream) = connected_pair().await;
        let (mut client, mut fake_client) = connected_pair().await;
        fake_server.write_all(response).await.unwrap();
        fake_server.flush().await.unwrap();
        drop(fake_server); // upstream 側に EOF を伝える。
        // クライアントへの書き込みがブロックしないよう受け側を空読みする。
        let drain = tokio::spawn(async move {
            let mut sink = Vec::new();
            let _ = fake_client.read_to_end(&mut sink).await;
            sink
        });
        let (_tx, mut rx) = watch::channel(false);
        let logs = crate::logging::LogManager::stdout();
        let live = crate::tap::ConnBytes::default();
        let res = forward_response(
            &logs,
            1,
            &mut upstream,
            &mut client,
            Duration::from_secs(5),
            Duration::from_secs(5),
            &live,
            &mut rx,
        )
        .await;
        drop(client); // fake_client の read_to_end を終わらせる。
        let _ = drain.await;
        (res, live)
    }

    #[tokio::test]
    async fn content_length_underrun_on_eof_is_error() {
        // Content-Length: 10 に対し 5 バイトで upstream が閉じたら error。
        let (res, _live) = run_forward(b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\nhello").await;
        assert!(res.is_err(), "部分レスポンスは error であるべき: {res:?}");
    }

    #[tokio::test]
    async fn content_length_complete_is_ok() {
        let (res, live) = run_forward(b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nhello").await;
        assert!(res.is_ok(), "完了レスポンスは ok であるべき: {res:?}");
        // ライブ転送量の下り (FR-D3 ⑥) は接続ログ用の down (head + ボディの client 書込
        // 全バイト) と一致し、上りはこの経路では計上しない (計上漏れ・方向取り違えの回帰検出)。
        let (_status, down) = res.unwrap();
        assert_eq!((live.up(), live.down()), (0, down));
    }

    #[tokio::test]
    async fn no_content_length_eof_is_ok() {
        let (res, live) = run_forward(b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\nhello").await;
        assert!(res.is_ok(), "Content-Length なしは EOF で ok: {res:?}");
        // Content-Length なし (EOF 終端) 経路でも down 計上が一致する。
        let (_status, down) = res.unwrap();
        assert_eq!(live.down(), down);
    }

    #[tokio::test]
    async fn upstream_eof_before_response_is_upstream_unreachable() {
        // 応答 head を 1 バイトも受け取らず upstream が閉じたら応答未開始 (status=null)。発生源
        // 分類で upstream_unreachable とする (旧実装は一律 relay_error にしていた誤分類の回帰
        // ガード。report の「client 切断 vs upstream 到達不可」弁別がこの経路でも効く)。
        let (res, _live) = run_forward(b"").await;
        let err = res.unwrap_err();
        assert_eq!(err.0, None, "応答未開始は status=null");
        assert!(
            matches!(err.2, Reason::UpstreamUnreachable),
            "upstream 起因の応答未開始失敗: {:?}",
            err.2
        );
    }

    #[tokio::test]
    async fn no_content_length_shutdown_is_error() {
        // バグ回帰: Content-Length 無し (Connection: close) で graceful shutdown により転送を
        // 中断したら、部分レスポンスを ok と記録しない (Content-Length あり経路と分類を揃える)。
        // EOF/idle は CL 無しの正規終端なので ok のまま。ここでは upstream を開いたまま保持し
        // shutdown を発火させて中断経路だけを踏む。
        let (mut fake_server, mut upstream) = connected_pair().await;
        let (mut client, mut fake_client) = connected_pair().await;
        // head + 一部ボディを送るが fake_server は drop しない (EOF させない)。
        fake_server
            .write_all(b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\nhello")
            .await
            .unwrap();
        fake_server.flush().await.unwrap();
        let drain = tokio::spawn(async move {
            let mut sink = Vec::new();
            let _ = fake_client.read_to_end(&mut sink).await;
            sink
        });
        let (tx, mut rx) = watch::channel(false);
        let handle = tokio::spawn(async move {
            let logs = LogManager::stdout();
            forward_response(
                &logs,
                1,
                &mut upstream,
                &mut client,
                Duration::from_secs(5),
                Duration::from_secs(5),
                &crate::tap::ConnBytes::default(),
                &mut rx,
            )
            .await
        });
        // head を読み status line を返し、None ボディ経路で upstream read に parked になるまで待つ
        // (idle=5s なのでこの待ちは十分余裕がある)。その後 shutdown を発火する。
        tokio::time::sleep(Duration::from_millis(100)).await;
        tx.send(true).unwrap();
        let res = handle.await.unwrap();
        drop(fake_server);
        let _ = drain.await;
        let err = res.expect_err("shutdown 中断は error であるべき");
        assert_eq!(err.0, Some(200), "status line 送信済みなので status を保持");
        assert!(
            matches!(err.2, Reason::RelayError),
            "shutdown 中断 (応答開始後) は relay_error: {:?}",
            err.2
        );
        assert!(
            err.3.contains("graceful shutdown"),
            "shutdown 中断の文言: {}",
            err.3
        );
    }

    #[tokio::test]
    async fn content_length_shutdown_is_error() {
        // 回帰: Content-Length あり経路で graceful shutdown により CL 未達のまま中断したら、部分
        // レスポンスを ok と記録せず、CL 無し経路 (no_content_length_shutdown_is_error) とは別文言
        // (`{forwarded}/{total} バイト`) を出す。CL あり/なしは別コードパスなので両方を固定する。
        let (mut fake_server, mut upstream) = connected_pair().await;
        let (mut client, mut fake_client) = connected_pair().await;
        // head + 一部ボディ (5/10) を送るが fake_server は drop しない (残り 5 バイトを送らず park させる)。
        fake_server
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\nhello")
            .await
            .unwrap();
        fake_server.flush().await.unwrap();
        let drain = tokio::spawn(async move {
            let mut sink = Vec::new();
            let _ = fake_client.read_to_end(&mut sink).await;
            sink
        });
        let (tx, mut rx) = watch::channel(false);
        let handle = tokio::spawn(async move {
            let logs = LogManager::stdout();
            forward_response(
                &logs,
                1,
                &mut upstream,
                &mut client,
                Duration::from_secs(5),
                Duration::from_secs(5),
                &crate::tap::ConnBytes::default(),
                &mut rx,
            )
            .await
        });
        // head を読み status line を返し、CL 未達 (5/10) で upstream read に parked になるまで待つ。
        tokio::time::sleep(Duration::from_millis(100)).await;
        tx.send(true).unwrap();
        let res = handle.await.unwrap();
        drop(fake_server);
        let _ = drain.await;
        let err = res.expect_err("shutdown 中断は error であるべき");
        assert_eq!(err.0, Some(200), "status line 送信済みなので status を保持");
        assert!(
            matches!(err.2, Reason::RelayError),
            "shutdown 中断 (応答開始後) は relay_error: {:?}",
            err.2
        );
        assert!(
            err.3.contains("graceful shutdown") && err.3.contains("5/10"),
            "CL あり経路の shutdown 中断は forwarded/total を含む文言: {}",
            err.3
        );
    }

    #[tokio::test]
    async fn stream_body_client_eof_is_client_read_error() {
        // 未カバーだった reason 分類: client がボディ送信途中で切断 (EOF) したら ClientReadError に
        // 分類する (upstream 到達不可 UpstreamUnreachable と弁別。report の outcome 帰属に効く)。
        let (mut client, fake_client) = connected_pair().await;
        let (mut upstream, mut fake_upstream) = connected_pair().await;
        // upstream 側を drain して prefix 書き込みがブロックしないようにする。
        let drain = tokio::spawn(async move {
            let mut sink = Vec::new();
            let _ = fake_upstream.read_to_end(&mut sink).await;
            sink
        });
        drop(fake_client); // client は即 EOF (total に満たない)。
        let (_tx, mut rx) = watch::channel(false);
        let err = stream_body(
            &mut client,
            &mut upstream,
            b"AB", // 先読み済み prefix (upstream へ転送される)
            10,    // total > prefix なので client から追加読取が要る → EOF を踏む
            Duration::from_secs(5),
            Duration::from_secs(5),
            &crate::tap::ConnBytes::default(),
            &mut rx,
        )
        .await
        .expect_err("ボディ未達は error");
        assert!(
            matches!(err.1, Reason::ClientReadError),
            "client 切断は ClientReadError: {:?}",
            err.1
        );
        assert_eq!(err.0, 2, "先読み prefix 2 バイトは送信済みとして計上される");
        drop(client);
        drop(upstream);
        let _ = drain.await;
    }

    #[tokio::test]
    async fn stream_body_completes_and_counts_live_up() {
        // 上りボディの正常完走でライブ転送量 (FR-D3 ⑥) が total と一致する: 先読み prefix 分と
        // client からの追加読取分の 2 経路の計上を合算で固定する (加算漏れ・二重計上の回帰検出)。
        let (mut client, mut fake_client) = connected_pair().await;
        let (mut upstream, mut fake_upstream) = connected_pair().await;
        let drain = tokio::spawn(async move {
            let mut sink = Vec::new();
            let _ = fake_upstream.read_to_end(&mut sink).await;
            sink
        });
        // prefix 2 バイト + client からの 3 バイト = total 5。
        fake_client.write_all(b"CDE").await.unwrap();
        fake_client.flush().await.unwrap();
        let (_tx, mut rx) = watch::channel(false);
        let live = crate::tap::ConnBytes::default();
        let sent = stream_body(
            &mut client,
            &mut upstream,
            b"AB",
            5,
            Duration::from_secs(5),
            Duration::from_secs(5),
            &live,
            &mut rx,
        )
        .await
        .expect("total ちょうどで正常完走");
        assert_eq!(sent, 5);
        assert_eq!(
            (live.up(), live.down()),
            (5, 0),
            "上りのみ total 分を計上する"
        );
        drop(client);
        drop(upstream);
        let _ = drain.await;
        drop(fake_client);
    }
}
