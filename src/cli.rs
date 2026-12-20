//! 起動時オプション定義 (clap)。常駐バイナリ `wslproxy.exe` のエントリが
//! `RunArgs::try_parse()` で受ける (FR-C3)。
//!
//! **サブコマンドは持たない** — console CLI `wslproxyctl.exe` (`run` / `start` / `pause` /
//! `restart` / `stop` / `status` / `enable-startup` 系) は ADR-0014 で撤去し、制御の入口は
//! トレイのみになった。旧・隠し `run-daemon` と Windows サービス概念 (`install` /
//! `uninstall` / `run-as-service`) も撤去済み。

use clap::Parser;
use std::path::PathBuf;

#[derive(Parser, Debug, Default, Clone)]
#[command(version)]
pub struct RunArgs {
    /// 設定ファイル (TOML) のパス。未指定なら既定の場所から探す。
    #[arg(long)]
    pub config: Option<PathBuf>,

    /// WSL のネットワークモード: nat | mirrored | auto。
    #[arg(long)]
    pub network_mode: Option<String>,

    /// 待ち受けアドレス (IPv4)。
    #[arg(long)]
    pub listen_addr: Option<String>,

    /// 待ち受けポート (既定 3128)。
    #[arg(long)]
    pub port: Option<u16>,

    /// 接続を許可する送信元の CIDR (例: 172.28.64.0/20)。
    #[arg(long)]
    pub allow_cidr: Option<String>,

    /// ログの出力先フォルダ。接続ログと動作ログをこの中に出力する。
    /// 未指定なら `run` は画面に表示、バックグラウンド起動時は `%APPDATA%\wslproxy` に保存する。
    #[arg(long)]
    pub log_dir: Option<String>,

    /// 動作ログの詳細度: off | info | debug (既定 info)。debug は接続ごとの詳細も記録する。
    #[arg(long)]
    pub event_log_level: Option<String>,

    /// ネットワークモード auto の判定に使う `.wslconfig` のパス。未指定なら自動で探す。
    #[arg(long)]
    pub wslconfig_path: Option<String>,
}

impl RunArgs {
    /// `--config` 以外の起動時上書きが 1 つでも指定されているか。
    /// スタートアップ登録 (config-file-first) で焼き込み拒否の判定に使う。
    pub fn has_non_config_overrides(&self) -> bool {
        self.network_mode.is_some()
            || self.listen_addr.is_some()
            || self.port.is_some()
            || self.allow_cidr.is_some()
            || self.log_dir.is_some()
            || self.event_log_level.is_some()
            || self.wslconfig_path.is_some()
    }
}

/// `RunArgs` → 設定解決の入力 (`CliOverrides`) への射影の単一定義点 (daemon /
/// foreground で共有する)。`--config` はパスであって上書き値ではないため含まない。
/// RunArgs へフィールドを足すときはここも更新する (漏れると新フラグが無言で無視される)。
impl From<&RunArgs> for crate::config::CliOverrides {
    fn from(args: &RunArgs) -> Self {
        Self {
            network_mode: args.network_mode.clone(),
            listen_addr: args.listen_addr.clone(),
            port: args.port,
            allow_cidr: args.allow_cidr.clone(),
            log_dir: args.log_dir.clone(),
            event_log_level: args.event_log_level.clone(),
            wslconfig_path: args.wslconfig_path.clone(),
        }
    }
}

/// `--help` の本文を **clap の定義から動的に組み立てる** (AC-54)。
///
/// `render_help()` をそのまま使わないのは、桁揃え (空白でのカラム整形) を前提にした整形が、
/// ダイアログのプロポーショナルフォントで崩れるため。`--flag <VALUE>` と説明を 1 項目ずつ
/// 縦に並べる形にして、フォント幅に依存しない見えにする。
///
/// 一覧を手書きしないのは定義との乖離を構造的に防ぐため — [`RunArgs`] にフィールドを足せば
/// 本文へ自動で現れる (`CliOverrides` への射影と同じ「足したらここも」の漏れを作らない)。
/// clap 組み込みの `--help` / `--version` は既定の説明が英語なので、末尾で日本語で添える。
pub fn help_body() -> String {
    use clap::CommandFactory;

    let mut s = String::from(
        "wslproxy — WSL からの通信を Windows のネットワーク経由で外部へ中継するプロキシ\n\n\
         使い方: wslproxy.exe [オプション]\n\n\
         引数なしで起動するとタスクトレイに常駐します。開始 / 一時停止 / 再起動 / 終了 / 状態 /\n\
         ログオン時の自動起動 / ライブトラフィック / 接続ログレポートは、すべてトレイアイコンの\n\
         右クリックメニューから操作します。\n\n\
         オプション (未指定なら config.toml と既定値で解決します):\n\n",
    );
    for a in RunArgs::command().get_arguments() {
        let Some(long) = a.get_long() else { continue };
        if matches!(long, "help" | "version") {
            continue;
        }
        let value = a
            .get_value_names()
            .and_then(|names| names.first())
            .map(|v| format!(" <{v}>"))
            .unwrap_or_default();
        let help = a.get_help().map(|h| h.to_string()).unwrap_or_default();
        s.push_str(&format!("  --{long}{value}\n      {help}\n\n"));
    }
    s.push_str("  --help\n      このヘルプを表示する\n\n  --version\n      バージョンを表示する\n");
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_run_overrides_without_subcommand() {
        // 常駐バイナリはサブコマンドを持たず、フラグだけを受ける (ADR-0014)。
        let a = RunArgs::parse_from([
            "wslproxy.exe",
            "--port",
            "9090",
            "--network-mode",
            "mirrored",
        ]);
        assert_eq!(a.port, Some(9090));
        assert_eq!(a.network_mode.as_deref(), Some("mirrored"));
        assert!(a.has_non_config_overrides());
    }

    #[test]
    fn bare_invocation_has_no_overrides() {
        // ダブルクリック相当 (引数なし) は上書きゼロで、設定は FR-C4 の探索順で解決する。
        let a = RunArgs::parse_from(["wslproxy.exe"]);
        assert!(a.config.is_none());
        assert!(!a.has_non_config_overrides());
    }

    #[test]
    fn rejects_removed_subcommands() {
        // 撤去契約の回帰検知: 旧サブコマンドは「未知の引数」として拒否される。
        // Windows サービス概念 (install / uninstall / run-as-service) と隠し run-daemon に加え、
        // console CLI 撤去 (ADR-0014) で run / start / pause / restart / stop / status /
        // enable-startup / disable-startup / startup-status / live-traffic も無くなった。
        for sub in [
            "install",
            "uninstall",
            "run-as-service",
            "run-daemon",
            "run",
            "start",
            "pause",
            "restart",
            "stop",
            "status",
            "enable-startup",
            "disable-startup",
            "startup-status",
            "live-traffic",
        ] {
            assert!(
                RunArgs::try_parse_from(["wslproxy.exe", sub]).is_err(),
                "サブコマンドとして受理してはならない: {sub}"
            );
        }
    }

    #[test]
    fn run_accepts_log_dir_flag() {
        // ログ出力先フォルダフラグがパースされること (FR-L)。
        let a = RunArgs::parse_from([
            "wslproxy.exe",
            "--log-dir",
            "C:/x/logs",
            "--event-log-level",
            "debug",
        ]);
        assert_eq!(a.log_dir.as_deref(), Some("C:/x/logs"));
        assert_eq!(a.event_log_level.as_deref(), Some("debug"));
        assert!(a.has_non_config_overrides());
    }

    #[test]
    fn log_flags_are_non_config_overrides() {
        // 差分検出の回帰: ログキーは --config 以外の上書きとして扱う。
        for flag in ["--log-dir", "--event-log-level"] {
            let a = RunArgs::parse_from(["wslproxy.exe", flag, "v"]);
            assert!(a.has_non_config_overrides(), "RunArgs: {flag}");
        }
    }

    #[test]
    fn help_body_lists_every_option_from_the_definition() {
        // AC-54: 本文は clap 定義から組み立てる。手書き一覧との乖離を作らないことが
        // 要点なので、「定義にある long フラグが全部出ている」ことを検証する
        // (RunArgs にフィールドを足してヘルプへ出し忘れる、を構造的に防ぐ)。
        use clap::CommandFactory;
        let body = help_body();
        let mut listed = 0;
        for a in RunArgs::command().get_arguments() {
            let Some(long) = a.get_long() else { continue };
            assert!(
                body.contains(&format!("--{long}")),
                "ヘルプに --{long} が無い"
            );
            listed += 1;
        }
        // 組み込みの --help / --version を含めて全件。少なくとも実オプションの数はある。
        assert!(listed >= 8, "オプション数が想定より少ない: {listed}");
        // 値を取るオプションは `<VALUE>` 付きで出る (フラグと区別できる)。
        assert!(
            body.contains("--config <CONFIG>"),
            "値名が出ていない:\n{body}"
        );
        // ダイアログ用なので桁揃えのための連続空白でカラムを作らない。
        assert!(
            !body.contains("      --"),
            "カラム整形が混ざっている (プロポーショナルフォントで崩れる):\n{body}"
        );
    }

    #[test]
    fn version_flag_is_recognized() {
        // `#[command(version)]` が無いと --version は「不明な引数」になり、
        // DisplayVersion 分岐 (ダイアログ表示) へ入らない。
        let e = RunArgs::try_parse_from(["wslproxy.exe", "--version"]).unwrap_err();
        assert_eq!(e.kind(), clap::error::ErrorKind::DisplayVersion);
    }

    #[test]
    fn help_flag_is_recognized() {
        let e = RunArgs::try_parse_from(["wslproxy.exe", "--help"]).unwrap_err();
        assert_eq!(e.kind(), clap::error::ErrorKind::DisplayHelp);
    }
}
