//! WSL から Windows を経由するフォワードプロキシの共通ロジック (lib クレート)。
//!
//! 実行ファイルは GUI 常駐バイナリ `wslproxy.exe` (`src/bin/gui.rs`) と
//! 検証専用 runner `examples/smoke-run.rs` (配布物外) から使い、
//! 両 bin がこの lib に依存する (FR-A14/A15)。設定読込・プロキシ本体・常駐状態機械・
//! 単一インスタンス・スタートアップ登録・タスクトレイを集約する。
//! 詳細仕様は `docs/spec/`。

pub mod app;
pub mod autodetect;
pub mod cidr;
pub mod cli;
pub mod config;
pub mod dnsdiag;
pub mod http;
pub mod live_traffic;
pub mod logging;
pub mod netfilter;
pub mod proxy;
pub mod report;
pub mod srcproc;
pub mod tap;

// 常駐アプリの Windows 連携 (単一インスタンス / スタートアップ登録 / トレイ /
// セッション終了観測) は Windows 限定。
#[cfg(windows)]
pub mod endsession;
#[cfg(windows)]
pub mod instance;
#[cfg(windows)]
pub mod startup;
#[cfg(windows)]
pub mod tray;
