use super::daemon::{Daemon, StatusSignals};
use super::{AppState, Command, ControlRequest, Reply};
use crate::cli::RunArgs;
use crate::logging::{self, EventFields, EventLogLevel, LogManager, RotationPolicy};
use crate::proxy::ProxyEvent;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64};
use std::sync::{Arc, Mutex};
use tokio::sync::{mpsc, oneshot};

impl Daemon {
    /// 制御コマンドをバリアント毎のハンドラへ振り分ける。`Stop` のとき true を返す (ループ終了)。
    async fn handle_control(
        &mut self,
        req: ControlRequest,
        event_rx: &mut mpsc::UnboundedReceiver<ProxyEvent>,
    ) -> bool {
        // IPC コマンド受信を動作ログ (debug) に残す。状態を変える前に出す。
        self.log_ipc_command(&req.command);
        match req.command {
            Command::Status => {
                let _ = req.reply.send(Reply::Status(self.status()));
                false
            }
            Command::Start => {
                self.handle_start(req.reply).await;
                false
            }
            Command::Pause => {
                self.handle_pause(event_rx, req.reply).await;
                false
            }
            Command::Restart => {
                self.handle_restart(event_rx, req.reply).await;
                false
            }
            Command::Stop => {
                self.handle_stop(event_rx, req.reply).await;
                true
            }
        }
    }

    /// `Pause`: 稼働中 (出現待ち Waiting を含む) の epoch を止めて `Paused` へ。
    async fn handle_pause(
        &mut self,
        event_rx: &mut mpsc::UnboundedReceiver<ProxyEvent>,
        reply: oneshot::Sender<Reply>,
    ) {
        match self.state {
            AppState::Running | AppState::Starting | AppState::Waiting => {
                self.state = AppState::Stopping;
                self.stop_epoch(event_rx).await;
                self.wait_reason = None;
                self.state = AppState::Paused;
                self.logs.event(
                    EventLogLevel::Info,
                    false,
                    "daemon.paused",
                    None,
                    "listener を一時停止しました",
                    EventFields::new(),
                );
                let _ = reply.send(Reply::Message("一時停止しました".into()));
            }
            AppState::Paused => {
                let _ = reply.send(Reply::Message("既に一時停止中です".into()));
            }
            _ => {
                let _ = reply.send(Reply::Message(format!(
                    "{} のため何もしません",
                    self.state.label()
                )));
            }
        }
    }

    /// `Restart`: epoch を止めて設定ファイル再読込 + 起動時上書き再適用で再起動する (FR-A4)。
    async fn handle_restart(
        &mut self,
        event_rx: &mut mpsc::UnboundedReceiver<ProxyEvent>,
        reply: oneshot::Sender<Reply>,
    ) {
        self.state = AppState::Restarting;
        self.stop_epoch(event_rx).await;
        self.logs.event(
            EventLogLevel::Info,
            false,
            "daemon.restart",
            None,
            "設定を再読み込みして再起動します",
            EventFields::new(),
        );
        self.build_and_spawn(true, Some(reply)).await;
    }

    /// `Stop`: epoch を止めて常駐プロセス終了を応答する (呼び出し側がループを抜ける)。
    async fn handle_stop(
        &mut self,
        event_rx: &mut mpsc::UnboundedReceiver<ProxyEvent>,
        reply: oneshot::Sender<Reply>,
    ) {
        self.state = AppState::Stopping;
        self.stop_epoch(event_rx).await;
        self.logs.event(
            EventLogLevel::Info,
            false,
            "daemon.stopping",
            None,
            "常駐プロセスを終了します",
            EventFields::new(),
        );
        let _ = reply.send(Reply::Message("終了します".into()));
    }

    /// IPC コマンド受信を `ipc.command` (debug) に記録する。通信内容は出さない。
    fn log_ipc_command(&self, command: &Command) {
        if !self.logs.event_enabled(EventLogLevel::Debug) {
            return;
        }
        let name = match command {
            Command::Status => "status",
            Command::Start => "start",
            Command::Pause => "pause",
            Command::Restart => "restart",
            Command::Stop => "stop",
        };
        self.logs.event(
            EventLogLevel::Debug,
            false,
            "ipc.command",
            None,
            "IPC コマンドを受信しました",
            EventFields::new().with("command", name),
        );
    }

    async fn handle_start(&mut self, reply: oneshot::Sender<Reply>) {
        match self.state {
            // 起動条件の差分検出 (旧 FR-A2) は撤去した (ADR-0015)。上書きを載せて START を
            // 送れる外部クライアントが消え、トレイの `開始` は常に上書き無しで来るため。
            AppState::Running => {
                let _ = reply.send(Reply::Message("既に実行中です".into()));
            }
            AppState::Paused | AppState::Error => {
                // 再開: Paused は既存 config を再利用、Error は再読込してから起動。
                let reload = self.config.is_none();
                self.build_and_spawn(reload, Some(reply)).await;
            }
            // 進行中 (出現待ち Waiting を含む) は冪等に状態を返す。
            AppState::Starting | AppState::Restarting | AppState::Stopping | AppState::Waiting => {
                let _ = reply.send(Reply::Message(format!("{} です", self.state.label())));
            }
        }
    }
}

/// 制御チャネルを作る。送信端はトレイへ渡す (プロセス外の制御口は無い。ADR-0015)。
pub fn control_channel() -> (mpsc::Sender<ControlRequest>, mpsc::Receiver<ControlRequest>) {
    mpsc::channel(32)
}

/// 次回ハートビートの絶対時刻。無効 (`None`) のときは値が使われない (select! の分岐
/// 前提条件で外れる) ため、現在時刻を番兵として返す。間隔は `Config::heartbeat_interval` /
/// `Daemon::heartbeat_interval` が 1 年上限に cap 済みのため、`Instant` 加算は overflow しない。
fn heartbeat_deadline(interval: Option<std::time::Duration>) -> tokio::time::Instant {
    tokio::time::Instant::now() + interval.unwrap_or_default()
}

/// 制御コマンド処理後のハートビート再アーム判定。実効間隔が**変わったときだけ**
/// `Some(新間隔)` を返す (不変なら `None` = 再アームしない)。status ポーリング等の頻繁な制御の
/// たびに次回時刻を先送りして heartbeat が永遠に出なくなるのを防ぐ意図を、この純関数で固定する。
fn heartbeat_rearm(
    current: Option<std::time::Duration>,
    new: Option<std::time::Duration>,
) -> Option<Option<std::time::Duration>> {
    (new != current).then_some(new)
}

/// 常駐 (background) の実効ログ出力先を fail-closed で検証する。`log_dir` 未指定かつ
/// `%APPDATA%` 未解決で stdout へ縮退する場合は、監査ログが永続化されず無音消失するため起動失敗
/// させ `log_dir` 明示を促す。foreground `run` の stdout は観測性前提で正常 (この検証を通さない)。
pub(super) fn require_persistent_background_sink(sinks: &logging::LogSinks) -> Result<(), String> {
    if sinks.is_stdout() {
        return Err(
            "ログ出力先を解決できません: log_dir 未指定かつ %APPDATA% 未解決のため\
                    常駐の監査ログを永続化できません。設定ファイルに log_dir を指定してください"
                .to_string(),
        );
    }
    Ok(())
}

/// 設定解決前 (CLI 引数のみ) の暫定ログ出力先を解決する (FR-L)。常駐起動経路なので
/// `--log-dir` 未指定は `%APPDATA%\wslproxy` 既定 (Background)。`%APPDATA%` 未解決は stdout。
/// TOML を含む最終解決は config resolve 後に `build_and_spawn` が reconfigure で適用する。
pub(super) fn initial_log_targets(args: &RunArgs) -> (logging::LogSinks, EventLogLevel) {
    // 暫定段階 (config 解決前) は config ファイル dir 基準の絶対化を行えないため、`--log-dir` は
    // そのまま使う (相対なら相対のまま暫定 sink を開く)。最終的な絶対化は resolve で確定する。
    let log_dir = args.log_dir.clone().map(PathBuf::from);
    let sinks = logging::effective_log_paths(log_dir.as_deref(), logging::RunMode::Background);
    let level = args
        .event_log_level
        .as_deref()
        .and_then(EventLogLevel::parse)
        .unwrap_or(EventLogLevel::Info);
    (sinks, level)
}

/// 設定解決前の暫定 `LogManager` を作る (FR-A15 / FR-L)。GUI バイナリが app ループ・トレイ・
/// セッション終了監視へ同一 `Arc` を配るために使う (reconfigure で restart 時に貼り替えるため、保持者が
/// stale にならない)。構築失敗時は stdout へフォールバックしエラー文言を返す (AC-18)。
pub fn initial_log_manager(args: &RunArgs) -> (Arc<LogManager>, Option<String>) {
    let (sinks, level) = initial_log_targets(args);
    // 初期 sink は config 解決前のため rotation off。policy は build_and_spawn の reconfigure で
    // 反映する (rotation は TOML 専用で RunArgs に乗らない)。
    match LogManager::build(
        sinks.conn(),
        sinks.event(),
        level,
        true,
        RotationPolicy::off(),
    ) {
        Ok(l) => (Arc::new(l), None),
        Err(e) => (Arc::new(LogManager::stdout()), Some(e)),
    }
}

/// `daemon.started` に記録する CLI 引数の要約 (FR-L8)。値そのものは記録せず
/// フラグ名のみ列挙する (秘匿情報を含めない)。例外として `--config` は参照した設定の
/// 特定に必要なためパス込みで残す。
fn args_summary(args: &RunArgs) -> Vec<String> {
    let mut v = Vec::new();
    if let Some(c) = &args.config {
        v.push(format!("--config {}", c.display()));
    }
    for (flag, present) in [
        ("--network-mode", args.network_mode.is_some()),
        ("--listen-addr", args.listen_addr.is_some()),
        ("--port", args.port.is_some()),
        ("--allow-cidr", args.allow_cidr.is_some()),
        ("--log-dir", args.log_dir.is_some()),
        ("--event-log-level", args.event_log_level.is_some()),
        ("--wslconfig-path", args.wslconfig_path.is_some()),
    ] {
        if present {
            v.push(flag.to_string());
        }
    }
    v
}

/// 親プロセスの実行ファイル名 (best-effort。FR-L8)。Toolhelp32 snapshot から
/// 自 PID の親 PID を引き、同一 snapshot 内で名前を解決する。親が既に終了していれば
/// 得られず、PID 再利用による誤記の可能性も残るため参考情報として扱う。
#[cfg(windows)]
fn parent_process_name() -> Option<String> {
    use std::collections::HashMap;
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
        TH32CS_SNAPPROCESS,
    };

    let my_pid = std::process::id();
    // SAFETY: プロセス一覧 snapshot を列挙して閉じるだけ。entry は dwSize を設定した
    // スタック上のバッファで、ハンドルは全経路で CloseHandle する。
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snap == INVALID_HANDLE_VALUE {
            return None;
        }
        let mut entry: PROCESSENTRY32W = std::mem::zeroed();
        entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
        let mut parent_pid = None;
        let mut names: HashMap<u32, String> = HashMap::new();
        let mut ok = Process32FirstW(snap, &mut entry) != 0;
        while ok {
            let len = entry
                .szExeFile
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(entry.szExeFile.len());
            names.insert(
                entry.th32ProcessID,
                String::from_utf16_lossy(&entry.szExeFile[..len]),
            );
            if entry.th32ProcessID == my_pid {
                parent_pid = Some(entry.th32ParentProcessID);
            }
            ok = Process32NextW(snap, &mut entry) != 0;
        }
        CloseHandle(snap);
        parent_pid.and_then(|p| names.get(&p).cloned())
    }
}

/// `daemon.started` の起動コンテキスト fields (FR-L8)。「どの版の・どのバイナリが・
/// どう起動されたか」を常時記録し、自動起動不発などの申告調査でログから確定できるようにする。
/// `version` / `exe` / `args` / `launch` は常時載せ (`exe` は解決失敗時 `-`)、`parent` は
/// 取得できたときだけ載せる。
fn launch_context_fields(args: &RunArgs) -> EventFields {
    let exe = std::env::current_exe()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|_| "-".to_string());
    let fields = EventFields::new()
        .with("version", env!("CARGO_PKG_VERSION"))
        .with("exe", exe)
        .with("args", args_summary(args));
    #[cfg(windows)]
    let fields = match parent_process_name() {
        Some(parent) => fields.with("parent", parent),
        None => fields,
    };
    fields
}

/// `startup.registration` に載せる fields を組み立てる純関数。`registered` は常時、
/// 登録があるときだけ `command` (登録コマンドライン) / `exe_match` (登録先 = 現行 exe) /
/// `target_exists` (登録先 exe の実在) / `approved` (`StartupApproved` の best-effort 判定) を
/// 載せる。`exe_match` は期待 exe を解決できた (`expected_known`) ときのみ載せる (解決失敗時の
/// `false` は「別 exe が登録されている」という偽シグナルになるため出さない)。毎起動のベース
/// ライン記録により「その時点で登録が存在していたか」を後追いできる (起動コンテキストと
/// 組で「登録状態 × 起動方法」を突合する)。
#[cfg(windows)]
fn registration_fields(check: &crate::startup::RegistrationCheck) -> EventFields {
    let mut fields = EventFields::new().with("registered", check.registered());
    if let Some(cmd) = &check.command {
        fields = fields
            .with("command", cmd.as_str())
            .with("target_exists", check.target_exists)
            .with("approved", check.approved.as_str());
        if check.expected_known {
            fields = fields.with("exe_match", check.exe_match);
        }
    }
    fields
}

/// 起動時の自動起動登録検査。`instance::acquire` 成功後 (= 自分が常駐本体になった後) に
/// 1 回だけ呼ぶ読み取り専用の検査で、レジストリは**書き換えない** (修復はトレイの明示クリック
/// のみ)。異常の有無に関わらず `startup.registration` (info) を記録し、異常時は grep 運用で
/// 異常だけを拾えるよう `startup.registration_dangling` / `startup.registration_mismatch` /
/// `startup.disabled_by_windows` を分けて 1 回だけ追記する (ナグらない)。
#[cfg(windows)]
fn log_startup_registration(logs: &LogManager) {
    let expected = std::env::current_exe().ok();
    match crate::startup::check_registration(expected.as_deref()) {
        Ok(check) => log_registration_result(logs, &check),
        // Run キーを開けない一過性失敗。検査自体の失敗も無音にしない。
        Err(e) => logs.event(
            EventLogLevel::Info,
            false,
            "startup.registration",
            None,
            &format!("自動起動の登録状態を取得できません: {e}"),
            EventFields::new(),
        ),
    }
}

/// 検査結果からイベント列を記録する。レジストリ非依存のためテスト可能な seam
/// (`log_startup_registration` から分離)。dangling / mismatch は構築上排他、disabled は
/// どちらとも共起しうる。
#[cfg(windows)]
fn log_registration_result(logs: &LogManager, check: &crate::startup::RegistrationCheck) {
    logs.event(
        EventLogLevel::Info,
        false,
        "startup.registration",
        None,
        "自動起動の登録状態を検査しました",
        registration_fields(check),
    );
    if check.dangling() {
        let target = check
            .target
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_default();
        logs.event(
            EventLogLevel::Info,
            false,
            "startup.registration_dangling",
            None,
            &format!("自動起動の登録先の実行ファイルが見つかりません: {target}"),
            EventFields::new(),
        );
    } else if check.mismatch() {
        logs.event(
            EventLogLevel::Info,
            false,
            "startup.registration_mismatch",
            None,
            "自動起動の登録先は現在の実行ファイルと異なります (旧バージョン併存 / \
             テストコピーの可能性)",
            EventFields::new(),
        );
    }
    if check.disabled_by_windows() {
        logs.event(
            EventLogLevel::Info,
            false,
            "startup.disabled_by_windows",
            None,
            "自動起動の登録は Windows により無効化されています (タスクマネージャの\
             「スタートアップ アプリ」で有効化できます)",
            EventFields::new(),
        );
    }
}

/// 常駐アプリの本体ループ。`Stop` まで制御要求と proxy イベントを処理する。
/// `state_signal` には現在の `AppState` を数値で書き込み、トレイ UI が読み取る。
/// `error_signal` には現在の `last_error` を共有し、トレイが Error 時のツールチップへ
/// 理由を出す (赤アイコンを自己診断可能にする)。`pending_signal` には切替保留の
/// 理由を共有し、トレイが Running のまま「実行中 (切替待ち: …)」+ ツートーンバッジを出す
/// (FR-A10)。`degraded_count_signal` はログ劣化件数 (write+drop) で、
/// トレイが「ログ劣化 累積N件」と注意表示する (ADR-0007)。`stopped_sinks_signal` は現在停止 sink の
/// bitmask で、トレイが「ログ停止あり」を点灯する (件数と別軸)。`stdout_fallback_signal` は
/// stdout 縮退 (監査ログ未保存) の恒久 degraded を共有し、トレイが件数とは別の専用文言で出す
/// (FR-L7。初期ロガー構築失敗で stdout へ縮退した場合の唯一の常時可視シグナル)。
/// `live_traffic_enabled_signal` は config `live_traffic = true` のときだけトレイ導線を表示するための
/// シグナル。
/// `logs` は GUI バイナリが `initial_log_manager` で作りトレイと共有する `Arc`。
/// `init_log_error` は暫定ロガー構築失敗の文言 (あれば `Error` の `last_error` に載せる)。
#[allow(clippy::too_many_arguments)]
pub async fn run(
    args: RunArgs,
    mut control_rx: mpsc::Receiver<ControlRequest>,
    state_signal: Arc<AtomicU8>,
    error_signal: Arc<Mutex<Option<String>>>,
    pending_signal: Arc<Mutex<Option<String>>>,
    degraded_count_signal: Arc<AtomicU64>,
    stopped_sinks_signal: Arc<AtomicU8>,
    stdout_fallback_signal: Arc<AtomicBool>,
    live_traffic_enabled_signal: Arc<AtomicBool>,
    logs: Arc<LogManager>,
    init_log_error: Option<String>,
) {
    let (event_tx, mut event_rx) = mpsc::unbounded_channel();
    let signals = StatusSignals {
        state: state_signal,
        error: error_signal,
        pending: pending_signal,
        degraded_count: degraded_count_signal,
        stopped_sinks: stopped_sinks_signal,
        stdout_fallback: stdout_fallback_signal,
        live_traffic_enabled: live_traffic_enabled_signal,
    };
    let mut daemon = Daemon::new(&args, logs, init_log_error, signals, event_tx);

    // 初期起動。起動完了を待つ呼び出し元は無い (制御の口はトレイだけ。ADR-0014 / ADR-0015)。
    daemon.build_and_spawn(true, None).await;

    // 起動コンテキストは config 解決後 (= sink reconfigure 済み) に出すことで、TOML の
    // log_dir が指す実効の event ログへ確実に残す (解決前に出すと暫定既定 sink 側へ書かれ、
    // 運用者が設定 log_dir を調べても起動記録が見つからない)。時系列上 config.loaded の後に
    // なるが、同一起動シーケンス内の並びであり launch 調査の用途には影響しない。
    daemon.logs.event(
        EventLogLevel::Info,
        false,
        "daemon.started",
        None,
        "常駐プロセスを開始します",
        launch_context_fields(&args),
    );

    // 自動起動登録の起動時検査。読み取りのみで 1 回。config 解決後 (= reconfigure 済み) に
    // 出すことで、実効の event ログへ確実に残す。
    #[cfg(windows)]
    log_startup_registration(&daemon.logs);

    daemon.publish_status();

    // 低頻度ハートビート。次回時刻を絶対時刻 (`sleep_until`) で持ち、select! の再評価で
    // 寝直しても deadline がずれないようにする。間隔は restart の config 再読込で変わりうるため、
    // 制御コマンド処理後に**実効間隔が変わったときだけ**再アームする (status ポーリング等の頻繁な
    // 制御で次回時刻を先送りし、heartbeat が永遠に出なくなるのを防ぐ)。
    let mut hb_interval = daemon.heartbeat_interval();
    let mut next_heartbeat = heartbeat_deadline(hb_interval);

    loop {
        tokio::select! {
            maybe = control_rx.recv() => {
                let Some(req) = maybe else { break };
                let stop = daemon.handle_control(req, &mut event_rx).await;
                daemon.publish_status();
                if stop {
                    break;
                }
                // restart 等で heartbeat 間隔が変わったときだけ再アームする。
                if let Some(ni) = heartbeat_rearm(hb_interval, daemon.heartbeat_interval()) {
                    hb_interval = ni;
                    next_heartbeat = heartbeat_deadline(ni);
                }
            }
            Some(ev) = event_rx.recv() => {
                daemon.handle_event(ev);
                daemon.publish_status();
            }
            // ハートビート。無効 (interval=None) なら分岐ごと外す (前提条件 false では
            // async 式は評価されない)。
            _ = tokio::time::sleep_until(next_heartbeat), if hb_interval.is_some() => {
                daemon.log_heartbeat();
                next_heartbeat = heartbeat_deadline(hb_interval);
            }
        }
    }

    // 終了処理: 残 epoch を drain する。
    daemon.state = AppState::Stopping;
    daemon.publish_status();
    daemon.stop_epoch(&mut event_rx).await;
    // live_traffic listener はプロセス寿命 (FR-D5)。daemon 終了のここだけが畳む
    // (pause / BindError では畳まれない)。
    daemon.stop_live_traffic().await;
    daemon.logs.event(
        EventLogLevel::Info,
        false,
        "daemon.stopped",
        None,
        "常駐プロセスを終了しました",
        EventFields::new(),
    );
    // ログ writer を graceful shutdown して残務 (daemon.stopped 含む) を drain + flush する。
    daemon.logs.shutdown();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::StatusResponse;
    use std::sync::atomic::Ordering;

    #[test]
    fn args_summary_lists_flag_names_only_except_config() {
        // 引数要約はフラグ名のみで値を漏らさない。例外は --config (パス込み)。
        let args = RunArgs {
            config: Some(PathBuf::from("C:\\x\\config.toml")),
            network_mode: Some("mirrored".into()),
            port: Some(9090),
            ..Default::default()
        };
        let s = args_summary(&args);
        assert_eq!(s[0], "--config C:\\x\\config.toml");
        assert!(s.contains(&"--network-mode".to_string()));
        assert!(s.contains(&"--port".to_string()));
        assert!(
            !s.iter()
                .any(|e| e.contains("mirrored") || e.contains("9090"))
        );
        // bare (無指定) は空配列。
        assert!(args_summary(&RunArgs::default()).is_empty());
    }

    #[test]
    fn launch_context_fields_records_version_exe_args() {
        // AC-46: daemon.started の fields に version / exe / args が常時載る
        // (`launch` は CLI 撤去 ADR-0014 で撤去済み — 設定者が `wslproxyctl start` だけだった)。
        // EventFields は opaque なので、実際に event sink へ書いて JSONL を読み戻して検証する
        // (shutdown で drain+flush してから 1 回だけ読む)。
        let dir = std::env::temp_dir().join(format!(
            "wnp-app-launchctx-{:?}",
            std::thread::current().id()
        ));
        let _ = std::fs::create_dir_all(&dir);
        let event = dir.join("events.jsonl");
        let _ = std::fs::remove_file(&event);
        let logs = LogManager::build(
            None,
            Some(&event),
            EventLogLevel::Info,
            false,
            RotationPolicy::off(),
        )
        .unwrap();
        let args = RunArgs {
            config: Some(PathBuf::from("c.toml")),
            port: Some(1),
            ..Default::default()
        };
        logs.event(
            EventLogLevel::Info,
            false,
            "daemon.started",
            None,
            "開始",
            launch_context_fields(&args),
        );
        logs.shutdown();
        let text = std::fs::read_to_string(&event).unwrap();
        let line: serde_json::Value = serde_json::from_str(text.lines().next().unwrap()).unwrap();
        assert_eq!(line["event"], "daemon.started");
        let fields = &line["fields"];
        assert_eq!(fields["version"], env!("CARGO_PKG_VERSION"));
        assert!(
            fields.get("launch").is_none(),
            "launch は撤去済み (ADR-0014)"
        );
        // exe は実行中バイナリ (テストランナー自身) の絶対パス。
        assert!(fields["exe"].as_str().is_some_and(|s| !s.is_empty()));
        let flags: Vec<&str> = fields["args"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        assert!(flags.iter().any(|f| f.starts_with("--config ")));
        assert!(flags.contains(&"--port"));
        // parent は best-effort (取れないときは省略) のため存在は要求しない。
        let _ = std::fs::remove_dir_all(&dir);
    }

    // --- 実プロキシ (mirrored loopback, port 0) を使った状態遷移の結合テスト ---

    use std::time::Duration;

    async fn send_cmd(tx: &mpsc::Sender<ControlRequest>, command: Command) -> Reply {
        let (rtx, rrx) = oneshot::channel();
        tx.send(ControlRequest {
            command,
            reply: rtx,
        })
        .await
        .unwrap();
        rrx.await.unwrap()
    }

    async fn wait_running(tx: &mpsc::Sender<ControlRequest>) -> StatusResponse {
        for _ in 0..100 {
            if let Reply::Status(s) = send_cmd(tx, Command::Status).await
                && s.running
            {
                return s;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("実行中になりませんでした");
    }

    /// テスト用に空きポートを 1 つ得る。`port = 0` は本番では resolve が拒否するため、
    /// app (RunArgs→resolve) 経由のテストは実ポートを渡す必要がある。
    ///
    /// **OS の ephemeral 範囲は使わない**。`bind("127.0.0.1:0")` で採らせて即 drop する
    /// 手口は、drop から呼び出し側の bind までの窓を横取りされうる TOCTOU で、`cargo test` は
    /// 多数の結合テストを並列実行し**どれも同じ ephemeral 範囲を掴む**ため実際に衝突した。
    ///
    /// 代わりに ephemeral 範囲 (Windows 既定 49152-) の外側の帯から探し、**呼び出しごとに
    /// 違う候補から始める** — `cargo test` は 1 プロセス内のスレッドで走るので、この採番だけで
    /// 同一プロセス内の並列テスト同士は原理的にぶつからなくなる。別プロセスとの衝突は残るが、
    /// OS が今まさに配っている帯を避けるぶん桁違いに起きにくい。bind して確かめた番号だけを
    /// 返すので、その帯を使う他のソフトとも衝突しない。
    fn free_port() -> u16 {
        use std::sync::atomic::AtomicU16;
        /// 候補帯の下端 (ephemeral 範囲の外)。
        const BASE: u16 = 20_000;
        /// 候補帯の幅。
        const SPAN: u16 = 20_000;
        static NEXT: AtomicU16 = AtomicU16::new(0);

        // 呼び出しごとに離れた候補から始める (連番だと隣接テスト同士が近接して無駄に競る)。
        let start = NEXT.fetch_add(97, Ordering::Relaxed) % SPAN;
        for i in 0..SPAN {
            let port = BASE + (start + i) % SPAN;
            if let Ok(l) = std::net::TcpListener::bind(("127.0.0.1", port)) {
                drop(l);
                return port;
            }
        }
        panic!(
            "テスト用の空きポートが {BASE}..{} に見つかりません",
            BASE + SPAN
        );
    }

    fn lifecycle_args(tag: &str) -> (RunArgs, Arc<AtomicU8>) {
        // log_dir 配下に固定名 connections.jsonl / events.jsonl が出る。テスト毎に独立した
        // 一時フォルダを使う。
        let dir =
            std::env::temp_dir().join(format!("wnp-app-{tag}-{:?}", std::thread::current().id()));
        let _ = std::fs::create_dir_all(&dir);
        let args = RunArgs {
            network_mode: Some("mirrored".into()),
            port: Some(free_port()),
            log_dir: Some(dir.to_string_lossy().into_owned()),
            ..Default::default()
        };
        (args, Arc::new(AtomicU8::new(0)))
    }

    #[tokio::test]
    async fn lifecycle_pause_resume_restart_stop() {
        let (args, signal) = lifecycle_args("wnp-app-lifecycle.log");
        let live_traffic_enabled = Arc::new(AtomicBool::new(false));
        let (logs, init_err) = initial_log_manager(&args);
        let (tx, rx) = control_channel();
        let handle = tokio::spawn(run(
            args,
            rx,
            signal,
            Arc::new(Mutex::new(None)),
            Arc::new(Mutex::new(None)),
            Arc::new(AtomicU64::new(0)),
            Arc::new(AtomicU8::new(0)),
            Arc::new(AtomicBool::new(false)),
            Arc::clone(&live_traffic_enabled),
            logs,
            init_err,
        ));

        let s = wait_running(&tx).await;
        // live_traffic は既定 ON (opt-out)。未設定でも導線シグナルが立つ。URL の実体は
        // live_traffic_enabled_serves_and_survives_pause で検証する。
        assert!(live_traffic_enabled.load(Ordering::Relaxed));
        assert_eq!(s.listen_addr.as_deref(), Some("127.0.0.1"));
        assert_ne!(s.port, 0);
        // bind 直後の単一 status で Running と実効ネット値 (B) が同時整合 (原子性)。
        assert_eq!(s.effective_network_mode.as_deref(), Some("Mirrored"));
        assert_eq!(s.effective_allow_cidr.as_deref(), Some("127.0.0.0/8"));
        // 設定パラメータ表 (A) も載る。
        assert!(!s.params.is_empty());
        assert!(s.params.iter().any(|p| p.name == "network_mode"));

        // pause → 一時停止中 / 非 running。
        assert!(matches!(
            send_cmd(&tx, Command::Pause).await,
            Reply::Message(_)
        ));
        match send_cmd(&tx, Command::Status).await {
            Reply::Status(s) => {
                assert_eq!(s.state, "一時停止中");
                assert!(!s.running);
                // pause 後は実効ネット値 (B) が未確定にクリアされる。
                assert_eq!(s.effective_network_mode, None);
                assert_eq!(s.effective_allow_cidr, None);
            }
            _ => panic!("status 期待"),
        }

        // bare start で再開 → 実行中。
        assert!(matches!(
            send_cmd(&tx, Command::Start).await,
            Reply::Message(_)
        ));
        wait_running(&tx).await;

        // restart → 再読込後 Running で応答。
        assert!(matches!(
            send_cmd(&tx, Command::Restart).await,
            Reply::Message(_)
        ));
        match send_cmd(&tx, Command::Status).await {
            Reply::Status(s) => assert!(s.running),
            _ => panic!("status 期待"),
        }

        // stop → プロセスループ終了。
        assert!(matches!(
            send_cmd(&tx, Command::Stop).await,
            Reply::Message(_)
        ));
        handle.await.unwrap();
    }

    /// live_traffic_url が載るまで status をポーリングする (live_traffic の bind は epoch spawn と
    /// 非同期のため)。
    async fn wait_live_traffic_url(tx: &mpsc::Sender<ControlRequest>) -> String {
        for _ in 0..100 {
            if let Reply::Status(s) = send_cmd(tx, Command::Status).await
                && let Some(u) = s.live_traffic_url
            {
                return u;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("live_traffic_url が確定しませんでした");
    }

    /// live_traffic URL からポートを取り出す。
    fn live_traffic_port_of(url: &str) -> u16 {
        url.strip_prefix("http://127.0.0.1:")
            .and_then(|r| r.split('/').next())
            .and_then(|p| p.parse().ok())
            .unwrap_or_else(|| panic!("URL 形式が想定外: {url}"))
    }

    /// live_traffic_error が載るまで status をポーリングする (bind 失敗の反映待ち)。
    async fn wait_live_traffic_error(tx: &mpsc::Sender<ControlRequest>) -> String {
        for _ in 0..100 {
            if let Reply::Status(s) = send_cmd(tx, Command::Status).await
                && let Some(e) = s.live_traffic_error
            {
                return e;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("live_traffic_error が確定しませんでした");
    }

    #[tokio::test]
    async fn live_traffic_enabled_serves_and_survives_pause() {
        // AC-D4 + FR-D1/D5/D7: config `live_traffic = true` で listener が上がり status へ
        // URL が載る。GET / が 200。**pause しても listener はプロセス寿命で稼働し続け、URL 不変の
        // まま応答する** (Paused でも `/report` が開ける, ADR-0012)。start (再開) 後も同一 URL。
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let dir = std::env::temp_dir().join(format!(
            "wnp-app-live_traffic-{:?}",
            std::thread::current().id()
        ));
        let _ = std::fs::create_dir_all(&dir);
        let cfg_path = dir.join("config.toml");
        // TOML 内の Windows パスはバックスラッシュがエスケープ扱いになるため / に正規化する。
        let log_dir = dir.to_string_lossy().replace('\\', "/");
        std::fs::write(
            &cfg_path,
            format!(
                "network_mode = \"mirrored\"\nport = {}\nlog_dir = \"{log_dir}\"\nlive_traffic = true\n",
                free_port()
            ),
        )
        .unwrap();
        let args = RunArgs {
            config: Some(cfg_path),
            ..Default::default()
        };
        let (logs, init_err) = initial_log_manager(&args);
        let (tx, rx) = control_channel();
        let live_traffic_enabled = Arc::new(AtomicBool::new(false));
        let handle = tokio::spawn(run(
            args,
            rx,
            Arc::new(AtomicU8::new(0)),
            Arc::new(Mutex::new(None)),
            Arc::new(Mutex::new(None)),
            Arc::new(AtomicU64::new(0)),
            Arc::new(AtomicU8::new(0)),
            Arc::new(AtomicBool::new(false)),
            Arc::clone(&live_traffic_enabled),
            logs,
            init_err,
        ));
        wait_running(&tx).await;
        assert!(live_traffic_enabled.load(Ordering::Relaxed));
        let url = wait_live_traffic_url(&tx).await;
        let port = live_traffic_port_of(&url);
        let token = url.split("token=").nth(1).unwrap().to_string();
        assert_eq!(token.len(), 32, "128bit hex token: {url}");

        // GET /live がテンプレートを返す (トレイから開く経路の実体。ADR-0017)。
        let mut s = tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .unwrap();
        s.write_all(
            format!("GET /live?token={token} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n")
                .as_bytes(),
        )
        .await
        .unwrap();
        let mut resp = Vec::new();
        let _ = tokio::time::timeout(Duration::from_secs(5), s.read_to_end(&mut resp)).await;
        let resp = String::from_utf8_lossy(&resp);
        assert!(resp.starts_with("HTTP/1.1 200 OK"), "{resp}");

        // pause: listener はプロセス寿命のため畳まれず、URL も不変のまま応答し続ける。
        assert!(matches!(
            send_cmd(&tx, Command::Pause).await,
            Reply::Message(_)
        ));
        match send_cmd(&tx, Command::Status).await {
            Reply::Status(s) => assert_eq!(
                s.live_traffic_url.as_deref(),
                Some(url.as_str()),
                "pause 中も URL 不変"
            ),
            _ => panic!("status 期待"),
        }
        {
            let mut s = tokio::net::TcpStream::connect(("127.0.0.1", port))
                .await
                .expect("pause 中も live_traffic ポートは開いている");
            s.write_all(
                format!("GET /live?token={token} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n")
                    .as_bytes(),
            )
            .await
            .unwrap();
            let mut resp = Vec::new();
            let _ = tokio::time::timeout(Duration::from_secs(5), s.read_to_end(&mut resp)).await;
            assert!(
                String::from_utf8_lossy(&resp).starts_with("HTTP/1.1 200 OK"),
                "pause 中も listener が応答する"
            );
        }

        // start (再開): listener は継続稼働のまま、URL・token 不変 (FR-D5/D7)。
        assert!(matches!(
            send_cmd(&tx, Command::Start).await,
            Reply::Message(_)
        ));
        wait_running(&tx).await;
        let url2 = wait_live_traffic_url(&tx).await;
        assert_eq!(url2, url, "pause→start を跨いで同一 URL (AC-D4)");

        assert!(matches!(
            send_cmd(&tx, Command::Stop).await,
            Reply::Message(_)
        ));
        handle.await.unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn live_traffic_opt_out_has_no_listener() {
        // AC-D3: 既定 ON のため無効化は opt-out (`live_traffic = false`)。opt-out した config で
        // 常駐すると listener が上がらず (URL が null)、トレイ導線シグナルも立たない。
        let dir = std::env::temp_dir().join(format!(
            "wnp-app-lt-optout-{:?}",
            std::thread::current().id()
        ));
        let _ = std::fs::create_dir_all(&dir);
        let cfg_path = dir.join("config.toml");
        let log_dir = dir.to_string_lossy().replace('\\', "/");
        std::fs::write(
            &cfg_path,
            format!(
                "network_mode = \"mirrored\"\nport = {}\nlog_dir = \"{log_dir}\"\nlive_traffic = false\n",
                free_port()
            ),
        )
        .unwrap();
        let args = RunArgs {
            config: Some(cfg_path),
            ..Default::default()
        };
        let (logs, init_err) = initial_log_manager(&args);
        let (tx, rx) = control_channel();
        let live_traffic_enabled = Arc::new(AtomicBool::new(false));
        let handle = tokio::spawn(run(
            args,
            rx,
            Arc::new(AtomicU8::new(0)),
            Arc::new(Mutex::new(None)),
            Arc::new(Mutex::new(None)),
            Arc::new(AtomicU64::new(0)),
            Arc::new(AtomicU8::new(0)),
            Arc::new(AtomicBool::new(false)),
            Arc::clone(&live_traffic_enabled),
            logs,
            init_err,
        ));
        let s = wait_running(&tx).await;
        assert!(
            !live_traffic_enabled.load(Ordering::Relaxed),
            "opt-out ではトレイ導線シグナルが立たない"
        );
        assert_eq!(
            s.live_traffic_url, None,
            "opt-out では listener が無い (AC-D3)"
        );

        assert!(matches!(
            send_cmd(&tx, Command::Stop).await,
            Reply::Message(_)
        ));
        handle.await.unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn live_traffic_bind_error_not_carried_over_after_restart() {
        // 固定ポートの bind 失敗で live_traffic_error が載った後
        // (listener task は終了)、ポートを直して restart すると `ensure_live_traffic` が再試行
        // として listener を再起動し、古いエラーを持ち越さず新ポートで URL が確定し error は
        // None になる (bind 失敗→修正→restart の end-to-end 回復を固定する)。
        // 注: reset (reset_listener_state) 機構そのものの隔離は、無効化ケース
        // (live_traffic_bind_error_cleared_when_disabled) とユニットテストが担う (成功再 bind
        // でも error は消えるため、本テスト単独では reset の有無を判別しない)。
        let dir = std::env::temp_dir().join(format!(
            "wnp-app-lt-rebind-{:?}",
            std::thread::current().id()
        ));
        let _ = std::fs::create_dir_all(&dir);
        let cfg_path = dir.join("config.toml");
        let log_dir = dir.to_string_lossy().replace('\\', "/");
        // live_traffic_port を確実に塞ぐ (テスト期間中 listener を保持し続ける = 決定論化)。
        let blocker = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let busy_port = blocker.local_addr().unwrap().port();
        // proxy port は blocker 保持中に確保して busy_port との衝突を排除する (free_port の :0 bind は
        // 保持中の busy_port を割り当てないため、両者は必ず異なる = resolve の同値衝突判定を誤発火しない)。
        let proxy_port = free_port();
        let write_cfg = |lt: &str| {
            std::fs::write(
                &cfg_path,
                format!(
                    "network_mode = \"mirrored\"\nport = {proxy_port}\nlog_dir = \"{log_dir}\"\n{lt}"
                ),
            )
            .unwrap();
        };
        write_cfg(&format!(
            "live_traffic = true\nlive_traffic_port = {busy_port}\n"
        ));

        let args = RunArgs {
            config: Some(cfg_path.clone()),
            ..Default::default()
        };
        let (logs, init_err) = initial_log_manager(&args);
        let (tx, rx) = control_channel();
        let live_traffic_enabled = Arc::new(AtomicBool::new(false));
        let handle = tokio::spawn(run(
            args,
            rx,
            Arc::new(AtomicU8::new(0)),
            Arc::new(Mutex::new(None)),
            Arc::new(Mutex::new(None)),
            Arc::new(AtomicU64::new(0)),
            Arc::new(AtomicU8::new(0)),
            Arc::new(AtomicBool::new(false)),
            Arc::clone(&live_traffic_enabled),
            logs,
            init_err,
        ));
        wait_running(&tx).await;
        // bind 失敗で error が載る (対象ポートを含む)。
        let err = wait_live_traffic_error(&tx).await;
        assert!(
            err.contains(&busy_port.to_string()),
            "対象ポートを示す: {err}"
        );

        // 設定を直す (ephemeral=0 で成功する。blocker は保持したままなので busy_port は避けられる)
        // → restart。reset→再 bind 成功で URL が確定し、古い error は残らない。
        write_cfg("live_traffic = true\nlive_traffic_port = 0\n");
        assert!(matches!(
            send_cmd(&tx, Command::Restart).await,
            Reply::Message(_)
        ));
        wait_running(&tx).await;
        let url = wait_live_traffic_url(&tx).await;
        assert_ne!(
            live_traffic_port_of(&url),
            busy_port,
            "塞がっていたポートではない"
        );
        match send_cmd(&tx, Command::Status).await {
            Reply::Status(s) => {
                assert_eq!(s.live_traffic_error, None, "古い bind エラーを持ち越さない")
            }
            _ => panic!("status 期待"),
        }

        assert!(matches!(
            send_cmd(&tx, Command::Stop).await,
            Reply::Message(_)
        ));
        handle.await.unwrap();
        drop(blocker);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn live_traffic_bind_error_cleared_when_disabled() {
        // bind 失敗で error が載った後 live_traffic = false へ変更して
        // restart すると、serve 自体が起動しなくても古い bind エラーが永続しない
        // (`ensure_live_traffic` の無効化経路の reset が唯一の clear 経路)。無効化後は
        // error None・URL None・導線シグナル false。
        let dir = std::env::temp_dir().join(format!(
            "wnp-app-lt-disable-{:?}",
            std::thread::current().id()
        ));
        let _ = std::fs::create_dir_all(&dir);
        let cfg_path = dir.join("config.toml");
        let log_dir = dir.to_string_lossy().replace('\\', "/");
        // live_traffic_port を確実に塞ぐ (テスト期間中 listener を保持)。proxy port は blocker
        // 保持中に確保して busy_port との衝突を排除する (resolve の同値衝突判定を誤発火しない)。
        let blocker = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let busy_port = blocker.local_addr().unwrap().port();
        let proxy_port = free_port();
        let write_cfg = |lt: &str| {
            std::fs::write(
                &cfg_path,
                format!(
                    "network_mode = \"mirrored\"\nport = {proxy_port}\nlog_dir = \"{log_dir}\"\n{lt}"
                ),
            )
            .unwrap();
        };
        write_cfg(&format!(
            "live_traffic = true\nlive_traffic_port = {busy_port}\n"
        ));

        let args = RunArgs {
            config: Some(cfg_path.clone()),
            ..Default::default()
        };
        let (logs, init_err) = initial_log_manager(&args);
        let (tx, rx) = control_channel();
        let live_traffic_enabled = Arc::new(AtomicBool::new(false));
        let handle = tokio::spawn(run(
            args,
            rx,
            Arc::new(AtomicU8::new(0)),
            Arc::new(Mutex::new(None)),
            Arc::new(Mutex::new(None)),
            Arc::new(AtomicU64::new(0)),
            Arc::new(AtomicU8::new(0)),
            Arc::new(AtomicBool::new(false)),
            Arc::clone(&live_traffic_enabled),
            logs,
            init_err,
        ));
        wait_running(&tx).await;
        let _ = wait_live_traffic_error(&tx).await;
        assert!(live_traffic_enabled.load(Ordering::Relaxed));

        // 無効化 → restart。serve は起動しないが古い error は reset で消える。
        write_cfg("live_traffic = false\n");
        assert!(matches!(
            send_cmd(&tx, Command::Restart).await,
            Reply::Message(_)
        ));
        wait_running(&tx).await;
        match send_cmd(&tx, Command::Status).await {
            Reply::Status(s) => {
                assert_eq!(
                    s.live_traffic_error, None,
                    "無効化で古い bind エラーが消える"
                );
                assert_eq!(s.live_traffic_url, None, "無効なので URL 無し");
            }
            _ => panic!("status 期待"),
        }
        assert!(
            !live_traffic_enabled.load(Ordering::Relaxed),
            "無効化で導線シグナルが落ちる"
        );

        assert!(matches!(
            send_cmd(&tx, Command::Stop).await,
            Reply::Message(_)
        ));
        handle.await.unwrap();
        drop(blocker);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn live_traffic_survives_proxy_bind_error_and_recovers() {
        // AC-D4 / ADR-0012: proxy port を塞いで epoch の proxy bind を
        // 失敗させ ProxyEvent::BindError (→Error) を起こす。listener はプロセス寿命のため
        // **Error の間も稼働し続けて応答する** (「調子が悪いからログを見たい」の導線)。
        // ポートを直して start すると Running へ回復し、listener は再起動されず同一 URL のまま・
        // error None を固定する。回復シーケンスを tokio::time::timeout で囲むのは従来どおり
        // (回帰でハングした場合に無期限ではなく短時間の明示 panic として検知する)。
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let dir = std::env::temp_dir().join(format!(
            "wnp-app-lt-proxybinderr-{:?}",
            std::thread::current().id()
        ));
        let _ = std::fs::create_dir_all(&dir);
        // proxy port を Error フェーズ中ずっと塞ぐ (決定論的 BindError)。
        let proxy_blocker = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let busy_proxy_port = proxy_blocker.local_addr().unwrap().port();
        // live_traffic は既定 ON。回復した epoch が LT listener を上げる。
        let args = RunArgs {
            network_mode: Some("mirrored".into()),
            port: Some(busy_proxy_port),
            log_dir: Some(dir.to_string_lossy().into_owned()),
            ..Default::default()
        };
        let (logs, init_err) = initial_log_manager(&args);
        let (tx, rx) = control_channel();
        let handle = tokio::spawn(run(
            args,
            rx,
            Arc::new(AtomicU8::new(0)),
            Arc::new(Mutex::new(None)),
            Arc::new(Mutex::new(None)),
            Arc::new(AtomicU64::new(0)),
            Arc::new(AtomicU8::new(0)),
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
            logs,
            init_err,
        ));

        // Error(BindError) を待つ。
        let mut hit_error = false;
        for _ in 0..200 {
            if let Reply::Status(s) = send_cmd(&tx, Command::Status).await
                && s.state == "エラー"
            {
                assert!(s.last_error.is_some(), "BindError 理由が status に載る");
                hit_error = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(hit_error, "proxy bind 失敗で Error にならなかった");

        // Error の間も listener は稼働し続けて応答する (AC-D4 の核心)。
        let url_in_error = wait_live_traffic_url(&tx).await;
        {
            let port = live_traffic_port_of(&url_in_error);
            let token = url_in_error.split("token=").nth(1).unwrap().to_string();
            let mut s = tokio::net::TcpStream::connect(("127.0.0.1", port))
                .await
                .unwrap();
            s.write_all(
                format!("GET /live?token={token} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n")
                    .as_bytes(),
            )
            .await
            .unwrap();
            let mut resp = Vec::new();
            let _ = tokio::time::timeout(Duration::from_secs(5), s.read_to_end(&mut resp)).await;
            assert!(
                String::from_utf8_lossy(&resp).starts_with("HTTP/1.1 200 OK"),
                "Error の間も listener が応答する"
            );
        }

        // ポートを解放し Error から start (config 再利用: 同一ポートが今度は bind 成功)。
        drop(proxy_blocker);
        // 回復シーケンス全体を timeout で囲み bounded failure にする: 制御ループが応答しなくなる
        // 回帰では send_cmd(Start) が無期限に待つため、ここで短時間の明示 panic に落とす。
        tokio::time::timeout(Duration::from_secs(15), async {
            assert!(matches!(
                send_cmd(&tx, Command::Start).await,
                Reply::Message(_)
            ));
            // Running へ回復。listener は再起動されず同一 URL のまま・error はクリア。
            wait_running(&tx).await;
            let url = wait_live_traffic_url(&tx).await;
            assert_eq!(url, url_in_error, "listener は再起動されず同一 URL のまま");
            let port = live_traffic_port_of(&url);
            let token = url.split("token=").nth(1).unwrap().to_string();
            let mut s = tokio::net::TcpStream::connect(("127.0.0.1", port))
                .await
                .unwrap();
            s.write_all(
                format!("GET /live?token={token} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n")
                    .as_bytes(),
            )
            .await
            .unwrap();
            let mut resp = Vec::new();
            let _ = tokio::time::timeout(Duration::from_secs(5), s.read_to_end(&mut resp)).await;
            assert!(
                String::from_utf8_lossy(&resp).starts_with("HTTP/1.1 200 OK"),
                "回復後の LT listener が応答する"
            );
            match send_cmd(&tx, Command::Status).await {
                Reply::Status(s) => {
                    assert!(s.running);
                    assert_eq!(
                        s.live_traffic_error, None,
                        "回復後に古い bind エラーを残さない"
                    );
                }
                _ => panic!("status 期待"),
            }
        })
        .await
        .expect("BindError からの回復がタイムアウトしました (drain deadlock?)");

        assert!(matches!(
            send_cmd(&tx, Command::Stop).await,
            Reply::Message(_)
        ));
        handle.await.unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn start_idempotent_and_rejects_diff_overrides() {
        let (args, signal) = lifecycle_args("wnp-app-idem.log");
        let (logs, init_err) = initial_log_manager(&args);
        let (tx, rx) = control_channel();
        let handle = tokio::spawn(run(
            args,
            rx,
            signal,
            Arc::new(Mutex::new(None)),
            Arc::new(Mutex::new(None)),
            Arc::new(AtomicU64::new(0)),
            Arc::new(AtomicU8::new(0)),
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
            logs,
            init_err,
        ));
        wait_running(&tx).await;

        // bare start は冪等成功。
        assert!(matches!(
            send_cmd(&tx, Command::Start).await,
            Reply::Message(_)
        ));

        // 設定は変わらず Running のまま。
        match send_cmd(&tx, Command::Status).await {
            Reply::Status(s) => assert!(s.running),
            _ => panic!("status 期待"),
        }

        assert!(matches!(
            send_cmd(&tx, Command::Stop).await,
            Reply::Message(_)
        ));
        handle.await.unwrap();
    }

    #[test]
    fn background_stdout_sink_is_rejected_fail_closed() {
        // fail-closed: 常駐で実効出力先が stdout へ縮退 (log_dir 未指定かつ %APPDATA%
        // 未解決) する場合は監査ログ無音消失を避けるため起動失敗させる。Files なら通過。
        use logging::LogSinks;
        let err = require_persistent_background_sink(&LogSinks::stdout()).unwrap_err();
        assert!(err.contains("log_dir"), "想定外のエラー: {err}");
        let files = LogSinks::files(PathBuf::from("C:/x"));
        assert!(require_persistent_background_sink(&files).is_ok());
    }

    #[cfg(windows)]
    #[test]
    fn registration_fields_include_details_only_when_registered() {
        // startup.registration の fields は registered を常時、登録があるときだけ
        // command / exe_match / target_exists / approved を載せる。EventFields は opaque な
        // ため event sink へ書いて JSONL を読み戻して検証する (launch_context と同方式)。
        let dir = std::env::temp_dir().join(format!(
            "wnp-app-regfields-{:?}",
            std::thread::current().id()
        ));
        let _ = std::fs::create_dir_all(&dir);
        let event = dir.join("events.jsonl");
        let _ = std::fs::remove_file(&event);
        let logs = LogManager::build(
            None,
            Some(&event),
            EventLogLevel::Info,
            false,
            RotationPolicy::off(),
        )
        .unwrap();
        let registered = crate::startup::RegistrationCheck {
            command: Some("\"C:\\Tools\\wslproxy.exe\"".into()),
            target: Some(PathBuf::from("C:\\Tools\\wslproxy.exe")),
            target_exists: false,
            exe_match: false,
            expected_known: true,
            approved: crate::startup::ApprovedState::Disabled,
        };
        logs.event(
            EventLogLevel::Info,
            false,
            "startup.registration",
            None,
            "検査",
            registration_fields(&registered),
        );
        let unregistered = crate::startup::RegistrationCheck {
            command: None,
            target: None,
            target_exists: false,
            exe_match: false,
            expected_known: true,
            approved: crate::startup::ApprovedState::Enabled,
        };
        logs.event(
            EventLogLevel::Info,
            false,
            "startup.registration",
            None,
            "検査",
            registration_fields(&unregistered),
        );
        // 期待 exe を解決できなかった場合は exe_match を載せない (false の偽シグナル防止)。
        let expected_unknown = crate::startup::RegistrationCheck {
            expected_known: false,
            ..registered.clone()
        };
        logs.event(
            EventLogLevel::Info,
            false,
            "startup.registration",
            None,
            "検査",
            registration_fields(&expected_unknown),
        );
        logs.shutdown();
        let text = std::fs::read_to_string(&event).unwrap();
        let mut lines = text.lines();
        let first: serde_json::Value = serde_json::from_str(lines.next().unwrap()).unwrap();
        assert_eq!(first["fields"]["registered"], true);
        assert_eq!(first["fields"]["command"], "\"C:\\Tools\\wslproxy.exe\"");
        assert_eq!(first["fields"]["exe_match"], false);
        assert_eq!(first["fields"]["target_exists"], false);
        assert_eq!(first["fields"]["approved"], "disabled");
        let second: serde_json::Value = serde_json::from_str(lines.next().unwrap()).unwrap();
        assert_eq!(second["fields"]["registered"], false);
        assert!(
            second["fields"].get("command").is_none(),
            "未登録では詳細 field を載せない"
        );
        let third: serde_json::Value = serde_json::from_str(lines.next().unwrap()).unwrap();
        assert!(
            third["fields"].get("exe_match").is_none(),
            "期待 exe 不明では exe_match を載せない"
        );
        assert_eq!(third["fields"]["target_exists"], false, "他の詳細は載せる");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(windows)]
    #[test]
    fn log_registration_result_selects_anomaly_events() {
        // 異常イベントの分岐選択。dangling / mismatch は排他 (dangling 優先)、disabled は
        // どちらとも共起する。ベースライン startup.registration は常に出る。
        use crate::startup::{ApprovedState, RegistrationCheck};
        let dir = std::env::temp_dir().join(format!(
            "wnp-app-regevents-{:?}",
            std::thread::current().id()
        ));
        let _ = std::fs::create_dir_all(&dir);
        let event = dir.join("events.jsonl");
        let _ = std::fs::remove_file(&event);
        let logs = LogManager::build(
            None,
            Some(&event),
            EventLogLevel::Info,
            false,
            RotationPolicy::off(),
        )
        .unwrap();
        // dangling + disabled: registration_dangling と disabled_by_windows が出て、
        // mismatch は出ない。
        let dangling_disabled = RegistrationCheck {
            command: Some("\"C:\\gone\\wslproxy.exe\"".into()),
            target: Some(PathBuf::from("C:\\gone\\wslproxy.exe")),
            target_exists: false,
            exe_match: false,
            expected_known: true,
            approved: ApprovedState::Disabled,
        };
        log_registration_result(&logs, &dangling_disabled);
        // mismatch (登録先実在 = 実行中のテストバイナリを使う): registration_mismatch のみ。
        let me = std::env::current_exe().unwrap();
        let mismatch = RegistrationCheck {
            command: Some(format!("\"{}\"", me.display())),
            target: Some(me),
            target_exists: true,
            exe_match: false,
            expected_known: true,
            approved: ApprovedState::Enabled,
        };
        log_registration_result(&logs, &mismatch);
        logs.shutdown();
        let text = std::fs::read_to_string(&event).unwrap();
        let events: Vec<String> = text
            .lines()
            .map(|l| {
                serde_json::from_str::<serde_json::Value>(l).unwrap()["event"]
                    .as_str()
                    .unwrap()
                    .to_string()
            })
            .collect();
        assert_eq!(
            events,
            vec![
                "startup.registration",
                "startup.registration_dangling",
                "startup.disabled_by_windows",
                "startup.registration",
                "startup.registration_mismatch",
            ]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn heartbeat_rearm_only_on_interval_change() {
        // 再アームは実効間隔が変わったときだけ。status ポーリング等の頻繁な制御で
        // 次回時刻が先送りされ heartbeat が枯れるのを防ぐ (starvation 防止のピン留め)。
        let a = Some(Duration::from_secs(1800));
        let b = Some(Duration::from_secs(3600));
        assert_eq!(heartbeat_rearm(a, a), None, "不変なら再アームしない");
        assert_eq!(heartbeat_rearm(None, None), None);
        assert_eq!(heartbeat_rearm(a, b), Some(b), "変更で新間隔へ再アーム");
        assert_eq!(heartbeat_rearm(a, None), Some(None), "無効化も反映する");
        assert_eq!(heartbeat_rearm(None, a), Some(a), "有効化も反映する");
    }
}
