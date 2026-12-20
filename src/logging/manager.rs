use serde_json::Value;
use std::path::Path;
#[cfg(test)]
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};
use std::sync::mpsc::TrySendError;
use std::time::{Duration, Instant};

use super::schema::{
    ConnLog, EventFields, EventLogLevel, LOG_SCHEMA_VERSION, now_timestamp, write_kv_null,
    write_kv_num, write_kv_str,
};
use super::sink::{
    ALWAYS_ON_DEADLINE, ALWAYS_ON_RETRY_BACKOFF, Emergency, FileSink, LogState, LogStats,
    QUEUE_CAPACITY, RotationPolicy, SINK_CONN, SINK_EVENT, STOP_TIMEOUT, SinkChannel, SinkStats,
    StoppedSinks, WriterMsg, WriterTarget, spawn_writer,
};

/// 接続ログ / 動作ログを別 sink (専用 writer スレッド) へ非ブロッキングに渡すログ基盤。
/// reconfigure / shutdown は writer の stop→start で行う。
pub struct LogManager {
    /// [`LogState`] を `AtomicU8` に符号化して保持する。
    state: AtomicU8,
    /// reconfigure と shutdown を相互排他する control lock (hot path は触らない)。
    control: Mutex<()>,
    /// `event_log_level` (reconfigure 中も即時更新する front 側 filter)。
    level: AtomicU8,
    conn: SinkChannel,
    event: SinkChannel,
    /// 現在停止している sink (bit0=conn / bit1=event)。件数でなく **current state** (ADR-0007)。
    /// `restart_sink`/`stop_sink` の制御経路 (hot path 非経由) からのみ `mark_stopped`/`clear_stopped`
    /// で set/clear する。復旧 (起動成功 / 成功 reconfigure / clean drain) で clear し永続点灯しない。
    stopped_sinks: AtomicU8,
    emergency: Emergency,
    /// `stop_sink` の bounded stop 待ち時間 (ミリ秒)。通常は [`STOP_TIMEOUT`]。writer が wedge した
    /// ときの degraded 経路をテストが実時間 5s を待たずに決定論で検証できるよう注入可能にする
    /// (本番は構築時に `STOP_TIMEOUT` 固定)。
    stop_timeout_ms: AtomicU64,
}

impl LogManager {
    /// 全 stdout の `LogManager` (フォアグラウンド既定 / テスト用)。
    pub fn stdout() -> Self {
        LogManager::from_targets(
            WriterTarget::Stdout,
            WriterTarget::Stdout,
            EventLogLevel::Info,
            Emergency::for_event(None),
        )
    }

    fn from_targets(
        conn: WriterTarget,
        event: WriterTarget,
        event_level: EventLogLevel,
        emergency: Emergency,
    ) -> Self {
        LogManager {
            state: AtomicU8::new(LogState::Running.to_u8()),
            control: Mutex::new(()),
            level: AtomicU8::new(event_level.to_u8()),
            conn: SinkChannel::start(conn, Arc::new(SinkStats::default())),
            event: SinkChannel::start(event, Arc::new(SinkStats::default())),
            stopped_sinks: AtomicU8::new(0),
            emergency,
            stop_timeout_ms: AtomicU64::new(STOP_TIMEOUT.as_millis() as u64),
        }
    }

    /// 実効パス (None=stdout) と level からマネージャを構築する。
    /// 固定 2 名 (`connections.jsonl` / `events.jsonl`) は別 stem の独立 sink。symlink/hardlink は
    /// 起動時に拒否する (regular file のみ契約)。`create_parent=true` で親ディレクトリ作成。
    pub fn build(
        conn: Option<&Path>,
        event: Option<&Path>,
        event_level: EventLogLevel,
        create_parent: bool,
        policy: RotationPolicy,
    ) -> Result<Self, String> {
        if let Some(c) = conn {
            ensure_parent_dir(c, create_parent)?;
            reject_alias_path(c)?;
        }
        if let Some(e) = event {
            ensure_parent_dir(e, create_parent)?;
            reject_alias_path(e)?;
        }
        let conn_target = open_writer_target(conn, create_parent, policy)?;
        let event_target = open_writer_target(event, create_parent, policy)?;
        Ok(LogManager::from_targets(
            conn_target,
            event_target,
            event_level,
            Emergency::for_event(event),
        ))
    }

    /// 出力先 / 回転方針を貼り替える。best-effort で all-or-none は保証しない。
    /// パス検証 (alias/親) の hard failure のみ `Err` を返し稼働中 sink を乱さない。sink stop timeout /
    /// open 失敗は degraded として status (stopped_sinks / last_error) で surface する (ADR-0007)。
    pub fn reconfigure(
        &self,
        conn: Option<&Path>,
        event: Option<&Path>,
        event_level: EventLogLevel,
        create_parent: bool,
        policy: RotationPolicy,
    ) -> Result<(), String> {
        // 検証は control を取る前に行い、hard failure では稼働中 sink を止めない。
        if let Some(c) = conn {
            ensure_parent_dir(c, create_parent)?;
            reject_alias_path(c)?;
        }
        if let Some(e) = event {
            ensure_parent_dir(e, create_parent)?;
            reject_alias_path(e)?;
        }
        let _g = self.control.lock().unwrap_or_else(|e| e.into_inner());
        self.state
            .store(LogState::Reconfiguring.to_u8(), Ordering::Release);
        // level は I/O 資源と独立。sink 切替の成否によらず即時反映する。
        self.level.store(event_level.to_u8(), Ordering::Release);

        let conn_ok = self.restart_sink(&self.conn, SINK_CONN, conn, create_parent, policy);
        let event_ok = self.restart_sink(&self.event, SINK_EVENT, event, create_parent, policy);
        // 緊急ファイル先は event sink が健全なときのみ新ディレクトリへ追従させる。
        if event_ok {
            self.emergency.set_for_event(event);
        }
        self.state
            .store(LogState::Running.to_u8(), Ordering::Release);

        if !conn_ok || !event_ok {
            // degraded は `stopped_sinks` (restart_sink が mark 済み) が surface する (ADR-0007:
            // reconfigure_failures 事象カウンタは撤去)。状態遷移の通知として always-on を 1 本残す。
            self.event(
                EventLogLevel::Info,
                true,
                "logging.reconfigure_failed",
                None,
                "ログ設定の再適用が degraded で終わりました (status を確認してください)",
                EventFields::new()
                    .with("conn_ok", conn_ok)
                    .with("event_ok", event_ok),
            );
        }
        Ok(())
    }

    /// 旧 writer を bounded stop → 新 writer を start する。stop timeout / open 失敗の sink は
    /// 新 writer を起動せず degraded のまま残す (同一 active file への二重 writer を避ける)。
    fn restart_sink(
        &self,
        sink: &SinkChannel,
        sink_bit: u8,
        path: Option<&Path>,
        create_parent: bool,
        policy: RotationPolicy,
    ) -> bool {
        if !self.stop_sink(sink, sink_bit) {
            // bounded stop timeout: writer がストール。新 writer を起動しない (二重 writer 回避)。
            // stop_sink が `stopped_sinks` を mark 済み・残量を `dropped` へ計上済み (ADR-0007)。
            return false;
        }
        let target = match open_writer_target(path, create_parent, policy) {
            Ok(t) => t,
            Err(e) => {
                *sink
                    .stats
                    .last_error
                    .lock()
                    .unwrap_or_else(|x| x.into_inner()) = Some(e);
                self.mark_stopped(sink_bit);
                return false;
            }
        };
        sink.stats
            .is_stdout
            .store(matches!(target, WriterTarget::Stdout), Ordering::Relaxed);
        let (tx, join, done) = spawn_writer(target, Arc::clone(&sink.stats));
        sink.stats.queue_len.store(0, Ordering::Relaxed);
        self.clear_stopped(sink_bit);
        *sink.sender.write().unwrap_or_else(|e| e.into_inner()) = Some(tx);
        *sink.join.lock().unwrap_or_else(|e| e.into_inner()) = Some(join);
        *sink.done.lock().unwrap_or_else(|e| e.into_inner()) = Some(done);
        true
    }

    /// sender を publish slot から外して drop し、writer が channel disconnect まで drain+flush する
    /// のを bounded で待つ。完遂で `true`、timeout で `false` (join せずプロセス継続を優先)。
    fn stop_sink(&self, sink: &SinkChannel, sink_bit: u8) -> bool {
        // sender を外して drop (manager 保持分も消える → 全 sender drop で writer は disconnect)。
        {
            let mut g = sink.sender.write().unwrap_or_else(|e| e.into_inner());
            if let Some(tx) = g.as_ref() {
                // 早期 wake のヒント (best-effort。Full/Disconnected は無視して drop を正とする)。
                let _ = tx.try_send(WriterMsg::FlushAndStop);
            }
            *g = None;
        }
        let done = sink.done.lock().unwrap_or_else(|e| e.into_inner()).take();
        let stop_timeout = Duration::from_millis(self.stop_timeout_ms.load(Ordering::Relaxed));
        let completed = match done {
            Some(rx) => rx.recv_timeout(stop_timeout).is_ok(),
            None => true,
        };
        let join = sink.join.lock().unwrap_or_else(|e| e.into_inner()).take();
        if completed {
            if let Some(j) = join {
                let _ = j.join();
            }
            // クリーン停止 (要求どおり drain を完遂) は failure ではない (=clean drain)。`stopped_sinks`
            // の bit を clear し、reconfigure / shutdown 後に劣化として誤点灯しないようにする (ADR-0007。
            // degraded な timeout 経路では下で mark のまま残す)。
            self.clear_stopped(sink_bit);
            true
        } else {
            // bounded stop timeout: writer が wedge。queue に残った in-flight 行は drain されず失われる
            // (FR-L8 非保証⑤)。残量を `dropped` へ畳み、欠落を黙らせず `degraded_drop` として surface
            // する。gauge を経ていない欠落のため `record_lost_line` (gauge 非対) で計上する。悲観計上
            // (放棄した writer が後で drain しても再計上はしない)。停止は `stopped_sinks` で mark する。
            let residual = sink.stats.queue_len.swap(0, Ordering::Relaxed);
            sink.stats.record_lost_line(residual);
            self.mark_stopped(sink_bit);
            false
        }
    }

    /// `stopped_sinks` に sink-bit を立てる (degraded。ADR-0007)。制御経路からのみ呼ぶ。
    fn mark_stopped(&self, sink_bit: u8) {
        self.stopped_sinks.fetch_or(sink_bit, Ordering::Relaxed);
    }

    /// `stopped_sinks` の sink-bit を下ろす (復旧。ADR-0007)。制御経路からのみ呼ぶ。
    fn clear_stopped(&self, sink_bit: u8) {
        self.stopped_sinks.fetch_and(!sink_bit, Ordering::Relaxed);
    }

    /// テスト専用: `stop_sink` の bounded stop タイムアウトを縮める (wedge した writer の degraded
    /// 経路を実時間 5s を待たずに検証する)。
    #[cfg(test)]
    fn set_stop_timeout_ms(&self, ms: u64) {
        self.stop_timeout_ms.store(ms, Ordering::Relaxed);
    }

    /// テスト専用: 実 reconfigure と同じ状態遷移 (Running→Reconfiguring→Running) の Reconfiguring
    /// 窓中にクロージャを実行する。reconfigure 窓に届いた行の drop 計上を競合なく決定論で検証する
    /// ための最小スコープ helper (ADR-0007: 任意状態の裸 store `set_state_for_test` は撤去し、実
    /// reconfigure と同じ遷移だけを踏む窓に限定する。本番状態機械や公開 API には昇格させない)。
    #[cfg(test)]
    fn in_reconfiguring_window_for_test(&self, f: impl FnOnce()) {
        self.state
            .store(LogState::Reconfiguring.to_u8(), Ordering::Release);
        f();
        self.state
            .store(LogState::Running.to_u8(), Ordering::Release);
    }

    /// テスト専用: 両 sink の writer が全行を durable 化するまで bounded で待つ (async writer の
    /// write→read テストを決定論にする)。閉じない (shutdown と違い以後も書ける)。
    #[cfg(test)]
    fn drain_for_test(&self) {
        for sink in [&self.conn, &self.event] {
            let deadline = Instant::now() + Duration::from_secs(5);
            // `Acquire` で読み、writer の `Release` デクリメント (= 書込結果) と happens-before を
            // 確立する。これで queue_len==0 を観測した後の write_failures / last_error 参照が確実。
            while sink.stats.queue_len.load(Ordering::Acquire) > 0 && Instant::now() < deadline {
                std::thread::yield_now();
            }
        }
    }

    /// テスト専用: 任意の `WriterTarget` と emergency 先からマネージャを組む。
    #[cfg(test)]
    fn for_test(
        conn: WriterTarget,
        event: WriterTarget,
        event_level: EventLogLevel,
        emergency_path: Option<PathBuf>,
    ) -> Self {
        LogManager::from_targets(
            conn,
            event,
            event_level,
            Emergency::for_test(emergency_path),
        )
    }

    /// graceful shutdown。conn→event の順に sender drop + drain + bounded join。timeout 後は
    /// プロセス終了を優先する (未 flush は非保証。FR-L8)。
    pub fn shutdown(&self) {
        let _g = self.control.lock().unwrap_or_else(|e| e.into_inner());
        self.state
            .store(LogState::Closing.to_u8(), Ordering::Release);
        let _ = self.stop_sink(&self.conn, SINK_CONN);
        let _ = self.stop_sink(&self.event, SINK_EVENT);
    }

    /// 現在の動作ログレベル。
    pub fn event_level(&self) -> EventLogLevel {
        EventLogLevel::from_u8(self.level.load(Ordering::Acquire))
    }

    /// 指定レベルのイベントが (always-on でなくても) 出力されるか。debug の `EventFields` 構築
    /// コストを避けるガードに使う。
    pub fn event_enabled(&self, level: EventLogLevel) -> bool {
        self.event_level().allows(level)
    }

    /// 接続ログを 1 行 JSONL で組み立てて conn channel へ非ブロッキングに enqueue する。
    pub fn conn(&self, rec: &ConnLog) {
        self.conn_line(format_conn_line(rec));
    }

    /// 整形済み接続ログ行 (改行込み) を conn channel へ非ブロッキングに enqueue する。
    /// tap へ行を共有する発行点 (`ConnContext`) が [`format_conn_line`] で 1 度だけ整形し
    /// てから呼ぶ (二重整形の回避。整形の正は `format_conn_line` の 1 箇所)。
    pub(crate) fn conn_line(&self, line: String) {
        match LogState::from_u8(self.state.load(Ordering::Acquire)) {
            LogState::Running => {
                self.conn.enqueue(line);
            }
            // Reconfiguring / Closing (および未知値): enqueue せず欠落行を `dropped` (=degraded_drop)
            // へ計上する (gauge_inc を経ていないため record_lost_line。FR-L8 非保証⑤⑦)。
            LogState::Reconfiguring | LogState::Closing => {
                self.conn.stats.record_lost_line(1);
            }
        }
        // conn sink の回転恒久停止 → event channel へ always-on で 1 回退避する (ADR-0007: surface_diag
        // 撤去に伴い直書き。event writer 自身の wedge は event() 側の send_always_on deadline + emergency
        // 縮退が受け止める)。劣化の write_failed 能動通知は行わない。
        // 注: ここで呼ぶ event() は入口で **event sink** の rotation フラグを drain する (conn のフラグは
        // この直前で swap 済み・別 atomic)。1-shot の対象が sink ごとに分かれている前提に依存するため、
        // 将来 event() を「同じ sink のフラグを drain した直後に同 sink で再入」させる変更はしないこと。
        if self
            .conn
            .stats
            .rotation_disable_pending
            .swap(false, Ordering::Relaxed)
        {
            self.event(
                EventLogLevel::Info,
                true,
                "logging.rotation_disabled",
                None,
                "サイズローテーションに失敗したため以後の回転を停止しました (active ログが無制限に増大する可能性)",
                EventFields::new().with("sink", "conn"),
            );
        }
    }

    /// 動作ログを 1 行 JSONL で組み立てて event channel へ渡す。`always_on` 致命診断は
    /// off でも有界 retry で best-effort 送出し、deadline 超過時は emergency へ縮退する。
    /// 劣化 (write 失敗) の能動通知は行わない (ADR-0007: 正は status counter + tray + last_error)。
    pub fn event(
        &self,
        level: EventLogLevel,
        always_on: bool,
        event: &str,
        conn_id: Option<u64>,
        message: &str,
        fields: EventFields,
    ) {
        // event sink の回転恒久停止通知は level / always-on に依存せず必ず drain する (ADR-0007)。
        // off ＋ always-on 診断のみが流れる窓でも通知が stranded しないよう、early return より前に置く。
        self.drain_event_rotation_notice();
        if !(always_on || self.event_level().allows(level)) {
            // FR-L7: off では event sink へ出さない (status / counter のみ)。意図的に出さない。
            return;
        }
        let line = format_event_line(level, event, conn_id, message, fields);
        if always_on {
            // 救済できなければ event sink の drop を 1 計上する (write_emergency_or_drop が
            // 「救済できなければ drop」の単一の真実。ADR-0007 案Y)。
            if !self.send_always_on(&line) {
                self.write_emergency_or_drop(&line);
            }
            return;
        }
        match LogState::from_u8(self.state.load(Ordering::Acquire)) {
            LogState::Running => {
                self.event.enqueue(line);
            }
            // Reconfiguring / Closing (および未知値): enqueue せず欠落行を `dropped` へ計上する
            // (gauge_inc を経ていないため record_lost_line。FR-L8 非保証⑤⑦)。
            LogState::Reconfiguring | LogState::Closing => {
                self.event.stats.record_lost_line(1);
            }
        }
    }

    /// event sink の回転恒久停止 `logging.rotation_disabled` を一度だけ emergency へ退避する (ADR-0007)。
    /// `event()` の全 return 経路より前で呼び、off / always-on のみの窓でも通知が stranded しないように
    /// する。event channel へ入れると自身の wedge へ再投入=再帰するため emergency 経由 (書けず消えたら
    /// drop +1)。劣化の write_failed 能動通知は行わない。
    fn drain_event_rotation_notice(&self) {
        if self
            .event
            .stats
            .rotation_disable_pending
            .swap(false, Ordering::Relaxed)
        {
            self.write_emergency_or_drop(&format_event_line(
                EventLogLevel::Info,
                "logging.rotation_disabled",
                None,
                "サイズローテーションに失敗したため以後の回転を停止しました (active ログが無制限に増大する可能性)",
                EventFields::new().with("sink", "event"),
            ));
        }
    }

    /// always-on 行を emergency へ best-effort 救済し、durable に残せなければ event sink の `dropped`
    /// (=degraded_drop) を 1 計上する (ADR-0007 案Y)。`Emergency::write -> bool` が durable 判定の
    /// 単一の真実、この helper が「救済できなければ drop」の単一の真実。救済成功は無計上 (行は
    /// emergency に残る)。symlink/hardlink 拒否・stdout 不可視で消えた場合も drop に数える。
    fn write_emergency_or_drop(&self, line: &str) {
        if !self.emergency.write(line) {
            self.event.stats.record_lost_line(1);
        }
    }

    /// always-on 診断を event channel へ有界 retry で送る。素の無期限 send は使わない。
    /// deadline 内に送れなければ `false` (呼び出し側が emergency へ縮退)。
    fn send_always_on(&self, line: &str) -> bool {
        let deadline = Instant::now() + ALWAYS_ON_DEADLINE;
        loop {
            if let Ok(guard) = self.event.sender.try_read()
                && let Some(tx) = guard.as_ref()
            {
                self.event.stats.gauge_inc();
                match tx.try_send(WriterMsg::Line(line.to_string())) {
                    Ok(()) => return true,
                    Err(TrySendError::Full(_)) => self.event.stats.gauge_rollback(),
                    Err(TrySendError::Disconnected(_)) => {
                        self.event.stats.gauge_rollback();
                        return false;
                    }
                }
            }
            if Instant::now() >= deadline {
                return false;
            }
            // 短い sleep で retry する。busy yield_now と違い writer が wedge (満杯のまま) でも
            // 1 コアを deadline まで焼かない。always-on 診断専用 (hot path ではない) のため数 ms の
            // 粒度で十分。
            std::thread::sleep(ALWAYS_ON_RETRY_BACKOFF);
        }
    }

    /// ログ劣化指標 (FR-L7 / ADR-0007)。`status` / wire / tray signal の **単一読取点**。`status()`
    /// (StatusResponse build) と `publish_status` (tray signal) の双方がこれを読む (二重 load 解消)。
    pub fn stats(&self) -> LogStats {
        let take_err = |s: &SinkStats| {
            s.last_error
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone()
        };
        LogStats {
            degraded_write: self.degraded_write(),
            degraded_drop: self.degraded_drop(),
            stopped_sinks: StoppedSinks::from_bits(self.stopped_sinks.load(Ordering::Relaxed)),
            stdout_fallback: self.is_stdout_fallback(),
            conn_queue_len: self.conn.stats.queue_len.load(Ordering::Relaxed),
            event_queue_len: self.event.stats.queue_len.load(Ordering::Relaxed),
            // capacity は channel の物理容量 (コンパイル時定数)。degraded (sender=None) でも容量は
            // 変わらないため常に QUEUE_CAPACITY を報告する。稼働状態は stopped_sinks/queue_len が表す
            // (0 にすると queue_len/capacity 使用率が壊れ「容量消失」と誤読される)。
            conn_queue_capacity: QUEUE_CAPACITY as u64,
            event_queue_capacity: QUEUE_CAPACITY as u64,
            conn_last_error: take_err(&self.conn.stats),
            event_last_error: take_err(&self.event.stats),
        }
    }

    /// 物理 write 失敗の 2 sink 合算 (= `degraded_write`)。**private**: 件数を status 経路から状態と
    /// 足すぶり返しを型で防ぐため、`stats()` の単一読取点からのみ呼ぶ (ADR-0007。合算 atomic は持たず
    /// 読み取り時に per-sink を合算する)。
    fn degraded_write(&self) -> u64 {
        self.conn.stats.write_failures.load(Ordering::Relaxed)
            + self.event.stats.write_failures.load(Ordering::Relaxed)
    }

    /// 永続化されなかった行の 2 sink 合算 (= `degraded_drop`)。private (`degraded_write` と同趣旨)。
    fn degraded_drop(&self) -> u64 {
        self.conn.stats.dropped.load(Ordering::Relaxed)
            + self.event.stats.dropped.load(Ordering::Relaxed)
    }

    /// stdout フォールバック (conn/event いずれかの実効先が stdout) か。常駐 (background) では
    /// ファイル書込不可の恒久 degraded を意味する (監査ログが永続化されない)。`stats()` の
    /// `stdout_fallback` がこれを呼ぶ (この事実の単一の真実源。I2 / FR-L7)。
    pub fn is_stdout_fallback(&self) -> bool {
        self.conn.stats.is_stdout.load(Ordering::Relaxed)
            || self.event.stats.is_stdout.load(Ordering::Relaxed)
    }
}

/// 接続ログ 1 行 (改行込み) を FR-L1 スキーマ v=1 で組み立てる。接続ログ行整形の
/// 単一の正: sink への書込 (`LogManager::conn`) と tap の `Finished` が同じ結果を共有し、
/// スキーマの二重定義を構造的に防ぐ。
pub(crate) fn format_conn_line(rec: &ConnLog) -> String {
    let mut line = String::with_capacity(256);
    line.push('{');
    write_kv_num(&mut line, "v", LOG_SCHEMA_VERSION as u128);
    line.push(',');
    write_kv_str(&mut line, "timestamp", &now_timestamp());
    line.push(',');
    write_kv_str(&mut line, "type", "connection");
    line.push(',');
    write_kv_num(&mut line, "conn_id", rec.conn_id as u128);
    line.push(',');
    write_kv_str(&mut line, "client", &rec.client);
    line.push(',');
    write_kv_str(&mut line, "method", rec.method.as_str());
    line.push(',');
    write_kv_str(&mut line, "dest", &rec.dest);
    line.push(',');
    write_kv_str(&mut line, "ua", &rec.ua);
    line.push(',');
    write_kv_str(&mut line, "outcome", rec.outcome.as_str());
    line.push(',');
    // status / reason は矩形に保つため常に出力 (未確定は null)。
    match rec.status {
        Some(s) => write_kv_num(&mut line, "status", s as u128),
        None => write_kv_null(&mut line, "status"),
    }
    line.push(',');
    match rec.reason {
        Some(r) => write_kv_str(&mut line, "reason", r.as_str()),
        None => write_kv_null(&mut line, "reason"),
    }
    line.push(',');
    write_kv_num(&mut line, "bytes_up", rec.bytes_up as u128);
    line.push(',');
    write_kv_num(&mut line, "bytes_down", rec.bytes_down as u128);
    line.push(',');
    write_kv_num(&mut line, "duration_ms", rec.duration_ms);
    line.push(',');
    match &rec.error {
        Some(err) => write_kv_str(&mut line, "error", err),
        None => write_kv_null(&mut line, "error"),
    }
    line.push(',');
    // DNS 失敗の詳細分類。reason=dns_error 以外は矩形維持のため null を明示出力する。
    match rec.reason.and_then(|r| r.dns_error_kind()) {
        Some(kind) => write_kv_str(&mut line, "dns_error_kind", kind.as_str()),
        None => write_kv_null(&mut line, "dns_error_kind"),
    }
    line.push(',');
    // 接続元プロセス名。ホスト発接続のみ best-effort で載る。矩形維持のため null 明示。
    match &rec.src_process {
        Some(p) => write_kv_str(&mut line, "src_process", p),
        None => write_kv_null(&mut line, "src_process"),
    }
    line.push('}');
    line.push('\n');
    line
}

/// 実効パス (None=stdout) から writer の出力先を開く。`create_parent=true` で親作成 (FR-L5)。
fn open_writer_target(
    path: Option<&Path>,
    create_parent: bool,
    policy: RotationPolicy,
) -> Result<WriterTarget, String> {
    let Some(path) = path else {
        return Ok(WriterTarget::Stdout);
    };
    ensure_parent_dir(path, create_parent)?;
    let sink = FileSink::open(path, policy)
        .map_err(|e| format!("ログファイルを開けません ({}): {e}", path.display()))?;
    Ok(WriterTarget::File(sink))
}

/// 動作ログ 1 行 (改行込み) を組み立てる。`fields` は `serde_json` で直列化する。
fn format_event_line(
    level: EventLogLevel,
    event: &str,
    conn_id: Option<u64>,
    message: &str,
    fields: EventFields,
) -> String {
    // 封筒キーは固定スカラーのみのため `conn()` / `append_event_line()` と同じく手書きで順序を
    // 制御する (serde_json::Map は preserve_order 無効だとキーをアルファベット順にソートし、
    // timestamp が埋もれる等の読みにくい並びになる)。任意型 (配列/bool/null/ネスト) を持つ
    // `fields` の値だけ serde_json に直列化を委ねる。
    let mut line = String::with_capacity(256);
    line.push('{');
    write_kv_num(&mut line, "v", LOG_SCHEMA_VERSION as u128);
    line.push(',');
    write_kv_str(&mut line, "timestamp", &now_timestamp());
    line.push(',');
    write_kv_str(&mut line, "type", "event");
    line.push(',');
    write_kv_str(&mut line, "level", level.as_str());
    // 相関キー `conn_id` は固定封筒 (level) の後・可変な内容 (event/message/fields) の前に置く。
    // 接続スコープを持たないイベント (daemon/config 等) では出さない (AC-42 で接続ログと突合)。
    if let Some(id) = conn_id {
        line.push(',');
        write_kv_num(&mut line, "conn_id", id as u128);
    }
    line.push(',');
    write_kv_str(&mut line, "event", event);
    line.push(',');
    write_kv_str(&mut line, "message", message);
    line.push(',');
    // 任意型の `fields` のみ serde_json で直列化する。直列化失敗 (通常は到達不能) でも封筒は壊さず、
    // 値を黙って空オブジェクトへ落とさず sentinel `{"_serialize_error":true}` を残して損失を log 内で
    // 可視化する (I3。診断ストリームの判定根拠が無音で消えるのを防ぐ)。
    line.push_str("\"fields\":");
    let fields_json = serde_json::to_string(&Value::Object(fields.0))
        .unwrap_or_else(|_| String::from("{\"_serialize_error\":true}"));
    line.push_str(&fields_json);
    line.push('}');
    line.push('\n');
    line
}

/// ログ親ディレクトリを用意する (FR-L5)。`create_parent=true` で作成、`false` で存在検証のみ。
/// `reject_alias_path` と `open_target` の前に呼び、存在検証のみモードでも親不在を明確なエラーに
/// する (旧 canonicalize ベースの衝突 / sink 共有判定は撤去済み)。
fn ensure_parent_dir(path: &Path, create_parent: bool) -> Result<(), String> {
    let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) else {
        return Ok(());
    };
    if parent.is_dir() {
        return Ok(());
    }
    if create_parent {
        std::fs::create_dir_all(parent).map_err(|e| {
            format!(
                "ログ親ディレクトリを作成できません ({}): {e}",
                parent.display()
            )
        })
    } else {
        Err(format!(
            "ログ親ディレクトリが存在しません: {}",
            parent.display()
        ))
    }
}

/// ログ出力先パスの alias (symlink / hardlink) を起動時に拒否する。固定 2 名
/// (`connections.jsonl` / `events.jsonl`) は同一フォルダでも別 stem のため、**通常ファイル**なら
/// conn==event・回転世代名衝突は起こり得ない。だが conn/event いずれかが symlink/hardlink で
/// 同一実体や別ディレクトリの実体を指すと、行混在・回転世代破壊・report の世代取りこぼしが残る。
/// これを構造的に排除し「ログは regular file のみ」という契約にする (canonicalize ベースの旧
/// sharing が hardlink alias を取り逃していた穴も塞ぐ)。**存在しないパスは対象外** (これから作る
/// 通常ファイル)。
///
/// **fail-open は意図的**: symlink でないが hardlink 数を確定できない場合は通過させる
/// ([`hardlink_count`] が `None`)。これは検査が善意の誤設定を弾くための best-effort であり、AV /
/// indexer による一時的な共有違反で開けないだけのファイルを起動失敗にしない (FR-L7 と同じ判断)。
/// `None` には 2 経路があり、[`open_target`] の backstop が効くのは前者だけである点に注意する:
/// - (a) `File::open` 自体が失敗した → 直後の [`open_target`] も同じく open に失敗し、明確なエラー
///   で弾く (backstop あり)。
/// - (b) Windows で `File::open` は成功したが `GetFileInformationByHandle` が失敗した
///   (ネットワーク / 特殊 FS 等) → ファイルは開けるので [`open_target`] も成功し、真の hardlink
///   alias がすり抜けうる (backstop なしの真の fail-open)。固定別名のため conn==event の衝突は通常
///   起きず、利用者がログを意図的に hardlink した稀ケースに限られる。特殊 FS 上の正常ファイルを
///   環境要因で起動失敗させない方を優先し、ここは通過させる (FR-L7)。
fn reject_alias_path(path: &Path) -> Result<(), String> {
    if path.is_symlink() {
        return Err(format!(
            "ログ出力先 ({}) が symlink です。ログは通常ファイルのみ対応します \
             (symlink は行混在・回転世代破壊の恐れ)。実ファイルを指すフォルダを log_dir に指定してください",
            path.display()
        ));
    }
    if let Some(n) = hardlink_count(path)
        && n > 1
    {
        return Err(format!(
            "ログ出力先 ({}) が hardlink です (リンク数 {n})。ログは通常ファイルのみ対応します \
             (別名で同一実体を指すと行混在・回転世代破壊の恐れ)",
            path.display()
        ));
    }
    Ok(())
}

/// 既存ファイルの hardlink 数を返す。存在しない / 取得不能 (open・メタデータ取得失敗) なら
/// `None` を返し、呼び出し側 [`reject_alias_path`] は通過させる (意図的 fail-open。理由は同関数 doc)。
/// `> 1` は alias (複数名で同一実体を指す) を意味する。
#[cfg(unix)]
pub(super) fn hardlink_count(path: &Path) -> Option<u64> {
    use std::os::unix::fs::MetadataExt;
    std::fs::symlink_metadata(path)
        .ok()
        .filter(|m| m.is_file())
        .map(|m| m.nlink())
}

/// Windows: `GetFileInformationByHandle` の `nNumberOfLinks` で hardlink 数を得る。
/// std の `File::open` でハンドルを得てから問い合わせる (CreateFileW を直に呼ばない)。
#[cfg(windows)]
pub(super) fn hardlink_count(path: &Path) -> Option<u64> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle,
    };
    let file = std::fs::File::open(path).ok()?;
    // SAFETY: 有効な std File の生ハンドルへ、ゼロ初期化した出力構造体を渡す単純な FFI 呼び出し。
    let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
    let ok = unsafe { GetFileInformationByHandle(file.as_raw_handle() as _, &mut info) };
    if ok == 0 {
        return None;
    }
    Some(info.nNumberOfLinks as u64)
}

#[cfg(not(any(unix, windows)))]
pub(super) fn hardlink_count(_path: &Path) -> Option<u64> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::logging::test_support::{rot_dir, rot_policy, try_symlink_file};
    use crate::logging::{ConnMethod, Outcome, Reason, rotated_name};
    use std::sync::atomic::AtomicBool;

    fn conn_rec(conn_id: u64, method: ConnMethod, dest: &str, outcome: Outcome) -> ConnLog {
        ConnLog::new(
            conn_id,
            "127.0.0.1:5000".into(),
            method,
            dest.into(),
            "ua/1.0".into(),
            outcome,
            if outcome == Outcome::Ok {
                Some(200)
            } else {
                None
            },
            if outcome == Outcome::Ok {
                None
            } else {
                Some(Reason::RelayError)
            },
            1,
            2,
            3,
            if outcome == Outcome::Ok {
                None
            } else {
                Some("理由".into())
            },
            None,
        )
    }

    /// File シンクのマネージャを作り、書いた内容を読み戻すヘルパ。
    fn file_manager(level: EventLogLevel) -> (LogManager, PathBuf, PathBuf) {
        let dir = std::env::temp_dir();
        let conn = dir.join(format!(
            "wnp-conn-{:?}-{level:?}.jsonl",
            std::thread::current().id()
        ));
        let event = dir.join(format!(
            "wnp-event-{:?}-{level:?}.jsonl",
            std::thread::current().id()
        ));
        let _ = std::fs::remove_file(&conn);
        let _ = std::fs::remove_file(&event);
        let mgr = LogManager::build(
            Some(&conn),
            Some(&event),
            level,
            false,
            RotationPolicy::off(),
        )
        .unwrap();
        (mgr, conn, event)
    }

    /// 書込専用 sink で LogManager を組み、両 writer を drain してから読み戻す (async writer の
    /// write→read を決定論にする)。
    fn drain_read(mgr: &LogManager, path: &Path) -> Vec<serde_json::Value> {
        mgr.drain_for_test();
        read_lines(path)
    }

    fn read_lines(path: &Path) -> Vec<serde_json::Value> {
        std::fs::read_to_string(path)
            .unwrap_or_default()
            .lines()
            .filter(|l| !l.is_empty())
            .map(|l| serde_json::from_str(l).expect("valid json line"))
            .collect()
    }

    fn parse_lines(s: &str) -> Vec<serde_json::Value> {
        s.lines()
            .filter(|l| !l.is_empty())
            .map(|l| serde_json::from_str(l).expect("valid json line"))
            .collect()
    }

    /// 緊急ファイル (`events.emergency.jsonl` 相当) の行を読み戻す。未出現は空で返す。
    fn read_emergency(path: &Path) -> Vec<serde_json::Value> {
        match std::fs::read_to_string(path) {
            Ok(s) => parse_lines(&s),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(e) => panic!("緊急ログの読込に失敗: {e}"),
        }
    }

    #[test]
    fn build_rejects_symlink_log_path() {
        // ログ出力先が symlink なら起動失敗 (regular file のみ契約)。symlink を作れない環境は
        // スキップ。
        let dir = std::env::temp_dir();
        let tid = format!("{:?}", std::thread::current().id()).replace(['(', ')'], "");
        let real = dir.join(format!("wnp-alias-real-{tid}.jsonl"));
        let link = dir.join(format!("wnp-alias-link-{tid}.jsonl"));
        let _ = std::fs::remove_file(&link);
        let _ = std::fs::remove_file(&real);
        std::fs::write(&real, "").unwrap();
        if !try_symlink_file(&real, &link) {
            // 権限なし (Developer Mode 外の Windows 等) では symlink を作れずスキップする。本
            // プロジェクトは Windows ネイティブが主対象なので、スキップを stderr へ可視化し
            // 「0 アサーションで PASS」をカバレッジと誤認しないようにする。
            eprintln!(
                "[skip] build_rejects_symlink_log_path: symlink 作成権限なし (Developer Mode 外の Windows 等)。\
                 symlink 拒否分岐は未検証。検証するには Developer Mode で実行する"
            );
            let _ = std::fs::remove_file(&real);
            return;
        }
        let err = match LogManager::build(
            Some(&link),
            None,
            EventLogLevel::Info,
            false,
            RotationPolicy::off(),
        ) {
            Ok(_) => panic!("symlink 出力先は起動失敗のはず"),
            Err(e) => e,
        };
        assert!(err.contains("symlink"), "symlink を拒否: {err}");
        let _ = std::fs::remove_file(&link);
        let _ = std::fs::remove_file(&real);
    }

    #[test]
    fn build_rejects_hardlink_log_path() {
        // ログ出力先が hardlink (リンク数 > 1) なら起動失敗。NTFS / unix とも hard link は
        // 非特権で作れるため OS 非依存で検証する (Windows は GetFileInformationByHandle 経路も通る)。
        let dir = std::env::temp_dir();
        let tid = format!("{:?}", std::thread::current().id()).replace(['(', ')'], "");
        let real = dir.join(format!("wnp-hl-real-{tid}.jsonl"));
        let hard = dir.join(format!("wnp-hl-hard-{tid}.jsonl"));
        let _ = std::fs::remove_file(&hard);
        let _ = std::fs::remove_file(&real);
        std::fs::write(&real, "").unwrap();
        std::fs::hard_link(&real, &hard).unwrap();
        let err = match LogManager::build(
            Some(&hard),
            None,
            EventLogLevel::Info,
            false,
            RotationPolicy::off(),
        ) {
            Ok(_) => panic!("hardlink 出力先は起動失敗のはず"),
            Err(e) => e,
        };
        assert!(err.contains("hardlink"), "hardlink を拒否: {err}");
        let _ = std::fs::remove_file(&hard);
        let _ = std::fs::remove_file(&real);
    }

    #[test]
    fn build_accepts_regular_files() {
        // 通常ファイル (固定 2 名相当) は alias 拒否を通過し正常に開ける。
        let dir = std::env::temp_dir();
        let tid = format!("{:?}", std::thread::current().id()).replace(['(', ')'], "");
        let conn = dir.join(format!("wnp-reg-conn-{tid}.jsonl"));
        let event = dir.join(format!("wnp-reg-event-{tid}.jsonl"));
        for p in [&conn, &event] {
            let _ = std::fs::remove_file(p);
        }
        assert!(
            LogManager::build(
                Some(&conn),
                Some(&event),
                EventLogLevel::Info,
                false,
                RotationPolicy::off(),
            )
            .is_ok()
        );
        for p in [&conn, &event] {
            let _ = std::fs::remove_file(p);
        }
    }

    #[test]
    fn build_rejects_missing_parent_without_create() {
        // 実在しない親ディレクトリ配下のパスを OS 非依存で組む。Windows パス直書き
        // (`Z:\\...`) は Linux では区切り扱いされず単一ファイル名になり、build がリポジトリ
        // 直下に実ファイルを作って commit を汚す (Windows checkout を壊す) ため避ける。
        let missing_parent =
            std::env::temp_dir().join(format!("wnp-missing-{:?}", std::thread::current().id()));
        let _ = std::fs::remove_dir_all(&missing_parent);
        let path = missing_parent.join("proxy.log");
        assert!(
            LogManager::build(
                Some(&path),
                None,
                EventLogLevel::Info,
                false,
                RotationPolicy::off()
            )
            .is_err()
        );
        // create_parent=false なので親もファイルも作られないが、念のため後始末する。
        let _ = std::fs::remove_dir_all(&missing_parent);
    }

    #[test]
    fn conn_log_has_required_fields_and_null_error_on_ok() {
        let (mgr, conn, _event) = file_manager(EventLogLevel::Info);
        mgr.conn(&conn_rec(
            42,
            ConnMethod::Connect,
            "example.com:443",
            Outcome::Ok,
        ));
        let lines = drain_read(&mgr, &conn);
        assert_eq!(lines.len(), 1);
        let r = &lines[0];
        // 新スキーマ: v / timestamp / type / conn_id / ... / status / reason / error。
        assert_eq!(r["v"], LOG_SCHEMA_VERSION);
        assert!(r["timestamp"].is_string(), "timestamp は RFC 3339 文字列");
        assert_eq!(r["type"], "connection");
        assert_eq!(r["conn_id"], 42);
        assert_eq!(r["client"], "127.0.0.1:5000");
        assert_eq!(r["method"], "CONNECT");
        assert_eq!(r["dest"], "example.com:443");
        assert_eq!(r["outcome"], "ok");
        assert_eq!(r["status"], 200);
        assert!(r.get("bytes_up").is_some());
        assert!(r.get("bytes_down").is_some());
        assert!(r.get("duration_ms").is_some());
        // ok 時は reason / error を null で明示出力 (省略しない)。
        assert!(r["reason"].is_null(), "ok の reason は null");
        assert!(r["error"].is_null(), "ok の error は null");
    }

    #[test]
    fn conn_log_includes_error_and_reason_on_failure() {
        let (mgr, conn, _event) = file_manager(EventLogLevel::Info);
        mgr.conn(&conn_rec(7, ConnMethod::Unknown, "-", Outcome::Rejected));
        let lines = drain_read(&mgr, &conn);
        assert_eq!(lines[0]["method"], "UNKNOWN");
        assert_eq!(lines[0]["dest"], "-");
        assert_eq!(lines[0]["outcome"], "rejected");
        assert_eq!(lines[0]["error"], "理由");
        // 失敗時は reason が安定 enum 文字列で出る。
        assert_eq!(lines[0]["reason"], "relay_error");
    }

    #[test]
    fn conn_log_includes_ua() {
        // 接続ログに ua が常時出力される (Part B / FR-L1・AC-41)。
        let (mgr, conn, _event) = file_manager(EventLogLevel::Info);
        let mut rec = conn_rec(1, ConnMethod::Http, "h:80", Outcome::Ok);
        rec.ua = "x".into();
        mgr.conn(&rec);
        let lines = drain_read(&mgr, &conn);
        assert_eq!(lines[0]["ua"], "x");
    }

    #[test]
    fn ua_injection_is_escaped() {
        // SEC キモ: 生 `"` `\n` や偽の JSON object を含む UA でもログ行インジェクション
        // は起きない (push_json_escaped の効果固定 / SEC)。実 HTTP では弾かれる入力を
        // ConnLog 直入力で writer の安全性として固定する。
        let (mgr, conn, _event) = file_manager(EventLogLevel::Info);
        let evil = "x\"\n{\"type\":\"connection\"}";
        let mut rec = conn_rec(1, ConnMethod::Connect, "h:443", Outcome::Ok);
        rec.ua = evil.into();
        mgr.conn(&rec);
        mgr.drain_for_test();
        let text = std::fs::read_to_string(&conn).unwrap();
        // 偽の追加行が生じず 1 行のみ。
        assert_eq!(text.lines().filter(|l| !l.is_empty()).count(), 1);
        // その 1 行を JSON parse し、ua が原文として round-trip する。
        let v: serde_json::Value = serde_json::from_str(text.lines().next().unwrap()).unwrap();
        assert_eq!(v["ua"], evil);
    }

    #[test]
    fn event_level_filters_debug_under_info() {
        let (mgr, _conn, event) = file_manager(EventLogLevel::Info);
        mgr.event(
            EventLogLevel::Info,
            false,
            "daemon.started",
            None,
            "開始",
            EventFields::new(),
        );
        mgr.event(
            EventLogLevel::Debug,
            false,
            "conn.accepted",
            Some(1),
            "accept",
            EventFields::new().with("peer", "127.0.0.1:1"),
        );
        let lines = drain_read(&mgr, &event);
        // info レベルでは debug イベントは出ない。
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0]["event"], "daemon.started");
        assert_eq!(lines[0]["type"], "event");
        assert_eq!(lines[0]["level"], "info");
    }

    #[test]
    fn debug_events_emitted_at_debug_level() {
        let (mgr, _conn, event) = file_manager(EventLogLevel::Debug);
        mgr.event(
            EventLogLevel::Debug,
            false,
            "dns.resolved",
            Some(9),
            "解決",
            EventFields::new()
                .with("host", "example.com")
                .with("accepted", vec!["93.184.216.34".to_string()])
                .with("rejected", Vec::<String>::new()),
        );
        let lines = drain_read(&mgr, &event);
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0]["event"], "dns.resolved");
        assert_eq!(lines[0]["conn_id"], 9);
        assert_eq!(lines[0]["fields"]["host"], "example.com");
        assert_eq!(lines[0]["fields"]["accepted"][0], "93.184.216.34");
        assert!(
            lines[0]["fields"]["rejected"]
                .as_array()
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn always_on_event_emitted_even_when_off() {
        let (mgr, _conn, event) = file_manager(EventLogLevel::Off);
        // 通常 info は off で出ない。
        mgr.event(
            EventLogLevel::Info,
            false,
            "daemon.started",
            None,
            "開始",
            EventFields::new(),
        );
        // always_on (致命診断) は off でも出る。
        mgr.event(
            EventLogLevel::Info,
            true,
            "listener.bind_error",
            None,
            "bind 失敗",
            EventFields::new(),
        );
        let lines = drain_read(&mgr, &event);
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0]["event"], "listener.bind_error");
    }

    #[test]
    fn always_on_falls_back_to_emergency_when_event_unavailable() {
        // event channel が enqueue 不能 (writer 停止) のとき、always-on 致命診断は有界 retry 後
        // emergency ファイルへ縮退する。無期限ブロックしない。
        let dir = std::env::temp_dir();
        let emerg = dir.join(format!("wnp-emerg-{:?}.jsonl", std::thread::current().id()));
        let _ = std::fs::remove_file(&emerg);
        let mgr = LogManager::for_test(
            WriterTarget::Stdout,
            WriterTarget::Stdout,
            EventLogLevel::Off,
            Some(emerg.clone()),
        );
        // shutdown で event sender を drop し enqueue 不能にする (always-on は emergency へ縮退)。
        mgr.shutdown();
        mgr.event(
            EventLogLevel::Info,
            true,
            "listener.bind_error",
            None,
            "bind 失敗",
            EventFields::new(),
        );
        let lines = read_emergency(&emerg);
        assert_eq!(lines.len(), 1, "always-on が emergency へ 1 行残る");
        assert_eq!(lines[0]["event"], "listener.bind_error");
        // 救済成功 (行は emergency に残る) なので drop は増えない (ADR-0007 案Y: 二重計上なし)。
        assert_eq!(
            mgr.stats().degraded_drop,
            0,
            "emergency 救済成功は drop に数えない"
        );
        let _ = std::fs::remove_file(&emerg);
    }

    #[test]
    fn emergency_rescue_failure_counts_as_drop() {
        // emergency 先も書けない二重縮退 (救済失敗) で event sink の drop を 1 計上する
        // (ADR-0007 案Y: 救済失敗→degraded_drop。専用 emergency atomic は撤去)。
        let dir = std::env::temp_dir();
        let emerg = dir.join(format!(
            "wnp-emerg-faildir-{:?}",
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&emerg);
        // emergency 先をディレクトリにして open を失敗させる。
        std::fs::create_dir_all(&emerg).unwrap();
        let mgr = LogManager::for_test(
            WriterTarget::Stdout,
            WriterTarget::Stdout,
            EventLogLevel::Off,
            Some(emerg.clone()),
        );
        mgr.shutdown();
        mgr.event(
            EventLogLevel::Info,
            true,
            "listener.bind_error",
            None,
            "bind 失敗",
            EventFields::new(),
        );
        let s = mgr.stats();
        assert!(s.degraded_drop >= 1, "救済失敗を degraded_drop に計上");
        let _ = std::fs::remove_dir_all(&emerg);
    }

    #[test]
    fn conn_id_present_in_both_logs() {
        let (mgr, conn, event) = file_manager(EventLogLevel::Debug);
        mgr.event(
            EventLogLevel::Debug,
            false,
            "conn.accepted",
            Some(123),
            "accept",
            EventFields::new(),
        );
        mgr.conn(&conn_rec(123, ConnMethod::Connect, "h:443", Outcome::Ok));
        assert_eq!(drain_read(&mgr, &event)[0]["conn_id"], 123);
        assert_eq!(read_lines(&conn)[0]["conn_id"], 123);
    }

    #[test]
    fn fresh_manager_reports_no_failures() {
        let mgr = LogManager::stdout();
        let s = mgr.stats();
        assert_eq!(s.degraded_write, 0);
        assert_eq!(s.degraded_drop, 0);
        assert!(!s.stopped_sinks.any());
    }

    #[test]
    fn counts_write_failures_in_degraded_write() {
        // 常時失敗 sink (WriterTarget::Fail) で物理 write 失敗を degraded_write に集約計上する。
        // ADR-0007: 劣化を event ログへ能動通知 (旧 surface_diag / write_failed) はしない。
        let mgr = LogManager::for_test(
            WriterTarget::Fail,
            WriterTarget::Fail,
            EventLogLevel::Info,
            None,
        );
        mgr.conn(&conn_rec(1, ConnMethod::Connect, "h:443", Outcome::Ok));
        mgr.drain_for_test();
        mgr.conn(&conn_rec(2, ConnMethod::Connect, "h:443", Outcome::Ok));
        mgr.drain_for_test();
        let s = mgr.stats();
        assert!(
            s.degraded_write >= 1,
            "conn 書込失敗を degraded_write に集約"
        );
    }

    #[test]
    fn rotation_off_appends_without_rotating() {
        let dir = rot_dir("off");
        let path = dir.join("proxy.log");
        let mgr = LogManager::build(
            Some(&path),
            None,
            EventLogLevel::Info,
            false,
            RotationPolicy::off(),
        )
        .unwrap();
        for i in 0..50u64 {
            mgr.conn(&conn_rec(
                i,
                ConnMethod::Connect,
                "example.com:443",
                Outcome::Ok,
            ));
        }
        let lines = drain_read(&mgr, &path);
        assert!(!rotated_name(&path, 1).exists(), "off では回転しない");
        assert_eq!(lines.len(), 50);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn stdout_sink_ignores_rotation_policy() {
        // 実効 sink が stdout のときは size でも回転 no-op で書込成功する。
        let mgr =
            LogManager::build(None, None, EventLogLevel::Info, false, rot_policy(1, 1)).unwrap();
        for i in 0..5u64 {
            mgr.conn(&conn_rec(i, ConnMethod::Connect, "h:443", Outcome::Ok));
        }
        mgr.drain_for_test();
        assert_eq!(mgr.stats().degraded_write, 0);
    }

    #[test]
    fn reconfigure_reinitializes_written_from_metadata() {
        // reconfigure で policy/path が変わったとき、新 path の metadata len から written を再初期化。
        let dir = rot_dir("reconf");
        let path = dir.join("proxy.log");
        std::fs::write(&path, b"0123456789\n").unwrap(); // 11 byte
        let mgr = LogManager::build(
            Some(&path),
            None,
            EventLogLevel::Info,
            false,
            RotationPolicy::off(),
        )
        .unwrap();
        mgr.reconfigure(
            Some(&path),
            None,
            EventLogLevel::Info,
            false,
            rot_policy(8, 3),
        )
        .unwrap();
        mgr.conn(&conn_rec(1, ConnMethod::Connect, "h:443", Outcome::Ok));
        mgr.drain_for_test();
        assert!(
            rotated_name(&path, 1).exists(),
            "written 再初期化で初回 write 前に回転"
        );
        assert!(
            std::fs::read_to_string(rotated_name(&path, 1))
                .unwrap()
                .contains("0123456789")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rotate_failure_keeps_appending_and_records_io_error() {
        // 回転失敗を模擬する: max_files=1 で最古世代 `.1` をディレクトリにすると、回転の最初の
        // 削除 (`remove_file` on dir) が `NotFound` 以外で失敗し回転が中断する。回転失敗でも
        // active へ append 継続し、実 io::Error が conn_last_error に出る (常駐は Error に
        // 落とさない)。
        let dir = rot_dir("rotfail");
        let path = dir.join("proxy.log");
        std::fs::write(&path, b"0123456789\n").unwrap();
        // `.1` を空でないディレクトリにして削除/移動を失敗させる (active は touch されない)。
        std::fs::create_dir_all(rotated_name(&path, 1).join("blocker")).unwrap();
        let mgr = LogManager::build(
            Some(&path),
            None,
            EventLogLevel::Info,
            false,
            rot_policy(8, 1),
        )
        .unwrap();
        let before = std::fs::read_to_string(&path).unwrap();
        mgr.conn(&conn_rec(1, ConnMethod::Connect, "h:443", Outcome::Ok));
        mgr.drain_for_test();
        let after = std::fs::read_to_string(&path).unwrap();
        assert!(after.starts_with(&before), "旧内容が残る");
        assert!(after.len() > before.len(), "新行が active へ append された");
        let s = mgr.stats();
        assert_eq!(s.degraded_write, 1, "回転失敗を write failure に計上");
        let err = s.conn_last_error.expect("last_error");
        assert_ne!(err, "ログ書込に失敗しました", "定数でなく実 io::Error");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reconfigure_clears_rotation_failed_and_resumes() {
        // 一度回転に失敗して抑止フラグが立っても、reconfigure で新 FileSink になれば
        // 回転が再開する (restart で degrade を引きずらない)。新 sink は rotation_failed=false で開く。
        let dir = rot_dir("reconf-resume");
        let path = dir.join("proxy.log");
        std::fs::write(&path, b"0123456789\n").unwrap(); // 11 byte (閾値 8 超)
        // `.1` を空でないディレクトリにして初回回転 (remove/rename) を失敗させる。
        std::fs::create_dir_all(rotated_name(&path, 1).join("blocker")).unwrap();
        let mgr = LogManager::build(
            Some(&path),
            None,
            EventLogLevel::Info,
            false,
            rot_policy(8, 1),
        )
        .unwrap();
        // 閾値超で回転を試みるが失敗 → rotation_failed が立ち active へ append 継続。
        mgr.conn(&conn_rec(1, ConnMethod::Connect, "h:443", Outcome::Ok));
        mgr.drain_for_test();
        assert_eq!(mgr.stats().degraded_write, 1, "回転失敗を計上");
        assert!(
            !rotated_name(&path, 1).join("blocker").exists() || rotated_name(&path, 1).is_dir(),
            "回転していない (.1 はまだディレクトリのまま)"
        );
        // 障害物を除去し reconfigure。新 FileSink は rotation_failed=false で開かれる。
        std::fs::remove_dir_all(rotated_name(&path, 1)).unwrap();
        mgr.reconfigure(
            Some(&path),
            None,
            EventLogLevel::Info,
            false,
            rot_policy(8, 1),
        )
        .unwrap();
        // active は既に閾値超のため次の write 前に回転が再開する。
        mgr.conn(&conn_rec(2, ConnMethod::Connect, "h:443", Outcome::Ok));
        mgr.drain_for_test();
        assert!(
            rotated_name(&path, 1).is_file(),
            "reconfigure 後に回転が再開し active が .1 へ退避する"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rotation_disable_emits_one_time_diagnostic() {
        // 回転が失敗して恒久停止に転じたとき、logging.rotation_disabled を event sink へ
        // 一度だけ出す (active 無制限増大の縮退を運用が検知できる)。再失敗では再出力しない。
        let dir = rot_dir("rotdisable");
        let conn_path = dir.join("connections.jsonl");
        let event_path = dir.join("events.jsonl");
        // conn を閾値超で開始し回転を誘発。閾値 1000 は event 行 (短い) を回転させない大きさ。
        std::fs::write(&conn_path, vec![b'x'; 1100]).unwrap();
        // conn の .1 を空でないディレクトリにして回転を失敗させる。
        std::fs::create_dir_all(rotated_name(&conn_path, 1).join("blocker")).unwrap();
        let mgr = LogManager::build(
            Some(&conn_path),
            Some(&event_path),
            EventLogLevel::Info,
            false,
            rot_policy(1000, 1),
        )
        .unwrap();
        // 1 回目: writer が回転失敗で rotation_disable_pending を立てる。次の conn() 末尾の直書き退避が
        // それを 1-shot 消費して event channel へ 1 件出す (ADR-0007)。3 回目で再診断しないことを固定する。
        mgr.conn(&conn_rec(1, ConnMethod::Connect, "h:443", Outcome::Ok));
        mgr.drain_for_test();
        mgr.conn(&conn_rec(2, ConnMethod::Connect, "h:443", Outcome::Ok));
        mgr.drain_for_test();
        mgr.conn(&conn_rec(3, ConnMethod::Connect, "h:443", Outcome::Ok));
        mgr.drain_for_test();
        let lines = read_lines(&event_path);
        let disabled: Vec<_> = lines
            .iter()
            .filter(|v| v["event"] == "logging.rotation_disabled")
            .collect();
        assert_eq!(disabled.len(), 1, "回転停止の診断は一度だけ: {lines:?}");
        assert_eq!(disabled[0]["fields"]["sink"], "conn");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn write_error_records_real_io_error_not_constant() {
        // 書込失敗時の conn_last_error が定数でなく実 io::Error 文言になる。常時失敗 sink で
        // writer の書込失敗を起こす。
        let mgr = LogManager::for_test(
            WriterTarget::Fail,
            WriterTarget::Stdout,
            EventLogLevel::Info,
            None,
        );
        mgr.conn(&conn_rec(1, ConnMethod::Connect, "h:443", Outcome::Ok));
        mgr.drain_for_test();
        let s = mgr.stats();
        assert_eq!(s.degraded_write, 1);
        let err = s.conn_last_error.expect("last_error");
        assert_ne!(err, "ログ書込に失敗しました", "実 io::Error を載せる");
    }

    #[test]
    fn enqueue_drops_and_counts_when_queue_full() {
        // queue 満杯時、hot path は block せず drop (degraded_drop) を計上し、gauge を
        // rollback する (drop がゲージを押し上げない)。writer を gate で止めて queue を確実に満杯化する。
        let gate = Arc::new(AtomicBool::new(false));
        let mgr = LogManager::for_test(
            WriterTarget::Block(Arc::clone(&gate)),
            WriterTarget::Stdout,
            EventLogLevel::Info,
            None,
        );
        // capacity + writer 保持分を超えて送る。writer は block 中で drain しないため必ず満杯になる。
        let n = QUEUE_CAPACITY + 64;
        for i in 0..n {
            mgr.conn(&conn_rec(
                i as u64,
                ConnMethod::Connect,
                "h:443",
                Outcome::Ok,
            ));
        }
        let s = mgr.stats();
        assert!(
            s.degraded_drop > 0,
            "満杯で drop を計上する: degraded_drop={}",
            s.degraded_drop
        );
        assert!(
            s.conn_queue_len <= QUEUE_CAPACITY as u64 + 2,
            "drop は gauge を押し上げない: queue_len={}",
            s.conn_queue_len
        );
        // writer を解放して drain → gauge は 0 へ収束する。
        gate.store(true, Ordering::Release);
        mgr.drain_for_test();
        assert_eq!(mgr.stats().conn_queue_len, 0, "drain 後 gauge は 0");
    }

    #[test]
    fn closing_state_drop_is_counted() {
        // shutdown 後 (LogState::Closing) の conn/event は無音にせず drop (degraded_drop) へ計上する
        // (ADR-0007「全 drop に counter」。無音の全ログ停止を作らない)。
        let mgr = LogManager::for_test(
            WriterTarget::Stdout,
            WriterTarget::Stdout,
            EventLogLevel::Info,
            None,
        );
        mgr.shutdown();
        let before = mgr.stats();
        mgr.conn(&conn_rec(1, ConnMethod::Connect, "h:443", Outcome::Ok));
        mgr.event(
            EventLogLevel::Info,
            false,
            "x",
            None,
            "m",
            EventFields::new(),
        );
        let after = mgr.stats();
        // closing の conn+event drop を degraded_drop へ集約計上する (件数は 2 sink 合算)。
        assert!(
            after.degraded_drop >= before.degraded_drop + 2,
            "closing の conn+event drop を計上: before={} after={}",
            before.degraded_drop,
            after.degraded_drop
        );
    }

    #[test]
    fn reconfiguring_window_drop_is_counted() {
        // reconfigure 実行窓 (LogState::Reconfiguring) に届いた conn/event 通常行は無音にせず
        // drop (degraded_drop) へ計上する (FR-L8 非保証⑤)。test-only の窓 helper で決定論 pin する
        // (set_state_for_test の裸 store は撤去・ADR-0007: 本番責務に見える新 API を作らない)。
        let mgr = LogManager::for_test(
            WriterTarget::Stdout,
            WriterTarget::Stdout,
            EventLogLevel::Info,
            None,
        );
        let before = mgr.stats().degraded_drop;
        mgr.in_reconfiguring_window_for_test(|| {
            mgr.conn(&conn_rec(1, ConnMethod::Connect, "h:443", Outcome::Ok));
            mgr.event(
                EventLogLevel::Info,
                false,
                "x",
                None,
                "m",
                EventFields::new(),
            );
        });
        let after = mgr.stats().degraded_drop;
        assert_eq!(
            after,
            before + 2,
            "Reconfiguring 窓の conn+event 通常行を drop に計上"
        );
    }

    #[test]
    fn always_on_stdout_emergency_counts_drop_without_write_success() {
        // emergency が stdout モード (background の file build 失敗で stdout 縮退) のとき、always-on の
        // 縮退書込は GUI subsystem で stderr 不可視。durable に残せていない (Emergency::write=false) ため
        // 救済失敗として event sink の drop を 1 計上する (ADR-0007 案Y。不可視行を成功扱いしない)。
        let mgr = LogManager::for_test(
            WriterTarget::Stdout,
            WriterTarget::Stdout,
            EventLogLevel::Off,
            None, // emergency も stdout モード (path 無し)
        );
        // shutdown で event sender を drop → always-on は有界 retry 後 emergency(stdout) へ縮退。
        mgr.shutdown();
        mgr.event(
            EventLogLevel::Info,
            true,
            "listener.bind_error",
            None,
            "bind 失敗",
            EventFields::new(),
        );
        let s = mgr.stats();
        assert!(
            s.degraded_drop >= 1,
            "stdout 不可視で durable に残せず drop を計上 (成功扱いしない)"
        );
    }

    #[test]
    fn emergency_follows_target_after_reconfigure_from_stdout() {
        // バグ回帰: 初回 file build 失敗で stdout 縮退 (emergency path None) のまま起動し、
        // 後で有効 file へ reconfigure すると emergency も file へ追従する。旧実装は別持ちの
        // stdout_mode フラグが据え置きで、緊急行が stderr (GUI subsystem 不可視) へ逃げて
        // events.emergency.jsonl が書かれなかった。path 一本化でこれを正す。
        let dir = rot_dir("emergency-follow-reconfigure");
        let conn = dir.join("connections.jsonl");
        let event = dir.join("events.jsonl");
        let emergency = dir.join("events.emergency.jsonl");
        // stdout 縮退状態 (emergency path None) で起動。
        let mgr = LogManager::for_test(
            WriterTarget::Stdout,
            WriterTarget::Stdout,
            EventLogLevel::Off,
            None,
        );
        // 有効 file へ reconfigure → set_for_event 経由で emergency path が file へ追従する。
        mgr.reconfigure(
            Some(&conn),
            Some(&event),
            EventLogLevel::Off,
            true,
            RotationPolicy::off(),
        )
        .unwrap();
        // event sender を drop し always-on を emergency へ縮退させる。
        mgr.shutdown();
        mgr.event(
            EventLogLevel::Info,
            true,
            "listener.bind_error",
            None,
            "bind 失敗",
            EventFields::new(),
        );
        // reconfigure で stdout→file 追従後、emergency は file へ書く (旧実装は stderr へ逃げた)。
        assert_eq!(
            read_emergency(&emergency).len(),
            1,
            "緊急ファイルに 1 行書かれる"
        );
        // 救済成功 (durable に残せた) なので drop は増えない (ADR-0007 案Y)。
        assert_eq!(mgr.stats().degraded_drop, 0, "救済成功は drop に数えない");
    }

    #[test]
    fn reconfigure_open_failure_leaves_sink_degraded() {
        // ADR-0007: reconfigure 先が開けない (パスがディレクトリ) と、その sink は新 writer を起動せず
        // degraded のまま残す。stopped_sinks (現在停止) / last_error で surface し、以後の enqueue も
        // drop (degraded_drop) として計上する (無音ではない)。健全な event sink は影響を受けない。
        let dir = rot_dir("reconf-degraded");
        let conn = dir.join("connections.jsonl");
        let event = dir.join("events.jsonl");
        let mgr = LogManager::build(
            Some(&conn),
            Some(&event),
            EventLogLevel::Info,
            false,
            RotationPolicy::off(),
        )
        .unwrap();
        // conn の新出力先をディレクトリにして open を失敗させる (parent は存在するため検証は通る)。
        let bad = dir.join("conn_as_dir");
        std::fs::create_dir_all(&bad).unwrap();
        mgr.reconfigure(
            Some(&bad),
            Some(&event),
            EventLogLevel::Info,
            false,
            RotationPolicy::off(),
        )
        .expect("検証 hard failure ではないため Ok (degraded を status で surface)");
        let s = mgr.stats();
        assert!(
            s.stopped_sinks.conn(),
            "conn sink は degraded (stopped_sinks の bit が立つ)"
        );
        assert!(s.conn_last_error.is_some(), "open 失敗の last_error を残す");
        assert!(
            !s.stopped_sinks.event(),
            "健全な event sink は影響を受けない"
        );
        let before = mgr.stats().degraded_drop;
        mgr.conn(&conn_rec(1, ConnMethod::Connect, "h:443", Outcome::Ok));
        assert!(
            mgr.stats().degraded_drop > before,
            "degraded 後の conn は drop として計上 (無音ではない)"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn clean_shutdown_keeps_aggregate_zero() {
        // クリーン shutdown 後、劣化集計は 0 のまま・stopped_sinks も 0 (clean drain で clear する。
        // ADR-0007)。トレイの誤「ログ劣化 / 停止あり」表示を防ぐ回帰ガード。
        let (mgr, conn, event) = file_manager(EventLogLevel::Info);
        mgr.conn(&conn_rec(1, ConnMethod::Connect, "h:443", Outcome::Ok));
        mgr.event(
            EventLogLevel::Info,
            false,
            "daemon.started",
            None,
            "開始",
            EventFields::new(),
        );
        mgr.drain_for_test();
        mgr.shutdown();
        let s = mgr.stats();
        assert_eq!(s.degraded_write, 0);
        assert_eq!(s.degraded_drop, 0);
        assert!(
            !s.stopped_sinks.any(),
            "クリーン停止 (clean drain) は stopped_sinks を立てない"
        );
        let _ = std::fs::remove_file(&conn);
        let _ = std::fs::remove_file(&event);
    }

    #[test]
    fn reconfigure_clean_keeps_stopped_sinks_clear() {
        // clean_shutdown_keeps_aggregate_zero の対: reconfigure (restart_sink 経由の stop→新 writer 起動)
        // でも、stop が timeout せず drain を完遂したクリーン経路では stopped_sinks を立てない (復旧で
        // clear)。shutdown とは別の stop_sink 呼び出し元 (restart_sink) を踏む回帰ガード (ADR-0007)。
        let (mgr, conn, event) = file_manager(EventLogLevel::Info);
        mgr.conn(&conn_rec(1, ConnMethod::Connect, "h:443", Outcome::Ok));
        mgr.drain_for_test();
        // 同一パスへクリーン reconfigure (wedge しないため stop は completed 経路を通る)。
        mgr.reconfigure(
            Some(&conn),
            Some(&event),
            EventLogLevel::Info,
            false,
            RotationPolicy::off(),
        )
        .unwrap();
        // 新 writer が稼働継続し、次の行も書ける。
        mgr.conn(&conn_rec(2, ConnMethod::Connect, "h:443", Outcome::Ok));
        mgr.drain_for_test();
        let s = mgr.stats();
        assert!(
            !s.stopped_sinks.any(),
            "クリーン reconfigure 後 stopped_sinks は 0 (復旧 clear)"
        );
        assert_eq!(s.degraded_write, 0);
        assert_eq!(s.degraded_drop, 0);
        let _ = std::fs::remove_file(&conn);
        let _ = std::fs::remove_file(&event);
    }

    #[test]
    fn stdout_fallback_reflects_effective_target() {
        // I2: 実効ターゲットが stdout かを機械可読に surface する。file sink は false、stdout へ
        // reconfigure で縮退したら true、直接 stdout マネージャも true。
        let (mgr, conn, event) = file_manager(EventLogLevel::Info);
        assert!(
            !mgr.stats().stdout_fallback,
            "file sink は stdout フォールバックではない"
        );
        // 出力先 None へ reconfigure すると両 sink が stdout ターゲットになる。
        mgr.reconfigure(
            None,
            None,
            EventLogLevel::Info,
            false,
            RotationPolicy::off(),
        )
        .unwrap();
        assert!(
            mgr.stats().stdout_fallback,
            "stdout へ縮退したら true (恒久 degraded を可観測化)"
        );
        assert!(LogManager::stdout().stats().stdout_fallback);
        let _ = std::fs::remove_file(&conn);
        let _ = std::fs::remove_file(&event);
    }

    #[test]
    fn event_sink_rotation_disabled_routes_to_emergency() {
        // ADR-0007: event sink の回転恒久停止は自己参照を避け emergency へ直行する (event channel へ
        // 出すと再帰になるため)。conn 経由 (rotation_disable_emits_one_time_diagnostic) の event 版。
        let dir = rot_dir("event-rotdisable");
        let conn_path = dir.join("connections.jsonl");
        let event_path = dir.join("events.jsonl");
        // event を閾値超で開始し回転を誘発 (conn は書かず回転させない)。
        std::fs::write(&event_path, vec![b'x'; 200]).unwrap();
        // event の .1 を空でないディレクトリにして回転を失敗させる。
        std::fs::create_dir_all(rotated_name(&event_path, 1).join("blocker")).unwrap();
        let mgr = LogManager::build(
            Some(&conn_path),
            Some(&event_path),
            EventLogLevel::Info,
            false,
            rot_policy(100, 1),
        )
        .unwrap();
        // 複数回 event を出す: 1 回目で writer が回転失敗 → rotation_disable_pending(event)、後続の
        // event() が `drain_event_rotation_notice` でそれを 1-shot 消費して emergency へ出す (ADR-0007)。
        for _ in 0..3 {
            mgr.event(
                EventLogLevel::Info,
                false,
                "x",
                None,
                "message",
                EventFields::new(),
            );
            mgr.drain_for_test();
        }
        let emerg = dir.join("events.emergency.jsonl");
        let lines = read_emergency(&emerg);
        let disabled: Vec<_> = lines
            .iter()
            .filter(|v| v["event"] == "logging.rotation_disabled")
            .collect();
        assert!(
            !disabled.is_empty(),
            "event sink 回転停止は emergency へ出る (event channel ではない): {lines:?}"
        );
        assert_eq!(disabled[0]["fields"]["sink"], "event");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn event_rotation_disabled_surfaces_in_off_always_on_only_window() {
        // 退行回帰: event_log_level=off で非 always-on event が一切流れず、always-on
        // 診断だけが流れる窓でも、event sink の回転恒久停止通知が stranded せず emergency へ出ること。
        // `drain_event_rotation_notice` を `event()` の全 return 経路より前に置いた修正の回帰テスト
        // (旧実装は末尾でのみ drain したため off / always-on のみの窓では永久に出なかった)。
        let dir = rot_dir("event-rotdisable-offwindow");
        let conn_path = dir.join("connections.jsonl");
        let event_path = dir.join("events.jsonl");
        std::fs::write(&event_path, vec![b'x'; 200]).unwrap();
        std::fs::create_dir_all(rotated_name(&event_path, 1).join("blocker")).unwrap();
        // level=off: 非 always-on event は early return で enqueue されず回転も誘発しないため、まず
        // always-on を 1 回流して writer に回転失敗 (rotation_disable_pending) を起こさせる。
        let mgr = LogManager::build(
            Some(&conn_path),
            Some(&event_path),
            EventLogLevel::Off,
            false,
            rot_policy(100, 1),
        )
        .unwrap();
        for _ in 0..3 {
            // always_on=true のみ (非 always-on は level=off で出ない)。旧実装ではこの経路は早期 return
            // するため rotation 通知の drain に到達しなかった。
            mgr.event(
                EventLogLevel::Info,
                true,
                "fatal.x",
                None,
                "always-on only",
                EventFields::new(),
            );
            mgr.drain_for_test();
        }
        let emerg = dir.join("events.emergency.jsonl");
        let lines = read_emergency(&emerg);
        let disabled: Vec<_> = lines
            .iter()
            .filter(|v| v["event"] == "logging.rotation_disabled")
            .collect();
        assert!(
            !disabled.is_empty(),
            "off / always-on のみの窓でも回転停止通知が emergency へ出る: {lines:?}"
        );
        assert_eq!(disabled[0]["fields"]["sink"], "event");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn concurrent_producers_during_reconfigure_account_every_line() {
        // I4: 並行プロデューサと reconfigure が競合しても、各 conn() は「書込成功」「書込失敗計上」
        // 「drop 計上」のいずれかに必ず帰着し無音消失しない (非ブロッキング設計の中核不変条件)。
        // panic / deadlock がないこと + written + write_failures + drop == 総送信数 を検証する。
        // 同一 path へ reconfigure するため append で行は同一ファイルに蓄積する (rotation off)。
        let dir = rot_dir("concurrent-reconf");
        let conn = dir.join("connections.jsonl");
        let event = dir.join("events.jsonl");
        let mgr = LogManager::build(
            Some(&conn),
            Some(&event),
            EventLogLevel::Info,
            false,
            RotationPolicy::off(),
        )
        .unwrap();
        const PRODUCERS: usize = 4;
        const PER: usize = 250;
        let total = (PRODUCERS * PER) as u64;
        std::thread::scope(|s| {
            for _ in 0..PRODUCERS {
                s.spawn(|| {
                    for i in 0..PER {
                        mgr.conn(&conn_rec(
                            i as u64,
                            ConnMethod::Connect,
                            "h:443",
                            Outcome::Ok,
                        ));
                    }
                });
            }
            s.spawn(|| {
                for _ in 0..3 {
                    mgr.reconfigure(
                        Some(&conn),
                        Some(&event),
                        EventLogLevel::Info,
                        false,
                        RotationPolicy::off(),
                    )
                    .unwrap();
                    std::thread::yield_now();
                }
            });
        });
        mgr.drain_for_test();
        mgr.shutdown();
        let s = mgr.stats();
        let written = read_lines(&conn).len() as u64;
        // event sink には producer 書込が無い (conn() のみ) ため、degraded_write/drop の合算は conn 由来。
        // 全 conn() が written / write 失敗 / drop (queue full・Reconfiguring・Closing・stop timeout 残量)
        // のいずれかに帰着する (ADR-0007: drop 系を degraded_drop に集約)。
        let accounted = written + s.degraded_write + s.degraded_drop;
        assert_eq!(
            accounted, total,
            "全 conn() が written/failure/drop のいずれかに帰着する \
             (written={written} degraded_write={} degraded_drop={} total={total})",
            s.degraded_write, s.degraded_drop
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reconfigure_stop_timeout_marks_sink_stopped() {
        // ADR-0007: writer が wedge (write_line 内で停止) したまま reconfigure すると、stop_sink は
        // bounded timeout で諦め、二重 writer を避けるため新 writer を起動せず degraded を surface する
        // (stopped_sinks に bit を立て、残量は degraded_drop へ)。stop timeout を縮めて実時間を抑える。
        let gate = Arc::new(AtomicBool::new(false));
        let mgr = LogManager::for_test(
            WriterTarget::Block(Arc::clone(&gate)),
            WriterTarget::Stdout,
            EventLogLevel::Info,
            None,
        );
        mgr.set_stop_timeout_ms(100);
        // 1 行送る: writer はこの行を dequeue して write_line (gate=false の sleep ループ) で wedge する。
        // 以後 channel disconnect へ到達できないため stop_sink は必ず timeout する。
        mgr.conn(&conn_rec(1, ConnMethod::Connect, "h:443", Outcome::Ok));
        mgr.reconfigure(
            None,
            None,
            EventLogLevel::Info,
            false,
            RotationPolicy::off(),
        )
        .unwrap();
        let s = mgr.stats();
        assert!(
            s.stopped_sinks.conn(),
            "timeout した conn sink は degraded (stopped_sinks の bit) のまま"
        );
        // wedge した writer を解放してクリーンアップ (sender は drop 済みなので disconnect で終了する)。
        gate.store(true, Ordering::Release);
    }

    #[test]
    fn stop_timeout_residual_lines_counted_as_dropped() {
        // FR-L8 非保証⑤: stop timeout で writer が wedge したまま諦めるとき、queue に残った
        // in-flight 行を degraded_drop へ悲観計上する (欠落を黙らせず件数化)。複数行を wedge writer の
        // 後ろに積み、reconfigure 後に degraded_drop が残量分ちょうど増えることを検証する。
        let gate = Arc::new(AtomicBool::new(false));
        let mgr = LogManager::for_test(
            WriterTarget::Block(Arc::clone(&gate)),
            WriterTarget::Stdout,
            EventLogLevel::Info,
            None,
        );
        mgr.set_stop_timeout_ms(100);
        // 3 行送る: writer は 1 行目で wedge し、残りは channel に滞留 (どれも durable 化されない)。
        for i in 1..=3 {
            mgr.conn(&conn_rec(i, ConnMethod::Connect, "h:443", Outcome::Ok));
        }
        let before = mgr.stats().degraded_drop;
        mgr.reconfigure(
            None,
            None,
            EventLogLevel::Info,
            false,
            RotationPolicy::off(),
        )
        .unwrap();
        let s = mgr.stats();
        assert_eq!(
            s.degraded_drop - before,
            3,
            "stop timeout 時の in-flight 残行 3 件を degraded_drop へ畳む"
        );
        gate.store(true, Ordering::Release);
    }

    #[test]
    fn emergency_rescue_success_does_not_count_as_drop() {
        // ADR-0007 案Y: emergency へ救済できた always-on 行は drop に計上しない (行は emergency に
        // 残る・救済成功はノーカウント)。救済成功時に degraded_drop が増えない不変の回帰ガード。
        let dir = std::env::temp_dir();
        let emerg = dir.join(format!(
            "wnp-emerg-nodbl-{:?}.jsonl",
            std::thread::current().id()
        ));
        let _ = std::fs::remove_file(&emerg);
        let mgr = LogManager::for_test(
            WriterTarget::Stdout,
            WriterTarget::Stdout,
            EventLogLevel::Off,
            Some(emerg.clone()),
        );
        // shutdown で event sender を drop → always-on は emergency (file) へ縮退して救済される。
        mgr.shutdown();
        mgr.event(
            EventLogLevel::Info,
            true,
            "listener.bind_error",
            None,
            "bind 失敗",
            EventFields::new(),
        );
        assert_eq!(read_emergency(&emerg).len(), 1, "emergency へ 1 行救済");
        assert_eq!(
            mgr.stats().degraded_drop,
            0,
            "救済成功は drop に数えない (二重計上なし)"
        );
        let _ = std::fs::remove_file(&emerg);
    }

    #[test]
    fn stdout_fallback_true_when_only_one_sink_stdout() {
        // G4: is_stdout_fallback は conn/event の OR。片側だけ stdout 縮退でも true になる
        // (非対称縮退: 一方の sink だけ open 失敗で stdout に倒れるケースを surface する)。
        let dir = std::env::temp_dir();
        let tid = format!("{:?}", std::thread::current().id());

        // conn=File, event=Stdout → event 側だけ stdout → fallback true。
        let conn = dir.join(format!("wnp-g4-conn-{tid}.jsonl"));
        let _ = std::fs::remove_file(&conn);
        let conn_target = WriterTarget::File(FileSink::open(&conn, RotationPolicy::off()).unwrap());
        let mgr =
            LogManager::for_test(conn_target, WriterTarget::Stdout, EventLogLevel::Info, None);
        assert!(
            mgr.is_stdout_fallback(),
            "event のみ stdout でも fallback=true"
        );

        // conn=Stdout, event=File → conn 側だけ stdout → fallback true。
        let event = dir.join(format!("wnp-g4-event-{tid}.jsonl"));
        let _ = std::fs::remove_file(&event);
        let event_target =
            WriterTarget::File(FileSink::open(&event, RotationPolicy::off()).unwrap());
        let mgr2 = LogManager::for_test(
            WriterTarget::Stdout,
            event_target,
            EventLogLevel::Info,
            None,
        );
        assert!(
            mgr2.is_stdout_fallback(),
            "conn のみ stdout でも fallback=true"
        );
    }
}
