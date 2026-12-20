use crate::cidr::Cidr;
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};

use super::resolved::ValueSource;

pub(super) fn parse_cidrs(raw: &[String]) -> Result<Vec<Cidr>, String> {
    raw.iter().map(|s| s.parse::<Cidr>()).collect()
}

/// `.max(1)` 系 (`max_resolved_ips_to_try` / `max_connections`) の値と由来を解決する。
/// `Some(0)`→`Adjusted`(値 `1`)、`Some(v>=1)`→`File`、`None`→`Default`(既定値)。
/// `0` は「上限なし」ではなく最も厳しい cap=1 へ着地するため、timeout 系 (`resolve_timeout_ms`)
/// と同じく警告する (cap=1 は dual-stack の family フォールバック (FR-P8) と probe ラウンド
/// (AC-53c) を無効化するので、黙って丸めると意図と正反対の設定になる)。
pub(super) fn resolve_min1_usize(
    name: &str,
    value: Option<usize>,
    default: usize,
    warnings: &mut Vec<String>,
) -> (usize, ValueSource) {
    match value {
        Some(0) => {
            warnings.push(format!(
                "{name}=0 は 1 未満のため 1 に丸めます (0 は「上限なし」ではありません)"
            ));
            (1, ValueSource::Adjusted)
        }
        Some(v) => (v, ValueSource::File),
        None => (default, ValueSource::Default),
    }
}

/// timeout 値 (ms) を解決する。未指定は既定 (`Default`)、`1` 未満 (=0) は 0ms timeout=即時
/// 失敗になるため既定へ丸めて警告する (`Adjusted`)。有効値は `File`。新規 timeout キーと
/// 既存 timeout キーで共用する。値と由来を返す。
pub(super) fn resolve_timeout_ms(
    name: &str,
    value: Option<u64>,
    default: u64,
    warnings: &mut Vec<String>,
) -> (u64, ValueSource) {
    match value {
        Some(v) if v < 1 => {
            warnings.push(format!(
                "{name}={v} は 1ms 未満 (即時失敗) のため既定 {default}ms に丸めます"
            ));
            (default, ValueSource::Adjusted)
        }
        Some(v) => (v, ValueSource::File),
        None => (default, ValueSource::Default),
    }
}

/// `log_dir` を絶対パスへ正規化する。絶対指定はそのまま、相対指定は config ファイルの
/// あるディレクトリ (`config_dir`) 基準で絶対化する (config-file-first)。基準が無い (設定ファイル
/// 不在の全既定 / CLI override のみ) のに相対指定なら fail-closed で起動失敗する。絶対化は
/// 字句的な `join` のみ (ファイル未作成でも確定させる。symlink 解決は logging の alias 拒否
/// と logging の alias 拒否に委ねる)。
pub(super) fn absolutize_log_dir(raw: &str, config_dir: Option<&Path>) -> Result<PathBuf, String> {
    let p = PathBuf::from(raw);
    if p.is_absolute() {
        return Ok(p);
    }
    match config_dir {
        Some(dir) => Ok(dir.join(p)),
        None => Err(format!(
            "相対 log_dir ({raw}) は設定ファイルからの相対基準が必要です。\
             設定ファイルを使うか、log_dir に絶対パスを指定してください"
        )),
    }
}

/// listen アドレスをパースし、`0.0.0.0` と IPv6 を拒否する (SEC-5)。
pub(super) fn parse_listen_addr(s: &str) -> Result<Ipv4Addr, String> {
    let s = s.trim();
    if s.contains(':') {
        return Err(format!("listen_addr は IPv4 のみ対応です (IPv6 不可): {s}"));
    }
    let addr: Ipv4Addr = s.parse().map_err(|_| format!("不正な listen_addr: {s}"))?;
    if addr.is_unspecified() {
        return Err("listen_addr に 0.0.0.0 は使えません".to_string());
    }
    Ok(addr)
}
