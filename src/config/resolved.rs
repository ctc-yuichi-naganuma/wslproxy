use crate::autodetect;
use crate::cidr::Cidr;
use crate::logging::{EventLogLevel, RotationPolicy};
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::time::Duration;

use super::auto::{AutoOutcome, resolve_auto_netparams};
use super::file::FileConfig;
use super::validation::{
    absolutize_log_dir, parse_cidrs, parse_listen_addr, resolve_min1_usize, resolve_timeout_ms,
};

/// 確定したネットワークモード。`auto` は判定後に NAT / Mirrored へ落ちる。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NetworkMode {
    Nat,
    Mirrored,
}

/// ネットワーク依存パラメータ。auto では再判定で差し替わりうる。
#[derive(Debug, Clone)]
pub struct NetParams {
    pub network_mode: NetworkMode,
    pub listen_addr: Ipv4Addr,
    /// 接続元許可 CIDR (loopback 許可は `127.0.0.0/8` として畳み込み済み)。
    pub allow_cidrs: Vec<Cidr>,
}

impl NetParams {
    /// 接続元 IPv4 が許可されているか (SEC-3)。
    pub fn client_allowed(&self, addr: Ipv4Addr) -> bool {
        self.allow_cidrs.iter().any(|c| c.contains(addr))
    }

    /// ログ用に allow_cidrs を文字列化する。
    pub fn allow_cidrs_str(&self) -> String {
        self.allow_cidrs
            .iter()
            .map(|c| c.to_string())
            .collect::<Vec<_>>()
            .join(",")
    }
}

/// ネットワークパラメータの供給元。
#[derive(Debug, Clone)]
pub enum NetSource {
    /// nat / mirrored を明示。起動時に確定し、固定 (監視・再判定しない)。
    Fixed(NetParams),
    /// auto。`.wslconfig` を判定源に起動時/再判定時に算出する。
    /// 明示上書き (CLI/TOML) は検出値より優先する。
    Auto {
        explicit_listen_addr: Option<Ipv4Addr>,
        explicit_allow_cidr: Option<Cidr>,
        wslconfig_path: Option<PathBuf>,
    },
}

/// CLI による上書き。`None` は「指定なし」を意味し、TOML/既定が使われる。
#[derive(Debug, Default, Clone)]
pub struct CliOverrides {
    pub network_mode: Option<String>,
    pub listen_addr: Option<String>,
    pub port: Option<u16>,
    pub allow_cidr: Option<String>,
    /// CLI `--log-dir` (FR-L)。ログ出力先フォルダ。
    pub log_dir: Option<String>,
    /// CLI `--event-log-level` (FR-L)。動作ログの粒度 (off/info/debug)。
    pub event_log_level: Option<String>,
    /// CLI `--wslconfig-path` (FR-C10 ①)。auto の `.wslconfig` 参照先。
    pub wslconfig_path: Option<String>,
}

/// 設定値の由来 (FR-A13)。`status` の設定パラメータ表で
/// 各値が「config 由来か既定か、CLI 上書きか、auto 実行時決定か、不正値の補正か」を示す。
/// serde 直列化では snake_case バリアント名 (`cli` / `file` / ...) で載る
/// (旧 wire の数値コード `wire_code` は撤去した)。
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ValueSource {
    /// CLI フラグで上書き (最優先, FR-C3)。
    Cli,
    /// 設定ファイル (TOML) の値を採用。
    File,
    /// ビルトイン既定値を採用 (config 未指定)。
    Default,
    /// auto モードで実行時に決定 (静的表では値を `(auto: 実行時に決定)` と表示)。
    Auto,
    /// config に値はあるが不正/範囲外で有効値へ補正 (補正先は既定値とは限らない)。
    Adjusted,
}

impl ValueSource {
    /// 表示用ラベル。
    pub fn label(self) -> &'static str {
        match self {
            ValueSource::Cli => "[CLI]",
            ValueSource::File => "[設定]",
            ValueSource::Default => "[既定]",
            ValueSource::Auto => "[自動検出]",
            ValueSource::Adjusted => "[補正]",
        }
    }
}

/// 解決済みパラメータ 1 行 (採用値 + 由来)。`name` は IPC 復元側でも使うため `String`。
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ResolvedParam {
    pub name: String,
    pub value: String,
    pub source: ValueSource,
}

/// 検証済みの最終設定。
#[derive(Debug, Clone)]
pub struct Config {
    /// ネットワークパラメータの供給元 (固定 or auto)。
    pub net: NetSource,
    pub port: u16,
    pub allow_dest_ports: Vec<u16>,
    pub reject_private_destinations: bool,
    pub allow_private_dest_cidrs: Vec<Cidr>,
    pub allow_private_dest_hosts: Vec<String>,
    pub connect_timeout_ms: u64,
    pub connect_attempt_total_timeout_ms: u64,
    /// 候補が 2 つ以上あるときの probe ラウンドの 1 試行上限 (NFR-8)。
    /// `connect_timeout_ms` 以下を保証する。
    pub connect_probe_timeout_ms: u64,
    /// DNS 名前解決 (`lookup_host`) の上限。
    pub dns_timeout_ms: u64,
    pub max_resolved_ips_to_try: usize,
    /// ヘッダ読み取りの per-read 沈黙検知タイムアウト。
    pub header_timeout_ms: u64,
    /// ヘッダ全体の総 deadline。`header_timeout_ms` 以上を保証する。
    pub header_total_timeout_ms: u64,
    pub connect_idle_timeout_ms: u64,
    /// v2 平文 HTTP のアイドル判定用。
    pub http_idle_timeout_ms: u64,
    /// 中継 / 応答の各 write の上限。
    pub write_timeout_ms: u64,
    pub shutdown_timeout_ms: u64,
    pub max_header_bytes: usize,
    /// v2 平文 HTTP のボディ上限 (NFR-7)。
    pub max_body_bytes: u64,
    pub max_connections: usize,
    /// ログ出力先フォルダ (FR-L)。`None` は層既定 (foreground=stdout /
    /// background=`%APPDATA%\wslproxy`)。相対指定は resolve 時に config ファイル dir 基準で
    /// 絶対化済みのため、ここには常に絶対パスが入る。フォルダ→conn/event フルパスの導出は
    /// `logging::effective_log_paths` が行う。
    pub log_dir: Option<PathBuf>,
    /// 動作ログの粒度 (FR-L)。
    pub event_log_level: EventLogLevel,
    /// ログのサイズローテーション方針 (FR-L4)。`logging` の sink へ build/reconfigure で渡す。
    pub rotation: RotationPolicy,
    /// auto の再判定・vEthernet 出現待ちのポーリング間隔 ms。
    pub auto_poll_interval_ms: u64,
    /// ハートビート `daemon.heartbeat` の間隔 (分)。`0` は無効。
    pub heartbeat_interval_min: u64,
    /// ライブトラフィック (FR-D) の有効化。既定 true (ON)。無効化は opt-out
    /// (`live_traffic = false`)。有効時のみ daemon が `127.0.0.1` 限定のミニ HTTP/SSE
    /// listener を上げる。
    pub live_traffic: bool,
    /// ライブトラフィック listener のポート (FR-D)。0 = ephemeral (既定。初回 bind の実ポートを
    /// daemon がプロセス寿命で記憶する, FR-D6)。
    pub live_traffic_port: u16,
    /// 起動時に出す警告メッセージ。
    pub warnings: Vec<String>,
    /// 各設定パラメータの採用値と由来 (FR-A13)。`status` の設定パラメータ表 (A) に使う。
    /// resolve 時に確定する静的 attribution。グループ順 (ネットワーク→フィルタ→
    /// タイムアウト→上限→ログ/auto) で push し表示順を安定させる。
    pub params: Vec<ResolvedParam>,
}

pub(super) const DEFAULT_PORT: u16 = 3128;

// --- タイムアウト系の既定値 (ms)。0/極小は既定へ丸める ---
const DEFAULT_CONNECT_TIMEOUT_MS: u64 = 10_000;
const DEFAULT_CONNECT_ATTEMPT_TOTAL_TIMEOUT_MS: u64 = 15_000;
const DEFAULT_CONNECT_PROBE_TIMEOUT_MS: u64 = 1_000;
const DEFAULT_DNS_TIMEOUT_MS: u64 = 5_000;
const DEFAULT_HEADER_TIMEOUT_MS: u64 = 5_000;
const DEFAULT_HEADER_TOTAL_TIMEOUT_MS: u64 = 10_000;
const DEFAULT_CONNECT_IDLE_TIMEOUT_MS: u64 = 1_800_000;
const DEFAULT_HTTP_IDLE_TIMEOUT_MS: u64 = 300_000;
const DEFAULT_WRITE_TIMEOUT_MS: u64 = 30_000;
const DEFAULT_SHUTDOWN_TIMEOUT_MS: u64 = 15_000;

/// サイズローテーションの既定閾値 (MiB) と既定保持世代数。既定はローテーション有効のため、
/// `log_rotation`/`log_max_*` 未指定時にこの値で回転する (`config.example.toml` の既定値と一致)。
const DEFAULT_LOG_MAX_SIZE_MB: u64 = 5;
const DEFAULT_LOG_MAX_FILES: usize = 2;
/// `log_max_files` の上限。回転は最大 `max` 回の rename と 1 回の削除を FileSink Mutex 保持中に行うため、
/// 誤設定 (`log_max_files = 1000000000` 等) で全ログ書込/プロキシ動作を長時間ストールさせないよう
/// fail-closed で弾く。1000 世代 × 既定 5MiB でも 5GiB 弱で実運用は十分に賄える。
const MAX_LOG_MAX_FILES: usize = 1000;

/// ハートビート `daemon.heartbeat` の既定間隔 (分)。info レベルのログ肥大を避けつつ
/// 「最後に生きていた時刻」の推定誤差を許容範囲に収める値。`0` は無効化。
pub const DEFAULT_HEARTBEAT_INTERVAL_MIN: u64 = 30;

/// auto のポーリング間隔の既定値。
const DEFAULT_AUTO_POLL_INTERVAL_MS: u64 = 5_000;
/// auto のポーリング間隔の下限。これ未満は既定へ丸める (PC 負荷対策)。
const MIN_AUTO_POLL_INTERVAL_MS: u64 = 1_000;
/// この値より長いポーリング間隔はモード切替の追従が遅れるため警告する。
const SLOW_AUTO_POLL_INTERVAL_MS: u64 = 60_000;

/// auto の net params 静的表示値 (実行時決定。実値は status (B) ブロックが示す)。
const AUTO_RUNTIME_VALUE: &str = "(auto: 実行時に決定)";

/// CLI 可否キーの由来: CLI 指定→`Cli`、TOML 指定→`File`、どちらも無し→`Default` (FR-C3)。
fn source_of(cli_set: bool, file_set: bool) -> ValueSource {
    if cli_set {
        ValueSource::Cli
    } else if file_set {
        ValueSource::File
    } else {
        ValueSource::Default
    }
}

/// CLI 上書きが効かないキーの由来: TOML 指定→`File`、無し→`Default`。
fn file_source(file_set: bool) -> ValueSource {
    if file_set {
        ValueSource::File
    } else {
        ValueSource::Default
    }
}

/// `ResolvedParam` を簡潔に作る。
fn rp(name: &str, value: impl Into<String>, source: ValueSource) -> ResolvedParam {
    ResolvedParam {
        name: name.to_string(),
        value: value.into(),
        source,
    }
}

/// 空リストの表示表記 (`status` / config 画面)。
const EMPTY_LIST_DISPLAY: &str = "(なし)";

/// 設定値の列を表示用にカンマ連結する。空なら `(なし)`。
///
/// ports / cidrs / hosts の 3 兄弟が同じ表記になるよう 1 関数へ寄せた。
/// `allow_dest_ports` は空を `Config::resolve` が起動失敗で弾くため実際には空にならないが、
/// 別実装にすると表記が割れるので同じ関数を通す。
fn join_display<T: std::fmt::Display>(items: &[T]) -> String {
    if items.is_empty() {
        return EMPTY_LIST_DISPLAY.to_string();
    }
    items
        .iter()
        .map(|v| v.to_string())
        .collect::<Vec<_>>()
        .join(",")
}

impl Config {
    /// `FileConfig` と `CliOverrides` を統合・検証して最終設定を作る。相対 `log_dir` の基準
    /// ディレクトリを持たない呼び出し (テスト等) 向けの薄いラッパ。相対 `log_dir` が指定されると
    /// 基準が無いため起動失敗する。実運用 (`ctl` / `app`) は config ファイル dir を渡せる
    /// [`Config::resolve_with_config_dir`] を使う。
    pub fn resolve(file: FileConfig, cli: CliOverrides) -> Result<Config, String> {
        Config::resolve_with_config_dir(file, cli, None)
    }

    /// `FileConfig` と `CliOverrides` を統合・検証する。`config_dir` は設定ファイルのある
    /// ディレクトリ (`FileConfig::load_or_search` の loaded path の親、既定値のみなら `None`)。
    /// 相対 `log_dir` はこの基準で絶対化する (config-file-first)。基準が無い (設定ファイル
    /// 不在) のに相対 `log_dir` が指定された場合は fail-closed で起動失敗する。
    pub fn resolve_with_config_dir(
        file: FileConfig,
        cli: CliOverrides,
        config_dir: Option<&Path>,
    ) -> Result<Config, String> {
        let mut warnings = Vec::new();

        // 旧 `[update]` テーブルは廃止 (自動更新機構は撤去済み。ADR-0001)。残っていても起動失敗させず
        // 無視し、削除を促す警告を 1 行出す (後方互換)。
        if file.update.is_some() {
            warnings.push(
                "[update] テーブルは廃止されました (自動更新機構は撤去済み)。値は無視します。\
                 設定ファイルから [update] セクションを削除してください"
                    .to_string(),
            );
        }

        // --- CLI 可否キーの由来を値の消費前に確定する (FR-C3) ---
        let network_mode_source =
            source_of(cli.network_mode.is_some(), file.network_mode.is_some());
        let listen_addr_source = source_of(cli.listen_addr.is_some(), file.listen_addr.is_some());
        let allow_cidr_source = source_of(cli.allow_cidr.is_some(), file.allow_cidr.is_some());
        let port_source = source_of(cli.port.is_some(), file.port.is_some());
        let log_dir_source = source_of(cli.log_dir.is_some(), file.log_dir.is_some());
        let wslconfig_path_source =
            source_of(cli.wslconfig_path.is_some(), file.wslconfig_path.is_some());
        let file_loopback = file.allow_loopback_clients;
        let allow_loopback_source = file_source(file_loopback.is_some());
        // wslconfig_path 表示値用に明示指定を退避する (auto 分岐が原本を消費するため)。
        let wslconfig_explicit = cli
            .wslconfig_path
            .clone()
            .or_else(|| file.wslconfig_path.clone());

        // 宛先フィルタ / 上限群の由来 (TOML-or-既定)。値の消費前に確定する。
        let allow_dest_ports_source = file_source(file.allow_dest_ports.is_some());
        let reject_private_source = file_source(file.reject_private_destinations.is_some());
        let allow_private_cidrs_source = file_source(file.allow_private_dest_cidrs.is_some());
        let allow_private_hosts_source = file_source(file.allow_private_dest_hosts.is_some());
        let max_header_bytes_source = file_source(file.max_header_bytes.is_some());
        let max_body_bytes_source = file_source(file.max_body_bytes.is_some());

        // --- network_mode (CLI > TOML)。未指定の既定は "auto" (FR-C6) ---
        let mode_raw = cli
            .network_mode
            .or(file.network_mode)
            .unwrap_or_else(|| "auto".to_string());

        let port = cli.port.or(file.port).unwrap_or(DEFAULT_PORT);
        if port == 0 {
            // port=0 は bind 時に OS 割当のエフェメラルポートになり、WSL が固定
            // エンドポイント (:3128 等) を指す前提が無言で壊れる。fail-closed で拒否する。
            return Err("port に 0 は使えません (固定ポートを指定してください)".to_string());
        }
        let listen_addr_raw = cli.listen_addr.or(file.listen_addr);
        let allow_cidr_raw = cli.allow_cidr.or(file.allow_cidr);
        // ログ出力先フォルダ (CLI > TOML > 層既定)。相対指定は config ファイル dir 基準で
        // 絶対化する (config-file-first)。基準が無い (設定ファイル不在) のに相対指定なら起動失敗。
        // conn/event のフルパス導出は層既定 (run=stdout / start=%APPDATA%) と同様 app 層で
        // `logging::effective_log_paths` が行う。
        let log_dir = match cli.log_dir.or(file.log_dir) {
            None => None,
            Some(raw) => Some(absolutize_log_dir(&raw, config_dir)?),
        };
        // 動作ログ粒度 (CLI > TOML > 既定 info)。未知値は info へ丸めて警告 (FR-C5)。
        let event_log_level = match cli.event_log_level.or(file.event_log_level) {
            Some(s) => match EventLogLevel::parse(&s) {
                Some(l) => l,
                None => {
                    warnings.push(format!(
                        "event_log_level={s} は不正です (off/info/debug)。info を使います"
                    ));
                    EventLogLevel::Info
                }
            },
            None => EventLogLevel::Info,
        };

        // --- ログのサイズローテーション (FR-L4)。TOML 専用、既定 size (5MiB / 2 世代) ---
        // fail-closed: 未知 log_rotation / 数値 0 / byte 換算 overflow は起動失敗にする。
        // `off` でも log_max_* が明示されていれば同じ validation を通す。
        let log_rotation_source = file_source(file.log_rotation.is_some());
        let log_max_size_mb_source = file_source(file.log_max_size_mb.is_some());
        let log_max_files_source = file_source(file.log_max_files.is_some());
        let rotation_enabled = match file.log_rotation.as_deref().map(str::trim) {
            // 既定はサイズローテーション有効。明示的に止めるときだけ `off`。
            // 24/7 常駐でログが無制限増大するのを防ぐため、未指定時はログを残す安全側で回転する
            // (`config.example.toml` の既定値と一致)。
            None | Some("size") => true,
            Some("off") => false,
            Some(other) => {
                return Err(format!(
                    "不明な log_rotation: {other} (off / size のみ対応)"
                ));
            }
        };
        let log_max_size_mb = match file.log_max_size_mb {
            Some(0) => return Err("log_max_size_mb に 0 は使えません".to_string()),
            Some(v) => v,
            None => DEFAULT_LOG_MAX_SIZE_MB,
        };
        let log_max_files = match file.log_max_files {
            Some(0) => return Err("log_max_files に 0 は使えません".to_string()),
            Some(v) if v > MAX_LOG_MAX_FILES => {
                return Err(format!(
                    "log_max_files={v} は大きすぎます (最大 {MAX_LOG_MAX_FILES})"
                ));
            }
            Some(v) => v,
            None => DEFAULT_LOG_MAX_FILES,
        };
        let max_bytes = log_max_size_mb.checked_mul(1024 * 1024).ok_or_else(|| {
            format!("log_max_size_mb={log_max_size_mb} は大きすぎます (byte 換算で overflow)")
        })?;
        // 不正状態 (enabled=true・閾値 0) を型レベルで作れないよう、有効時は必ず size() を経由する。
        // 上の検証で max_bytes>0 / max_files>=1 は保証済みなので size() は失敗しない。
        // off の policy は閾値を持たない。明示された log_max_* は validation 済みの入力として
        // params に出すが、省略された log_max_* の既定値は inactive なので "-" 表示にする。
        let rotation = if rotation_enabled {
            RotationPolicy::size(max_bytes, log_max_files)?
        } else {
            RotationPolicy::off()
        };
        let log_max_size_mb_display = if rotation_enabled || file.log_max_size_mb.is_some() {
            log_max_size_mb.to_string()
        } else {
            "-".to_string()
        };
        let log_max_files_display = if rotation_enabled || file.log_max_files.is_some() {
            log_max_files.to_string()
        } else {
            "-".to_string()
        };

        // --- モード別の NetSource 解決 + net 群 (listen_addr/allow_cidr/loopback) の由来 ---
        // fixed は解決値と出所由来、auto は値 `(auto: 実行時に決定)`・由来 Auto を載せる。
        let net_listen_value: String;
        let net_listen_source: ValueSource;
        let net_cidr_value: String;
        let net_cidr_source: ValueSource;
        let net_loopback_value: String;
        let net_loopback_source: ValueSource;
        let net = match mode_raw.as_str() {
            "nat" => {
                let np = resolve_nat_fixed(listen_addr_raw, allow_cidr_raw, file_loopback)?;
                net_listen_value = np.listen_addr.to_string();
                net_listen_source = listen_addr_source;
                net_cidr_value = np.allow_cidrs_str();
                net_cidr_source = allow_cidr_source;
                net_loopback_value = file_loopback.unwrap_or(false).to_string();
                net_loopback_source = allow_loopback_source;
                NetSource::Fixed(np)
            }
            "mirrored" => {
                let np = resolve_mirrored_fixed(
                    listen_addr_raw,
                    allow_cidr_raw,
                    file_loopback,
                    &mut warnings,
                )?;
                net_listen_value = np.listen_addr.to_string();
                net_listen_source = listen_addr_source;
                net_cidr_value = np.allow_cidrs_str();
                net_cidr_source = allow_cidr_source;
                net_loopback_value = file_loopback.unwrap_or(true).to_string();
                net_loopback_source = allow_loopback_source;
                NetSource::Fixed(np)
            }
            "auto" => {
                // auto の net params は実行時決定。(A) は値を集約し由来 Auto、実値は (B) で示す。
                net_listen_value = AUTO_RUNTIME_VALUE.to_string();
                net_listen_source = ValueSource::Auto;
                net_cidr_value = AUTO_RUNTIME_VALUE.to_string();
                net_cidr_source = ValueSource::Auto;
                net_loopback_value = AUTO_RUNTIME_VALUE.to_string();
                net_loopback_source = ValueSource::Auto;
                // 明示上書きを事前検証してから保持する。
                let explicit_listen_addr = match listen_addr_raw {
                    Some(s) => Some(parse_listen_addr(&s)?),
                    None => None,
                };
                let explicit_allow_cidr = match allow_cidr_raw {
                    Some(s) => Some(s.parse::<Cidr>()?),
                    None => None,
                };
                // `.wslconfig` 参照先の解決順 (FR-C10):
                // ① CLI --wslconfig-path > ② TOML wslconfig_path >
                // ③ 実行プロセスの %USERPROFILE%\.wslconfig。
                let wslconfig_path = cli
                    .wslconfig_path
                    .or(file.wslconfig_path)
                    .map(PathBuf::from)
                    .or_else(autodetect::wslconfig_path);
                NetSource::Auto {
                    explicit_listen_addr,
                    explicit_allow_cidr,
                    wslconfig_path,
                }
            }
            other => return Err(format!("不明な network_mode: {other}")),
        };

        // wslconfig_path 表示値: auto=解決パス (未解決は注記)、fixed=未使用注記。
        // source は出所どおり (fixed でも Default に潰さない)。
        let wslconfig_value = match &net {
            NetSource::Auto { wslconfig_path, .. } => match wslconfig_path {
                Some(p) => p.display().to_string(),
                None => "(未解決: USERPROFILE)".to_string(),
            },
            NetSource::Fixed(_) => match &wslconfig_explicit {
                Some(p) => format!("{p} (auto 時のみ有効)"),
                None => "(auto 時のみ有効)".to_string(),
            },
        };

        let allow_dest_ports = file.allow_dest_ports.unwrap_or_else(|| vec![80, 443]);
        if allow_dest_ports.is_empty() {
            return Err(
                "allow_dest_ports が空です。少なくとも 1 ポート許可してください".to_string(),
            );
        }
        if allow_dest_ports.contains(&0) {
            return Err("allow_dest_ports に 0 は使えません".to_string());
        }

        let reject_private_destinations = file.reject_private_destinations.unwrap_or(true);
        let allow_private_dest_cidrs =
            parse_cidrs(&file.allow_private_dest_cidrs.unwrap_or_default())?;
        let allow_private_dest_hosts: Vec<String> = file
            .allow_private_dest_hosts
            .unwrap_or_default()
            .into_iter()
            .map(|h| h.to_ascii_lowercase())
            .collect();

        let (max_resolved_ips_to_try, max_resolved_source) = resolve_min1_usize(
            "max_resolved_ips_to_try",
            file.max_resolved_ips_to_try,
            4,
            &mut warnings,
        );

        // --- timeout 系の解決と検証 (0/極小は既定へ丸めて警告) ---
        let (connect_timeout_ms, connect_timeout_source) = resolve_timeout_ms(
            "connect_timeout_ms",
            file.connect_timeout_ms,
            DEFAULT_CONNECT_TIMEOUT_MS,
            &mut warnings,
        );
        let (connect_attempt_total_timeout_ms, connect_attempt_total_source) = resolve_timeout_ms(
            "connect_attempt_total_timeout_ms",
            file.connect_attempt_total_timeout_ms,
            DEFAULT_CONNECT_ATTEMPT_TOTAL_TIMEOUT_MS,
            &mut warnings,
        );
        // connect_probe_timeout_ms: 0 丸め後、per-attempt (connect_timeout_ms) 超なら引き下げる
        // (probe は「短く一巡する」ラウンドであり per-attempt を超える意味がない。NFR-8)。
        let (mut connect_probe_timeout_ms, mut connect_probe_source) = resolve_timeout_ms(
            "connect_probe_timeout_ms",
            file.connect_probe_timeout_ms,
            DEFAULT_CONNECT_PROBE_TIMEOUT_MS,
            &mut warnings,
        );
        if connect_probe_timeout_ms > connect_timeout_ms {
            warnings.push(format!(
                "connect_probe_timeout_ms={connect_probe_timeout_ms} は connect_timeout_ms=\
                 {connect_timeout_ms} 超のため connect_timeout_ms へ引き下げます"
            ));
            connect_probe_timeout_ms = connect_timeout_ms;
            connect_probe_source = ValueSource::Adjusted;
        }
        let (dns_timeout_ms, dns_timeout_source) = resolve_timeout_ms(
            "dns_timeout_ms",
            file.dns_timeout_ms,
            DEFAULT_DNS_TIMEOUT_MS,
            &mut warnings,
        );
        let (header_timeout_ms, header_timeout_source) = resolve_timeout_ms(
            "header_timeout_ms",
            file.header_timeout_ms,
            DEFAULT_HEADER_TIMEOUT_MS,
            &mut warnings,
        );
        // header_total_timeout_ms: 0 丸め後、per-read (header_timeout_ms) 未満なら引き上げる
        // (二段防御の前提: 総 deadline ≥ 1 回の沈黙検知)。引き上げは補正 (補正先は既定とは限らない)。
        let (mut header_total_timeout_ms, mut header_total_source) = resolve_timeout_ms(
            "header_total_timeout_ms",
            file.header_total_timeout_ms,
            DEFAULT_HEADER_TOTAL_TIMEOUT_MS,
            &mut warnings,
        );
        if header_total_timeout_ms < header_timeout_ms {
            warnings.push(format!(
                "header_total_timeout_ms={header_total_timeout_ms} は header_timeout_ms=\
                 {header_timeout_ms} 未満のため header_timeout_ms へ引き上げます"
            ));
            header_total_timeout_ms = header_timeout_ms;
            header_total_source = ValueSource::Adjusted;
        }
        let (connect_idle_timeout_ms, connect_idle_source) = resolve_timeout_ms(
            "connect_idle_timeout_ms",
            file.connect_idle_timeout_ms,
            DEFAULT_CONNECT_IDLE_TIMEOUT_MS,
            &mut warnings,
        );
        let (http_idle_timeout_ms, http_idle_source) = resolve_timeout_ms(
            "http_idle_timeout_ms",
            file.http_idle_timeout_ms,
            DEFAULT_HTTP_IDLE_TIMEOUT_MS,
            &mut warnings,
        );
        let (write_timeout_ms, write_timeout_source) = resolve_timeout_ms(
            "write_timeout_ms",
            file.write_timeout_ms,
            DEFAULT_WRITE_TIMEOUT_MS,
            &mut warnings,
        );
        let (shutdown_timeout_ms, shutdown_source) = resolve_timeout_ms(
            "shutdown_timeout_ms",
            file.shutdown_timeout_ms,
            DEFAULT_SHUTDOWN_TIMEOUT_MS,
            &mut warnings,
        );

        // auto ポーリング間隔の解決とクランプ。下限未満は補正、過大は警告のみで File。
        let (auto_poll_interval_ms, auto_poll_source) = match file.auto_poll_interval_ms {
            Some(v) if v < MIN_AUTO_POLL_INTERVAL_MS => {
                warnings.push(format!(
                    "auto_poll_interval_ms={v} は下限 {MIN_AUTO_POLL_INTERVAL_MS}ms 未満のため \
                     既定 {DEFAULT_AUTO_POLL_INTERVAL_MS}ms に丸めます"
                ));
                (DEFAULT_AUTO_POLL_INTERVAL_MS, ValueSource::Adjusted)
            }
            Some(v) => {
                if v > SLOW_AUTO_POLL_INTERVAL_MS {
                    warnings.push(format!(
                        "auto_poll_interval_ms={v} は長すぎます。モード切替/アダプタ出現の \
                         追従が遅れます"
                    ));
                }
                (v, ValueSource::File)
            }
            None => (DEFAULT_AUTO_POLL_INTERVAL_MS, ValueSource::Default),
        };

        // ハートビート間隔。0 は無効化の明示 opt-out として有効値 (timeout 系の
        // 「0 は既定へ丸める」とは異なり、丸めない)。
        let (heartbeat_interval_min, heartbeat_source) = match file.heartbeat_interval_min {
            Some(v) => (v, ValueSource::File),
            None => (DEFAULT_HEARTBEAT_INTERVAL_MIN, ValueSource::Default),
        };

        // ライブトラフィック (FR-D)。既定 ON (opt-out。無効化は live_traffic = false)。
        // live_traffic_port の 0 は ephemeral の明示値として有効 (proxy `port` の 0 拒否とは
        // 意味が異なる)。
        let live_traffic_source = file_source(file.live_traffic.is_some());
        let live_traffic_port_source = file_source(file.live_traffic_port.is_some());
        let live_traffic = file.live_traffic.unwrap_or(true);
        let live_traffic_port = file.live_traffic_port.unwrap_or(0);
        // proxy の待受ポートとの同値は fail-closed で拒否する (FR-D1)。mirrored では両者が同じ
        // 127.0.0.1 を bind するため、spawn 順によっては live_traffic task が先にポートを取り
        // proxy 本体を BindError に落とし得る。NAT (別アドレス) でも同一
        // ポートは運用を混乱させるだけなので、アドレスに依らず一律拒否する。
        if live_traffic && live_traffic_port != 0 && live_traffic_port == port {
            return Err(format!(
                "live_traffic_port ({live_traffic_port}) が port と同じです。プロキシの待受ポートとは\
                 別のポートを指定してください (0 = 自動割当)"
            ));
        }

        let max_header_bytes = file.max_header_bytes.unwrap_or(32_768);
        let max_body_bytes = file.max_body_bytes.unwrap_or(104_857_600);
        let (max_connections, max_connections_source) =
            resolve_min1_usize("max_connections", file.max_connections, 256, &mut warnings);

        // log_dir: resolve 時点では未指定なら値未確定 (層既定が run/background で異なる)。実効
        // フォルダは Daemon が status() で補完する。source は出所どおり。
        let log_dir_value = match &log_dir {
            Some(p) => p.display().to_string(),
            None => "(実行時に決定)".to_string(),
        };

        // --- 設定パラメータ表 (A) をグループ順で組み立てる ---
        let params = vec![
            rp("network_mode", mode_raw.clone(), network_mode_source),
            rp("listen_addr", net_listen_value, net_listen_source),
            rp("allow_cidr", net_cidr_value, net_cidr_source),
            rp(
                "allow_loopback_clients",
                net_loopback_value,
                net_loopback_source,
            ),
            rp("port", port.to_string(), port_source),
            rp("wslconfig_path", wslconfig_value, wslconfig_path_source),
            rp(
                "allow_dest_ports",
                join_display(&allow_dest_ports),
                allow_dest_ports_source,
            ),
            rp(
                "reject_private_destinations",
                reject_private_destinations.to_string(),
                reject_private_source,
            ),
            rp(
                "allow_private_dest_cidrs",
                join_display(&allow_private_dest_cidrs),
                allow_private_cidrs_source,
            ),
            rp(
                "allow_private_dest_hosts",
                join_display(&allow_private_dest_hosts),
                allow_private_hosts_source,
            ),
            rp(
                "max_resolved_ips_to_try",
                max_resolved_ips_to_try.to_string(),
                max_resolved_source,
            ),
            rp(
                "connect_timeout_ms",
                connect_timeout_ms.to_string(),
                connect_timeout_source,
            ),
            rp(
                "connect_attempt_total_timeout_ms",
                connect_attempt_total_timeout_ms.to_string(),
                connect_attempt_total_source,
            ),
            rp(
                "connect_probe_timeout_ms",
                connect_probe_timeout_ms.to_string(),
                connect_probe_source,
            ),
            rp(
                "dns_timeout_ms",
                dns_timeout_ms.to_string(),
                dns_timeout_source,
            ),
            rp(
                "header_timeout_ms",
                header_timeout_ms.to_string(),
                header_timeout_source,
            ),
            rp(
                "header_total_timeout_ms",
                header_total_timeout_ms.to_string(),
                header_total_source,
            ),
            rp(
                "connect_idle_timeout_ms",
                connect_idle_timeout_ms.to_string(),
                connect_idle_source,
            ),
            rp(
                "http_idle_timeout_ms",
                http_idle_timeout_ms.to_string(),
                http_idle_source,
            ),
            rp(
                "write_timeout_ms",
                write_timeout_ms.to_string(),
                write_timeout_source,
            ),
            rp(
                "shutdown_timeout_ms",
                shutdown_timeout_ms.to_string(),
                shutdown_source,
            ),
            rp(
                "max_header_bytes",
                max_header_bytes.to_string(),
                max_header_bytes_source,
            ),
            rp(
                "max_body_bytes",
                max_body_bytes.to_string(),
                max_body_bytes_source,
            ),
            rp(
                "max_connections",
                max_connections.to_string(),
                max_connections_source,
            ),
            rp("log_dir", log_dir_value, log_dir_source),
            rp(
                "log_rotation",
                if rotation_enabled { "size" } else { "off" },
                log_rotation_source,
            ),
            rp(
                "log_max_size_mb",
                log_max_size_mb_display,
                log_max_size_mb_source,
            ),
            rp("log_max_files", log_max_files_display, log_max_files_source),
            rp(
                "auto_poll_interval_ms",
                auto_poll_interval_ms.to_string(),
                auto_poll_source,
            ),
            rp(
                "heartbeat_interval_min",
                heartbeat_interval_min.to_string(),
                heartbeat_source,
            ),
            rp(
                "live_traffic",
                live_traffic.to_string(),
                live_traffic_source,
            ),
            rp(
                "live_traffic_port",
                // 0 は「ephemeral (自動割当)」の意味を表示で補う (proxy port の 0 拒否と混同させない)。
                if live_traffic_port == 0 {
                    "0 (自動割当)".to_string()
                } else {
                    live_traffic_port.to_string()
                },
                live_traffic_port_source,
            ),
        ];

        Ok(Config {
            net,
            port,
            allow_dest_ports,
            reject_private_destinations,
            allow_private_dest_cidrs,
            allow_private_dest_hosts,
            connect_timeout_ms,
            connect_attempt_total_timeout_ms,
            connect_probe_timeout_ms,
            dns_timeout_ms,
            max_resolved_ips_to_try,
            header_timeout_ms,
            header_total_timeout_ms,
            connect_idle_timeout_ms,
            http_idle_timeout_ms,
            write_timeout_ms,
            shutdown_timeout_ms,
            max_header_bytes,
            max_body_bytes,
            max_connections,
            log_dir,
            event_log_level,
            rotation,
            auto_poll_interval_ms,
            heartbeat_interval_min,
            live_traffic,
            live_traffic_port,
            warnings,
            params,
        })
    }

    /// auto の再判定・vEthernet 出現待ちのポーリング間隔。
    pub fn auto_poll_interval(&self) -> Duration {
        Duration::from_millis(self.auto_poll_interval_ms)
    }

    /// ハートビートの間隔。`heartbeat_interval_min = 0` (無効) は `None`。
    /// 分→秒の換算は極端な設定値でも panic しないよう saturating で行い、さらに 1 年で cap
    /// する: `tokio::time::Instant + Duration` は加算 overflow で panic するため、巨大な設定値
    /// (例: u64::MAX 分) が観測性設定のつもりで daemon をクラッシュさせないよう、スケジュール
    /// 可能な上限に丸める (1 年超の heartbeat は事実上の無効化に等しい)。
    pub fn heartbeat_interval(&self) -> Option<Duration> {
        const MAX_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(365 * 24 * 60 * 60);
        (self.heartbeat_interval_min > 0).then(|| {
            Duration::from_secs(self.heartbeat_interval_min.saturating_mul(60))
                .min(MAX_HEARTBEAT_INTERVAL)
        })
    }

    /// 起動時/再評価時の `NetParams` を確定する。Fixed は常に `Resolved`、Auto は
    /// `.wslconfig` を判定源に算出する。NAT でアダプタ不在なら `Waiting`、
    /// 判定不能 (読取不可・未対応値・候補複数) なら `Err` (fail-closed)。
    pub fn start_netparams(&self) -> Result<AutoOutcome, String> {
        match &self.net {
            NetSource::Fixed(p) => Ok(AutoOutcome::Resolved {
                params: p.clone(),
                warnings: Vec::new(),
            }),
            NetSource::Auto {
                explicit_listen_addr,
                explicit_allow_cidr,
                wslconfig_path,
            } => resolve_auto_netparams(
                wslconfig_path.as_deref(),
                *explicit_listen_addr,
                *explicit_allow_cidr,
            ),
        }
    }

    /// auto モードか (監視・再判定を行うか)。
    pub fn is_auto(&self) -> bool {
        matches!(self.net, NetSource::Auto { .. })
    }

    /// 宛先ポートが許可リストにあるか (SEC-6)。
    pub fn dest_port_allowed(&self, port: u16) -> bool {
        self.allow_dest_ports.contains(&port)
    }

    /// 宛先ホスト名が内部宛先例外に明示されているか (SEC-8)。
    pub fn private_dest_host_allowed(&self, host: &str) -> bool {
        let lower = host.to_ascii_lowercase();
        self.allow_private_dest_hosts.contains(&lower)
    }
}

/// NAT 明示時の NetParams 解決 (FR-C8): listen_addr / allow_cidr 必須、listen は CIDR 内。
fn resolve_nat_fixed(
    listen_addr_raw: Option<String>,
    allow_cidr_raw: Option<String>,
    file_allow_loopback: Option<bool>,
) -> Result<NetParams, String> {
    let addr_str =
        listen_addr_raw.ok_or("network_mode=nat では listen_addr の明示指定が必須です")?;
    let listen_addr = parse_listen_addr(&addr_str)?;
    let cidr_str = allow_cidr_raw.ok_or("network_mode=nat では allow_cidr の明示指定が必須です")?;
    let cidr: Cidr = cidr_str.parse()?;
    if !cidr.contains(listen_addr) {
        return Err(format!(
            "listen_addr ({listen_addr}) が allow_cidr ({cidr_str}) に含まれていません"
        ));
    }
    let mut allow_cidrs = vec![cidr];
    if file_allow_loopback.unwrap_or(false) {
        allow_cidrs.push("127.0.0.0/8".parse().expect("static cidr"));
    }
    Ok(NetParams {
        network_mode: NetworkMode::Nat,
        listen_addr,
        allow_cidrs,
    })
}

/// Mirrored 明示時の NetParams 解決 (FR-C8): listen 既定 127.0.0.1、loopback 既定許可。
fn resolve_mirrored_fixed(
    listen_addr_raw: Option<String>,
    allow_cidr_raw: Option<String>,
    file_allow_loopback: Option<bool>,
    warnings: &mut Vec<String>,
) -> Result<NetParams, String> {
    let listen_addr = match listen_addr_raw {
        Some(s) => {
            let addr = parse_listen_addr(&s)?;
            if !addr.is_loopback() {
                warnings.push(format!(
                    "Mirrored で loopback 以外に bind します ({addr})。LAN へ露出しないこと"
                ));
            }
            addr
        }
        None => Ipv4Addr::LOCALHOST,
    };
    let allow_loopback = file_allow_loopback.unwrap_or(true);
    let mut allow_cidrs = match allow_cidr_raw {
        Some(s) => vec![s.parse::<Cidr>()?],
        None => Vec::new(),
    };
    if allow_loopback {
        allow_cidrs.push("127.0.0.0/8".parse().expect("static cidr"));
    }
    Ok(NetParams {
        network_mode: NetworkMode::Mirrored,
        listen_addr,
        allow_cidrs,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::test_support::file_with;

    #[test]
    fn obsolete_update_table_is_ignored_with_warning() {
        // 旧 [update] が残っていても resolve は成功し、廃止警告を 1 行出す。
        let cfg = Config::resolve(
            file_with("network_mode = \"mirrored\"\n[update]\nenabled = true\nchannel = \"beta\""),
            CliOverrides::default(),
        )
        .unwrap();
        assert!(
            cfg.warnings
                .iter()
                .any(|w| w.contains("[update]") && w.contains("廃止")),
            "廃止警告が無い: {:?}",
            cfg.warnings
        );
        // [update] 不在では廃止警告を出さない。
        let cfg = Config::resolve(
            file_with("network_mode = \"mirrored\""),
            CliOverrides::default(),
        )
        .unwrap();
        assert!(!cfg.warnings.iter().any(|w| w.contains("[update]")));
    }

    /// Fixed モードの NetParams を取り出す (テスト用)。
    fn fixed(cfg: &Config) -> &NetParams {
        match &cfg.net {
            NetSource::Fixed(p) => p,
            NetSource::Auto { .. } => panic!("expected Fixed"),
        }
    }

    #[test]
    fn mirrored_defaults_to_loopback() {
        let cfg = Config::resolve(
            file_with("network_mode = \"mirrored\""),
            CliOverrides::default(),
        )
        .unwrap();
        let np = fixed(&cfg);
        assert_eq!(np.listen_addr, Ipv4Addr::LOCALHOST);
        assert_eq!(np.network_mode, NetworkMode::Mirrored);
        assert_eq!(cfg.port, 3128);
        assert_eq!(cfg.allow_dest_ports, vec![80, 443]);
        assert!(cfg.reject_private_destinations);
        assert!(np.client_allowed("127.0.0.1".parse().unwrap()));
        assert!(!np.client_allowed("10.0.0.5".parse().unwrap()));
    }

    #[test]
    fn auto_mode_resolves_to_netsource_auto() {
        // auto は v2 で受理される (もはや起動失敗にしない)。
        let cfg = Config::resolve(
            file_with("network_mode = \"auto\""),
            CliOverrides::default(),
        )
        .unwrap();
        assert!(cfg.is_auto());
    }

    #[test]
    fn missing_network_mode_defaults_to_auto() {
        // 未指定 (CLI 無し・TOML 無し) の既定は auto (FR-C6 / AC-37)。
        let cfg = Config::resolve(FileConfig::default(), CliOverrides::default()).unwrap();
        assert!(cfg.is_auto());
    }

    #[test]
    fn port_zero_is_rejected() {
        // port=0 は OS 割当エフェメラルになり固定エンドポイント契約が壊れるため拒否。
        // TOML 経由。
        let err = Config::resolve(
            file_with("network_mode = \"mirrored\"\nport = 0"),
            CliOverrides::default(),
        )
        .unwrap_err();
        assert!(err.contains("port"), "想定外のエラー: {err}");
        // CLI 上書き経由。
        let err = Config::resolve(
            FileConfig::default(),
            CliOverrides {
                port: Some(0),
                ..CliOverrides::default()
            },
        )
        .unwrap_err();
        assert!(err.contains("port"), "想定外のエラー: {err}");
    }

    #[test]
    fn allow_dest_ports_zero_is_rejected() {
        // 宛先ポート許可リストの 0 も拒否する。
        let err = Config::resolve(
            file_with("network_mode = \"mirrored\"\nallow_dest_ports = [80, 0]"),
            CliOverrides::default(),
        )
        .unwrap_err();
        assert!(err.contains("allow_dest_ports"), "想定外のエラー: {err}");
    }

    #[test]
    fn config_example_toml_parses_under_deny_unknown_fields() {
        // 同梱の config.example.toml が deny_unknown_fields で弾かれないことを保証する
        // (将来 FileConfig にキーを追加し example を更新し忘れた場合の回帰検出)。
        let text =
            std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/config.example.toml"))
                .expect("config.example.toml を読めません");
        let file: FileConfig =
            toml::from_str(&text).unwrap_or_else(|e| panic!("config.example.toml が弾かれた: {e}"));
        let cfg = Config::resolve(file, CliOverrides::default())
            .expect("config.example.toml の解決に失敗しました");
        assert_eq!(
            cfg.rotation,
            RotationPolicy::size(5 * 1024 * 1024, 2).unwrap()
        );
        // rotation の 3 行は example でコメントアウトされており、組み込み既定で解決される。
        // source が Default であることを検証し、「example は既定値を File 固定せず、省略で
        // 同じ挙動になる」意図を回帰検出する (将来 example で実値を書くと検出される)。
        let p = |name: &str| cfg.params.iter().find(|r| r.name == name).unwrap();
        assert_eq!(p("log_rotation").source, ValueSource::Default);
        assert_eq!(p("log_max_size_mb").source, ValueSource::Default);
        assert_eq!(p("log_max_files").source, ValueSource::Default);
    }

    // --- ハートビート間隔 ---

    #[test]
    fn heartbeat_interval_defaults_to_30_min() {
        // 既定 30 分 (info レベルの肥大を避けつつ生存時刻の推定誤差を許容範囲に収める)。
        let cfg = Config::resolve(
            file_with("network_mode = \"mirrored\""),
            CliOverrides::default(),
        )
        .unwrap();
        assert_eq!(cfg.heartbeat_interval_min, DEFAULT_HEARTBEAT_INTERVAL_MIN);
        assert_eq!(
            cfg.heartbeat_interval(),
            Some(Duration::from_secs(DEFAULT_HEARTBEAT_INTERVAL_MIN * 60))
        );
        let p = param(&cfg, "heartbeat_interval_min");
        assert_eq!(p.value, "30");
        assert_eq!(p.source, ValueSource::Default);
    }

    #[test]
    fn heartbeat_interval_is_configurable_and_zero_disables() {
        // 明示値は分単位で採用され、0 は無効化 (timeout 系の「0 は既定へ丸め」とは異なり丸めない)。
        let cfg = Config::resolve(
            file_with("network_mode = \"mirrored\"\nheartbeat_interval_min = 60"),
            CliOverrides::default(),
        )
        .unwrap();
        assert_eq!(cfg.heartbeat_interval(), Some(Duration::from_secs(3600)));
        assert_eq!(
            param(&cfg, "heartbeat_interval_min").source,
            ValueSource::File
        );

        let off = Config::resolve(
            file_with("network_mode = \"mirrored\"\nheartbeat_interval_min = 0"),
            CliOverrides::default(),
        )
        .unwrap();
        assert_eq!(off.heartbeat_interval(), None);
        assert_eq!(param(&off, "heartbeat_interval_min").value, "0");
        assert!(off.warnings.is_empty(), "0 は正当な opt-out で警告しない");
    }

    #[test]
    fn heartbeat_interval_caps_huge_values() {
        // 巨大な設定値で `Instant + Duration` が overflow panic しない
        // よう、実効間隔は 1 年で cap する (それ以上は事実上の無効化に等しい)。
        let cfg = Config::resolve(
            file_with(&format!(
                "network_mode = \"mirrored\"\nheartbeat_interval_min = {}",
                u64::MAX
            )),
            CliOverrides::default(),
        )
        .unwrap();
        let capped = cfg.heartbeat_interval().unwrap();
        assert_eq!(capped, Duration::from_secs(365 * 24 * 60 * 60));
        // cap 済み間隔なら Instant 加算が panic しない (スケジュール可能)。
        let _ = std::time::Instant::now() + capped;
    }

    // --- ライブトラフィック (FR-D) ---

    #[test]
    fn live_traffic_defaults_to_on_with_ephemeral_port() {
        // 既定 ON (opt-out)。live_traffic_port の既定は 0 (ephemeral)。無効化は
        // live_traffic = false を明示する。
        let cfg = Config::resolve(
            file_with("network_mode = \"mirrored\""),
            CliOverrides::default(),
        )
        .unwrap();
        assert!(cfg.live_traffic);
        assert_eq!(cfg.live_traffic_port, 0);
        let p = |name: &str| cfg.params.iter().find(|r| r.name == name).unwrap();
        assert_eq!(p("live_traffic").value, "true");
        assert_eq!(p("live_traffic").source, ValueSource::Default);
        assert_eq!(p("live_traffic_port").value, "0 (自動割当)");
        assert_eq!(p("live_traffic_port").source, ValueSource::Default);
    }

    #[test]
    fn live_traffic_opt_out_disables() {
        // opt-out: live_traffic = false を明示すると無効になる (source は File)。
        let cfg = Config::resolve(
            file_with("network_mode = \"mirrored\"\nlive_traffic = false"),
            CliOverrides::default(),
        )
        .unwrap();
        assert!(!cfg.live_traffic);
        let p = |name: &str| cfg.params.iter().find(|r| r.name == name).unwrap();
        assert_eq!(p("live_traffic").value, "false");
        assert_eq!(p("live_traffic").source, ValueSource::File);
    }

    #[test]
    fn live_traffic_enabled_with_fixed_port() {
        // 明示有効 + 固定ポート。live_traffic_port は proxy `port` と異なり 0 を拒否しない
        // (0 = ephemeral の明示指定として受理される)。
        let cfg = Config::resolve(
            file_with("network_mode = \"mirrored\"\nlive_traffic = true\nlive_traffic_port = 9310"),
            CliOverrides::default(),
        )
        .unwrap();
        assert!(cfg.live_traffic);
        assert_eq!(cfg.live_traffic_port, 9310);
        let p = |name: &str| cfg.params.iter().find(|r| r.name == name).unwrap();
        assert_eq!(p("live_traffic").value, "true");
        assert_eq!(p("live_traffic").source, ValueSource::File);
        assert_eq!(p("live_traffic_port").value, "9310");
        assert_eq!(p("live_traffic_port").source, ValueSource::File);
        // 0 の明示指定も有効 (ephemeral)。
        let cfg = Config::resolve(
            file_with("network_mode = \"mirrored\"\nlive_traffic = true\nlive_traffic_port = 0"),
            CliOverrides::default(),
        )
        .unwrap();
        assert_eq!(cfg.live_traffic_port, 0);
    }

    #[test]
    fn live_traffic_port_colliding_with_proxy_port_is_rejected() {
        // FR-D1: live_traffic_port が proxy の port と同値なら fail-closed で
        // 起動失敗する (live_traffic task が先に bind して proxy 本体を BindError に落とす事故を
        // 構成段階で塞ぐ)。
        let err = Config::resolve(
            file_with(
                "network_mode = \"mirrored\"\nport = 3128\nlive_traffic = true\nlive_traffic_port = 3128",
            ),
            CliOverrides::default(),
        )
        .unwrap_err();
        assert!(err.contains("live_traffic_port"), "想定外のエラー: {err}");
        assert!(err.contains("3128"), "衝突ポートを示す: {err}");
        // live_traffic 無効なら同値でも listener が無いため拒否しない (opt-out 明示)。
        assert!(
            Config::resolve(
                file_with(
                    "network_mode = \"mirrored\"\nport = 3128\nlive_traffic = false\nlive_traffic_port = 3128"
                ),
                CliOverrides::default(),
            )
            .is_ok()
        );
    }

    #[test]
    fn auto_poll_interval_defaults_and_clamps() {
        // 既定 5000ms。
        let cfg = Config::resolve(
            file_with("network_mode = \"auto\""),
            CliOverrides::default(),
        )
        .unwrap();
        assert_eq!(cfg.auto_poll_interval_ms, 5_000);
        assert_eq!(cfg.auto_poll_interval().as_millis(), 5_000);

        // 下限 1000ms 未満 (0 含む) は既定へ丸めて警告。
        let cfg = Config::resolve(
            file_with("network_mode = \"auto\"\nauto_poll_interval_ms = 200"),
            CliOverrides::default(),
        )
        .unwrap();
        assert_eq!(cfg.auto_poll_interval_ms, 5_000);
        assert!(cfg.warnings.iter().any(|w| w.contains("下限")));

        // 1000ms 以上はそのまま採用。
        let cfg = Config::resolve(
            file_with("network_mode = \"auto\"\nauto_poll_interval_ms = 2000"),
            CliOverrides::default(),
        )
        .unwrap();
        assert_eq!(cfg.auto_poll_interval_ms, 2_000);
    }

    // --- ログのサイズローテーション ---

    #[test]
    fn log_rotation_defaults_to_size() {
        // 既定はサイズローテーション有効 (5MiB / 2 世代)。log_rotation/log_max_* 未指定でも回転する
        // (config.example.toml の既定値と一致)。
        let cfg = Config::resolve(
            file_with("network_mode = \"mirrored\""),
            CliOverrides::default(),
        )
        .unwrap();
        assert_eq!(
            cfg.rotation,
            RotationPolicy::size(5 * 1024 * 1024, 2).unwrap()
        );
        // 既定値は status の params に [既定] 由来で載る。
        let p = |name: &str| cfg.params.iter().find(|r| r.name == name).unwrap();
        assert_eq!(p("log_rotation").value, "size");
        assert_eq!(p("log_rotation").source, ValueSource::Default);
        assert_eq!(p("log_max_size_mb").value, "5");
        assert_eq!(p("log_max_files").value, "2");
    }

    #[test]
    fn log_rotation_size_resolves_policy() {
        let cfg = Config::resolve(
            file_with(
                "network_mode = \"mirrored\"\n\
                 log_rotation = \"size\"\n\
                 log_max_size_mb = 10\n\
                 log_max_files = 3",
            ),
            CliOverrides::default(),
        )
        .unwrap();
        assert_eq!(
            cfg.rotation,
            RotationPolicy::size(10 * 1024 * 1024, 3).unwrap()
        );
        // status の設定パラメータ表に採用値 + 由来が載る。
        let p = |name: &str| cfg.params.iter().find(|r| r.name == name).unwrap();
        assert_eq!(p("log_rotation").value, "size");
        assert_eq!(p("log_rotation").source, ValueSource::File);
        assert_eq!(p("log_max_size_mb").value, "10");
        assert_eq!(p("log_max_files").value, "3");
    }

    #[test]
    fn log_rotation_unknown_value_is_rejected() {
        let err = Config::resolve(
            file_with("network_mode = \"mirrored\"\nlog_rotation = \"daily\""),
            CliOverrides::default(),
        )
        .unwrap_err();
        assert!(err.contains("log_rotation"), "想定外のエラー: {err}");
    }

    #[test]
    fn log_rotation_zero_values_are_rejected() {
        // log_rotation 未指定 (既定 size) でも log_max_* の 0 は同じ validation で起動失敗にする。
        let err = Config::resolve(
            file_with("network_mode = \"mirrored\"\nlog_max_size_mb = 0"),
            CliOverrides::default(),
        )
        .unwrap_err();
        assert!(err.contains("log_max_size_mb"), "想定外のエラー: {err}");
        let err = Config::resolve(
            file_with("network_mode = \"mirrored\"\nlog_max_files = 0"),
            CliOverrides::default(),
        )
        .unwrap_err();
        assert!(err.contains("log_max_files"), "想定外のエラー: {err}");
    }

    #[test]
    fn log_max_files_over_cap_is_rejected() {
        // 上限超の log_max_files は起動失敗 (回転の rename 連鎖が Mutex 保持中に暴走しないよう
        // fail-closed)。上限値ちょうどは許可する。
        let err = Config::resolve(
            file_with("network_mode = \"mirrored\"\nlog_max_files = 1000000000"),
            CliOverrides::default(),
        )
        .unwrap_err();
        assert!(err.contains("log_max_files"), "想定外のエラー: {err}");
        assert!(err.contains("大きすぎます"), "上限超の理由を示す: {err}");
        let cfg = Config::resolve(
            file_with(&format!(
                "network_mode = \"mirrored\"\nlog_max_files = {MAX_LOG_MAX_FILES}"
            )),
            CliOverrides::default(),
        );
        assert!(cfg.is_ok(), "上限値ちょうどは許可: {cfg:?}");
    }

    #[test]
    fn log_max_size_mb_byte_overflow_is_rejected() {
        // MiB -> byte 換算で u64 overflow する値は起動失敗にする。
        let huge = u64::MAX / (1024 * 1024) + 1;
        let err = Config::resolve(
            file_with(&format!(
                "network_mode = \"mirrored\"\nlog_max_size_mb = {huge}"
            )),
            CliOverrides::default(),
        )
        .unwrap_err();
        assert!(err.contains("overflow"), "想定外のエラー: {err}");
    }

    #[test]
    fn log_rotation_off_still_validates_max_keys() {
        // 明示 off でも、指定された log_max_* は validation を通す (0 は失敗)。
        // 有効値なら enabled=false のまま policy には載らない (閾値 0)。
        let cfg = Config::resolve(
            file_with(
                "network_mode = \"mirrored\"\n\
                 log_rotation = \"off\"\n\
                 log_max_size_mb = 20\n\
                 log_max_files = 2",
            ),
            CliOverrides::default(),
        )
        .unwrap();
        // off の policy は閾値を持たないが、明示値が validation を通ったことは params で確認する。
        assert_eq!(cfg.rotation, RotationPolicy::off());
        let p = |name: &str| cfg.params.iter().find(|r| r.name == name).unwrap();
        assert_eq!(p("log_max_size_mb").value, "20");
        assert_eq!(p("log_max_files").value, "2");
    }

    #[test]
    fn log_rotation_off_omitted_max_keys_are_inactive_in_params() {
        let cfg = Config::resolve(
            file_with(
                "network_mode = \"mirrored\"\n\
                 log_rotation = \"off\"",
            ),
            CliOverrides::default(),
        )
        .unwrap();
        assert_eq!(cfg.rotation, RotationPolicy::off());

        let p = |name: &str| cfg.params.iter().find(|r| r.name == name).unwrap();
        assert_eq!(p("log_rotation").value, "off");
        assert_eq!(p("log_rotation").source, ValueSource::File);
        assert_eq!(p("log_max_size_mb").value, "-");
        assert_eq!(p("log_max_size_mb").source, ValueSource::Default);
        assert_eq!(p("log_max_files").value, "-");
        assert_eq!(p("log_max_files").source, ValueSource::Default);
    }

    #[test]
    fn timeout_defaults_are_applied() {
        let cfg = Config::resolve(
            file_with("network_mode = \"mirrored\""),
            CliOverrides::default(),
        )
        .unwrap();
        assert_eq!(cfg.connect_timeout_ms, 10_000);
        assert_eq!(cfg.connect_attempt_total_timeout_ms, 15_000);
        assert_eq!(cfg.connect_probe_timeout_ms, 1_000);
        assert_eq!(cfg.dns_timeout_ms, 5_000);
        assert_eq!(cfg.header_timeout_ms, 5_000);
        assert_eq!(cfg.header_total_timeout_ms, 10_000);
        assert_eq!(cfg.connect_idle_timeout_ms, 1_800_000);
        assert_eq!(cfg.http_idle_timeout_ms, 300_000);
        assert_eq!(cfg.write_timeout_ms, 30_000);
        assert_eq!(cfg.shutdown_timeout_ms, 15_000);
    }

    #[test]
    fn zero_timeout_values_round_to_default_with_warning() {
        // 既存・新規の各 timeout キーで 0 (1ms 未満) は既定へ丸めて警告する。
        let cfg = Config::resolve(
            file_with(
                "network_mode = \"mirrored\"\n\
                 header_timeout_ms = 0\n\
                 dns_timeout_ms = 0\n\
                 write_timeout_ms = 0\n\
                 connect_timeout_ms = 0",
            ),
            CliOverrides::default(),
        )
        .unwrap();
        assert_eq!(cfg.header_timeout_ms, 5_000);
        assert_eq!(cfg.dns_timeout_ms, 5_000);
        assert_eq!(cfg.write_timeout_ms, 30_000);
        assert_eq!(cfg.connect_timeout_ms, 10_000);
        // 4 キー分の丸め警告が出る。
        assert!(
            cfg.warnings
                .iter()
                .filter(|w| w.contains("既定") && w.contains("丸めます"))
                .count()
                >= 4
        );
    }

    #[test]
    fn zero_min1_values_round_to_one_with_warning() {
        // max_* の 0 は「上限なし」ではなく cap=1 へ着地するため、timeout 系と同じく警告する
        // (cap=1 は FR-P8 の family フォールバックと AC-53c の probe ラウンドを無効化する)。
        let cfg = Config::resolve(
            file_with(
                "network_mode = \"mirrored\"\n\
                 max_resolved_ips_to_try = 0\n\
                 max_connections = 0",
            ),
            CliOverrides::default(),
        )
        .unwrap();
        assert_eq!(cfg.max_resolved_ips_to_try, 1);
        assert_eq!(cfg.max_connections, 1);
        for name in ["max_resolved_ips_to_try", "max_connections"] {
            assert!(
                cfg.warnings
                    .iter()
                    .any(|w| w.contains(name) && w.contains("1 に丸めます")),
                "{name} の丸め警告が無い: {:?}",
                cfg.warnings
            );
        }
    }

    #[test]
    fn valid_min1_values_do_not_warn() {
        // 有効値 (>=1) と未指定では警告しない (丸め警告が常時出る回帰を防ぐ)。
        let cfg = Config::resolve(
            file_with("network_mode = \"mirrored\"\nmax_resolved_ips_to_try = 2"),
            CliOverrides::default(),
        )
        .unwrap();
        assert_eq!(cfg.max_resolved_ips_to_try, 2);
        assert_eq!(cfg.max_connections, 256);
        assert!(
            !cfg.warnings.iter().any(|w| w.contains("1 に丸めます")),
            "想定外の丸め警告: {:?}",
            cfg.warnings
        );
    }

    #[test]
    fn header_total_below_per_read_is_raised() {
        // header_total_timeout_ms が header_timeout_ms 未満なら引き上げて警告する。
        let cfg = Config::resolve(
            file_with(
                "network_mode = \"mirrored\"\n\
                 header_timeout_ms = 8000\n\
                 header_total_timeout_ms = 3000",
            ),
            CliOverrides::default(),
        )
        .unwrap();
        assert_eq!(cfg.header_total_timeout_ms, 8_000);
        assert!(cfg.warnings.iter().any(|w| w.contains("引き上げます")));
    }

    #[test]
    fn header_total_zero_rounds_then_satisfies_per_read() {
        // 0 はまず既定 10000 へ丸められ、header_timeout 既定 5000 以上なので引き上げ無し。
        let cfg = Config::resolve(
            file_with("network_mode = \"mirrored\"\nheader_total_timeout_ms = 0"),
            CliOverrides::default(),
        )
        .unwrap();
        assert_eq!(cfg.header_total_timeout_ms, 10_000);
    }

    #[test]
    fn connect_probe_above_per_attempt_is_lowered() {
        // connect_probe_timeout_ms が connect_timeout_ms 超なら引き下げて警告する (NFR-8)。
        // probe は「短く一巡する」ラウンドなので per-attempt を超える意味がない。
        let cfg = Config::resolve(
            file_with(
                "network_mode = \"mirrored\"\n\
                 connect_timeout_ms = 3000\n\
                 connect_probe_timeout_ms = 8000",
            ),
            CliOverrides::default(),
        )
        .unwrap();
        assert_eq!(cfg.connect_probe_timeout_ms, 3_000);
        assert!(cfg.warnings.iter().any(|w| w.contains("引き下げます")));
    }

    #[test]
    fn connect_probe_zero_rounds_to_default() {
        // 0 は既定 1000 へ丸められ、connect_timeout 既定 10000 以下なので引き下げ無し。
        let cfg = Config::resolve(
            file_with("network_mode = \"mirrored\"\nconnect_probe_timeout_ms = 0"),
            CliOverrides::default(),
        )
        .unwrap();
        assert_eq!(cfg.connect_probe_timeout_ms, 1_000);
    }

    #[test]
    fn nat_requires_listen_addr_and_cidr() {
        assert!(
            Config::resolve(file_with("network_mode = \"nat\""), CliOverrides::default()).is_err()
        );
    }

    #[test]
    fn nat_full_config_resolves() {
        let cfg = Config::resolve(
            file_with(
                "network_mode = \"nat\"\nlisten_addr = \"172.28.64.1\"\nallow_cidr = \"172.28.64.0/20\"",
            ),
            CliOverrides::default(),
        )
        .unwrap();
        let np = fixed(&cfg);
        assert_eq!(np.listen_addr, "172.28.64.1".parse::<Ipv4Addr>().unwrap());
        assert!(np.client_allowed("172.28.72.50".parse().unwrap()));
        assert!(!np.client_allowed("172.29.0.1".parse().unwrap()));
        assert!(!np.client_allowed("127.0.0.1".parse().unwrap()));
    }

    #[test]
    fn nat_listen_addr_outside_cidr_fails() {
        let err = Config::resolve(
            file_with(
                "network_mode = \"nat\"\nlisten_addr = \"10.0.0.1\"\nallow_cidr = \"172.28.64.0/20\"",
            ),
            CliOverrides::default(),
        )
        .unwrap_err();
        assert!(err.contains("含まれていません"));
    }

    #[test]
    fn rejects_zero_and_ipv6_listen_addr() {
        let err = Config::resolve(
            file_with(
                "network_mode = \"nat\"\nlisten_addr = \"0.0.0.0\"\nallow_cidr = \"0.0.0.0/0\"",
            ),
            CliOverrides::default(),
        )
        .unwrap_err();
        assert!(err.contains("0.0.0.0"));

        let err = Config::resolve(
            file_with("network_mode = \"mirrored\"\nlisten_addr = \"::1\""),
            CliOverrides::default(),
        )
        .unwrap_err();
        assert!(err.contains("IPv4"));
    }

    #[test]
    fn cli_overrides_file_and_default() {
        let cli = CliOverrides {
            port: Some(9090),
            ..Default::default()
        };
        let cfg =
            Config::resolve(file_with("network_mode = \"mirrored\"\nport = 8081"), cli).unwrap();
        assert_eq!(cfg.port, 9090);
    }

    /// auto の `NetSource::Auto.wslconfig_path` を取り出す (テスト用)。
    fn auto_wslconfig(cfg: &Config) -> Option<PathBuf> {
        match &cfg.net {
            NetSource::Auto { wslconfig_path, .. } => wslconfig_path.clone(),
            NetSource::Fixed(_) => panic!("expected Auto"),
        }
    }

    #[test]
    fn wslconfig_path_resolution_order() {
        // ① CLI --wslconfig-path が最優先 (TOML より上位)。
        let cli = CliOverrides {
            network_mode: Some("auto".into()),
            wslconfig_path: Some("C:/cli/.wslconfig".into()),
            ..Default::default()
        };
        let cfg =
            Config::resolve(file_with("wslconfig_path = \"C:/toml/.wslconfig\""), cli).unwrap();
        assert_eq!(
            auto_wslconfig(&cfg),
            Some(PathBuf::from("C:/cli/.wslconfig"))
        );

        // ② CLI 無し → TOML wslconfig_path。
        let cli = CliOverrides {
            network_mode: Some("auto".into()),
            ..Default::default()
        };
        let cfg =
            Config::resolve(file_with("wslconfig_path = \"C:/toml/.wslconfig\""), cli).unwrap();
        assert_eq!(
            auto_wslconfig(&cfg),
            Some(PathBuf::from("C:/toml/.wslconfig"))
        );
    }

    #[test]
    fn mirrored_non_loopback_bind_warns() {
        let cfg = Config::resolve(
            file_with("network_mode = \"mirrored\"\nlisten_addr = \"192.168.1.10\""),
            CliOverrides::default(),
        )
        .unwrap();
        assert!(!cfg.warnings.is_empty());
    }

    // --- 由来 (ValueSource) の記録 ---

    /// 名前で `ResolvedParam` を引く (テスト用)。
    fn param<'a>(cfg: &'a Config, name: &str) -> &'a ResolvedParam {
        cfg.params
            .iter()
            .find(|p| p.name == name)
            .unwrap_or_else(|| panic!("param {name} が無い"))
    }

    #[test]
    fn provenance_all_defaults_for_bare_auto() {
        let cfg = Config::resolve(FileConfig::default(), CliOverrides::default()).unwrap();
        // network_mode 未指定 → 既定 auto。
        assert_eq!(param(&cfg, "network_mode").value, "auto");
        assert_eq!(param(&cfg, "network_mode").source, ValueSource::Default);
        // auto の net params は実行時決定 (値集約 + Auto)。
        assert_eq!(param(&cfg, "listen_addr").value, AUTO_RUNTIME_VALUE);
        assert_eq!(param(&cfg, "listen_addr").source, ValueSource::Auto);
        assert_eq!(param(&cfg, "allow_cidr").source, ValueSource::Auto);
        assert_eq!(
            param(&cfg, "allow_loopback_clients").source,
            ValueSource::Auto
        );
        // スカラ既定。
        assert_eq!(param(&cfg, "port").value, "3128");
        assert_eq!(param(&cfg, "port").source, ValueSource::Default);
        assert_eq!(param(&cfg, "connect_timeout_ms").value, "10000");
        assert_eq!(
            param(&cfg, "connect_timeout_ms").source,
            ValueSource::Default
        );
        assert_eq!(param(&cfg, "max_connections").value, "256");
        assert_eq!(param(&cfg, "max_connections").source, ValueSource::Default);
        assert_eq!(param(&cfg, "log_dir").source, ValueSource::Default);
        // 空リストは (なし) 表示。
        assert_eq!(param(&cfg, "allow_private_dest_hosts").value, "(なし)");
    }

    #[test]
    fn provenance_toml_value_is_file() {
        let cfg = Config::resolve(
            file_with("network_mode = \"mirrored\"\nheader_timeout_ms = 3000\nport = 9000"),
            CliOverrides::default(),
        )
        .unwrap();
        assert_eq!(param(&cfg, "network_mode").value, "mirrored");
        assert_eq!(param(&cfg, "network_mode").source, ValueSource::File);
        assert_eq!(param(&cfg, "header_timeout_ms").value, "3000");
        assert_eq!(param(&cfg, "header_timeout_ms").source, ValueSource::File);
        assert_eq!(param(&cfg, "port").value, "9000");
        assert_eq!(param(&cfg, "port").source, ValueSource::File);
        // fixed mirrored の net params は解決値 + 出所由来 (未指定なので既定)。
        assert_eq!(param(&cfg, "listen_addr").value, "127.0.0.1");
        assert_eq!(param(&cfg, "listen_addr").source, ValueSource::Default);
        assert_eq!(param(&cfg, "allow_cidr").value, "127.0.0.0/8");
        assert_eq!(param(&cfg, "allow_loopback_clients").value, "true");
    }

    #[test]
    fn provenance_cli_overrides_are_cli() {
        let cli = CliOverrides {
            port: Some(9090),
            network_mode: Some("mirrored".into()),
            ..Default::default()
        };
        let cfg = Config::resolve(file_with("port = 8081"), cli).unwrap();
        assert_eq!(param(&cfg, "port").value, "9090");
        assert_eq!(param(&cfg, "port").source, ValueSource::Cli);
        assert_eq!(param(&cfg, "network_mode").source, ValueSource::Cli);
    }

    #[test]
    fn provenance_adjusted_timeout_and_min1() {
        let cfg = Config::resolve(
            file_with(
                "network_mode = \"mirrored\"\n\
                 connect_timeout_ms = 0\n\
                 max_connections = 0\n\
                 max_resolved_ips_to_try = 0",
            ),
            CliOverrides::default(),
        )
        .unwrap();
        // timeout<1 → 既定値で Adjusted。
        assert_eq!(param(&cfg, "connect_timeout_ms").value, "10000");
        assert_eq!(
            param(&cfg, "connect_timeout_ms").source,
            ValueSource::Adjusted
        );
        // max_*=0 → 1 で Adjusted (補正先は既定ではない)。
        assert_eq!(param(&cfg, "max_connections").value, "1");
        assert_eq!(param(&cfg, "max_connections").source, ValueSource::Adjusted);
        assert_eq!(param(&cfg, "max_resolved_ips_to_try").value, "1");
        assert_eq!(
            param(&cfg, "max_resolved_ips_to_try").source,
            ValueSource::Adjusted
        );
    }

    #[test]
    fn provenance_header_total_raised_is_adjusted() {
        let cfg = Config::resolve(
            file_with(
                "network_mode = \"mirrored\"\n\
                 header_timeout_ms = 8000\n\
                 header_total_timeout_ms = 3000",
            ),
            CliOverrides::default(),
        )
        .unwrap();
        // header_total < header → header_timeout 値へ補正 (既定 10000 ではない)。
        assert_eq!(param(&cfg, "header_total_timeout_ms").value, "8000");
        assert_eq!(
            param(&cfg, "header_total_timeout_ms").source,
            ValueSource::Adjusted
        );
    }

    #[test]
    fn provenance_param_order_is_stable() {
        let cfg = Config::resolve(FileConfig::default(), CliOverrides::default()).unwrap();
        let names: Vec<&str> = cfg.params.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(
            names,
            vec![
                "network_mode",
                "listen_addr",
                "allow_cidr",
                "allow_loopback_clients",
                "port",
                "wslconfig_path",
                "allow_dest_ports",
                "reject_private_destinations",
                "allow_private_dest_cidrs",
                "allow_private_dest_hosts",
                "max_resolved_ips_to_try",
                "connect_timeout_ms",
                "connect_attempt_total_timeout_ms",
                "connect_probe_timeout_ms",
                "dns_timeout_ms",
                "header_timeout_ms",
                "header_total_timeout_ms",
                "connect_idle_timeout_ms",
                "http_idle_timeout_ms",
                "write_timeout_ms",
                "shutdown_timeout_ms",
                "max_header_bytes",
                "max_body_bytes",
                "max_connections",
                "log_dir",
                "log_rotation",
                "log_max_size_mb",
                "log_max_files",
                "auto_poll_interval_ms",
                "heartbeat_interval_min",
                "live_traffic",
                "live_traffic_port",
            ]
        );
    }

    #[test]
    fn provenance_wslconfig_path_fixed_keeps_source_and_notes_unused() {
        // fixed でも明示指定の source は潰さず、value は未使用注記つき。
        let cli = CliOverrides {
            network_mode: Some("mirrored".into()),
            wslconfig_path: Some("C:/x/.wslconfig".into()),
            ..Default::default()
        };
        let cfg = Config::resolve(FileConfig::default(), cli).unwrap();
        let w = param(&cfg, "wslconfig_path");
        assert_eq!(w.source, ValueSource::Cli);
        assert_eq!(w.value, "C:/x/.wslconfig (auto 時のみ有効)");
    }

    #[test]
    fn value_source_serde_roundtrips_as_snake_case() {
        // 由来表現の serde 形。snake_case バリアント名で直列化され、
        // 逆変換で元へ戻る。未知バリアント名は decode エラー (バージョン不一致として扱われる)。
        for (s, name) in [
            (ValueSource::Cli, "\"cli\""),
            (ValueSource::File, "\"file\""),
            (ValueSource::Default, "\"default\""),
            (ValueSource::Auto, "\"auto\""),
            (ValueSource::Adjusted, "\"adjusted\""),
        ] {
            assert_eq!(serde_json::to_string(&s).unwrap(), name);
            assert_eq!(serde_json::from_str::<ValueSource>(name).unwrap(), s);
        }
        assert!(serde_json::from_str::<ValueSource>("\"unknown\"").is_err());
    }

    // --- ログ分離 (FR-L) ---

    #[test]
    fn event_log_level_defaults_to_info() {
        let cfg = Config::resolve(
            file_with("network_mode = \"mirrored\""),
            CliOverrides::default(),
        )
        .unwrap();
        assert_eq!(cfg.event_log_level, EventLogLevel::Info);
    }

    #[test]
    fn event_log_level_parses_from_toml() {
        let cfg = Config::resolve(
            file_with("network_mode = \"mirrored\"\nevent_log_level = \"debug\""),
            CliOverrides::default(),
        )
        .unwrap();
        assert_eq!(cfg.event_log_level, EventLogLevel::Debug);
    }

    #[test]
    fn event_log_level_invalid_falls_back_to_info_with_warning() {
        let cfg = Config::resolve(
            file_with("network_mode = \"mirrored\"\nevent_log_level = \"verbose\""),
            CliOverrides::default(),
        )
        .unwrap();
        assert_eq!(cfg.event_log_level, EventLogLevel::Info);
        assert!(cfg.warnings.iter().any(|w| w.contains("event_log_level")));
    }

    #[test]
    fn event_log_level_cli_overrides_toml() {
        let cli = CliOverrides {
            event_log_level: Some("off".into()),
            ..Default::default()
        };
        let cfg = Config::resolve(
            file_with("network_mode = \"mirrored\"\nevent_log_level = \"debug\""),
            cli,
        )
        .unwrap();
        assert_eq!(cfg.event_log_level, EventLogLevel::Off);
    }

    #[test]
    fn log_dir_resolution_and_derived_paths() {
        use crate::logging::{LogSinks, RunMode, effective_log_paths};
        // 絶対 log_dir を指定すると絶対パスのまま格納され、conn/event は固定名で導出される。
        let cfg = Config::resolve(
            file_with("network_mode = \"mirrored\"\nlog_dir = \"C:/x/logs\""),
            CliOverrides::default(),
        )
        .unwrap();
        assert_eq!(cfg.log_dir, Some(PathBuf::from("C:/x/logs")));
        let sinks = effective_log_paths(cfg.log_dir.as_deref(), RunMode::Background);
        assert!(
            sinks.conn().unwrap().ends_with("connections.jsonl"),
            "sinks={sinks:?}"
        );
        assert!(
            sinks.event().unwrap().ends_with("events.jsonl"),
            "sinks={sinks:?}"
        );

        // 未指定なら None (層既定: foreground=stdout / background=%APPDATA%)。
        let cfg = Config::resolve(
            file_with("network_mode = \"mirrored\""),
            CliOverrides::default(),
        )
        .unwrap();
        assert_eq!(cfg.log_dir, None);
        // foreground 既定は stdout。
        assert_eq!(
            effective_log_paths(None, RunMode::Foreground),
            LogSinks::stdout()
        );
    }

    #[test]
    fn log_dir_cli_overrides_toml() {
        let cli = CliOverrides {
            log_dir: Some("C:/cli/logs".into()),
            ..Default::default()
        };
        let cfg = Config::resolve(
            file_with("network_mode = \"mirrored\"\nlog_dir = \"C:/toml/logs\""),
            cli,
        )
        .unwrap();
        assert_eq!(cfg.log_dir, Some(PathBuf::from("C:/cli/logs")));
        assert_eq!(param(&cfg, "log_dir").source, ValueSource::Cli);
        assert_eq!(param(&cfg, "log_dir").value, "C:/cli/logs");
    }

    #[test]
    fn relative_log_dir_resolves_against_config_dir() {
        // 相対 log_dir は config ファイルのあるディレクトリ基準で絶対化する。
        let cfg = Config::resolve_with_config_dir(
            file_with("network_mode = \"mirrored\"\nlog_dir = \"logs\""),
            CliOverrides::default(),
            Some(Path::new("C:/conf")),
        )
        .unwrap();
        assert_eq!(cfg.log_dir, Some(PathBuf::from("C:/conf").join("logs")));

        // 設定ファイル不在 (基準なし) の相対指定は起動失敗 (config-file-first)。
        let err = Config::resolve_with_config_dir(
            file_with("network_mode = \"mirrored\"\nlog_dir = \"logs\""),
            CliOverrides::default(),
            None,
        )
        .unwrap_err();
        assert!(err.contains("相対 log_dir"), "想定外のエラー: {err}");

        // 絶対指定は config_dir に依らずそのまま。
        let cfg = Config::resolve_with_config_dir(
            file_with("network_mode = \"mirrored\"\nlog_dir = \"C:/abs/logs\""),
            CliOverrides::default(),
            None,
        )
        .unwrap();
        assert_eq!(cfg.log_dir, Some(PathBuf::from("C:/abs/logs")));
    }
}
