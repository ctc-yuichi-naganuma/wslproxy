use serde::Deserialize;
use std::path::{Path, PathBuf};

/// TOML から読む生の設定。全項目 Option で、未指定は既定値かモード依存で補完する。
///
/// `deny_unknown_fields`: 未知キー (例: `allow_cidr` の typo `allow_cidrs`) を黙って
/// 無視せず起動エラーにする。fail-closed プロキシでは、絞めたつもりのセキュリティキーが
/// typo で既定値に戻る footgun を防ぐのが重要 (SEC)。
#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct FileConfig {
    pub network_mode: Option<String>,
    pub listen_addr: Option<String>,
    pub port: Option<u16>,
    pub allow_cidr: Option<String>,
    pub allow_loopback_clients: Option<bool>,
    pub allow_dest_ports: Option<Vec<u16>>,
    pub reject_private_destinations: Option<bool>,
    pub allow_private_dest_cidrs: Option<Vec<String>>,
    pub allow_private_dest_hosts: Option<Vec<String>>,
    pub connect_timeout_ms: Option<u64>,
    pub connect_attempt_total_timeout_ms: Option<u64>,
    /// 候補が 2 つ以上あるときに全候補を一巡する probe ラウンドの 1 試行上限 ms (NFR-8)。
    /// 既定 1000ms。1 未満は既定へ、`connect_timeout_ms` 超は `connect_timeout_ms` へ丸める。
    pub connect_probe_timeout_ms: Option<u64>,
    /// DNS 名前解決 (`lookup_host`) の上限 ms。既定 5000ms。1 未満は既定へ丸める。
    pub dns_timeout_ms: Option<u64>,
    pub max_resolved_ips_to_try: Option<usize>,
    pub header_timeout_ms: Option<u64>,
    /// ヘッダ全体の総 deadline ms (slowloris 対策)。既定 10000ms。1 未満は既定へ、
    /// `header_timeout_ms` 未満なら `header_timeout_ms` へ引き上げる。
    pub header_total_timeout_ms: Option<u64>,
    pub connect_idle_timeout_ms: Option<u64>,
    pub http_idle_timeout_ms: Option<u64>,
    /// 中継 / 応答の各 write の上限 ms (backpressure 打ち切り)。既定 30000ms。
    pub write_timeout_ms: Option<u64>,
    pub shutdown_timeout_ms: Option<u64>,
    pub max_header_bytes: Option<usize>,
    pub max_body_bytes: Option<u64>,
    pub max_connections: Option<usize>,
    /// ログ出力先フォルダ (FR-L)。この配下に固定名 (`connections.jsonl` /
    /// `events.jsonl`) で接続ログ / 動作ログを分離出力する。未指定は層既定 (foreground=stdout /
    /// background=`%APPDATA%\wslproxy`)。相対指定は設定ファイルのあるディレクトリ基準で絶対化する。
    pub log_dir: Option<String>,
    /// 動作ログの粒度 (`off`/`info`/`debug`、既定 `info`)。未知値は `info` へ丸める。
    pub event_log_level: Option<String>,
    /// ログのサイズローテーション方式 (`off`/`size`、既定 `size`。FR-L4)。未知値は起動失敗。
    pub log_rotation: Option<String>,
    /// サイズローテーションの閾値 (MiB、既定 5)。0 / byte 換算 overflow は起動失敗。
    pub log_max_size_mb: Option<u64>,
    /// 保持する rotated 世代数 (active を含まない、既定 2)。0 は起動失敗。
    pub log_max_files: Option<usize>,
    /// auto 時に参照する `.wslconfig` のパス (FR-C5/FR-C10 ②)。
    pub wslconfig_path: Option<String>,
    /// auto の再判定・vEthernet 出現待ちのポーリング間隔 ms (FR-C5)。
    /// 既定 5000ms。下限 1000ms 未満は既定へ丸める。
    pub auto_poll_interval_ms: Option<u64>,
    /// 常駐 daemon の低頻度ハートビート `daemon.heartbeat` の間隔 (分)。既定 30 分。
    /// `0` で無効化。非 graceful 終了 (ログオフ kill / クラッシュ) 時に「最後に生きていた時刻」の
    /// 下限をログから推定するための項目で、TOML 専用 (CLI override なし)。
    pub heartbeat_interval_min: Option<u64>,
    /// ライブトラフィック (FR-D) の有効化。既定 true (**ON**)。無効化は opt-out で
    /// `live_traffic = false` を明示する。有効時のみ daemon 内に `127.0.0.1` 限定のミニ
    /// HTTP/SSE listener が上がる。TOML 専用 (CLI override なし)。
    pub live_traffic: Option<bool>,
    /// ライブトラフィック listener のポート (FR-D)。既定 0 = ephemeral (OS 割当)。proxy の `port` と
    /// 異なり 0 を許す (WSL が固定エンドポイントで参照する対象ではなく、URL は status 経由で
    /// 都度取得するため)。TOML 専用。
    pub live_traffic_port: Option<u16>,
    /// 旧 `[update]` テーブル (自動更新機構は撤去済み。ADR-0001) との後方互換受け皿。出荷済みの
    /// feature OFF ビルドは `[update]` を受理・無視していたため、削除して `deny_unknown_fields`
    /// で弾くとアップグレード時に既存設定が起動失敗する。これを避けるため**テーブルが残って
    /// いても受理し、中身は問わず無視する** ([`ObsoleteUpdateTable`] が内部キーを ignore)。
    /// `Some` のとき resolve で廃止警告を 1 行出し、利用者へ削除を促す。
    #[serde(default)]
    pub update: Option<ObsoleteUpdateTable>,
}

/// 撤去済み `[update]` テーブルの後方互換受け皿。`deny_unknown_fields` を**付けず**、
/// 旧設定に残る任意の内部キー (`enabled` / `channel` 等) を黙って無視して起動失敗を防ぐ。
/// 値は保持しない (存在判定のみ resolve の廃止警告に使う)。
#[derive(Debug, Default, Clone, Deserialize)]
pub struct ObsoleteUpdateTable {}

impl FileConfig {
    /// TOML ファイルを読む。
    pub fn load(path: &Path) -> Result<Self, String> {
        let text = std::fs::read_to_string(path)
            .map_err(|e| format!("設定ファイルを読めません ({}): {e}", path.display()))?;
        toml::from_str(&text)
            .map_err(|e| format!("設定ファイルの構文エラー ({}): {e}", path.display()))
    }

    /// `--config` 指定があればそれを、無ければ既定探索順で最初に存在するものを読む。
    /// どれも無ければ既定値のみの空設定を返す (FR-C4)。読み込んだ設定ファイルパス
    /// (既定値のみなら `None`) を `LoadedFileConfig.source_path` として併せて返す。
    pub fn load_or_search(explicit: Option<&Path>) -> Result<LoadedFileConfig, String> {
        if let Some(path) = explicit {
            return Ok(LoadedFileConfig {
                config: Self::load(path)?,
                source_path: Some(path.to_path_buf()),
            });
        }
        for candidate in Self::default_search_paths() {
            if candidate.is_file() {
                return Ok(LoadedFileConfig {
                    config: Self::load(&candidate)?,
                    source_path: Some(candidate),
                });
            }
        }
        Ok(LoadedFileConfig {
            config: Self::default(),
            source_path: None,
        })
    }

    /// 既定の探索順 (FR-C4): exe 同階層の `config.toml`、次に
    /// `%APPDATA%\wslproxy\config.toml`、次に
    /// `%ProgramData%\wslproxy\config.toml`。
    pub fn default_search_paths() -> Vec<PathBuf> {
        let exe_dir = std::env::current_exe()
            .ok()
            .and_then(|e| e.parent().map(PathBuf::from));
        build_search_paths(
            exe_dir,
            std::env::var("APPDATA").ok(),
            std::env::var("ProgramData").ok(),
        )
    }
}

/// 探索パスを組み立てる純関数 (env に依存しない。テスト容易性のため分離)。
fn build_search_paths(
    exe_dir: Option<PathBuf>,
    appdata: Option<String>,
    programdata: Option<String>,
) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    if let Some(dir) = exe_dir {
        paths.push(dir.join("config.toml"));
    }
    if let Some(app_data) = appdata {
        paths.push(PathBuf::from(app_data).join("wslproxy").join("config.toml"));
    }
    if let Some(program_data) = programdata {
        paths.push(
            PathBuf::from(program_data)
                .join("wslproxy")
                .join("config.toml"),
        );
    }
    paths
}

/// 読み込んだ `FileConfig` と、その出所パス (既定値のみなら `None`)。
/// `source_path` は `status` 表示と `restart` 時の再読み込みに使う。
#[derive(Debug)]
pub struct LoadedFileConfig {
    pub config: FileConfig,
    pub source_path: Option<PathBuf>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::test_support::file_with;

    // --- 旧 [update] テーブルの後方互換 (自動更新機構は撤去済み。ADR-0001) ---

    #[test]
    fn obsolete_update_table_does_not_break_parse() {
        // 出荷済み feature OFF ビルドは [update] を受理・無視していた。撤去後も、旧設定に残る
        // [update] (任意の内部キーを含む) が deny_unknown_fields で起動失敗しないこと。
        let r: Result<FileConfig, _> = toml::from_str(
            "[update]\nenabled = true\nchannel = \"beta\"\ncheck_interval_hours = 12\nenabld = 1",
        );
        assert!(r.is_ok(), "旧 [update] が弾かれた: {:?}", r.err());
        assert!(r.unwrap().update.is_some());
        // [update] 不在は None。
        let f = file_with("network_mode = \"mirrored\"");
        assert!(f.update.is_none());
    }

    #[test]
    fn unknown_toml_key_is_rejected() {
        // 未知キー (allow_cidr の typo) は deny_unknown_fields で構文解析時に弾く。
        let r: Result<FileConfig, _> = toml::from_str("allow_cidrs = \"10.0.0.0/8\"");
        assert!(r.is_err(), "未知キーが受理された");
        // reject_private_destinations の typo も同様。
        let r: Result<FileConfig, _> = toml::from_str("reject_private_destination = true");
        assert!(r.is_err(), "未知キーが受理された");
    }

    #[test]
    fn search_paths_include_appdata_in_order() {
        let paths = build_search_paths(
            Some(PathBuf::from("C:/app")),
            Some("C:/Users/x/AppData/Roaming".into()),
            Some("C:/ProgramData".into()),
        );
        // 順序: exe 同階層 → %APPDATA% → %ProgramData%。
        assert_eq!(paths[0], PathBuf::from("C:/app/config.toml"));
        assert!(paths[1].to_string_lossy().contains("AppData"));
        assert!(paths[1].to_string_lossy().contains("wslproxy"));
        assert!(paths[2].to_string_lossy().contains("ProgramData"));
        // APPDATA は ProgramData より前。
        assert!(
            paths
                .iter()
                .position(|p| p.to_string_lossy().contains("AppData"))
                < paths
                    .iter()
                    .position(|p| p.to_string_lossy().contains("ProgramData"))
        );
    }

    #[test]
    fn load_or_search_records_explicit_source_path() {
        let p = std::env::temp_dir().join("wnp-cfg-source-test.toml");
        std::fs::write(&p, "network_mode = \"mirrored\"\n").unwrap();
        let loaded = FileConfig::load_or_search(Some(&p)).unwrap();
        assert_eq!(loaded.source_path.as_deref(), Some(p.as_path()));
        assert_eq!(loaded.config.network_mode.as_deref(), Some("mirrored"));
        std::fs::remove_file(&p).ok();
    }

    #[test]
    fn removed_log_keys_are_rejected_by_deny_unknown_fields() {
        // 旧 3 キーは撤去済み。残った config.toml は未知キーとして parse 失敗する (未リリース)。
        for key in ["log_path", "conn_log_path", "event_log_path"] {
            let r: Result<FileConfig, _> = toml::from_str(&format!("{key} = \"C:/x/proxy.log\""));
            assert!(r.is_err(), "{key} が未知キーとして弾かれない");
        }
    }
}
