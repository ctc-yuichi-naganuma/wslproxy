use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::num::{NonZeroU64, NonZeroUsize};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::RwLock;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender, TrySendError, sync_channel};
use std::thread::JoinHandle;
use std::time::Duration;

use super::manager::hardlink_count;

/// `stopped_sinks` のビット (ADR-0007)。bit0=conn / bit1=event。
pub(super) const SINK_CONN: u8 = 0b01;
pub(super) const SINK_EVENT: u8 = 0b10;

/// 現在停止している sink の bitmask (ADR-0007)。bit0=conn / bit1=event。件数でなく current state で、
/// 復旧 (起動成功 / 成功 reconfigure / clean drain) で clear される。生 `u8` の magic bit (`0b01`/`0b10`)
/// を `LogStats` / `StatusResponse` の消費側へ漏らさず `conn()`/`event()`/`any()` で意味を表す。wire は
/// `AtomicU8` 越しに生ビットで運ぶため `bits()` で encode、`from_bits` が decode 時に未定義ビット
/// (bit2..7) を mask して旧 wire / 破損から守る (private 定数 `SINK_CONN`/`SINK_EVENT` の単一の真実)。
/// `StatusResponse` (serde) も同じ生ビット (`u8`) 表現で運ぶ (`From` 経由で
/// `from_bits` の mask を通る)。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(into = "u8", from = "u8")]
pub struct StoppedSinks(u8);

impl From<StoppedSinks> for u8 {
    fn from(s: StoppedSinks) -> u8 {
        s.bits()
    }
}

impl From<u8> for StoppedSinks {
    fn from(bits: u8) -> Self {
        StoppedSinks::from_bits(bits)
    }
}

impl StoppedSinks {
    /// conn sink が現在停止中か。
    pub fn conn(self) -> bool {
        self.0 & SINK_CONN != 0
    }
    /// event sink が現在停止中か。
    pub fn event(self) -> bool {
        self.0 & SINK_EVENT != 0
    }
    /// いずれかの sink が現在停止中か (トレイ注意表示 / queue 行の出し分け)。
    pub fn any(self) -> bool {
        self.0 != 0
    }
    /// wire / signal encode 用の生ビット。
    pub fn bits(self) -> u8 {
        self.0
    }
    /// wire / signal decode: 未定義ビット (bit2..7) を落として構築する (旧 wire / 破損対策)。
    pub fn from_bits(bits: u8) -> Self {
        Self(bits & (SINK_CONN | SINK_EVENT))
    }
}

/// ログ劣化の可観測性指標 (FR-L7 / ADR-0007)。`status` / wire / tray signal に載せる。劣化は
/// **件数 2 本** (物理 write 失敗 `degraded_write` / 永続化されなかった行 `degraded_drop`) +
/// **現在停止状態** (`stopped_sinks`) + **直近エラー** (`*_last_error`) に集約する。件数の保持は
/// per-sink (`SinkStats`) のままで、ここへは `stats()` 単一読取点で 2 sink 合算した値だけを出す
/// (LogManager 直下の集約 atomic は置かない)。合算 (write+drop) は wire に載せず受信側で計算する。
#[derive(Debug, Clone, Default)]
pub struct LogStats {
    /// 通常 sink (conn/event) の物理 write 失敗の合算件数 (= Σ`SinkStats.write_failures`)。
    pub degraded_write: u64,
    /// どこにも永続化されなかった行の合算件数 (= Σ`SinkStats.dropped`)。queue full / writer 停止 /
    /// Closing / Reconfiguring / always-on 救済失敗 / stop timeout 残量。
    pub degraded_drop: u64,
    /// 現在停止している sink。件数でなく current state。復旧で clear される ([`StoppedSinks`])。
    pub stopped_sinks: StoppedSinks,
    /// 実効 sink が stdout へ縮退しているか (I2)。常駐 daemon でファイル書込不可により stdout
    /// (GUI subsystem では不可視) へフォールバックした恒久 degraded 状態を機械可読に surface する。
    /// いずれかの sink が stdout なら true。foreground `run` は正常に stdout のため対象外 (status 非経由)。
    pub stdout_fallback: bool,
    pub conn_queue_len: u64,
    pub event_queue_len: u64,
    pub conn_queue_capacity: u64,
    pub event_queue_capacity: u64,
    pub conn_last_error: Option<String>,
    pub event_last_error: Option<String>,
}

/// トレイ signal への投影 (ADR-0007 / FR-L7)。`publish_status` が 3 つの atomic signal へ store する
/// 唯一の値で、劣化件数の合算 (`degraded_write + degraded_drop`) と停止状態・stdout 縮退をまとめる。
/// `&Daemon` 依存の `publish_status` を直接 unit 化しにくいため、合算ロジックを純関数として切り出して
/// 単体検証する。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TraySignals {
    /// トレイ「ログ劣化 累積N件」用の合算件数 (write + drop)。受信側計算のためここで合算する。
    pub degraded_total: u64,
    /// 現在停止している sink (トレイ「ログ停止あり」は `any()` で点灯)。
    pub stopped: StoppedSinks,
    /// stdout 縮退 (件数でも停止でもない別軸の恒久 degraded)。
    pub stdout_fallback: bool,
}

impl LogStats {
    /// トレイ signal 3 値への投影 (`publish_status` の唯一の射影点)。劣化件数の合算は wire に載せず
    /// 受信側で計算する契約のため、ここ (daemon プロセス内の受信側) で `write + drop` を合算する。
    pub fn tray_signals(&self) -> TraySignals {
        TraySignals {
            degraded_total: self.degraded_write + self.degraded_drop,
            stopped: self.stopped_sinks,
            stdout_fallback: self.stdout_fallback,
        }
    }
}

/// サイズローテーション方針 (FR-L4)。`tracing-appender` を使わず std のみで実装する。
/// `Off` のとき従来どおり append のみ (`log_rotation = "off"`)。`Stdout` sink には適用しない
/// (`run` 等で実効 sink が stdout の場合は rotation no-op)。
///
/// 不変条件を**型で**閉じる: 回転無効 (`Off`) は閾値を持たず、回転有効
/// (`Size`) は `max_bytes > 0` かつ `max_files >= 1` を `NonZero*` で表現する。これにより
/// 「有効だが閾値 0」のような不正状態が crate 内のリテラル構築でも表現不能になる (旧 struct +
/// `enabled` bool は番兵 0 を `pub(crate)` フィールドへ書けてしまう穴があった)。生成は
/// `off()` / `size()` のみを正規入口とする。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RotationPolicy {
    /// 回転無効 (append のみ)。`log_rotation = "off"` と初期 sink 用。
    Off,
    /// size 回転。`max_bytes` 超過で世代を繰り上げ、`max_files` 世代まで保持する。
    Size {
        /// 回転トリガとなる active file のサイズ閾値 (byte)。`log_max_size_mb` の MiB を byte 換算。
        max_bytes: NonZeroU64,
        /// active file を含まない保持世代数 (`log_max_files`)。
        max_files: NonZeroUsize,
    },
}

impl RotationPolicy {
    /// 無効 (append のみ) の方針。`log_rotation = "off"` と初期 sink 用。
    pub fn off() -> Self {
        RotationPolicy::Off
    }

    /// size 回転を有効にした方針。型の不変条件 (`max_bytes > 0` かつ `max_files >= 1`) を構築時に
    /// `NonZero*` で強制する。`max_files` の上限など追加のドメイン検証は
    /// 呼び出し側 (config) が行う。不正値は呼び出し側が利用者向けメッセージへ変換できるよう
    /// `Err` で返す。
    pub(crate) fn size(max_bytes: u64, max_files: usize) -> Result<Self, String> {
        let max_bytes = NonZeroU64::new(max_bytes)
            .ok_or_else(|| "回転閾値 (max_bytes) は 1 以上である必要があります".to_string())?;
        let max_files = NonZeroUsize::new(max_files)
            .ok_or_else(|| "保持世代数 (max_files) は 1 以上である必要があります".to_string())?;
        Ok(RotationPolicy::Size {
            max_bytes,
            max_files,
        })
    }
}

/// ファイル sink の状態。回転判定のため書込済みサイズを抱え、回転中に旧 handle を
/// 一時的に手放せるよう `file` を `Option` にする。各 write 終了時に `file` は必ず
/// 「使用可能な handle (`Some`)」か「`None` + sink 別 last_error に実エラー」のいずれかへ
/// 収束させる (壊れた handle を `Some` のまま残さない / `None` の無音 no-op を作らない)。
pub(super) struct FileSink {
    /// 回転で rename する実体パス。symlink のときは解決済み (生 symlink を rename すると entry 自体が
    /// 動いて target を切り離すため、実ファイルを指す)。
    path: PathBuf,
    /// 現在の active file handle。回転中・open 失敗時のみ一時的に `None`。
    file: Option<File>,
    /// open 時の `metadata().len()` を起点に、書込ごとに UTF-8 byte 長を加算した推定サイズ。
    written: u64,
    policy: RotationPolicy,
    /// 回転が途中失敗した後の再回転抑止フラグ。チェーン (remove .max → shift → active→.1) は
    /// 非アトミックで、active→.1 前に失敗すると旧世代だけ繰り上がる。これを毎 write 再試行すると
    /// 行を書かずに世代を削り続けるため、一度失敗したら回転を止めて active へ append 継続する
    /// (FR-L4 の「失敗時は append 継続」と整合)。reconfigure で新 sink になると解除される。
    rotation_failed: bool,
    /// 回転が `rotation_failed` で恒久停止に転じた直後に立て、診断 event を一度だけ出すための
    /// 1-shot フラグ。LogManager が `take_rotation_disable_report` で消費する。
    rotation_disable_pending: bool,
}

impl FileSink {
    /// active path を append で開き、`written` を実サイズで初期化した sink を作る。
    pub(super) fn open(path: &Path, policy: RotationPolicy) -> io::Result<FileSink> {
        let (file, len) = open_append_sized(path)?;
        // 回転は実ファイルを rename するため、symlink なら実体へ解決して保持する。通常パスは
        // 余計な `\\?\` 前置を避けるためそのまま (canonicalize は symlink のときだけ使う)。
        // canonicalize が失敗 (直前の open は成功しているので稀) したときは生 symlink パスへ
        // フォールバックする。この場合に限り回転で symlink entry 自体が rename され target が
        // 切り離される既知の縮退があるが、解決不能なパスで回転を止めるよりログ継続を優先する。
        let path = if path.is_symlink() {
            std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
        } else {
            path.to_path_buf()
        };
        Ok(FileSink {
            path,
            file: Some(file),
            written: len,
            policy,
            rotation_failed: false,
            rotation_disable_pending: false,
        })
    }

    /// 回転が恒久停止に転じたことの 1-shot 報告を取り出す (取得後はクリア)。診断 event を二重に
    /// 出さないよう、停止転換 1 回につき 1 度だけ `true` を返す。
    fn take_rotation_disable_report(&mut self) -> bool {
        std::mem::take(&mut self.rotation_disable_pending)
    }

    /// 1 行を書く。回転判定は 1 回だけ行い、rotate 直後に再判定しない (空ファイルの無限回転を
    /// 防ぐ単一決定契約)。判定 → (必要なら) rotate → 無条件 write → `written` 更新の一方向。
    ///
    /// 回転失敗時はログ欠落を避けるため可能な限り現 active へ append を継続するが、回転失敗の実
    /// `io::Error` を返して write failure として surface する (FR-L7)。
    fn write_line(&mut self, line: &str) -> io::Result<()> {
        let line_len = line.len() as u64; // UTF-8 byte 長 (file byte と一致, chars().count() 不可)。
        // 回転判定 (単一)。active が空 (`written == 0`) のときは回転しない: 1 行が閾値より
        // 大きくても空ファイルを作って即回転し続けず、その 1 行を現 active へ書く。
        let mut rotate_err: Option<io::Error> = None;
        if let RotationPolicy::Size { max_bytes, .. } = self.policy
            && self.file.is_some()
            && !self.rotation_failed
            && self.written > 0
            && self.written.saturating_add(line_len) > max_bytes.get()
            && let Err(e) = self.rotate()
        {
            // 回転失敗: 以後の再回転を抑止し (途中失敗チェーンの毎 write 反復で世代を削らない)、
            // 現 active へ append 継続を試みる (データ保全)。実エラーは後で返す。回転が恒久停止に
            // 転じたことを 1-shot で報告し、LogManager が診断 event を一度だけ出せるようにする。
            self.rotation_failed = true;
            self.rotation_disable_pending = true;
            rotate_err = Some(e);
        }
        // `file.is_some()` ガード: 前回 rotate が active を rename 後に新 active open まで失敗すると
        // `file=None` + 旧 `written` が残る。ここで回転せず直後の再 open で `written` を整合させることで、
        // 行を書かず rotate を反復して保持世代 (`.1->.2->...`) を削り続ける事故を防ぐ (回転 1 回分の遅延)。

        // handle を確定させる。rotate が `None` を残した / 前回失敗で `None` の場合は再 open。
        if self.file.is_none() {
            match open_append_sized(&self.path) {
                Ok((f, len)) => {
                    self.file = Some(f);
                    self.written = len;
                }
                Err(e) => {
                    // 復旧失敗: `None` + last_error 確定状態へ (呼び出し側が failure 計上)。
                    self.file = None;
                    return Err(rotate_err.unwrap_or(e));
                }
            }
        }

        let f = self.file.as_mut().expect("handle present after ensure");
        match f.write_all(line.as_bytes()).and_then(|()| f.flush()) {
            Ok(()) => {
                self.written = self.written.saturating_add(line_len);
                // 行は書けたが、先行の回転失敗があれば failure として返す (FR-L7)。
                match rotate_err {
                    Some(e) => Err(e),
                    None => Ok(()),
                }
            }
            Err(e) => {
                // 書込失敗: handle が壊れた可能性があるため手放し、次回 write で再 open させる。
                self.file = None;
                Err(rotate_err.unwrap_or(e))
            }
        }
    }

    /// 世代 chain を 1 つずつ繰り上げ、新しい空の active を開く。旧 active handle を先に
    /// 手放してから rename する。削除対象/移動元が存在しない (`NotFound`) 場合は成功扱いで
    /// スキップする (初回回転で `.1` 以降が無いのは正常)。
    fn rotate(&mut self) -> io::Result<()> {
        // rename 前に現 handle を手放す (Windows の sharing violation 回避)。
        self.file = None;
        // 回転は `Size` のときのみ呼ばれる (write_line のガード)。`Off` は防御的に no-op。
        let max = match self.policy {
            RotationPolicy::Size { max_files, .. } => max_files.get(),
            RotationPolicy::Off => return Ok(()),
        };
        // 最古世代 (`.max`) を削除。
        remove_if_exists(&rotated_name(&self.path, max))?;
        // `.(N-1) -> .N` を大きい番号側から繰り上げ (既存世代を上書きしない)。
        for generation in (1..max).rev() {
            rename_if_exists(
                &rotated_name(&self.path, generation),
                &rotated_name(&self.path, generation + 1),
            )?;
        }
        // active -> .1。
        rename_if_exists(&self.path, &rotated_name(&self.path, 1))?;
        // 新しい空の active を開く。
        let (file, _len) = open_append_sized(&self.path)?;
        self.file = Some(file);
        self.written = 0;
        Ok(())
    }
}

// ===== 非ブロッキング writer パイプライン =====
//
// hot path (proxy/http/app/ipc) は整形済み 1 行を sink ごとの bounded `sync_channel` へ
// `try_send` するだけ。sink ごとに専用 OS スレッドが `FileSink` を単独所有し、受信 → 書込 →
// 回転 → flush する。回転中も hot path は非ブロック。満杯時は drop + counter。

/// writer スレッドへ渡すメッセージ。`Line` は整形済み 1 行 (改行込み)。`FlushAndStop` は早期
/// wake のヒント (停止の正は sender drop による channel disconnect)。
pub(super) enum WriterMsg {
    Line(String),
    FlushAndStop,
}

/// bounded channel 容量 (設定化までは固定値)。
pub(super) const QUEUE_CAPACITY: usize = 8192;
/// writer の recv タイムアウト (定期 flush / 停止検知の応答性)。
const WRITER_RECV_TIMEOUT: Duration = Duration::from_millis(200);
/// always-on 診断送出の有界 deadline (無期限ブロックしない)。
pub(super) const ALWAYS_ON_DEADLINE: Duration = Duration::from_millis(200);
/// always-on 診断 retry の sleep 粒度 (busy spin を避ける)。
pub(super) const ALWAYS_ON_RETRY_BACKOFF: Duration = Duration::from_millis(1);
/// reconfigure / shutdown の bounded stop タイムアウト。
pub(super) const STOP_TIMEOUT: Duration = Duration::from_secs(5);
/// emergency ファイルの上限 (通常回転とは別枠 1 MiB + 1 世代)。
const EMERGENCY_MAX_BYTES: u64 = 1024 * 1024;

/// `LogManager` の状態。`AtomicU8` に符号化して producer が lock-free に `Acquire` load し、
/// sender 可視性を得る。値域を型で閉じ、`from_u8` で未知値を `Closing` (drop) に倒すことで、異常な
/// state 値が `match` の捨て腕に落ちて**全ログを無音停止**する事故を防ぐ (`EventLogLevel` と同じ
/// atomic 橋渡しパターン)。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum LogState {
    Running,
    Reconfiguring,
    Closing,
}

impl LogState {
    pub(super) fn to_u8(self) -> u8 {
        match self {
            LogState::Running => 0,
            LogState::Reconfiguring => 1,
            LogState::Closing => 2,
        }
    }

    pub(super) fn from_u8(v: u8) -> Self {
        match v {
            0 => LogState::Running,
            1 => LogState::Reconfiguring,
            // 2 と未知値は Closing (drop) へ。異常値を無音の全ログ停止でなく計上 drop に倒す fail-safe。
            _ => LogState::Closing,
        }
    }
}

/// sink ごとの可観測性指標 (writer スレッドと front が `Arc` で共有)。reconfigure を跨いで累積
/// するため sink ごとに 1 つ生かし続ける (writer 入れ替え時も Arc を引き継ぐ)。
#[derive(Default)]
pub(super) struct SinkStats {
    /// 物理 write 失敗 (`record_error` 由来)。`degraded_write` の集約元 (ADR-0007)。
    pub(super) write_failures: AtomicU64,
    /// どこにも永続化されなかった行 (queue full / Closing / Reconfiguring / always-on 救済失敗 /
    /// stop timeout 残量)。enqueue 段に限らない集約名。`degraded_drop` の集約元 (ADR-0007。旧 drop 系
    /// 5 系統 (enqueue / enqueue_reconfiguring / always-on / stop timeout 残量 / Closing) を統合改名)。
    pub(super) dropped: AtomicU64,
    /// 近似 queue ゲージ。front が try_send 前に +1・失敗で -1、writer が Line 受信で -1。
    pub(super) queue_len: AtomicU64,
    /// writer が回転を恒久停止に転じたとき true。front が `swap(false)` で 1-shot 消費して診断する。
    pub(super) rotation_disable_pending: AtomicBool,
    /// 現在の実効ターゲットが stdout か (I2)。writer 起動時 (start / restart_sink) に設定する。
    /// 常駐 daemon (GUI subsystem) でこれが true = ファイル書込不可で stdout (不可視) へ縮退した状態で、
    /// 監査ログがディスクへ残らない恒久的 degraded を意味する。foreground `run` では正常 (stdout 既定)。
    pub(super) is_stdout: AtomicBool,
    pub(super) last_error: Mutex<Option<String>>,
}

impl SinkStats {
    fn record_error(&self, e: &io::Error) {
        self.write_failures.fetch_add(1, Ordering::Relaxed);
        *self.last_error.lock().unwrap_or_else(|x| x.into_inner()) = Some(e.to_string());
    }

    /// queue ゲージ +1 (front が try_send 前に呼ぶ)。
    pub(super) fn gauge_inc(&self) {
        self.queue_len.fetch_add(1, Ordering::Relaxed);
    }

    /// queue ゲージ -1 rollback (front が enqueue 失敗時に `gauge_inc` を取り消す)。`Relaxed` で十分
    /// (durable 化を伴わないため happens-before を作る必要がない)。
    pub(super) fn gauge_rollback(&self) {
        let _ = self
            .queue_len
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |v| {
                Some(v.saturating_sub(1))
            });
    }

    /// queue ゲージ -1 (writer が 1 行を durable 化した後に呼ぶ)。`Release` で先行する write_failures /
    /// last_error 更新の happens-before を作り、`queue_len==0` を `Acquire` 観測した側がその結果を
    /// 確実に観測できるようにする。`gauge_rollback` との差はこの順序のみ。
    fn gauge_dec_durable(&self) {
        let _ = self
            .queue_len
            .fetch_update(Ordering::Release, Ordering::Relaxed, |v| {
                Some(v.saturating_sub(1))
            });
    }

    /// producer 側の enqueue drop。`gauge_inc` 済みの 1 行を writer へ渡せなかったときに呼ぶ:
    /// ゲージを rollback し `dropped` を 1 計上する。この 2 つは producer の drop 経路で
    /// **常に対**で起きる (writer の `gauge_dec_durable` と違いここで完結する) ため、片方の付け忘れを
    /// 構造的に防ぐべく 1 メソッドへ束ねる。停止状態 (`stopped_sinks`) の mark 等の追加処理は制御経路が
    /// 明示する (drop の種類で異なるため guard には含めない)。
    fn drop_enqueued(&self) {
        self.gauge_rollback();
        self.dropped.fetch_add(1, Ordering::Relaxed);
    }

    /// gauge を伴わない lost line を `dropped` へ素の +n 計上する (ADR-0007)。`drop_enqueued`
    /// (gauge 対) と別経路: always-on 救済失敗 / stop timeout 残量 / Closing / Reconfiguring の
    /// ように gauge_inc を経ていない欠落行に使う (gauge rollback すると未 inc を負に振らせるため)。
    pub(super) fn record_lost_line(&self, n: u64) {
        if n > 0 {
            self.dropped.fetch_add(n, Ordering::Relaxed);
        }
    }
}

/// writer スレッドが単独所有する出力先。`FileSink` の `Mutex` を撤去し、回転を 1 スレッドに閉じる。
pub(super) enum WriterTarget {
    Stdout,
    File(FileSink),
    /// テスト専用: 常に書込失敗する sink。write failure / last_error / counter を決定論的に検証する。
    #[cfg(test)]
    Fail,
    /// テスト専用: gate が false の間 1 行目で停止し続ける sink。queue を満杯にして enqueue drop
    /// (満杯) パスを決定論的に検証する。gate を true にすると以後は黙って成功扱いで drain する。
    #[cfg(test)]
    Block(Arc<AtomicBool>),
}

impl WriterTarget {
    fn write_line(&mut self, line: &str, stats: &SinkStats) {
        match self {
            WriterTarget::Stdout => {
                let so = std::io::stdout();
                let mut h = so.lock();
                if let Err(e) = h.write_all(line.as_bytes()).and_then(|()| h.flush()) {
                    stats.record_error(&e);
                }
            }
            WriterTarget::File(sink) => {
                let r = sink.write_line(line);
                if sink.take_rotation_disable_report() {
                    stats
                        .rotation_disable_pending
                        .store(true, Ordering::Relaxed);
                }
                if let Err(e) = r {
                    stats.record_error(&e);
                }
            }
            #[cfg(test)]
            WriterTarget::Fail => stats.record_error(&io::Error::other("test sink (always fails)")),
            #[cfg(test)]
            WriterTarget::Block(gate) => {
                while !gate.load(Ordering::Acquire) {
                    std::thread::sleep(Duration::from_millis(1));
                }
                // 解放後は黙って成功扱い (drop しないので drain で queue が空く)。
            }
        }
    }
}

/// writer スレッドのループ。`Line` を書込+回転+flush し、`FlushAndStop` は早期 wake のヒントとして
/// 扱う。停止の正は全 sender drop による channel disconnect で、その時点まで残務を drain+flush して
/// から完了 channel へ通知する。
fn writer_loop(
    rx: Receiver<WriterMsg>,
    mut target: WriterTarget,
    stats: Arc<SinkStats>,
    done: SyncSender<()>,
) {
    loop {
        match rx.recv_timeout(WRITER_RECV_TIMEOUT) {
            Ok(WriterMsg::Line(s)) => {
                // 書込+flush 完了後にゲージを減らす。queue_len==0 は「全行が durable」を意味し、
                // テストの drain・status の「未処理行」表示の意味が一貫する。
                target.write_line(&s, &stats);
                stats.gauge_dec_durable();
            }
            // 早期 wake のヒント。これ単体で「後続が無い」とは判定しない。
            Ok(WriterMsg::FlushAndStop) => {}
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }
    // 停止状態は制御経路 (stop_sink/restart_sink) が `stopped_sinks` で管理する (ADR-0007)。
    // writer_loop 末尾では触らない (復旧後の残留点灯を避けるため hot path/writer から状態を触らない)。
    let _ = done.send(());
}

/// front 側の sink ハンドル。`sender` は publish slot (`RwLock<Option<..>>`)。producer は `try_read`
/// で non-blocking に取得する (reconfigure の write lock とぶつかれば drop)。
///
/// ロック規律 (整合は型ではなく外部規律で担保する): hot path の `enqueue` は `sender` のみ参照する。
/// `join`/`done` の lock→take は reconfigure/shutdown の control 経路 (`LogManager::control` で直列化)
/// 配下に限る。3 ロックは独立だが、3 つを同時に差し替える `stop_sink`/`restart_sink` が control lock 下
/// でしか走らないため「sender 差し替え済みだが join 古いまま」のような中間状態を hot path は観測しない。
pub(super) struct SinkChannel {
    pub(super) sender: RwLock<Option<SyncSender<WriterMsg>>>,
    pub(super) join: Mutex<Option<JoinHandle<()>>>,
    pub(super) done: Mutex<Option<Receiver<()>>>,
    pub(super) stats: Arc<SinkStats>,
}

impl SinkChannel {
    /// 新 writer を起動し publish 済みハンドルを作る。`stats` は sink 寿命で共有する。
    pub(super) fn start(target: WriterTarget, stats: Arc<SinkStats>) -> SinkChannel {
        stats
            .is_stdout
            .store(matches!(target, WriterTarget::Stdout), Ordering::Relaxed);
        let (tx, join, done) = spawn_writer(target, Arc::clone(&stats));
        SinkChannel {
            sender: RwLock::new(Some(tx)),
            join: Mutex::new(Some(join)),
            done: Mutex::new(Some(done)),
            stats,
        }
    }

    /// producer から 1 行を non-blocking に enqueue する。queue ゲージを try_send 前に +1、
    /// 失敗 (Full/Disconnected/publish 不可) で `drop_enqueued` (rollback + 計上) する。
    /// writer へ渡せたら `true`、drop したら `false` を返す (呼び出し側の自己診断 surface 判定に使う)。
    pub(super) fn enqueue(&self, line: String) -> bool {
        self.stats.gauge_inc();
        // try_read: reconfigure の write lock 中なら待たず drop する (hot path をブロックしない)。
        let Ok(guard) = self.sender.try_read() else {
            self.stats.drop_enqueued();
            return false;
        };
        match guard.as_ref() {
            Some(tx) => match tx.try_send(WriterMsg::Line(line)) {
                Ok(()) => true,
                Err(TrySendError::Full(_)) => {
                    self.stats.drop_enqueued();
                    false
                }
                Err(TrySendError::Disconnected(_)) => {
                    // hot path から停止状態を触らない (ADR-0007)。Disconnected は reconfigure/shutdown の
                    // sender drop 中のみで、制御経路 (stop_sink) が `stopped_sinks` の権威。drop だけ計上。
                    self.stats.drop_enqueued();
                    false
                }
            },
            None => {
                self.stats.drop_enqueued();
                false
            }
        }
    }
}

/// writer スレッドを起動し (sender, join, 完了 receiver) を返す。
pub(super) fn spawn_writer(
    target: WriterTarget,
    stats: Arc<SinkStats>,
) -> (SyncSender<WriterMsg>, JoinHandle<()>, Receiver<()>) {
    let (tx, rx) = sync_channel::<WriterMsg>(QUEUE_CAPACITY);
    let (done_tx, done_rx) = sync_channel::<()>(1);
    let join = std::thread::spawn(move || writer_loop(rx, target, stats, done_tx));
    (tx, join, done_rx)
}

/// 緊急フォールバック。post-worker の always-on 診断が event channel へ送れないときに、active
/// `events.jsonl` とは別の `events.emergency.jsonl` (bounded・追記専用) へ best-effort で 1 行残す。
/// foreground/stdout モードは file sink を持たないため stderr へ出す。
pub(super) struct Emergency {
    /// `<event_dir>/events.emergency.jsonl` (file-sink モード)。stdout モード (file sink 不在) は
    /// None。`path` が唯一の真実で、reconfigure 後の追従は `set_for_event` の path 更新だけで足りる。
    path: Mutex<Option<PathBuf>>,
    /// 複数スレッドからの直接 append で行混在しないよう直列化する。
    lock: Mutex<()>,
}

impl Emergency {
    pub(super) fn for_event(event: Option<&Path>) -> Emergency {
        Emergency {
            path: Mutex::new(event.and_then(emergency_path_for)),
            lock: Mutex::new(()),
        }
    }

    /// テスト専用: 緊急ファイル先を明示する (stdout モードは `None`)。
    #[cfg(test)]
    pub(super) fn for_test(path: Option<PathBuf>) -> Emergency {
        Emergency {
            path: Mutex::new(path),
            lock: Mutex::new(()),
        }
    }

    /// reconfigure 後、有効な event ディレクトリへ緊急ファイル先を追従させる (degraded 時は
    /// 旧ディレクトリのまま呼ばれない)。
    pub(super) fn set_for_event(&self, event: Option<&Path>) {
        *self.path.lock().unwrap_or_else(|e| e.into_inner()) = event.and_then(emergency_path_for);
    }

    /// 整形済み 1 行 (改行込み) を緊急経路へ best-effort で書く。**durable に残せたら `true`**
    /// (ADR-0007: durable 判定の単一の真実)。file 成功=true / file 失敗=false / stdout モード
    /// (file sink 不在) は stderr へ best-effort 出力するが、background daemon (GUI subsystem) では
    /// stderr 未接続=不可視になり得るため durable とみなさず `false` を返す (呼び出し側が drop 計上)。
    /// `#[must_use]`: durability 結果を握り潰すと ADR-0007 が解消した silent-drop が再発するため。
    #[must_use]
    pub(super) fn write(&self, line: &str) -> bool {
        let path = self.path.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let Some(p) = path else {
            eprint!("{line}");
            return false;
        };
        let _g = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        emergency_append(&p, line).is_ok()
    }
}

/// event ログパスから緊急ファイルパス (`events.emergency.jsonl`) を導く。
fn emergency_path_for(event: &Path) -> Option<PathBuf> {
    let parent = event.parent()?;
    Some(parent.join("events.emergency.jsonl"))
}

/// 緊急ファイルへ 1 行追記する。bounded (1 MiB + 1 世代) を保ち、symlink は拒否する。
fn emergency_append(path: &Path, line: &str) -> io::Result<()> {
    // alias 拒否 (ログ出力先の `reject_alias_path` と同契約。regular file のみ)。
    if path.is_symlink() {
        return Err(io::Error::other("emergency log is a symlink"));
    }
    let cur = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    if cur > 0 && cur.saturating_add(line.len() as u64) > EMERGENCY_MAX_BYTES {
        // 最小 rename chain: 旧 .1 を消して active→.1。失敗しても追記は試みる。
        let g1 = rotated_name(path, 1);
        let _ = std::fs::remove_file(&g1);
        let _ = std::fs::rename(path, &g1);
    }
    let mut f = OpenOptions::new().create(true).append(true).open(path)?;
    // open 後の link count 検証で TOCTOU を縮小する (ログ出力先の検証と同趣旨)。
    if hardlink_count(path).is_some_and(|n| n > 1) {
        return Err(io::Error::other("emergency log is a hardlink"));
    }
    f.write_all(line.as_bytes())?;
    f.flush()
}

/// active path を append で開き、実サイズ (`metadata().len()`) を併せて返す。
fn open_append_sized(path: &Path) -> io::Result<(File, u64)> {
    let file = OpenOptions::new().create(true).append(true).open(path)?;
    let len = file.metadata().map(|m| m.len()).unwrap_or(0);
    Ok((file, len))
}

/// 回転失敗を避けるため、`NotFound` を成功扱いでスキップして削除する。
fn remove_if_exists(path: &Path) -> io::Result<()> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

/// 移動元が無い (`NotFound`) 場合は成功扱いでスキップして rename する。初回回転で `.1` 以降が
/// 存在しないのは正常なため、ここを失敗扱いにしない。
fn rename_if_exists(from: &Path, to: &Path) -> io::Result<()> {
    match std::fs::rename(from, to) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

/// 回転後ファイル名を導出する。**拡張子の前に世代番号を挿入**し、`.jsonl` 等の拡張子を
/// 維持する。std の `Path::file_stem()` / `Path::extension()` セマンティクスで dot 判定を委ね、
/// 手書きしない (`.proxy` の先頭 dot は拡張子でない / `.proxy.log` の `log` は拡張子)。
///
/// `gen=1` が最新、数字が大きいほど古い世代。`report.rs` からも import して命名規約を
/// 共有する (重複実装を避けるための単一定義点)。
pub(crate) fn rotated_name(path: &Path, generation: usize) -> PathBuf {
    let stem = path.file_stem().map(|s| s.to_string_lossy().into_owned());
    let ext = path.extension().map(|e| e.to_string_lossy().into_owned());
    let file_name = match (stem, ext) {
        (Some(stem), Some(ext)) => format!("{stem}.{generation}.{ext}"),
        (Some(stem), None) => format!("{stem}.{generation}"),
        // file_name 不在 (".." 等) は通常のログパスでは起きないが、安全側で末尾に付す。
        (None, _) => format!(
            "{}.{generation}",
            path.file_name()
                .map(|n| n.to_string_lossy())
                .unwrap_or_default()
        ),
    };
    match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p.join(file_name),
        _ => PathBuf::from(file_name),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::logging::EventLogLevel;
    use crate::logging::test_support::{rot_dir, rot_policy, try_symlink_file};

    #[test]
    fn unopened_sink_reopens_without_re_rotating() {
        // 前回 rotate が active rename 後の open 失敗で file=None / written=旧サイズのまま残った
        // 状態を再現し、次の write が行を書かずに世代を繰り上げ続けない (保持世代を削らない) ことを確認。
        let dir = std::env::temp_dir();
        let active = dir.join(format!(
            "wnp-norerotate-{:?}.jsonl",
            std::thread::current().id()
        ));
        let gen1 = rotated_name(&active, 1);
        let gen2 = rotated_name(&active, 2);
        for p in [&active, &gen1, &gen2] {
            let _ = std::fs::remove_file(p);
        }
        std::fs::write(&active, "old\n").unwrap();
        std::fs::write(&gen1, "gen1\n").unwrap();
        let policy = RotationPolicy::size(1000, 3).unwrap();
        // file=None + 旧 written (閾値超) を直接構築 (rotate 後の open 失敗状態)。
        let mut sink = FileSink {
            path: active.clone(),
            file: None,
            written: 5000,
            policy,
            rotation_failed: false,
            rotation_disable_pending: false,
        };
        sink.write_line("new\n").unwrap();
        assert!(!gen2.exists(), "未 open のまま再回転して世代を繰り上げない");
        assert_eq!(
            std::fs::read_to_string(&gen1).unwrap(),
            "gen1\n",
            ".1 は保持"
        );
        assert_eq!(
            std::fs::read_to_string(&active).unwrap(),
            "old\nnew\n",
            "再 open して active へ追記"
        );
        for p in [&active, &gen1] {
            let _ = std::fs::remove_file(p);
        }
    }

    #[test]
    fn rotation_suppressed_after_failure() {
        // rotation_failed=true の間は閾値超でも回転せず active へ append する (途中失敗チェーンの
        // 毎 write 反復で世代を削らないため)。
        let dir = std::env::temp_dir();
        let active = dir.join(format!(
            "wnp-rotsuppress-{:?}.jsonl",
            std::thread::current().id()
        ));
        let gen1 = rotated_name(&active, 1);
        let _ = std::fs::remove_file(&active);
        let _ = std::fs::remove_file(&gen1);
        std::fs::write(&active, "old\n").unwrap();
        let policy = RotationPolicy::size(10, 3).unwrap();
        let mut sink = FileSink::open(&active, policy).unwrap();
        sink.rotation_failed = true;
        sink.written = 5000; // 閾値超を強制
        sink.write_line("new\n").unwrap();
        assert!(!gen1.exists(), "rotation_failed 中は回転しない");
        assert_eq!(
            std::fs::read_to_string(&active).unwrap(),
            "old\nnew\n",
            "active へ append 継続"
        );
        let _ = std::fs::remove_file(&active);
    }

    #[test]
    fn open_resolves_symlinked_active_to_real_file() {
        // symlink を active に指定したとき、回転対象 (sink.path) は symlink でなく実体を指す
        // (symlink entry を rename して target を切り離さない)。symlink を作れない環境はスキップ。
        let dir = std::env::temp_dir();
        let tid = format!("{:?}", std::thread::current().id()).replace(['(', ')'], "");
        let real = dir.join(format!("wnp-real-{tid}.jsonl"));
        let link = dir.join(format!("wnp-link-{tid}.jsonl"));
        let _ = std::fs::remove_file(&link);
        let _ = std::fs::remove_file(&real);
        std::fs::write(&real, "").unwrap();
        if !try_symlink_file(&real, &link) {
            return; // 権限なし (Windows 等): スキップ
        }
        let sink = FileSink::open(&link, RotationPolicy::off()).unwrap();
        assert!(!sink.path.is_symlink(), "sink.path は symlink を解決済み");
        assert_eq!(
            std::fs::canonicalize(&sink.path).unwrap(),
            std::fs::canonicalize(&real).unwrap(),
            "回転対象は実体ファイルを指す"
        );
        let _ = std::fs::remove_file(&link);
        let _ = std::fs::remove_file(&real);
    }

    #[test]
    fn tray_signals_projects_sum_and_state() {
        // `publish_status` の seam (LogStats→tray 3 signal 射影 + write+drop 合算)
        // を純関数 `tray_signals` として検証する。件数の取り違え (drop 単独・swap) や合算漏れを捕まえる。
        let stats = LogStats {
            degraded_write: 2,
            degraded_drop: 5,
            stopped_sinks: StoppedSinks::from_bits(SINK_EVENT),
            stdout_fallback: true,
            ..Default::default()
        };
        let sig = stats.tray_signals();
        assert_eq!(sig.degraded_total, 7, "合算は write+drop");
        assert!(!sig.stopped.conn(), "conn は停止していない");
        assert!(sig.stopped.event(), "event 停止が伝播する");
        assert!(sig.stdout_fallback, "stdout 縮退が伝播する");

        // 劣化なし: 合算 0・停止なし・縮退なし。
        let clean = LogStats::default().tray_signals();
        assert_eq!(clean.degraded_total, 0);
        assert!(!clean.stopped.any());
        assert!(!clean.stdout_fallback);
    }

    #[test]
    fn stopped_sinks_from_bits_masks_undefined_bits() {
        // wire / signal decode で未定義ビット (bit2..7) を落とす (旧 wire / 破損対策。ADR-0007)。
        let s = StoppedSinks::from_bits(0b1111_1111);
        assert!(s.conn() && s.event());
        assert_eq!(
            s.bits(),
            SINK_CONN | SINK_EVENT,
            "未定義ビットは mask される"
        );
    }

    // --- サイズローテーション ---

    #[test]
    fn rotated_name_inserts_generation_before_extension() {
        // 拡張子前に世代番号を挿入 (std Path セマンティクス)。
        let base = Path::new("base");
        assert_eq!(
            rotated_name(&base.join("proxy.log"), 1),
            base.join("proxy.1.log")
        );
        assert_eq!(
            rotated_name(&base.join("connections.jsonl"), 2),
            base.join("connections.2.jsonl")
        );
        // 拡張子なし / dotfile。
        assert_eq!(rotated_name(&base.join("proxy"), 1), base.join("proxy.1"));
        assert_eq!(rotated_name(&base.join(".proxy"), 1), base.join(".proxy.1"));
        assert_eq!(
            rotated_name(&base.join(".proxy.log"), 1),
            base.join(".proxy.1.log")
        );
    }

    #[test]
    fn rotation_chain_shifts_and_drops_oldest() {
        // 各行 6 byte ("lineN\n")、閾値 10、保持 2 世代。.1 が最新・数字が大きいほど古い。
        let dir = rot_dir("chain");
        let path = dir.join("connections.jsonl");
        let mut sink = FileSink::open(&path, rot_policy(10, 2)).unwrap();
        for i in 1..=4 {
            sink.write_line(&format!("line{i}\n")).unwrap();
        }
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "line4\n");
        assert_eq!(
            std::fs::read_to_string(rotated_name(&path, 1)).unwrap(),
            "line3\n"
        );
        assert_eq!(
            std::fs::read_to_string(rotated_name(&path, 2)).unwrap(),
            "line2\n"
        );
        // 保持上限超過の最古世代 (line1) は削除され、.3 は作られない。active は消さない。
        assert!(!rotated_name(&path, 3).exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rotation_chain_shift_preserves_order_three_plus_generations() {
        // 既存世代の繰り上げは大きい番号側から行う必要がある (昇順だと `.1->.2` が
        // 先に走って `.2` を上書き破壊する)。max_files=3 で `.1`/`.2`/`.3` をすべて埋め、各世代の
        // 内容が正しい世代へ降順シフトで対応することを固定する (max_files=2 だけでは連鎖が 1 段)。
        let dir = rot_dir("chain3");
        let path = dir.join("connections.jsonl");
        let mut sink = FileSink::open(&path, rot_policy(10, 3)).unwrap();
        // 各行 6 byte ("lineN\n")、閾値 10 なので 2 行目以降は毎回 1 回転する。
        for i in 1..=5 {
            sink.write_line(&format!("line{i}\n")).unwrap();
        }
        // active=line5、.1=line4、.2=line3、.3=line2。最古 line1 は保持上限超で削除。
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "line5\n");
        assert_eq!(
            std::fs::read_to_string(rotated_name(&path, 1)).unwrap(),
            "line4\n"
        );
        assert_eq!(
            std::fs::read_to_string(rotated_name(&path, 2)).unwrap(),
            "line3\n"
        );
        assert_eq!(
            std::fs::read_to_string(rotated_name(&path, 3)).unwrap(),
            "line2\n"
        );
        assert!(!rotated_name(&path, 4).exists(), ".4 は作られない");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn first_rotation_with_missing_rotated_files_succeeds() {
        // 初回回転は `.1` 以降が存在しない。NotFound を成功扱いにして active -> .1 まで進む。
        let dir = rot_dir("first");
        let path = dir.join("proxy.log");
        let mut sink = FileSink::open(&path, rot_policy(6, 3)).unwrap();
        sink.write_line("aaaaa\n").unwrap(); // 6 byte, written=6
        sink.write_line("bbbbb\n").unwrap(); // 6+6>6 → 初回回転
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "bbbbb\n");
        assert_eq!(
            std::fs::read_to_string(rotated_name(&path, 1)).unwrap(),
            "aaaaa\n"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn oversize_line_does_not_rotate_loop() {
        // 1 行が閾値より大きくても、空 active からは回転しない (空ファイル無限回転の禁止)。
        let dir = rot_dir("oversize");
        let path = dir.join("proxy.log");
        let mut sink = FileSink::open(&path, rot_policy(4, 3)).unwrap();
        sink.write_line("hello\n").unwrap(); // 6 > 4 だが空 active → 回転せず active に残す
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "hello\n");
        assert!(
            !rotated_name(&path, 1).exists(),
            "空 active からは回転しない"
        );
        // 次の行: active 非空 → 1 回だけ回転し、その 1 行が新 active に残る。
        sink.write_line("world\n").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "world\n");
        assert_eq!(
            std::fs::read_to_string(rotated_name(&path, 1)).unwrap(),
            "hello\n"
        );
        assert!(!rotated_name(&path, 2).exists(), "回転は 1 回だけ");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn startup_over_threshold_rotates_before_first_write() {
        // 起動時点で active が既に閾値超過なら、初回 write 前に回転する。
        let dir = rot_dir("startup");
        let path = dir.join("proxy.log");
        std::fs::write(&path, b"already-over-threshold\n").unwrap();
        let mut sink = FileSink::open(&path, rot_policy(8, 3)).unwrap();
        sink.write_line("new\n").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "new\n");
        assert!(
            std::fs::read_to_string(rotated_name(&path, 1))
                .unwrap()
                .contains("already-over-threshold")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn write_line_recovers_from_none_handle_or_stays_failed() {
        // 復旧も失敗した場合: file=None + Err を返す (無音 no-op にしない)。親を作れば次 write で
        // None から再 open して書ける (handle 不変条件)。
        let dir = rot_dir("recover");
        let path = dir.join("sub").join("proxy.log"); // 親 "sub" 不在
        let mut sink = FileSink {
            path: path.clone(),
            file: None,
            written: 0,
            policy: RotationPolicy::off(),
            rotation_failed: false,
            rotation_disable_pending: false,
        };
        assert!(sink.write_line("x\n").is_err(), "親不在で open 失敗");
        assert!(sink.file.is_none(), "失敗状態は None + Err 確定");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        sink.write_line("y\n").unwrap();
        assert!(sink.file.is_some(), "None から再 open して復帰");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "y\n");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn logstate_and_level_u8_roundtrip() {
        // 型ガード: enum↔AtomicU8 の往復が全 variant で保たれること。decode 側の腕忘れによる
        // silent collapse (異常 state で全ログ無音停止 / level 誤判定) を検出する。
        for st in [
            LogState::Running,
            LogState::Reconfiguring,
            LogState::Closing,
        ] {
            assert_eq!(LogState::from_u8(st.to_u8()), st);
        }
        for lv in [
            EventLogLevel::Off,
            EventLogLevel::Info,
            EventLogLevel::Debug,
        ] {
            assert_eq!(EventLogLevel::from_u8(lv.to_u8()), lv);
        }
        // 未知値は安全側へ収束する (Closing=計上される drop / Info=既定粒度)。
        assert_eq!(LogState::from_u8(99), LogState::Closing);
        assert_eq!(EventLogLevel::from_u8(99), EventLogLevel::Info);
    }
}
