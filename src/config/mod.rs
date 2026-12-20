//! 設定の読み込み・上書き・検証。
//!
//! 優先順位は **CLI 引数 > TOML 設定ファイル > 既定値** (FR-C3)。auto では
//! さらに **CLI > TOML > 自動検出 > 既定** (FR-C3)。`FileConfig` が TOML、
//! `CliOverrides` が CLI 上書き、`Config` が検証済みの最終形。検証は fail-closed:
//! 不整合は起動失敗にする (SEC-1〜8)。
//!
//! ネットワーク依存パラメータ (listen_addr / allow_cidr) は `NetParams` に分離する。
//! `network_mode=nat|mirrored` では起動時に確定 (`NetSource::Fixed`)、`auto` では
//! `.wslconfig` から起動時・再判定時に算出する (`NetSource::Auto`, `docs/spec/network.md`)。

mod auto;
mod file;
mod resolved;
mod validation;

#[cfg(test)]
mod test_support;

pub use auto::*;
pub use file::*;
pub use resolved::*;
