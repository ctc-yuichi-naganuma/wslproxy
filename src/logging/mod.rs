//! JSONL ロギング (FR-L)。接続ログと動作ログを別 sink に分離する。
//!
//! - **接続ログ** (`type="connection"`): 監査・集計向け。1 接続 1 レコード、低粒度、安定
//!   スキーマ。手書き JSON (`write_kv_*`) を維持し、互換のため**追加のみ**で進める。
//! - **動作ログ** (`type="event"`): 診断向け。状態遷移・処理段階・判定根拠をイベント
//!   ストリームで記録する。`level` (off/info/debug) で粒度を絞り、`fields` は `serde_json`
//!   で直列化する (配列/null/ネストを安全に扱う)。
//!
//! `LogManager` が 2 系統の `LogSink` を束ねる。接続ログと動作ログは同一フォルダ配下の固定別名
//! (`connections.jsonl` / `events.jsonl`) へ分離するため、通常ファイルなら同一ファイルへ混在しない
//! (NFR-3)。symlink / hardlink で同一実体を指す出力先は起動時に拒否する (`reject_alias_path`)。
//! 出力先は内部可変 (`RwLock`) で、`reconfigure`
//! により restart 時に貼り替えられる。書込失敗は sink ごとにカウントし `status` / トレイへ
//! surface する (FR-L7)。致命診断 (config / listener bind 失敗) は `always_on` で
//! `event_log_level=off` でも event sink へ書き、無音にしない (AC-36)。

mod manager;
mod paths;
mod schema;
mod sink;
#[cfg(test)]
mod test_support;

pub use manager::*;
pub use paths::*;
pub use schema::*;
pub use sink::*;
