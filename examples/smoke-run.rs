//! スモーク検証専用のフォアグラウンド runner。
//!
//! `smoke.ps1` / `smoke-ssm-tunnel.ps1` の器。CLI `run` と同一の lib 経路
//! ([`wslproxy::app::foreground::run_foreground`] = 設定解決 → JSONL ロガー →
//! `proxy::run_server`) を console サブシステムで回し、Ctrl+C で graceful shutdown する。
//!
//! - **配布物ではない**: `examples/` は `cargo build --release --bins` にも
//!   `package-release.ps1` にも含まれない。ビルドは
//!   `cargo build --release --example smoke-run`。
//! - GUI 常駐本体を器にしない理由 (FR-A7 mutex + トレイ常駐が本番常駐と並走できない) は
//!   `docs/architecture/README.md` の「実行ファイル構成」を参照。
//! - CLI `run` (`wslproxyctl.exe`) は ADR-0014 で撤去済み。フォアグラウンド実行の器は本 runner だけで、
//!   この runner がスモークの唯一の器である。

use clap::Parser;
use std::process::ExitCode;

fn main() -> ExitCode {
    let args = wslproxy::cli::RunArgs::parse();
    match wslproxy::app::foreground::run_foreground(&args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("[fatal] {e}");
            ExitCode::FAILURE
        }
    }
}
