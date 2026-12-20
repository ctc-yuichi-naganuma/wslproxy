use super::*;

/// 1 接続を処理する。接続元フィルタ → リクエスト解析 → CONNECT / 平文 HTTP。
pub(super) async fn handle_connection(
    shared: Arc<Shared>,
    mut stream: TcpStream,
    peer: SocketAddr,
    mut ctx: ConnContext,
    netparams: Arc<NetParams>,
    mut shutdown: watch::Receiver<bool>,
) {
    // spawn 後に計測起点を取り直し、通常接続の duration_ms を旧実装と等価に保つ
    // (permit 判定・conn.accepted・spawn scheduling を除く。overload は取り直さない)。
    ctx.reset_start();

    // --- 接続元フィルタ (SEC-3) ---
    if !client_allowed(&shared, peer, &ctx, &netparams) {
        return;
    }

    // 接続元プロセスの best-effort 特定。ホスト発 (peer が自ホストアドレス) のときだけ
    // TCP テーブルを引く (非ホスト発は即 None)。即 RST される投機接続 (header_read_error) にこそ
    // 効くため、ヘッダ読取より前のこの時点で解決する。TTL スナップショット共有により通常は
    // map lookup のみ (テーブル取得はスナップショット失効時の 1 接続だけが担う)。
    let src_process = shared.src_proc.resolve(peer).await;
    ctx.set_src_process(src_process.clone());

    // tap の Opened 発行点 (フィルタ通過直後)。ガードをこのスコープで保持し、以降の
    // 全終了経路 (早期 return / panic の unwind 含む) でアクティブ数を decrement する。
    // ライブ転送量カウンタ (FR-D3 ⑥) は ctx へ渡し、relay / HTTP 転送ループが加算する。
    let active = shared.tap.opened(ctx.conn_id, peer, src_process.as_deref());
    ctx.set_live_bytes(active.bytes());

    // request フェーズの総 deadline (FR-P6, slowloris 対策) は接続 1 本につきここで 1 度だけ
    // 確定し、プロトコル判定・HTTP ヘッダ読取・SOCKS5 ハンドシェイクが同じ予算を共有する
    // (受け口ごとに deadline を張り直すと sniff の待ち時間分だけ実効上限が伸びる)。
    let deadline = Instant::now() + Duration::from_millis(shared.config.header_total_timeout_ms);
    // 拒否応答の write は write_timeout_ms と shutdown に競合させる (NFR-5)。
    let write_timeout = Duration::from_millis(shared.config.write_timeout_ms);

    // --- プロトコル判定 (FR-P9): 先頭バイトを peek し SOCKS5 (0x05) と HTTP を振り分ける。
    // SOCKS5 greeting は 0x05、HTTP リクエスト行は ASCII 英大文字メソッドで始まるため衝突しない。
    match sniff_protocol(&shared.config, &stream, deadline).await {
        Ok(Protocol::Socks5) => {
            ctx.set_method(ConnMethod::Socks5);
            handle_socks5(&shared, stream, &mut ctx, deadline, shutdown).await;
            return;
        }
        Ok(Protocol::Http) => {}
        Err(e) => {
            // 先頭バイト未到達 (timeout / EOF / I/O 失敗)。request line 未到達のため
            // method=UNKNOWN / dest="-" (既存の head 未受信経路と同じ扱い)。
            ctx.reject(&shared.logs, &mut stream, e, write_timeout, &mut shutdown)
                .await;
            return;
        }
    }

    // --- リクエストヘッダ読み取り ---
    let (head, header_end) = match read_request_head(&shared.config, &mut stream, deadline).await {
        Ok(h) => h,
        Err(e) => {
            // head 未受信のため UA は取得できない (`-`)。
            ctx.reject(&shared.logs, &mut stream, e, write_timeout, &mut shutdown)
                .await;
            return;
        }
    };

    // head 受信済み。以降の全 log 経路へ配布する UA をヘッダ部のみから 1 度だけ抽出する
    // (Part B)。tolerant scan のため request line 破損経路 (parse_request_line 失敗) でも
    // 取得できる。body / TLS prefix を見ないよう `&head[..header_end]` を渡す。
    let ua = http::extract_user_agent(&head[..header_end]);
    ctx.set_ua(ua.as_deref());

    // --- メソッド判定 ---
    let (method, target) = match parse_request_line(&head) {
        Ok(v) => v,
        Err(e) => {
            ctx.reject(&shared.logs, &mut stream, e, write_timeout, &mut shutdown)
                .await;
            return;
        }
    };

    let is_connect = method == "CONNECT";
    if shared.logs.event_enabled(EventLogLevel::Debug) {
        shared.event(
            EventLogLevel::Debug,
            false,
            "request.parsed",
            Some(ctx.conn_id),
            "リクエスト行を解析しました",
            EventFields::new().with("method", if is_connect { "CONNECT" } else { "HTTP" }),
        );
    }

    if is_connect {
        // ヘッダ終端後に同一 read へ併合された先読みバイト (TLS ClientHello 等) を
        // handle_connect へ渡し、欠落させず upstream へ先行転送する。
        ctx.set_method(ConnMethod::Connect);
        ctx.set_dest(&target);
        handle_connect(&shared, stream, &mut ctx, &head[header_end..], shutdown).await;
    } else {
        // v2: 平文 HTTP 転送 (FR-P4)。
        ctx.set_method(ConnMethod::Http);
        http::handle_plain_http(&shared, stream, &head, header_end, &mut ctx, shutdown).await;
    }
}

/// 接続元フィルタ (SEC-3)。IPv6 と許可外 IPv4 は rejected の接続ログを確定して `false` を
/// 返す (呼び出し側は即 return し、stream の drop で切断する)。request line 未到達のため
/// method=UNKNOWN / dest="-"。
fn client_allowed(
    shared: &Arc<Shared>,
    peer: SocketAddr,
    ctx: &ConnContext,
    netparams: &NetParams,
) -> bool {
    let client = peer.to_string();
    let peer_v4 = match peer.ip() {
        IpAddr::V4(v4) => v4,
        IpAddr::V6(_) => {
            emit_rejected_client(shared, ctx.conn_id, &client, "IPv6 接続元は非対応");
            ctx.finish_fault(
                &shared.logs,
                ConnFault::rejected(Reason::Ipv6Rejected, "IPv6 接続元は非対応"),
                None,
                0,
                0,
            );
            return false;
        }
    };
    if !netparams.client_allowed(peer_v4) {
        emit_rejected_client(shared, ctx.conn_id, &client, "許可外の接続元");
        ctx.finish_fault(
            &shared.logs,
            ConnFault::rejected(Reason::ClientFiltered, "許可外の接続元"),
            None,
            0,
            0,
        );
        return false;
    }
    true
}

/// 接続元フィルタ拒否を動作ログ (debug) に残す (`conn.rejected_client`)。接続ログは別途
/// `ConnContext::finish_fault` が `outcome="rejected"` で残す。
fn emit_rejected_client(shared: &Arc<Shared>, conn_id: u64, client: &str, reason: &str) {
    if shared.logs.event_enabled(EventLogLevel::Debug) {
        shared.event(
            EventLogLevel::Debug,
            false,
            "conn.rejected_client",
            Some(conn_id),
            reason,
            EventFields::new().with("peer", client.to_string()),
        );
    }
}

/// リクエストヘッダを `\r\n\r\n` まで読む。上限超過 400 / タイムアウト 408 (FR-P6)。
/// 戻り値は (読み込んだ全バイト, ヘッダ終端の次インデックス)。終端より後ろのバイトは
/// 平文 HTTP のボディ先頭として呼び出し側が使う。
///
/// `deadline` は request フェーズの総 deadline (slowloris 対策)。per-read 沈黙検知
/// (header_timeout_ms) を毎回張り直すだけだと max_header_bytes × header_timeout_ms 相当を
/// 保持できてしまうため、総時間もここで打ち切る。deadline は `handle_connection` が接続
/// 1 本につき 1 度だけ確定し、プロトコル判定 (`sniff_protocol`) と予算を共有する。
async fn read_request_head<R: tokio::io::AsyncRead + Unpin>(
    config: &Config,
    stream: &mut R,
    deadline: Instant,
) -> Result<(Vec<u8>, usize), ProxyError> {
    let per_read = Duration::from_millis(config.header_timeout_ms);
    let max = config.max_header_bytes;
    let mut buf: Vec<u8> = Vec::with_capacity(1024);
    let mut chunk = [0u8; 1024];

    loop {
        // 総 deadline を超えていれば 408 (slowloris 対策)。
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(ProxyError::error(
                STATUS_REQUEST_TIMEOUT,
                Reason::HeaderTimeout,
                "ヘッダ総読み取り時間を超過しました",
            ));
        }
        // per-read 沈黙検知と残り総時間の小さい方で待つ。
        let read = timeout(per_read.min(remaining), stream.read(&mut chunk)).await;
        match read {
            Err(_) => {
                // 総 deadline 超過か per-read 沈黙かを切り分ける (どちらも 408)。
                let msg = if deadline.saturating_duration_since(Instant::now()).is_zero() {
                    "ヘッダ総読み取り時間を超過しました"
                } else {
                    "ヘッダ読み取りタイムアウト"
                };
                return Err(ProxyError::error(
                    STATUS_REQUEST_TIMEOUT,
                    Reason::HeaderTimeout,
                    msg,
                ));
            }
            Ok(Ok(0)) => {
                return Err(ProxyError::error(
                    STATUS_REQUEST_TIMEOUT,
                    Reason::HeaderTimeout,
                    "ヘッダ受信前に接続が閉じられました",
                ));
            }
            Ok(Ok(n)) => {
                buf.extend_from_slice(&chunk[..n]);
                if let Some(pos) = find_header_end(&buf) {
                    // 終端付きで一括受信された場合も、返す前に上限を検査する (FR-P6)。
                    // ヘッダ長は終端 `\r\n\r\n` を含む `header_end` で判定し、`max` ちょうどは許可。
                    let header_end = pos + 4;
                    if header_end > max {
                        return Err(ProxyError::error(
                            STATUS_BAD_REQUEST,
                            Reason::HeaderTooLarge,
                            format!("ヘッダが上限 {max} バイトを超えました"),
                        ));
                    }
                    return Ok((buf, header_end));
                }
                if buf.len() > max {
                    return Err(ProxyError::error(
                        STATUS_BAD_REQUEST,
                        Reason::HeaderTooLarge,
                        format!("ヘッダが上限 {max} バイトを超えました"),
                    ));
                }
            }
            Ok(Err(e)) => {
                return Err(ProxyError::error(
                    STATUS_BAD_REQUEST,
                    Reason::HeaderReadError,
                    format!("読み取りエラー: {e}"),
                ));
            }
        }
    }
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

/// 接続の受け口プロトコル (FR-P9)。
#[derive(Debug)]
enum Protocol {
    /// SOCKS5 (先頭バイト 0x05)。`handle_socks5` へ。
    Socks5,
    /// HTTP CONNECT / 平文 HTTP (既存経路)。
    Http,
}

/// 接続先頭 1 バイトを **peek** (非消費) してプロトコルを判定する (FR-P9)。SOCKS5 greeting は
/// `0x05`、HTTP リクエスト行は ASCII 英大文字メソッドで始まるため衝突しない。peek はバイトを
/// 消費しないため、HTTP 判定時は後続の `read_request_head` が先頭から読み直せる。
/// 先頭バイト未到達 (per-read 沈黙 / 総 deadline 超過 / 受信前 close) は 408 (HeaderTimeout)
/// とし、既存の head timeout と同じ扱いにする (request line 未到達 → method=UNKNOWN / dest="-")。
async fn sniff_protocol(
    config: &Config,
    stream: &TcpStream,
    deadline: Instant,
) -> Result<Protocol, ProxyError> {
    let per_read = Duration::from_millis(config.header_timeout_ms);
    let remaining = deadline.saturating_duration_since(Instant::now());
    let mut first = [0u8; 1];
    let n = match timeout(per_read.min(remaining), stream.peek(&mut first)).await {
        Ok(Ok(n)) => n,
        Ok(Err(e)) => {
            return Err(ProxyError::error(
                STATUS_BAD_REQUEST,
                Reason::HeaderReadError,
                format!("先頭バイトの読み取りに失敗しました: {e}"),
            ));
        }
        Err(_) => {
            return Err(ProxyError::error(
                STATUS_REQUEST_TIMEOUT,
                Reason::HeaderTimeout,
                "先頭バイトの読み取りタイムアウト",
            ));
        }
    };
    if n == 0 {
        return Err(ProxyError::error(
            STATUS_REQUEST_TIMEOUT,
            Reason::HeaderTimeout,
            "先頭バイト受信前に接続が閉じられました",
        ));
    }
    if first[0] == SOCKS5_VERSION {
        Ok(Protocol::Socks5)
    } else {
        Ok(Protocol::Http)
    }
}

/// リクエスト行から (method, target) を取り出す。
///
/// 構文は `METHOD SP TARGET SP VERSION` の 3 トークン厳密。target/version 欠落と余剰
/// トークンは 400、`HTTP/1.0` / `HTTP/1.1` 以外の version は 501 で拒否する。これにより
/// CONNECT の構文検証を平文 HTTP 側 (httparse) と揃える。
fn parse_request_line(head: &[u8]) -> Result<(String, String), ProxyError> {
    let line_end = head
        .windows(2)
        .position(|w| w == b"\r\n")
        .unwrap_or(head.len());
    let line = std::str::from_utf8(&head[..line_end]).map_err(|_| {
        ProxyError::error(
            STATUS_BAD_REQUEST,
            Reason::RequestParseError,
            "リクエスト行が UTF-8 ではありません",
        )
    })?;
    let mut parts = line.split(' ');
    let method = parts.next().filter(|m| !m.is_empty()).ok_or_else(|| {
        ProxyError::error(
            STATUS_BAD_REQUEST,
            Reason::RequestParseError,
            "リクエスト行が空です",
        )
    })?;
    let target = parts.next().filter(|t| !t.is_empty()).ok_or_else(|| {
        ProxyError::error(
            STATUS_BAD_REQUEST,
            Reason::RequestParseError,
            "リクエスト行に target がありません",
        )
    })?;
    let version = parts.next().ok_or_else(|| {
        ProxyError::error(
            STATUS_BAD_REQUEST,
            Reason::RequestParseError,
            "リクエスト行に HTTP version がありません",
        )
    })?;
    if parts.next().is_some() {
        return Err(ProxyError::error(
            STATUS_BAD_REQUEST,
            Reason::RequestParseError,
            "リクエスト行に余剰トークンがあります",
        ));
    }
    if version != "HTTP/1.0" && version != "HTTP/1.1" {
        return Err(ProxyError::error(
            STATUS_NOT_IMPLEMENTED,
            Reason::SchemeUnsupported,
            format!("未対応の HTTP version: {version}"),
        ));
    }
    Ok((method.to_string(), target.to_string()))
}

/// 接続ログの非 `Ok` 終了の確定。`outcome` は `Error | Rejected | Closed` のみ (非公開)、
/// `reason` と `error` を必ず対で持つ。`ProxyError` と同じく `Ok` を型で表現不能にし、
/// `ConnLog::new` の outcome⟺reason 不変条件を構造的に満たす。`Closed` は
/// `ClosedReason` を要求する専用入口 `closed` に限ることで「closed ⟺ reset/abort 系 reason」
/// も構造的に成立する。
pub(crate) struct ConnFault {
    /// `Outcome::Error` / `Outcome::Rejected` / `Outcome::Closed` のいずれか
    /// (構築入口 `error` / `rejected` / `closed` で固定)。
    outcome: Outcome,
    reason: Reason,
    error: String,
}

impl ConnFault {
    pub(crate) fn error(reason: Reason, msg: impl Into<String>) -> Self {
        ConnFault {
            outcome: Outcome::Error,
            reason,
            error: msg.into(),
        }
    }

    pub(super) fn rejected(reason: Reason, msg: impl Into<String>) -> Self {
        ConnFault {
            outcome: Outcome::Rejected,
            reason,
            error: msg.into(),
        }
    }

    /// CONNECT トンネル確立後の peer reset/abort (ADR-0009)。`ClosedReason` 型で
    /// reset/abort 系 reason 以外を渡せない (Reason 全域を受ける `error` と対照)。
    pub(super) fn closed(reason: ClosedReason, msg: impl Into<String>) -> Self {
        ConnFault {
            outcome: Outcome::Closed,
            reason: reason.reason(),
            error: msg.into(),
        }
    }
}

impl From<&ProxyError> for ConnFault {
    fn from(e: &ProxyError) -> Self {
        ConnFault {
            outcome: e.outcome(),
            reason: e.reason,
            error: e.message.clone(),
        }
    }
}

/// 接続 1 本を通じて不変 (または段階的に一度だけ確定) の文脈。全 finish はこの器を経由し
/// `ConnLog::new` を唯一の出力点として残す。借用を持たない所有データのみを持ち
/// (`Send + 'static`)、`tokio::spawn` 境界を move で跨げる。出力先 `&LogManager` は保持せず
/// 各 finish が引数で受ける。
pub(crate) struct ConnContext {
    pub(super) conn_id: u64,
    client: String,
    start: Instant,
    method: ConnMethod,
    pub(super) dest: String,
    ua: Option<String>,
    /// 接続イベント tap。finish (= 接続ログ行の整形点) で `Finished` を発行する。
    tap: Arc<crate::tap::ConnTap>,
    /// ライブ転送量カウンタ (FR-D3 ⑥)。tap の現在集合エントリ (`ActiveConn::bytes`) と同一
    /// Arc で、`handle_connection` が `opened` 直後に配る。overload 拒否など `opened` を経ない
    /// 経路は `None` のまま (転送が発生しないため計上不要)。
    live: Option<Arc<crate::tap::ConnBytes>>,
    /// 接続元プロセス名。`handle_connection` 冒頭 (フィルタ通過直後) に `srcproc` が
    /// best-effort で解決した値を保持し、全 finish 経路の接続ログへ載せる。overload 拒否など
    /// spawn 前の経路は `None` のまま (未解決 = `null`)。
    src_process: Option<String>,
}

impl ConnContext {
    /// accept loop で conn_id 採番直後に作る。method=Unknown / dest="-" / ua=None で初期化。
    pub(super) fn new(
        conn_id: u64,
        client: String,
        start: Instant,
        tap: Arc<crate::tap::ConnTap>,
    ) -> Self {
        ConnContext {
            conn_id,
            client,
            start,
            method: ConnMethod::Unknown,
            dest: "-".to_string(),
            ua: None,
            tap,
            live: None,
            src_process: None,
        }
    }

    /// 接続元プロセス名を受け取る (`handle_connection` 冒頭で 1 度だけ)。
    pub(crate) fn set_src_process(&mut self, src_process: Option<String>) {
        self.src_process = src_process;
    }

    /// ライブ転送量カウンタを受け取る (`handle_connection` の `opened` 直後に 1 度だけ)。
    pub(crate) fn set_live_bytes(&mut self, bytes: Arc<crate::tap::ConnBytes>) {
        self.live = Some(bytes);
    }

    /// ライブ転送量カウンタの共有ハンドル。`opened` を経ていない経路 (発生しない想定の防御)
    /// では誰にも読まれない独立カウンタへ落とし、転送ループ側の `Option` 分岐を消す。
    /// この縮退は release では無音のため、debug/テストでは「転送経路が `set_live_bytes` を
    /// 経ずに呼んだ」配線バグ (ライブ転送量が常時 0 表示になる) を assert で早期検出する。
    pub(crate) fn live_bytes(&self) -> Arc<crate::tap::ConnBytes> {
        debug_assert!(
            self.live.is_some(),
            "live_bytes() が set_live_bytes 前に呼ばれた (opened を経ない転送経路?)"
        );
        self.live.clone().unwrap_or_default()
    }

    /// head + `extract_user_agent` 後に一度だけ確定する。
    fn set_ua(&mut self, ua: Option<&str>) {
        self.ua = ua.map(|s| s.to_owned());
    }

    /// request line 解析で method を確定する。
    fn set_method(&mut self, m: ConnMethod) {
        self.method = m;
    }

    /// host:port 確定で dest を更新する (内部で to_owned するので &str / &String 双方から呼べる)。
    /// tap の `Dest` 発行点でもある: ライブトラフィックのアクティブ接続一覧が
    /// 「接続中…」→ host:port へ更新する。set_dest は set_ua / set_method の後に呼ばれるため
    /// (CONNECT / 平文 HTTP とも)、その時点の method と ua を相乗りさせる (FR-D3)。
    /// 同一 dest の再設定 (CONNECT 拒否経路は `handle_connection` の set_dest と `reject` の
    /// `err.dest` で 2 回呼ぶ) は no-op にし、tap への冗長な `Dest` 二重発行を避ける。
    pub(crate) fn set_dest(&mut self, dest: &str) {
        if self.dest == dest {
            return;
        }
        self.dest = dest.to_owned();
        self.tap.dest_known(
            self.conn_id,
            &self.dest,
            self.method.as_str(),
            self.ua.as_deref(),
        );
    }

    /// conn_id を返す (establish_upstream / 動作ログの Some(conn_id) 充填に使う)。
    pub(crate) fn conn_id(&self) -> u64 {
        self.conn_id
    }

    /// spawn 後、`handle_connection` 冒頭で計測起点を取り直す。ctx は accept loop の
    /// conn_id 採番直後に構築するため、そのままだと通常接続の `duration_ms` に permit 判定・
    /// `conn.accepted` debug event・spawn scheduling 遅延が混ざる。旧実装は通常接続の start を
    /// `handle_connection` 冒頭 (spawn 後) で取っていたので、ここで取り直して等価に戻す。
    /// overload 拒否は spawn 前に accept loop の start を使うため取り直さない。
    fn reset_start(&mut self) {
        self.start = Instant::now();
    }

    /// 成功終了。reason=None / error=None を型で保証する。
    pub(crate) fn finish_ok(&self, logs: &LogManager, status: Option<u16>, up: u64, down: u64) {
        self.emit(
            logs,
            &ConnLog::new(
                self.conn_id,
                self.client.clone(),
                self.method,
                self.dest.clone(),
                // head 未受信や UA 欠落は `"-"` でスキーマを矩形に保つ (Part B)。
                self.ua.as_deref().unwrap_or("-").to_string(),
                Outcome::Ok,
                status,
                None,
                up,
                down,
                self.start.elapsed().as_millis(),
                None,
                self.src_process.clone(),
            ),
        );
    }

    /// 失敗終了。`ConnFault` が outcome⟺reason を対で運ぶため不変条件が構造的に成立する。
    pub(crate) fn finish_fault(
        &self,
        logs: &LogManager,
        fault: ConnFault,
        status: Option<u16>,
        up: u64,
        down: u64,
    ) {
        self.emit(
            logs,
            &ConnLog::new(
                self.conn_id,
                self.client.clone(),
                self.method,
                self.dest.clone(),
                self.ua.as_deref().unwrap_or("-").to_string(),
                fault.outcome,
                status,
                Some(fault.reason),
                up,
                down,
                self.start.elapsed().as_millis(),
                Some(fault.error),
                self.src_process.clone(),
            ),
        );
    }

    /// 接続ログ行の整形 choke point。1 度だけ整形した行を tap の `Finished` (終端改行
    /// なし) と conn sink (改行込み) で共有し、tap の行がログファイルの行と byte 単位で一致する
    /// ことを構造的に保証する。tap 発行は非ブロッキング (受信者 0 なら `Arc<str>` 確保ごとスキップ)。
    fn emit(&self, logs: &LogManager, rec: &ConnLog) {
        let line = crate::logging::format_conn_line(rec);
        self.tap.finished(line.strip_suffix('\n').unwrap_or(&line));
        logs.conn_line(line);
    }

    /// 「エラー応答を書いてからログ」の定型を 1 メソッドに畳む。`err.dest` が Some なら dest を
    /// 上書きしてから status を write し、`ConnFault::from(&err)` で失敗終了を記録する。
    /// 応答の write は `write_timeout` と shutdown に競合させる (NFR-5。CONNECT の 200 応答と
    /// 対称。write できなければ status=None のまま確定する)。
    pub(crate) async fn reject(
        &mut self,
        logs: &LogManager,
        stream: &mut TcpStream,
        err: ProxyError,
        write_timeout: Duration,
        shutdown: &mut watch::Receiver<bool>,
    ) {
        if let Some(d) = err.dest.as_deref() {
            self.set_dest(d);
        }
        let status = write_status_logged(stream, err.status, write_timeout, shutdown).await;
        self.finish_fault(logs, ConnFault::from(&err), status, 0, 0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proxy::test_support::*;

    /// [`run_conn_log_e2e`] の結果。接続ログ行に加え、tap の観測を併載する。
    struct ConnLogE2e {
        /// 接続ログ行の (パース済み JSON, 生の JSONL 行) のリスト。
        records: Vec<(serde_json::Value, String)>,
        /// 送信前に購読した receiver が受けた全 tap イベント (server 停止後に drain)。
        tap_events: Vec<crate::tap::TapEvent>,
        /// serve へ渡した tap (active カウンタの検証用)。
        tap: Arc<crate::tap::ConnTap>,
    }

    /// mirrored / loopback / port=0 で serve を起動し、127.0.0.1 から
    /// `request` を 1 本送って、接続ログ (type="connection") が出るまで polling する。
    async fn run_conn_log_e2e(tag: &str, request: &[u8]) -> ConnLogE2e {
        use crate::config::{CliOverrides, FileConfig};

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
        // テストはエフェメラルポート (127.0.0.1:0) に bind する。本番では port=0 は
        // resolve で拒否されるため、resolve 後に直接差し替える。
        let mut cfg = Config::resolve(
            FileConfig {
                network_mode: Some("mirrored".into()),
                shutdown_timeout_ms: Some(300),
                ..Default::default()
            },
            CliOverrides::default(),
        )
        .unwrap();
        cfg.port = 0;

        let (stop_tx, stop_rx) = watch::channel(false);
        let (ev_tx, mut ev_rx) = mpsc::unbounded_channel();
        let tap = Arc::new(crate::tap::ConnTap::new());
        // tap は接続 (送信) より前に購読する (リプレイなしのため)。
        let mut tap_rx = tap.subscribe();
        let server = tokio::spawn(serve(cfg, logs, Arc::clone(&tap), stop_rx, Some(ev_tx)));

        let port = loop {
            match ev_rx.recv().await {
                Some(ProxyEvent::Listening { port, .. }) => break port,
                Some(_) => continue,
                None => panic!("listener が起動しませんでした"),
            }
        };
        let addr = format!("127.0.0.1:{port}");

        let mut client = TcpStream::connect(&addr).await.unwrap();
        client.write_all(request).await.unwrap();
        client.flush().await.unwrap();

        let mut records = Vec::new();
        for _ in 0..50 {
            tokio::time::sleep(Duration::from_millis(40)).await;
            if let Ok(text) = std::fs::read_to_string(&log) {
                records.clear();
                for line in text.lines() {
                    if let Ok(v) = serde_json::from_str::<serde_json::Value>(line)
                        && v["type"] == "connection"
                    {
                        records.push((v, line.to_string()));
                    }
                }
                if !records.is_empty() {
                    break;
                }
            }
        }

        drop(client);
        let _ = stop_tx.send(true);
        let _ = server.await;
        let _ = std::fs::remove_file(&log);
        // server 停止 (= 全接続 task 終了) 後に buffered イベントを drain する。
        let mut tap_events = Vec::new();
        while let Ok(ev) = tap_rx.try_recv() {
            tap_events.push(ev);
        }
        ConnLogE2e {
            records,
            tap_events,
            tap,
        }
    }

    /// Part A+B e2e: absolute-form の非対応スキーム https 拒否で接続ログに
    /// dest=host:port と ua が載り、path/query は混入しない。
    #[tokio::test]
    async fn http_unsupported_scheme_logs_dest_and_ua() {
        let recs = run_conn_log_e2e(
            "http-https",
            b"GET https://example.com/secret?token=abc HTTP/1.1\r\nHost: example.com\r\nUser-Agent: test-agent/1.0\r\n\r\n",
        )
        .await;
        let (v, raw) = recs
            .records
            .first()
            .expect("接続ログ (connection) が出るべき");
        assert_eq!(v["method"], "HTTP");
        assert_eq!(v["outcome"], "error");
        assert_eq!(v["dest"], "example.com:443");
        assert_eq!(v["ua"], "test-agent/1.0");
        // src_process キーは矩形に常時出力される。loopback からの接続 = ホスト発のため
        // Windows では自プロセス (テストランナー) 名へ解決される (実配線の回帰ガード)。
        assert!(v.get("src_process").is_some(), "{raw}");
        #[cfg(windows)]
        assert!(
            v["src_process"].is_string(),
            "loopback 接続はテスト自身のプロセス名へ解決される: {raw}"
        );
        // SEC: 生 JSONL 行に path/query が混入しない。
        assert!(!raw.contains("secret"), "{raw}");
        assert!(!raw.contains("token"), "{raw}");
    }

    /// Part B e2e (CONNECT): dest_port=22 拒否で method=CONNECT / dest / ua が載る。
    /// CONNECT 側で ua=None を渡す実装ミスを検出する。
    #[tokio::test]
    async fn connect_rejected_logs_dest_and_ua() {
        let recs = run_conn_log_e2e(
            "connect-22",
            b"CONNECT example.com:22 HTTP/1.1\r\nHost: example.com:22\r\nUser-Agent: test-agent/1.0\r\n\r\n",
        )
        .await;
        let (v, _) = recs
            .records
            .first()
            .expect("接続ログ (connection) が出るべき");
        assert_eq!(v["method"], "CONNECT");
        assert_eq!(v["outcome"], "rejected");
        assert_eq!(v["dest"], "example.com:22");
        assert_eq!(v["ua"], "test-agent/1.0");
    }

    /// Part B e2e (parse_request_line 失敗): request line 破損でも UNKNOWN 経路の
    /// 接続ログに ua が載る (tolerant scan + エラー分岐の ua 配線を固定)。
    #[tokio::test]
    async fn malformed_request_line_logs_ua() {
        let recs =
            run_conn_log_e2e("garbage", b"GARBAGE\r\nUser-Agent: test-agent/1.0\r\n\r\n").await;
        let (v, _) = recs
            .records
            .first()
            .expect("接続ログ (connection) が出るべき");
        assert_eq!(v["method"], "UNKNOWN");
        assert_eq!(v["dest"], "-");
        assert_eq!(v["outcome"], "error");
        assert_eq!(v["ua"], "test-agent/1.0");
    }

    /// tap e2e: 1 接続で Opened → Finished が届き、`Finished` の行は接続ログファイル
    /// の行と byte 単位で一致する (単一の正)。接続 task 終了後は active が 0 に戻る。
    #[tokio::test]
    async fn tap_finished_line_matches_conn_log_bytes() {
        use crate::tap::TapEvent;
        let out = run_conn_log_e2e(
            "tap-connect-22",
            b"CONNECT example.com:22 HTTP/1.1\r\nHost: example.com:22\r\nUser-Agent: test-agent/1.0\r\n\r\n",
        )
        .await;
        let (v, raw) = out
            .records
            .first()
            .expect("接続ログ (connection) が出るべき");

        let opened: Vec<_> = out
            .tap_events
            .iter()
            .filter_map(|e| match e {
                TapEvent::Opened {
                    conn_id, client, ..
                } => Some((*conn_id, *client)),
                _ => None,
            })
            .collect();
        let finished: Vec<_> = out
            .tap_events
            .iter()
            .filter_map(|e| match e {
                TapEvent::Finished(line) => Some(line.clone()),
                _ => None,
            })
            .collect();
        // 本番の set_dest → dest_known 配線の回帰ガード。この Dest 検証があることで、
        // set_dest 内の dest_known 呼び出しを削除するとテストが落ちる (削除しても素通りする穴を塞ぐ)。
        let dests: Vec<_> = out
            .tap_events
            .iter()
            .filter_map(|e| match e {
                TapEvent::Dest {
                    dest, method, ua, ..
                } => Some((dest.to_string(), *method, ua.as_deref().map(String::from))),
                _ => None,
            })
            .collect();

        // 1 接続 = Opened 1 + Finished 1 で、buffer 上も Opened が先行する。
        assert_eq!(opened.len(), 1, "events: {:?}", out.tap_events);
        assert_eq!(finished.len(), 1, "events: {:?}", out.tap_events);
        assert!(
            matches!(out.tap_events.first(), Some(TapEvent::Opened { .. })),
            "Opened が Finished より先に届く"
        );
        // 宛先確定は 1 度だけ届き (CONNECT 拒否経路の二重 set_dest は同一 dest で
        // no-op)、host:port と method / ua (相乗り, FR-D3) を運ぶ。
        assert_eq!(dests.len(), 1, "Dest は 1 度だけ: {:?}", out.tap_events);
        assert_eq!(
            dests[0],
            (
                "example.com:22".to_string(),
                "CONNECT",
                Some("test-agent/1.0".to_string())
            )
        );

        // Opened は接続ログと同じ conn_id / 接続元 (ip:port 同形) を運ぶ。
        assert_eq!(opened[0].0, v["conn_id"].as_u64().unwrap());
        assert_eq!(
            opened[0].1.to_string(),
            v["client"].as_str().unwrap(),
            "Opened の client は接続ログの client と同形 (ip:port)"
        );

        // AC: Finished の行 (終端改行なし) がログファイルの行と byte 単位で一致する。
        assert_eq!(&*finished[0], raw.as_str());

        // AC: 受付→完了で active が 0 に戻る (server drain 完了後)。
        assert_eq!(out.tap.active(), 0);
    }

    #[test]
    fn parses_connect_line() {
        let head = b"CONNECT example.com:443 HTTP/1.1\r\nHost: example.com:443\r\n\r\n";
        let (m, t) = parse_request_line(head).unwrap();
        assert_eq!(m, "CONNECT");
        assert_eq!(t, "example.com:443");
    }

    #[test]
    fn rejects_malformed_request_line() {
        assert!(parse_request_line(b"GARBAGE\r\n\r\n").is_err());
    }

    #[test]
    fn rejects_missing_version_in_request_line() {
        let err = parse_request_line(b"CONNECT example.com:443\r\n\r\n").unwrap_err();
        assert_eq!(err.status, STATUS_BAD_REQUEST);
    }

    #[test]
    fn rejects_trailing_token_in_request_line() {
        let err =
            parse_request_line(b"CONNECT example.com:443 HTTP/1.1 trailing\r\n\r\n").unwrap_err();
        assert_eq!(err.status, STATUS_BAD_REQUEST);
    }

    #[test]
    fn rejects_missing_target_in_request_line() {
        // method の後に target を伴わない (連続スペース) 行。
        let err = parse_request_line(b"CONNECT  HTTP/1.1\r\n\r\n").unwrap_err();
        assert_eq!(err.status, STATUS_BAD_REQUEST);
    }

    #[test]
    fn rejects_http2_request_line() {
        let err = parse_request_line(b"CONNECT example.com:443 HTTP/2.0\r\n\r\n").unwrap_err();
        assert_eq!(err.status, STATUS_NOT_IMPLEMENTED);
    }

    #[test]
    fn detects_non_connect_method() {
        let head = b"GET http://example.com/ HTTP/1.1\r\n\r\n";
        let (m, _) = parse_request_line(head).unwrap();
        assert_eq!(m, "GET");
    }

    #[test]
    fn finds_header_end() {
        assert_eq!(find_header_end(b"abc\r\n\r\nxyz"), Some(3));
        assert!(find_header_end(b"abc\r\n").is_none());
    }

    /// FR-P9 / AC-52: 先頭バイト peek で SOCKS5 (0x05) と HTTP (英大文字メソッド) を振り分ける。
    /// peek は非消費なので、判定後も後続の read が先頭から読める。
    #[tokio::test]
    async fn sniff_protocol_detects_socks5_and_http() {
        let cfg = test_config(1024);

        // SOCKS5 greeting: 0x05 で始まる。
        let (mut a, b) = connected_pair().await;
        a.write_all(&[0x05, 0x01, 0x00]).await.unwrap();
        a.flush().await.unwrap();
        assert!(matches!(
            sniff_protocol(&cfg, &b, head_deadline(&cfg)).await.unwrap(),
            Protocol::Socks5
        ));
        // 非消費の確認: sniff 後も greeting 3 バイト全体を読み出せる。
        let mut buf = [0u8; 3];
        b.peek(&mut buf).await.unwrap();
        assert_eq!(buf, [0x05, 0x01, 0x00]);

        // HTTP CONNECT: ASCII 英大文字メソッドで始まる。
        let (mut c, d) = connected_pair().await;
        c.write_all(b"CONNECT example.com:443 HTTP/1.1\r\n")
            .await
            .unwrap();
        c.flush().await.unwrap();
        assert!(matches!(
            sniff_protocol(&cfg, &d, head_deadline(&cfg)).await.unwrap(),
            Protocol::Http
        ));
    }

    /// FR-P9: 先頭バイト受信前に close されたら 408 (HeaderTimeout) で request line 未到達扱い。
    #[tokio::test]
    async fn sniff_protocol_eof_is_header_timeout() {
        let cfg = test_config(1024);
        let (a, b) = connected_pair().await;
        drop(a); // 何も送らず即 close → peek は 0 バイト。
        let err = sniff_protocol(&cfg, &b, head_deadline(&cfg))
            .await
            .unwrap_err();
        assert_eq!(err.status, STATUS_REQUEST_TIMEOUT);
        assert_eq!(err.reason, Reason::HeaderTimeout);
    }

    /// `config` の header_total_timeout_ms から request フェーズ総 deadline を作る
    /// (本番の `handle_connection` と同じ計算)。
    fn head_deadline(config: &Config) -> Instant {
        Instant::now() + Duration::from_millis(config.header_total_timeout_ms)
    }

    /// クライアントから `bytes` を送り、`read_request_head` の結果を返す。
    async fn run_read_head(
        max_header_bytes: usize,
        bytes: &[u8],
    ) -> Result<(Vec<u8>, usize), ProxyError> {
        let cfg = test_config(max_header_bytes);
        let (mut client, mut server) = connected_pair().await;
        client.write_all(bytes).await.unwrap();
        client.flush().await.unwrap();
        drop(client); // 終端なしケースで EOF を伝える。
        read_request_head(&cfg, &mut server, head_deadline(&cfg)).await
    }

    /// 1 度だけ `data` を返し、以降は `io::Error` を返す `AsyncRead`。ヘッダ読取中のソケット
    /// I/O 失敗 (ECONNRESET 等) を決定論で注入する (実ソケットの RST は SO_LINGER 依存で
    /// deprecated・タイムアウトと競合するため、reader を注入して timeout 経路と切り分ける)。
    struct ErrAfterReader {
        data: Vec<u8>,
        sent: bool,
    }

    impl tokio::io::AsyncRead for ErrAfterReader {
        fn poll_read(
            mut self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
            buf: &mut tokio::io::ReadBuf<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            if self.sent {
                return std::task::Poll::Ready(Err(std::io::Error::new(
                    std::io::ErrorKind::ConnectionReset,
                    "injected read error",
                )));
            }
            self.sent = true;
            let n = self.data.len().min(buf.remaining());
            buf.put_slice(&self.data[..n]);
            std::task::Poll::Ready(Ok(()))
        }
    }

    #[tokio::test]
    async fn read_head_io_error_is_header_read_error() {
        // 終端前のヘッダ読取で実 I/O 失敗 (ECONNRESET 等) が起きたら EOF (Ok(0)) ではなく
        // io::Error 経路を踏む。I1: これを HeaderTimeout (408・slowloris) でなく HeaderReadError
        // (400) に分類する (status↔reason 整合)。HeaderReadError は定義/as_str 以外で参照のなかった
        // 未カバー分岐。reader 注入で timeout を待たず決定論で検証する。
        let cfg = test_config(1024);
        let mut reader = ErrAfterReader {
            data: b"GET / HTTP/1.1\r\n".to_vec(),
            sent: false,
        };
        let err = read_request_head(&cfg, &mut reader, head_deadline(&cfg))
            .await
            .unwrap_err();
        assert_eq!(err.status, STATUS_BAD_REQUEST);
        assert_eq!(err.reason, Reason::HeaderReadError);
    }

    /// 終端 `\r\n\r\n` を含めて全長 `len` バイトのヘッダを作る。
    fn header_of_len(len: usize) -> Vec<u8> {
        assert!(len >= 4);
        let mut h = vec![b'X'; len - 4];
        h.extend_from_slice(b"\r\n\r\n");
        h
    }

    #[tokio::test]
    async fn read_head_at_max_is_accepted() {
        // ちょうど max バイトの終端付きヘッダは通る (FR-P6 境界)。
        let head = header_of_len(16);
        let (_buf, end) = run_read_head(16, &head).await.unwrap();
        assert_eq!(end, 16);
    }

    #[tokio::test]
    async fn read_head_over_max_terminated_is_rejected() {
        // max+1 バイトの終端付きヘッダが一括受信されても上限超過で 400。
        let head = header_of_len(17);
        let err = run_read_head(16, &head).await.unwrap_err();
        assert_eq!(err.status, STATUS_BAD_REQUEST);
        // I1: サイズ超過は timeout でなく header_too_large に分類する (status↔reason 整合)。
        assert_eq!(err.reason, Reason::HeaderTooLarge);
    }

    #[tokio::test]
    async fn read_head_over_max_unterminated_is_rejected() {
        // 終端なしで上限を超えた場合も 400。
        let blob = vec![b'X'; 64];
        let err = run_read_head(16, &blob).await.unwrap_err();
        assert_eq!(err.status, STATUS_BAD_REQUEST);
        assert_eq!(err.reason, Reason::HeaderTooLarge);
    }

    #[tokio::test]
    async fn read_head_eof_before_terminator_is_timeout() {
        // 終端 `\r\n\r\n` を受け取る前に接続が閉じられたら 408 (HeaderTimeout)。run_read_head は
        // 送信後に client を drop し EOF を伝えるので `Ok(Ok(0))` 経路を決定論で踏む。
        let err = run_read_head(1024, b"GET / HTTP/1.1\r\n")
            .await
            .unwrap_err();
        assert_eq!(err.status, STATUS_REQUEST_TIMEOUT);
        assert_eq!(err.reason, Reason::HeaderTimeout);
    }

    #[tokio::test]
    async fn read_head_returns_prefix_after_terminator() {
        // CONNECT 行 + ヘッダ終端の後ろに併合された先読みバイトが
        // head[header_end..] に残ること (これを handle_connect が upstream へ先行転送する)。
        let req =
            b"CONNECT example.com:443 HTTP/1.1\r\nHost: example.com:443\r\n\r\n\x16\x03\x01PREFIX";
        let (buf, end) = run_read_head(32_768, req).await.unwrap();
        assert_eq!(&buf[end..], b"\x16\x03\x01PREFIX");
    }

    /// header_timeout_ms / header_total_timeout_ms を指定した mirrored Config。
    fn timeout_config(header_ms: u64, total_ms: u64) -> Config {
        use crate::config::{CliOverrides, FileConfig};
        Config::resolve(
            FileConfig {
                network_mode: Some("mirrored".into()),
                header_timeout_ms: Some(header_ms),
                header_total_timeout_ms: Some(total_ms),
                ..Default::default()
            },
            CliOverrides::default(),
        )
        .unwrap()
    }

    /// 回帰ガード: request フェーズ総 deadline は sniff_protocol と
    /// 共有の単一予算であり、`read_request_head` 側で張り直さない。既に消費し切った deadline を
    /// 渡すと (client がバイトを送っていても) 即 408 になる。deadline 引数を内部計算へ戻すと
    /// 「sniff の per-read + 総 deadline」の二重予算になり slowloris 上限が伸びる。
    #[tokio::test]
    async fn read_head_expired_deadline_is_immediate_timeout() {
        let cfg = test_config(1024);
        let (mut client, mut server) = connected_pair().await;
        client.write_all(b"GET / HTTP/1.1\r\n").await.unwrap();
        client.flush().await.unwrap();
        let err = read_request_head(&cfg, &mut server, Instant::now())
            .await
            .unwrap_err();
        assert_eq!(err.status, STATUS_REQUEST_TIMEOUT);
        assert_eq!(err.reason, Reason::HeaderTimeout);
        drop(client);
    }

    #[tokio::test]
    async fn read_head_total_deadline_returns_timeout() {
        // 終端を送らず接続を開いたまま保持すると、総 deadline 超過で 408 を返す。
        // header_timeout==header_total としているので、待ちは残り総時間にクランプされ、
        // タイムアウト時点で deadline 超過と判定され「総読み取り時間超過」になる。
        let cfg = timeout_config(120, 120);
        let (mut client, mut server) = connected_pair().await;
        // 部分ヘッダだけ送り、終端は送らず、接続は開いたまま保持 (drop しない = EOF なし)。
        client.write_all(b"GET / HTTP/1.1\r\n").await.unwrap();
        client.flush().await.unwrap();
        let err = read_request_head(&cfg, &mut server, head_deadline(&cfg))
            .await
            .unwrap_err();
        assert_eq!(err.status, STATUS_REQUEST_TIMEOUT);
        drop(client);
    }

    // --- bounded write ---
}
