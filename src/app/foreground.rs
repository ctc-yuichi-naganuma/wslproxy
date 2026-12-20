//! フォアグラウンド実行 (検証導線) の glue。
//!
//! 設定解決 → JSONL ロガー構築 → tokio runtime → Ctrl+C 停止トリガ → [`proxy::run_server`]
//! を 1 本にまとめ、検証専用 runner (`examples/smoke-run.rs`, 配布物外)
//! が**同一経路**を共有する (器を GUI 常駐本体にしない理由と examples が配布物外である点は
//! `docs/architecture/README.md` の「実行ファイル構成」を参照)。

use crate::cli::RunArgs;
use crate::config::{CliOverrides, Config, FileConfig};
use crate::logging::{EventFields, EventLogLevel, LogManager, RunMode, effective_log_paths};
use crate::proxy;
use std::sync::Arc;

/// CLI 上書きと設定ファイルを統合して `Config` を作る。相対 `log_dir` は設定ファイルのある
/// ディレクトリ基準で絶対化するため、loaded path の親を渡す。
pub fn resolve_run_config(args: &RunArgs) -> Result<Config, String> {
    let loaded = FileConfig::load_or_search(args.config.as_deref())?;
    let config_dir = loaded.source_path.as_deref().and_then(|p| p.parent());
    Config::resolve_with_config_dir(loaded.config, CliOverrides::from(args), config_dir)
}

/// フォアグラウンド `run` のロガー。`log_dir` 配下に固定名で接続ログ / 動作ログを分離出力する。
/// `log_dir` 未指定は stdout (Foreground 既定)。親ディレクトリは作成せず存在検証のみ
/// (create_parent=false。FR-L5)。
fn make_logger(config: &Config) -> Result<LogManager, String> {
    let sinks = effective_log_paths(config.log_dir.as_deref(), RunMode::Foreground);
    LogManager::build(
        sinks.conn(),
        sinks.event(),
        config.event_log_level,
        false,
        config.rotation,
    )
}

/// フォアグラウンド実行の本体 (blocking)。Ctrl+C を停止トリガへ接続して
/// [`proxy::run_server`] を回す。呼び出し元はエラー文字列を終了コードへ写像するだけでよい。
pub fn run_foreground(args: &RunArgs) -> Result<(), String> {
    // 継承された CTRL+C 無視フラグを明示解除する。親プロセス連鎖のどこかが
    // `CREATE_NEW_PROCESS_GROUP` で作られていると、暗黙の `SetConsoleCtrlHandler(NULL, TRUE)`
    // (CTRL+C 無視) が子プロセスへ継承され、`GenerateConsoleCtrlEvent` が成功しても tokio の
    // ctrl_c ハンドラまで届かない (エージェントハーネス等の非対話起動で実在した挙動 —
    // smoke の Ctrl+C leg が `ping -t` ごと落とせなかった原因)。フォアグラウンド実行は
    // Ctrl+C graceful shutdown を仕様 (FR-S3) として掲げるため、起動方法に依らず受け付ける。
    #[cfg(windows)]
    // SAFETY: 自プロセスのコンソール属性を既定 (CTRL+C を処理する) へ戻すだけの呼び出し。
    unsafe {
        windows_sys::Win32::System::Console::SetConsoleCtrlHandler(None, 0);
    }
    let config = resolve_run_config(args)?;
    let logs = Arc::new(make_logger(&config)?);
    for w in &config.warnings {
        logs.event(
            EventLogLevel::Info,
            false,
            "config.warning",
            None,
            w,
            EventFields::new(),
        );
    }
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("tokio runtime の初期化に失敗: {e}"))?;
    runtime.block_on(async move {
        let (tx, rx) = tokio::sync::watch::channel(false);
        tokio::spawn(async move {
            if tokio::signal::ctrl_c().await.is_ok() {
                let _ = tx.send(true);
            }
        });
        proxy::run_server(config, logs, rx).await
    })
}
