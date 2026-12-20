//! プロキシ本体: listener / accept ループ / CONNECT トンネル / 平文 HTTP 転送 /
//! DNS+内部宛先フィルタ / アイドルタイムアウト付き中継 / graceful shutdown /
//! auto モードの listener 貼り替え (`docs/spec/network.md`)。

use crate::config::{AutoOutcome, Config, NetParams, NetworkMode, resolve_auto_netparams};
use crate::http;
use crate::logging::{
    ClosedReason, ConnLog, ConnMethod, DnsErrorKind, EventFields, EventLogLevel, LogManager,
    Outcome, Reason,
};
use crate::netfilter::InternalDestPolicy;
use crate::srcproc::SrcProcResolver;
use crate::tap::ConnTap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Semaphore, mpsc, watch};
use tokio::time::timeout;

mod connection;
mod errors;
mod server;
mod socks;
#[cfg(test)]
mod test_support;
mod tunnel;

pub(crate) use connection::*;
pub(crate) use errors::*;
pub use server::*;
use socks::*;
pub(crate) use tunnel::*;

/// 中継バッファ 1 枚のバイト数。CONNECT トンネル (上り/下りで 2 枚) と平文 HTTP の
/// リクエストボディ転送が共有する。**接続ごとに確保する** (プールは持たない) ため、
/// `max_connections` 倍が中継バッファの上限になる。config には出さない。
pub(crate) const RELAY_BUF_BYTES: usize = 16 * 1024;

/// 共有実行コンテキスト。
pub(crate) struct Shared {
    pub config: Config,
    pub logs: Arc<LogManager>,
    /// 接続イベントの tap。app が生成し `serve` 経由で受け取る (`logs` と同じ配り方)。
    pub tap: Arc<ConnTap>,
    pub internal_policy: InternalDestPolicy,
    /// 接続元プロセスの resolver。ホスト発接続の `src_process` を per-connection
    /// タスクが best-effort で解決する (TTL スナップショット / キャッシュを epoch 内で共有)。
    pub src_proc: SrcProcResolver,
    /// 接続受付ごとに採番する単調増加 conn_id。accept 直後・semaphore 前に
    /// `fetch_add` するため、上限拒否を含む全経路が conn_id を持つ。
    conn_seq: AtomicU64,
}

impl Shared {
    /// accept した接続に conn_id を採番する (1 始まり)。
    fn next_conn_id(&self) -> u64 {
        self.conn_seq.fetch_add(1, Ordering::Relaxed)
    }

    /// 動作ログを書く糖衣 (`self.logs.event` への委譲)。
    fn event(
        &self,
        level: EventLogLevel,
        always_on: bool,
        event: &str,
        conn_id: Option<u64>,
        message: &str,
        fields: EventFields,
    ) {
        self.logs
            .event(level, always_on, event, conn_id, message, fields);
    }
}
