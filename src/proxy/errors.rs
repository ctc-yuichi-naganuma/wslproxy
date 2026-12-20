use super::*;

/// `ProxyError` が表す失敗種別。`ProxyError` は **常に失敗** (`Outcome::Ok` を取り得ない) ことを
/// 型で保証するため、3 値 `Outcome` ではなく 2 値で保持する (型と実態を一致させ、Ok を表現不能に
/// する。`RotationPolicy` と同じく不正状態を型で閉じる方針)。接続ログ充填時に `outcome()` で
/// 3 値 `Outcome` へ射影する。
#[derive(Debug, Clone, Copy)]
enum FailureKind {
    Rejected,
    Error,
}

impl FailureKind {
    fn outcome(self) -> Outcome {
        match self {
            FailureKind::Rejected => Outcome::Rejected,
            FailureKind::Error => Outcome::Error,
        }
    }
}

/// リクエスト処理中に確定する HTTP エラー。状態コードと失敗種別を持つ (常に失敗)。
///
/// `dest` は宛先 host:port が確定できた拒否でのみ `Some` になり、接続ログの `dest`
/// 充填に使う (Part A)。`rejected` / `error` は `None` 初期化で、宛先未確定経路は従来
/// どおり `dest="-"` を維持する。記録粒度は host:port まで (path/query は載せない。SEC)。
#[derive(Debug)]
pub(crate) struct ProxyError {
    pub status: &'static str,
    /// 失敗種別 (Rejected / Error)。非公開にし `rejected()` / `error()` を唯一の構築入口とする
    /// (Ok を型で表現不能にする)。接続ログ `outcome` は `outcome()` で射影する。
    kind: FailureKind,
    /// 失敗 / 拒否理由の安定 enum。**発生源が直接持つ** (文字列推測しない)。接続ログ
    /// `reason` に充てる。
    pub reason: Reason,
    pub message: String,
    pub dest: Option<String>,
}

impl ProxyError {
    /// 接続ログ `outcome` に充てる 3 値 `Outcome` を返す (常に `Rejected` か `Error`)。
    pub fn outcome(&self) -> Outcome {
        self.kind.outcome()
    }

    pub fn rejected(status: &'static str, reason: Reason, message: impl Into<String>) -> Self {
        ProxyError {
            status,
            kind: FailureKind::Rejected,
            reason,
            message: message.into(),
            dest: None,
        }
    }
    pub fn error(status: &'static str, reason: Reason, message: impl Into<String>) -> Self {
        ProxyError {
            status,
            kind: FailureKind::Error,
            reason,
            message: message.into(),
            dest: None,
        }
    }

    /// 宛先 host:port が判明した拒否で `dest` を載せる (Part A)。記録粒度は host:port
    /// まで (呼び出し側が path/query を含めない host:port のみを渡す。SEC)。
    pub fn with_dest(mut self, dest: impl Into<String>) -> Self {
        self.dest = Some(dest.into());
        self
    }
}

/// HTTP ステータス行文字列 (`"404 Not Found"` 等) の先頭数値コードを取り出す。接続ログ
/// `status` (client へ write したコード) に充てる。先頭が数値でなければ 0。
pub(crate) fn status_code(status: &str) -> u16 {
    status
        .split_whitespace()
        .next()
        .and_then(|s| s.parse().ok())
        .unwrap_or(0)
}

/// 応答バッファ `data` (先頭が status line) のうち `sent` バイトを送信できたとき、client が
/// status line を受領済みとみなせるかを判定する (`status` は「client へ
/// status line を write できたか」で決まる)。status line の終端 (最初の CRLF) まで送信できて
/// いれば true。write 全体の成否ではなく status line 到達で判定することで、部分送信後の
/// timeout / shutdown / I/O 失敗でも送信済みステータスを接続ログへ正しく残す。
pub(crate) fn status_line_sent(data: &[u8], sent: u64) -> bool {
    match data.windows(2).position(|w| w == b"\r\n") {
        Some(p) => sent >= (p + 2) as u64,
        None => false,
    }
}

/// `status` 行を client へ write し、status line の終端まで送信できたときだけそのコードを返す
/// ([`status_line_sent`])。status line 未達 (write 前切断 / 途中打ち切り) は `None`。
pub(crate) async fn write_status_logged<W>(
    stream: &mut W,
    status: &'static str,
    write_timeout: Duration,
    shutdown: &mut watch::Receiver<bool>,
) -> Option<u16>
where
    W: AsyncWriteExt + Unpin,
{
    let (sent, _res) = write_status(stream, status, write_timeout, shutdown).await;
    status_line_sent(format!("HTTP/1.1 {status}\r\n").as_bytes(), sent).then(|| status_code(status))
}

pub(crate) const STATUS_BAD_REQUEST: &str = "400 Bad Request";
pub(crate) const STATUS_REQUEST_TIMEOUT: &str = "408 Request Timeout";
pub(crate) const STATUS_FORBIDDEN: &str = "403 Forbidden";
pub(crate) const STATUS_NOT_IMPLEMENTED: &str = "501 Not Implemented";
pub(crate) const STATUS_EXPECTATION_FAILED: &str = "417 Expectation Failed";
pub(crate) const STATUS_PAYLOAD_TOO_LARGE: &str = "413 Payload Too Large";
pub(crate) const STATUS_BAD_GATEWAY: &str = "502 Bad Gateway";
pub(crate) const STATUS_GATEWAY_TIMEOUT: &str = "504 Gateway Timeout";

/// HTTP エラー/拒否応答を client へ write する。中継・応答の書き込みは `write_timeout_ms` と
/// shutdown に競合させる (NFR-5。詰まった client にプロキシが引きずられない)。戻り値は
/// (実送信バイト数, 終了理由) で、部分送信でも status line 到達を判定できる。
pub(crate) async fn write_status<W>(
    stream: &mut W,
    status: &str,
    write_timeout: Duration,
    shutdown: &mut watch::Receiver<bool>,
) -> (u64, BoundedWrite)
where
    W: AsyncWriteExt + Unpin,
{
    let body = format!("HTTP/1.1 {status}\r\nConnection: close\r\nContent-Length: 0\r\n\r\n");
    write_all_bounded(stream, body.as_bytes(), write_timeout, shutdown).await
}
