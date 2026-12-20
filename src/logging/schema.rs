use serde_json::{Map, Value};
use std::time::{SystemTime, UNIX_EPOCH};
use time::OffsetDateTime;
use time::format_description::FormatItem;

/// ログスキーマ版 (FR-L)。接続ログ / 動作ログの各行 `v` に出す。report が互換判定に使う
/// (`accepted_log_versions`)。スキーマ非互換の変更でのみ上げる。
pub const LOG_SCHEMA_VERSION: u32 = 1;

/// `timestamp` の固定幅 RFC 3339 フォーマット。
/// `YYYY-MM-DDTHH:MM:SS.mmmZ` (UTC, `Z`, ミリ秒 3 桁固定・末尾ゼロも出力)。well-known
/// `Rfc3339` は小数桁が可変になり得るため使わず、固定 3 桁をこのカスタム descriptor で保証する。
const TS_FORMAT: &[FormatItem] = time::macros::format_description!(
    "[year]-[month]-[day]T[hour]:[minute]:[second].[subsecond digits:3]Z"
);

/// epoch ミリ秒を `timestamp` 文字列 (RFC 3339 UTC・ミリ秒 3 桁固定) へ整形する。
/// `time` crate に暦変換を委ね、閏年 / 月境界 / 桁上がりの自前バグを排除する。テストは既知
/// epoch を渡して固定文字列を検証できる (`Date::now` 非依存)。
pub fn format_timestamp_ms(ms: i64) -> String {
    OffsetDateTime::from_unix_timestamp_nanos((ms as i128) * 1_000_000)
        .ok()
        .and_then(|dt| dt.format(&TS_FORMAT).ok())
        // 範囲外 epoch (通常は到達不能) は UNIX_EPOCH を返し、行を無効にしない。
        .unwrap_or_else(|| "1970-01-01T00:00:00.000Z".to_string())
}

/// 現在時刻の `timestamp` 文字列 (RFC 3339 UTC・ミリ秒 3 桁固定)。
pub(super) fn now_timestamp() -> String {
    format_timestamp_ms(now_millis() as i64)
}

/// RFC 3339 文字列を **lenient に** parse して UTC epoch ミリ秒へ正規化する。
/// report が接続ログ `timestamp` を読むときに使う。`Z` / 数値オフセット (`+09:00`)・小数 0〜9 桁を
/// 許容し、内部で UTC epoch ms へ揃える (自身の出力は固定 3 桁 `Z` だが手編集・外部混入に頑健)。
/// RFC 3339 として解釈できないものは `None` (呼び出し側が skip する)。
pub fn parse_timestamp_to_ms(s: &str) -> Option<i64> {
    use time::format_description::well_known::Rfc3339;
    let dt = OffsetDateTime::parse(s, &Rfc3339).ok()?;
    Some((dt.unix_timestamp_nanos() / 1_000_000) as i64)
}

/// 接続結果。`Closed` は CONNECT トンネル確立 (200 送信) 後に peer の reset/abort で終了した
/// 接続で、失敗 (`Error`) と区別し集計・色分けでは正常系として扱う (ADR-0009)。
///
/// 宣言順は表示順 (「正常 → 意図した拒否 → 意図しない失敗」) に合わせてある。この順に依存する
/// 処理は無い (`Ord` も serde の derive も持たず、直列化は `as_str` の固定文字列) が、UI 側の
/// 並び (SPEC FR-D4 ③ / FR-R3) を型定義から読み取れるようにするため揃えている。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Ok,
    Closed,
    Rejected,
    Error,
}

impl Outcome {
    pub fn as_str(self) -> &'static str {
        match self {
            Outcome::Ok => "ok",
            Outcome::Closed => "closed",
            Outcome::Rejected => "rejected",
            Outcome::Error => "error",
        }
    }
}

/// `outcome="closed"` 専用の終了分類 (ADR-0009)。`Reason` の部分集合を型で切り出し、
/// 「closed は必ず reset/abort 系 reason を持つ」を構築側 (`ConnFault::closed`) で構造的に
/// 保証する (`ProxyError` が `Ok` を表現不能にするのと同じ方針)。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClosedReason {
    /// client 側 I/O の `ConnectionReset`。
    ClientReset,
    /// client 側 I/O の `ConnectionAborted`。
    ClientAborted,
    /// upstream 側 I/O の `ConnectionReset` / `ConnectionAborted`。
    UpstreamReset,
}

impl ClosedReason {
    /// 接続ログ `reason` へ射影する。
    pub fn reason(self) -> Reason {
        match self {
            ClosedReason::ClientReset => Reason::ClientReset,
            ClosedReason::ClientAborted => Reason::ClientAborted,
            ClosedReason::UpstreamReset => Reason::UpstreamReset,
        }
    }

    /// `relay.closed` event の `end_reason` と接続ログ `reason` 兼用の安定文字列。
    pub fn as_str(self) -> &'static str {
        self.reason().as_str()
    }
}

/// `reason=dns_error` の詳細分類。`reason` と同様に**発生源が直接持つ** (文字列推測
/// しない)。接続ログの `dns_error_kind` 列 (DNS 失敗以外は `null`) に出す。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DnsErrorKind {
    /// 否定応答 (NXDOMAIN 等。Windows `WSAHOST_NOT_FOUND`)。
    HostNotFound,
    /// `dns_timeout_ms` 超過。
    Timeout,
    /// 解決は成功したが接続候補が空。
    NoAddress,
    /// その他の resolver 失敗。
    ResolverError,
}

impl DnsErrorKind {
    /// 接続ログ `dns_error_kind` の安定文字列 (集計キー。変更非互換)。
    pub fn as_str(self) -> &'static str {
        match self {
            DnsErrorKind::HostNotFound => "host_not_found",
            DnsErrorKind::Timeout => "timeout",
            DnsErrorKind::NoAddress => "no_address",
            DnsErrorKind::ResolverError => "resolver_error",
        }
    }
}

/// 接続のメソッド種別 (FR-L)。`CONNECT` / `HTTP` / `SOCKS5` / `UNKNOWN` に留める。
/// `Socks5` は SOCKS5 CONNECT 受け口 (FR-P9)。request line 未到達経路 (接続元フィルタ拒否・
/// max_connections 上限拒否・header timeout・プロトコル判定前の切断) は `Unknown` とする。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnMethod {
    Connect,
    Http,
    Socks5,
    Unknown,
}

impl ConnMethod {
    pub fn as_str(self) -> &'static str {
        match self {
            ConnMethod::Connect => "CONNECT",
            ConnMethod::Http => "HTTP",
            ConnMethod::Socks5 => "SOCKS5",
            ConnMethod::Unknown => "UNKNOWN",
        }
    }
}

/// 失敗 / 拒否理由の安定 enum。集計・フィルタ用。
/// **エラー / 拒否を生成する箇所が直接持つ** (`error` 文字列からの推測はしない)。人間可読の
/// 詳細は `ConnLog::error` に残し、集計はこの `reason` で行う。`outcome=ok` のとき `reason=None`。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reason {
    /// 許可外接続元 (CIDR / loopback)。
    ClientFiltered,
    /// IPv6 接続元。
    Ipv6Rejected,
    /// max_connections 上限。
    Overload,
    /// header 読取の**タイムアウト系** (総 deadline 超過 / per-read 沈黙 / 受信前 close。status 408)。
    HeaderTimeout,
    /// ヘッダサイズが `max_header_bytes` 上限を超過 (status 400)。timeout とは別の拒否理由として
    /// 集計できるよう独立変種にする (slowloris=408 と巨大ヘッダ=400 を `reason` で切り分ける)。
    HeaderTooLarge,
    /// ヘッダ読取中のソケット I/O 失敗 (status 400)。timeout / サイズ超過とは別の障害として分離する。
    HeaderReadError,
    /// request 行 / ヘッダ解析失敗 (不正 Host / Content-Length / Transfer-Encoding 等)。
    RequestParseError,
    /// 非対応スキーム / 非対応 HTTP 機能 (Upgrade / HTTP2 / Expect 等)。
    SchemeUnsupported,
    /// SOCKS5 の方針拒否 (FR-P9): 認証必須クライアント / BIND / UDP ASSOCIATE。HTTP 側の
    /// `scheme_unsupported` と分けて集計できるよう独立変種にする (プロトコル不正の切り詰め /
    /// 不正 ATYP 等は `request_parse_error`)。
    SocksUnsupported,
    /// 内部宛先拒否 (private range / 許可外ポート)。
    InternalDestDenied,
    /// DNS 解決失敗 / timeout。詳細分類 (`DnsErrorKind`) を発生源が直接持ち、接続ログの
    /// `dns_error_kind` 列に出す。`as_str` (集計キー) は分類によらず `dns_error`。
    DnsError(DnsErrorKind),
    /// upstream 接続失敗 / timeout / request 送信失敗。request head/body の upstream 書込が
    /// **graceful shutdown で中断**された場合は到達性の信号ではないため `RelayError` に分ける。
    UpstreamUnreachable,
    /// CONNECT 200 応答 / SOCKS5 成功 REP の送信失敗。`status` は status line 到達で判定する
    /// (200 の status line 送信後に残り書込が打ち切られた場合は status=200・未達は null)。
    ConnectResponseFailed,
    /// HTTP body サイズ超過。
    BodyTooLarge,
    /// 中継経路の失敗。応答開始後の転送失敗 (200 / 応答開始後) に加え、graceful shutdown 中断
    /// (応答待ち中・リクエスト head/body の upstream 書込中) と応答 head の client 書込失敗
    /// (応答開始前だが中継経路の失敗) を含む。shutdown 中断は upstream 到達性の信号ではない
    /// (運用停止) ため `upstream_unreachable` と分けてここへ集約する (FR-L1 の relay_error 注記)。
    RelayError,
    /// 応答開始前のクライアント側リクエストボディ読取失敗 (idle timeout / 受信中 close / I/O)。
    /// upstream 障害 (UpstreamUnreachable) や応答開始後の中継 (RelayError) と分けて集計するため
    /// 独立変種にする (client 切断 vs upstream 到達不可を report で弁別できる)。
    ClientReadError,
    /// `outcome="closed"` 専用: CONNECT トンネル確立後の client 側 `ConnectionReset`。
    /// 構築は `ClosedReason` 経由に限る (closed ⟺ reset/abort 系 reason を `ConnLog::new` が検査)。
    ClientReset,
    /// `outcome="closed"` 専用: CONNECT トンネル確立後の client 側 `ConnectionAborted`。
    ClientAborted,
    /// `outcome="closed"` 専用: CONNECT トンネル確立後の upstream 側 reset/abort。
    UpstreamReset,
}

impl Reason {
    /// 接続ログ `reason` フィールドの安定文字列。report の集計キーになる (変更非互換)。
    pub fn as_str(self) -> &'static str {
        match self {
            Reason::ClientFiltered => "client_filtered",
            Reason::Ipv6Rejected => "ipv6_rejected",
            Reason::Overload => "overload",
            Reason::HeaderTimeout => "header_timeout",
            Reason::HeaderTooLarge => "header_too_large",
            Reason::HeaderReadError => "header_read_error",
            Reason::RequestParseError => "request_parse_error",
            Reason::SchemeUnsupported => "scheme_unsupported",
            Reason::SocksUnsupported => "socks_unsupported",
            Reason::InternalDestDenied => "internal_dest_denied",
            Reason::DnsError(_) => "dns_error",
            Reason::UpstreamUnreachable => "upstream_unreachable",
            Reason::ConnectResponseFailed => "connect_response_failed",
            Reason::BodyTooLarge => "body_too_large",
            Reason::RelayError => "relay_error",
            Reason::ClientReadError => "client_read_error",
            Reason::ClientReset => "client_reset",
            Reason::ClientAborted => "client_aborted",
            Reason::UpstreamReset => "upstream_reset",
        }
    }

    /// `dns_error_kind` 列の値。`DnsError` 以外は `None` (= `null` 出力)。
    pub fn dns_error_kind(self) -> Option<DnsErrorKind> {
        match self {
            Reason::DnsError(kind) => Some(kind),
            _ => None,
        }
    }
}

/// 1 接続分の接続ログレコード (FR-L1)。`type="connection"` で出力する。
///
/// スキーマ: `v` / `timestamp` / `type` / `conn_id` / `client` / `method` / `dest` /
/// `ua` / `outcome` / `status` / `reason` / `bytes_up` / `bytes_down` / `duration_ms` /
/// `error` / `dns_error_kind` / `src_process`。`status` は client へ write した最終 HTTP
/// ステータス (送信前断 / 未送出は `None`)。
/// `reason` は失敗理由の安定 enum (`ok` は `None`)。`error` は人間可読の詳細 (`ok` は `None` →
/// `null`)。`ua` は要求 `User-Agent` (欠落・head 未受信は `"-"`、256 文字上限。Part B)。
/// `src_process` はホスト発接続の接続元プロセス名 (best-effort。非ホスト発・取得不能は
/// `None` → `null`)。`push_json_escaped` で安全化するためログ行インジェクションは起きない。
///
/// フィールドは非公開にし、唯一のコンストラクタ `ConnLog::new` を構築の choke point にする。
/// これにより `outcome=Ok ⟺ reason=None` の不変条件 (new の `assert!`・release 含む) を
/// crate 内のリテラル迂回でも破れなくする。整形する `conn()` は同一モジュールなので非公開
/// フィールドを読める。
#[derive(Debug)]
pub struct ConnLog {
    pub(super) conn_id: u64,
    pub(super) client: String,
    pub(super) method: ConnMethod,
    pub(super) dest: String,
    pub(super) ua: String,
    /// 接続結果。`as_str()` で安定文字列へ整形する。`outcome=Ok` なら `reason=None`。
    pub(super) outcome: Outcome,
    /// client へ write した (write しようとした) 最終 HTTP ステータス。送信前断 / 未送出は `None`。
    pub(super) status: Option<u16>,
    /// 失敗 / 拒否理由の安定 enum。`ok` は `None`。
    pub(super) reason: Option<Reason>,
    pub(super) bytes_up: u64,
    pub(super) bytes_down: u64,
    pub(super) duration_ms: u128,
    pub(super) error: Option<String>,
    /// 接続元プロセス名。ホスト発 (peer が自ホストアドレス) の接続のみ `srcproc` が
    /// best-effort で解決する (WSL ゲスト発・即 RST でテーブルから消えた等は `None`)。
    pub(super) src_process: Option<String>,
}

impl ConnLog {
    /// 接続レコードを組む唯一のコンストラクタ。`outcome=Ok ⟺ reason=None` の不変条件を release を
    /// 含む全ビルドで検査し、全構築経路 (proxy::ConnContext の finish_ok / finish_fault) が単一地点で
    /// この不変条件を継承するようにする。型 (`Option<Reason>`) では表現可能だが不正な「ok + reason」
    /// 「error + reason 欠落」を、構築の choke point で loud に弾く。
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        conn_id: u64,
        client: String,
        method: ConnMethod,
        dest: String,
        ua: String,
        outcome: Outcome,
        status: Option<u16>,
        reason: Option<Reason>,
        bytes_up: u64,
        bytes_down: u64,
        duration_ms: u128,
        error: Option<String>,
        src_process: Option<String>,
    ) -> Self {
        // release を含む全ビルドで検査する (`assert!`)。不変違反は構築側のプログラミングミスで
        // 入力では起き得ず、release で黙って矛盾レコードを出すより loud に弾く方が監査ログの
        // 信頼性が高い。呼出は接続ごとの spawn タスク内なので失敗しても当該接続のみ abort し
        // プロキシ本体は生存する (panic=unwind)。
        assert_eq!(
            matches!(outcome, Outcome::Ok),
            reason.is_none(),
            "ConnLog 不変条件違反: outcome=Ok ⟺ reason=None (outcome={outcome:?}, reason={reason:?})"
        );
        // closed ⟺ reset/abort 系 reason (ADR-0009)。`ClosedReason` 経由の構築なら
        // 構造的に成立するが、リテラル迂回 (error + client_reset 等) もここで弾く。
        assert_eq!(
            matches!(outcome, Outcome::Closed),
            matches!(
                reason,
                Some(Reason::ClientReset | Reason::ClientAborted | Reason::UpstreamReset)
            ),
            "ConnLog 不変条件違反: outcome=Closed ⟺ reason=client_reset/client_aborted/upstream_reset (outcome={outcome:?}, reason={reason:?})"
        );
        ConnLog {
            conn_id,
            client,
            method,
            dest,
            ua,
            outcome,
            status,
            reason,
            bytes_up,
            bytes_down,
            duration_ms,
            error,
            src_process,
        }
    }
}

/// 動作ログの粒度 (FR-C)。`off` でも致命診断 (always-on) は event sink へ書く。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EventLogLevel {
    /// 通常の event ストリームを止める。早期診断と always-on 致命診断は残る。
    Off,
    /// 起動/停止/設定/listener/致命・警告イベントのみ (既定)。
    Info,
    /// 接続ごとの段階イベント (DNS/upstream/relay/HTTP 転送段階など) も出す。
    Debug,
}

impl EventLogLevel {
    /// 設定文字列をパースする。未知値は `None` (呼び出し側が既定 Info + 警告で扱う)。
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "off" => Some(EventLogLevel::Off),
            "info" => Some(EventLogLevel::Info),
            "debug" => Some(EventLogLevel::Debug),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            EventLogLevel::Off => "off",
            EventLogLevel::Info => "info",
            EventLogLevel::Debug => "debug",
        }
    }

    fn rank(self) -> u8 {
        match self {
            EventLogLevel::Off => 0,
            EventLogLevel::Info => 1,
            EventLogLevel::Debug => 2,
        }
    }

    /// 設定レベル (`self`) でイベントレベル (`event_level`) を出力すべきか。
    /// `Off` (0) はどのイベント (Info=1/Debug=2) も許可しない。always-on は別途迂回する。
    pub fn allows(self, event_level: EventLogLevel) -> bool {
        self.rank() >= event_level.rank()
    }

    /// `AtomicU8` 保持用エンコード (reconfigure 中も即時更新する)。
    pub(super) fn to_u8(self) -> u8 {
        self.rank()
    }

    pub(super) fn from_u8(v: u8) -> Self {
        match v {
            0 => EventLogLevel::Off,
            2 => EventLogLevel::Debug,
            _ => EventLogLevel::Info,
        }
    }
}

/// 動作ログの `fields` (判定根拠など)。`serde_json::Map` を包む薄い newtype。
/// 配列・null・ネストを安全に扱うため手書きせず `serde_json` で直列化する。
#[derive(Debug, Default)]
pub struct EventFields(pub(super) Map<String, Value>);

impl EventFields {
    pub fn new() -> Self {
        EventFields(Map::new())
    }

    /// フィールドを 1 つ足す (builder)。`Value` への変換は `serde_json` の `From` 群に委ねる
    /// (&str / String / u64 / bool / Vec<T: Into<Value>> など)。
    pub fn with(mut self, key: &str, value: impl Into<Value>) -> Self {
        self.0.insert(key.to_string(), value.into());
        self
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// キーの値を読む (組み立て結果の検証用。dnsdiag のテスト等)。
    pub fn get(&self, key: &str) -> Option<&Value> {
        self.0.get(key)
    }
}

fn now_millis() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

pub(super) fn write_kv_num(out: &mut String, key: &str, val: u128) {
    out.push('"');
    out.push_str(key);
    out.push_str("\":");
    out.push_str(&val.to_string());
}

pub(super) fn write_kv_str(out: &mut String, key: &str, val: &str) {
    out.push('"');
    out.push_str(key);
    out.push_str("\":\"");
    push_json_escaped(out, val);
    out.push('"');
}

/// `"key":null` を書く (矩形スキーマで未確定値を明示する)。
pub(super) fn write_kv_null(out: &mut String, key: &str) {
    out.push('"');
    out.push_str(key);
    out.push_str("\":null");
}

/// JSON 文字列値のエスケープ。制御文字・引用符・バックスラッシュを処理する。
fn push_json_escaped(out: &mut String, s: &str) {
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                out.push_str(&format!("\\u{:04x}", c as u32));
            }
            c => out.push(c),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[should_panic(expected = "ConnLog 不変条件違反")]
    fn conn_log_new_rejects_ok_with_reason() {
        // outcome=Ok なのに reason=Some は表現可能だが不正 → debug ビルドで弾く。
        let _ = ConnLog::new(
            1,
            "127.0.0.1:5000".into(),
            ConnMethod::Connect,
            "h:443".into(),
            "-".into(),
            Outcome::Ok,
            Some(200),
            Some(Reason::RelayError),
            0,
            0,
            0,
            None,
            None,
        );
    }

    #[test]
    #[should_panic(expected = "ConnLog 不変条件違反")]
    fn conn_log_new_rejects_error_without_reason() {
        // outcome=Error なのに reason=None も不正 (集計キーが欠ける) → 弾く。
        let _ = ConnLog::new(
            1,
            "127.0.0.1:5000".into(),
            ConnMethod::Http,
            "h:80".into(),
            "-".into(),
            Outcome::Error,
            None,
            None,
            0,
            0,
            0,
            Some("x".into()),
            None,
        );
    }

    #[test]
    fn escapes_json_special_chars() {
        let mut s = String::new();
        push_json_escaped(&mut s, "a\"b\\c\nd\te");
        assert_eq!(s, "a\\\"b\\\\c\\nd\\te");
    }

    #[test]
    fn escapes_control_chars() {
        let mut s = String::new();
        push_json_escaped(&mut s, "\u{0001}");
        assert_eq!(s, "\\u0001");
    }

    #[test]
    fn event_log_level_parses_and_defaults() {
        assert_eq!(EventLogLevel::parse("off"), Some(EventLogLevel::Off));
        assert_eq!(EventLogLevel::parse("INFO"), Some(EventLogLevel::Info));
        assert_eq!(EventLogLevel::parse(" debug "), Some(EventLogLevel::Debug));
        assert_eq!(EventLogLevel::parse("verbose"), None);
    }

    #[test]
    fn event_level_filtering_order() {
        // off は何も許可しない。info は info のみ、debug は info+debug。
        assert!(!EventLogLevel::Off.allows(EventLogLevel::Info));
        assert!(!EventLogLevel::Off.allows(EventLogLevel::Debug));
        assert!(EventLogLevel::Info.allows(EventLogLevel::Info));
        assert!(!EventLogLevel::Info.allows(EventLogLevel::Debug));
        assert!(EventLogLevel::Debug.allows(EventLogLevel::Info));
        assert!(EventLogLevel::Debug.allows(EventLogLevel::Debug));
    }

    #[test]
    fn timestamp_is_fixed_width_rfc3339_utc() {
        // 既知 epoch を固定文字列へ整形できる (time のカスタム descriptor が 3 桁固定を保証)。
        // 2026-06-28T12:34:56.123Z = 1782650096123 ms。
        assert_eq!(
            format_timestamp_ms(1_782_650_096_123),
            "2026-06-28T12:34:56.123Z"
        );
        // 末尾ゼロも省略しない。
        assert_eq!(format_timestamp_ms(0), "1970-01-01T00:00:00.000Z");
        assert_eq!(
            format_timestamp_ms(1_000),
            "1970-01-01T00:00:01.000Z",
            "ミリ秒 3 桁固定 (.000 も出す)"
        );
        // 閏年 2 月末の桁上がり (2024-02-29T23:59:59.999Z = 1709251199999)。
        assert_eq!(
            format_timestamp_ms(1_709_251_199_999),
            "2024-02-29T23:59:59.999Z"
        );
    }

    #[test]
    fn parse_timestamp_lenient_and_roundtrip() {
        // Z / 数値オフセット / 小数 0..9 桁を許容し UTC epoch ms へ正規化する。
        let z = parse_timestamp_to_ms("2026-06-28T12:34:56.123Z").unwrap();
        let off = parse_timestamp_to_ms("2026-06-28T21:34:56.123+09:00").unwrap();
        assert_eq!(z, off, "+09:00 は同時刻の UTC(Z) と一致する");
        // 小数桁数の違い (0/1/6/9 桁) を許容する。
        assert!(parse_timestamp_to_ms("2026-06-28T12:34:56Z").is_some());
        assert!(parse_timestamp_to_ms("2026-06-28T12:34:56.1Z").is_some());
        assert!(parse_timestamp_to_ms("2026-06-28T12:34:56.123456Z").is_some());
        assert!(parse_timestamp_to_ms("2026-06-28T12:34:56.123456789Z").is_some());
        // RFC 3339 として解釈不能は None (呼び出し側が skip)。
        assert!(parse_timestamp_to_ms("oops").is_none());
        assert!(parse_timestamp_to_ms("2026-06-28 12:34:56").is_none());
        // format → parse の往復で ms が保存される (固定 3 桁 Z 出力との整合)。
        let ms: i64 = 1_751_111_696_123;
        assert_eq!(parse_timestamp_to_ms(&format_timestamp_ms(ms)), Some(ms));
    }

    #[test]
    fn reason_as_str_keys_are_stable() {
        // FR-L1: `reason` の安定文字列は report の集計キー (変更非互換)。全 variant の文字列を
        // ここで固定し、誤った rename / 追加時の文字列ミスを loud に弾く。新 variant 追加時は
        // この表に 1 行足すこと (網羅性は match の exhaustiveness が別途強制する)。
        let pairs = [
            (Reason::ClientFiltered, "client_filtered"),
            (Reason::Ipv6Rejected, "ipv6_rejected"),
            (Reason::Overload, "overload"),
            (Reason::HeaderTimeout, "header_timeout"),
            (Reason::HeaderTooLarge, "header_too_large"),
            (Reason::HeaderReadError, "header_read_error"),
            (Reason::RequestParseError, "request_parse_error"),
            (Reason::SchemeUnsupported, "scheme_unsupported"),
            (Reason::InternalDestDenied, "internal_dest_denied"),
            (Reason::DnsError(DnsErrorKind::ResolverError), "dns_error"),
            (Reason::UpstreamUnreachable, "upstream_unreachable"),
            (Reason::ConnectResponseFailed, "connect_response_failed"),
            (Reason::BodyTooLarge, "body_too_large"),
            (Reason::RelayError, "relay_error"),
            (Reason::ClientReadError, "client_read_error"),
            (Reason::ClientReset, "client_reset"),
            (Reason::ClientAborted, "client_aborted"),
            (Reason::UpstreamReset, "upstream_reset"),
        ];
        for (reason, expected) in pairs {
            assert_eq!(reason.as_str(), expected, "{reason:?} の安定キー");
        }
    }

    #[test]
    fn dns_error_kind_keys_are_stable() {
        // `dns_error_kind` の安定文字列も集計キー (変更非互換)。新 variant はここへ足す。
        let pairs = [
            (DnsErrorKind::HostNotFound, "host_not_found"),
            (DnsErrorKind::Timeout, "timeout"),
            (DnsErrorKind::NoAddress, "no_address"),
            (DnsErrorKind::ResolverError, "resolver_error"),
        ];
        for (kind, expected) in pairs {
            assert_eq!(kind.as_str(), expected, "{kind:?} の安定キー");
        }
        // Reason::DnsError だけが dns_error_kind を持つ。
        assert_eq!(
            Reason::DnsError(DnsErrorKind::Timeout).dns_error_kind(),
            Some(DnsErrorKind::Timeout)
        );
        assert_eq!(Reason::RelayError.dns_error_kind(), None);
    }

    #[test]
    fn closed_reason_projects_to_closed_only_reasons() {
        // ClosedReason → Reason の射影と安定キー。
        assert_eq!(ClosedReason::ClientReset.as_str(), "client_reset");
        assert_eq!(ClosedReason::ClientAborted.as_str(), "client_aborted");
        assert_eq!(ClosedReason::UpstreamReset.as_str(), "upstream_reset");
        assert_eq!(Outcome::Closed.as_str(), "closed");
    }

    #[test]
    #[should_panic(expected = "ConnLog 不変条件違反")]
    fn conn_log_new_rejects_closed_without_closed_reason() {
        // outcome=Closed なのに reason が reset/abort 系でないのは不正 → 弾く。
        let _ = ConnLog::new(
            1,
            "127.0.0.1:5000".into(),
            ConnMethod::Connect,
            "h:443".into(),
            "-".into(),
            Outcome::Closed,
            Some(200),
            Some(Reason::RelayError),
            0,
            0,
            0,
            Some("x".into()),
            None,
        );
    }

    #[test]
    #[should_panic(expected = "ConnLog 不変条件違反")]
    fn conn_log_new_rejects_error_with_closed_reason() {
        // 逆方向: outcome=Error に closed 専用 reason を積むリテラル迂回も弾く。
        let _ = ConnLog::new(
            1,
            "127.0.0.1:5000".into(),
            ConnMethod::Connect,
            "h:443".into(),
            "-".into(),
            Outcome::Error,
            Some(200),
            Some(Reason::ClientReset),
            0,
            0,
            0,
            Some("x".into()),
            None,
        );
    }

    #[test]
    fn format_timestamp_ms_out_of_range_falls_back_to_epoch() {
        // from_unix_timestamp_nanos が Err になる範囲外 epoch でも panic / 空にせず、行を
        // 無効にしない既定文字列へ縮退する (通常到達不能の防御分岐)。
        assert_eq!(format_timestamp_ms(i64::MAX), "1970-01-01T00:00:00.000Z");
        assert_eq!(format_timestamp_ms(i64::MIN), "1970-01-01T00:00:00.000Z");
    }
}
