//! 常駐アプリの状態機械とプロキシ監督。
//!
//! app 層がプロセス寿命を持ち、proxy 層 (`proxy::serve`) は listener epoch と接続処理を
//! 担う。両者を分離することで pause / restart で auto 監視や状態管理を壊さない (`docs/spec/network.md`)。
//!
//! - 状態: `Starting` / `Running` / `Paused` / `Restarting` / `Error` / `Stopping`。
//! - コマンド: `Start` / `Pause` / `Restart` / `Stop` / `Status`。
//! - `Start` は未起動時の起動だけでなく、`Paused` / `Error` からの再試行にも使う。
//! - `Restart` は「設定ファイル再読み込み + 起動時 CLI 上書きの再適用」。
//!
//! 制御要求は `ControlRequest` として `mpsc` で送られ (トレイ → 状態機械)、応答は
//! `oneshot` で返す。proxy の状態は `ProxyEvent` で受け、Running / Error 等へ反映する。

use crate::config::ResolvedParam;
use crate::logging::StoppedSinks;
use serde::{Deserialize, Serialize};
use tokio::sync::oneshot;

mod daemon;
pub mod foreground;
mod handlers;
mod status_format;

pub use handlers::*;
pub use status_format::*;

/// 常駐アプリの状態 (FR-A10)。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AppState {
    Starting,
    Running,
    /// auto NAT 判定だが vEthernet(WSL) 出現待ち。listener は無い。
    /// `Error` とは区別し、ツールチップ/status に待機理由を表示する (FR-A10)。
    Waiting,
    Paused,
    Restarting,
    Error,
    Stopping,
}

impl AppState {
    pub fn label(self) -> &'static str {
        match self {
            AppState::Starting => "起動中",
            AppState::Running => "実行中",
            AppState::Waiting => "待機中",
            AppState::Paused => "一時停止中",
            AppState::Restarting => "再起動中",
            AppState::Error => "エラー",
            AppState::Stopping => "終了処理中",
        }
    }

    /// トレイ等へ共有するための数値化。
    pub fn to_u8(self) -> u8 {
        match self {
            AppState::Starting => 0,
            AppState::Running => 1,
            AppState::Paused => 2,
            AppState::Restarting => 3,
            AppState::Error => 4,
            AppState::Stopping => 5,
            AppState::Waiting => 6,
        }
    }

    pub fn from_u8(v: u8) -> AppState {
        match v {
            1 => AppState::Running,
            2 => AppState::Paused,
            3 => AppState::Restarting,
            4 => AppState::Error,
            5 => AppState::Stopping,
            6 => AppState::Waiting,
            _ => AppState::Starting,
        }
    }
}

/// 制御コマンド (トレイ発)。
#[derive(Debug, Clone)]
pub enum Command {
    /// 起動 / 再開 (トレイの `開始`)。起動条件の差分検出 (旧 FR-A2 の `signature` / `bare`) は
    /// ADR-0015 で撤去した — 上書きを載せて送れる外部クライアントが消えたため。
    Start,
    Pause,
    Restart,
    Stop,
    Status,
}

/// 制御応答。
// `Status` は他バリアントより大きいが、低頻度の制御メッセージを oneshot で 1 回返すだけで
// あり、box 化の間接コストに見合わないため variant サイズ差は許容する。
#[allow(clippy::large_enum_variant)]
#[derive(Debug)]
pub enum Reply {
    Message(String),
    Status(StatusResponse),
    Error(String),
}

/// `status` 応答 (FR-A13)。
///
/// 直列化の消費者は現在いない — 唯一の直列化先だった IPC wire (`ipc.rs` の `StatusEnvelope`)
/// は ADR-0015 で撤去した。`Serialize` / `Deserialize` の derive は残骸で、要否は別途判断する。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StatusResponse {
    pub running: bool,
    pub state: String,
    pub listen_addr: Option<String>,
    pub port: u16,
    /// 処理中のアクティブ接続数 (接続元フィルタ通過済み。`ConnTap::active`)。
    pub active_connections: u64,
    pub config_path: Option<String>,
    pub last_error: Option<String>,
    pub has_overrides: bool,
    /// 接続ログの出力先 (FR-L)。実効パス。`None` は stdout / 未確定。
    pub conn_log_path: Option<String>,
    /// 動作ログの出力先 (FR-L)。
    pub event_log_path: Option<String>,
    /// 動作ログの粒度 (`off`/`info`/`debug`)。
    pub event_log_level: String,
    /// 接続ログ sink の直近書込エラー文言 (FR-L7)。write 失敗の sink 手掛かり。
    pub conn_log_last_error: Option<String>,
    /// 動作ログ sink の直近書込エラー文言 (FR-L7)。
    pub event_log_last_error: Option<String>,
    // --- ログ劣化指標 (FR-L7 / ADR-0007)。件数 2 本 + 停止状態へ集約。合算は受信側計算。 ---
    /// 物理 write 失敗の 2 sink 合算件数。
    pub degraded_write: u64,
    /// どこにも永続化されなかった行の 2 sink 合算件数 (queue full / 停止 / Closing / Reconfiguring /
    /// 救済失敗 / stop timeout 残量)。トレイの合算 (write+drop) はこの 2 本から受信側で計算する。
    pub degraded_drop: u64,
    /// 現在停止している sink。件数でなく **current state** (復旧で clear)。[`StoppedSinks`]。
    pub stopped_sinks: StoppedSinks,
    /// 実効 sink が stdout へ縮退しているか (I2)。常駐でファイル書込不可により stdout (GUI 不可視)
    /// へフォールバックし監査ログがディスクに残らない恒久 degraded を機械可読に示す (件数と別軸)。
    pub stdout_fallback: bool,
    pub conn_queue_len: u64,
    pub event_queue_len: u64,
    pub conn_queue_capacity: u64,
    pub event_queue_capacity: u64,
    /// 設定パラメータ表 (A)。採用値と由来 (FR-A13)。`config` 未解決時は空。
    pub params: Vec<ResolvedParam>,
    /// 実効ネットワーク値 (B): 実行時に bind されている network_mode (NAT / Mirrored)。
    /// 待機中 / Error / 未 bind では `None` (未確定)。
    pub effective_network_mode: Option<String>,
    /// 実効ネットワーク値 (B): 実行時の実許可 allow_cidr リスト。未確定時 `None`。
    pub effective_allow_cidr: Option<String>,
    /// auto 稼働中の再判定が未解決 (切替保留) の理由。`Running` を
    /// 維持したまま貼り替えを保留している間だけ `Some` (例: `.wslconfig` は NAT 化済みだが
    /// vEthernet(WSL) 出現待ち)。FR-A10/FR-A13。
    pub pending_rebind: Option<String>,
    /// ライブトラフィックの URL (`http://127.0.0.1:<port>/live?token=..`。FR-D7)。
    /// `live_traffic = true` で listener 稼働中のみ `Some`。token を含むため人間向け status
    /// テキストには出さず、露出経路は**トレイの `ライブトラフィック` / `接続ログレポート` から
    /// 既定ブラウザを開く経路だけ**に限る (プロセス外へ出す口は無い。ADR-0015)。
    pub live_traffic_url: Option<String>,
    /// ライブトラフィックが有効なのに listener を起動できない理由 (bind 失敗等。FR-D5)。
    /// トレイが「無効 (未設定)」と誤案内せず実原因
    /// (ポート競合等) を示すために使う。起動成功でクリアされる。
    pub live_traffic_error: Option<String>,
}

/// 制御要求 (コマンド + 応答チャネル)。
#[derive(Debug)]
pub struct ControlRequest {
    pub command: Command,
    pub reply: oneshot::Sender<Reply>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn state_labels_are_distinct() {
        let all = [
            AppState::Starting,
            AppState::Running,
            AppState::Waiting,
            AppState::Paused,
            AppState::Restarting,
            AppState::Error,
            AppState::Stopping,
        ];
        for (i, a) in all.iter().enumerate() {
            for b in &all[i + 1..] {
                assert_ne!(a.label(), b.label());
            }
        }
    }

    #[test]
    fn state_u8_roundtrips() {
        for s in [
            AppState::Starting,
            AppState::Running,
            AppState::Waiting,
            AppState::Paused,
            AppState::Restarting,
            AppState::Error,
            AppState::Stopping,
        ] {
            assert_eq!(AppState::from_u8(s.to_u8()), s);
        }
    }
}
