use super::handlers::{initial_log_targets, require_persistent_background_sink};
use super::{AppState, Reply, StatusResponse};
use crate::cli::RunArgs;
use crate::config::{CliOverrides, Config, FileConfig, NetworkMode};
use crate::logging::{self, EventFields, EventLogLevel, LogManager, LogStats, RotationPolicy};
use crate::proxy::{self, ProxyEvent};
use std::net::Ipv4Addr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinHandle;

/// 稼働中の listener epoch ハンドル。
struct Epoch {
    stop_tx: watch::Sender<bool>,
    join: JoinHandle<Result<(), String>>,
}

/// プロセス寿命の live_traffic listener ハンドル (FR-D5)。
struct LiveTrafficTask {
    /// listener 専用の stop 信号 (proxy epoch とは独立)。
    stop_tx: watch::Sender<bool>,
    join: JoinHandle<()>,
    /// 起動時の設定ポート (`ensure_live_traffic` の変更検知用)。
    config_port: u16,
}

/// トレイ UI と共有する状態シグナル束。`run` の呼び出し元 (GUI バイナリ) が Arc を渡し、
/// `Daemon::publish_status` が状態変化のたびにまとめて書き込む (tokio→非 tokio スレッド境界)。
/// 各シグナルの意味は [`run`] のドキュメントを参照。
#[derive(Default)]
pub(super) struct StatusSignals {
    /// 現在の `AppState` (数値化)。
    pub(super) state: Arc<AtomicU8>,
    /// Error 理由 / 待機理由 (トレイのツールチップ用)。
    pub(super) error: Arc<Mutex<Option<String>>>,
    /// 切替保留の理由。
    pub(super) pending: Arc<Mutex<Option<String>>>,
    /// ログ劣化件数 (write+drop 合算, ADR-0007)。
    pub(super) degraded_count: Arc<AtomicU64>,
    /// 現在停止 sink の bitmask (件数と別軸の current state)。
    pub(super) stopped_sinks: Arc<AtomicU8>,
    /// stdout 縮退 (監査ログ未保存) の恒久 degraded (FR-L7)。
    pub(super) stdout_fallback: Arc<AtomicBool>,
    /// ライブトラフィック導線をトレイへ出すか。config `live_traffic = true` のときだけ true。
    pub(super) live_traffic_enabled: Arc<AtomicBool>,
}

/// 監督対象の常駐状態。
pub(super) struct Daemon {
    /// 起動時の `--config` (再読込で再利用)。
    config_arg: Option<PathBuf>,
    /// 起動時 CLI 上書き (restart で再適用)。
    overrides: CliOverrides,
    /// 起動時上書きが 1 つでもあるか (status 表示用)。
    has_overrides: bool,
    /// 現在の解決済み設定 (resume で epoch を再生成するため保持。失敗時 None)。
    pub(super) config: Option<Config>,
    /// 現在の実効ログ出力先フォルダ (status の log_dir 行補完用)。`None`=stdout
    /// (`%APPDATA%` 未解決)。`Some(d)` のとき conn/event は `d/connections.jsonl` /
    /// `d/events.jsonl`。
    log_dir: Option<PathBuf>,
    /// 現在の接続ログ実効出力先 (変更検知 + status 表示用)。`None`=既定 sink。
    conn_log_path: Option<PathBuf>,
    /// 現在の動作ログ実効出力先 (変更検知 + status 表示用)。
    event_log_path: Option<PathBuf>,
    /// 現在の動作ログ粒度 (変更検知 + status 表示用)。
    event_log_level: EventLogLevel,
    /// 現在のログローテーション方針 (変更検知用)。path/level だけでなく policy 変更でも
    /// reconfigure する。
    rotation: RotationPolicy,
    /// 現在のログ基盤 (接続ログ / 動作ログを分離。restart で reconfigure する)。
    pub(super) logs: Arc<LogManager>,
    /// 接続イベント tap。epoch を跨いで同一インスタンスを保持し (購読が epoch 再起動で
    /// 切れない)、`spawn_epoch` が proxy へ配る。購読者 (ライブトラフィック / top / トレイ活動表示)
    /// は別途。`active()` の status 露出は wire JSON 化と同時に行う。
    pub(super) tap: Arc<crate::tap::ConnTap>,
    /// ライブトラフィックのプロセス寿命状態 (FR-D)。token (起動時生成・不変)・記憶
    /// ポート (FR-D6)・実効接続ログパスを保持する。listener 本体もプロセス寿命
    /// (`live_traffic_task` / `ensure_live_traffic`)。
    pub(super) live_traffic: Arc<crate::live_traffic::LiveTrafficCtx>,
    /// 読み込んだ設定ファイルパス (status 表示用)。
    source_path: Option<PathBuf>,
    /// 現在の listener epoch。
    epoch: Option<Epoch>,
    /// プロセス寿命の live_traffic listener (FR-D5)。`ensure_live_traffic` が設定と
    /// 突き合わせて起動・再起動し、daemon 終了時の `stop_live_traffic` だけが畳む。pause /
    /// proxy の `BindError` では触らない — Paused / Error の間も `/report` が生きる (ADR-0012)。
    live_traffic_task: Option<LiveTrafficTask>,
    pub(super) state: AppState,
    last_error: Option<String>,
    /// 待機中の理由。`Error` の `last_error` とは別に保持し、status/トレイへ出す。
    pub(super) wait_reason: Option<String>,
    /// 切替保留 (auto 稼働中 pending) の理由。`Running` を維持したまま貼り替えを
    /// 保留している間だけ `Some`。`last_error` / `wait_reason` とは別に保持し、status の
    /// `切替保留` 行とトレイの「実行中 (切替待ち: …)」表示へ出す (FR-A10/FR-A13)。
    pending_rebind: Option<String>,
    listen: Option<(Ipv4Addr, u16)>,
    /// 実効ネットワーク値 (B): 実行時の network_mode。ライフサイクルを `self.listen` と
    /// 完全に一致させ (Listening/EffectiveNetParams で set、listen を None にする全箇所で
    /// クリア)、待機/停止/エラー時に stale な値を残さない。
    eff_mode: Option<NetworkMode>,
    /// 実効ネットワーク値 (B): 実行時の allow_cidr (= `NetParams.allow_cidrs_str()`)。
    eff_allow_cidr: Option<String>,
    port: u16,
    /// proxy 状態イベント送信端 (epoch ごとに clone)。
    event_tx: mpsc::UnboundedSender<ProxyEvent>,
    /// 起動 / 再起動完了を待つ要求への保留応答 (現時点の待機者については
    /// [`supersede_pending`] の説明を参照)。
    pending: Option<oneshot::Sender<Reply>>,
    /// トレイ UI と共有する状態シグナル束 (`publish_status` の書き込み先)。
    signals: StatusSignals,
}

/// 保留応答が後続の要求に置き換えられたときの理由。
pub(super) const SUPERSEDED: &str = "後続の操作に置き換えられたため、この要求は完了しませんでした";

/// 保留応答の席 (`pending`) を次の要求へ明け渡す。**先行の待機者を放置しない**。
///
/// `pending` は「起動 / 再起動の完了を待つ 1 者」ぶんしか無い席で、素朴に代入すると前の
/// `oneshot::Sender` が drop され、待機者は `RecvError` を受ける = **理由の無い失敗**になる。
/// 置き換える前に、置き換えられたこと自体を理由として返す。
///
/// `Reply::Error` を使うのは、先行要求が**完了していない**からである (後続がやり直すので
/// 障害ではないが、`Message` にすると成功として読めてしまう)。区別が要る待機者が現れたら
/// 専用の variant を足せばよい。
///
/// **現時点で本番の待機者は居ない** — CLI (ADR-0014) と制御 IPC (ADR-0015) は撤去済みで、
/// トレイの `send_control` は受信端を捨てる fire-and-forget (応答を待つのは読み取り専用の
/// `Command::Status` だけで、そちらはこの席を通らない)。つまりこれは**罠を先に塞ぐ**もので、
/// 応答を待つ制御面 (例: Web からの操作) が増えた瞬間に無音の失敗として現れる。
pub(super) fn supersede_pending(
    pending: &mut Option<oneshot::Sender<Reply>>,
    next: Option<oneshot::Sender<Reply>>,
) {
    if let Some(prev) = std::mem::replace(pending, next) {
        let _ = prev.send(Reply::Error(SUPERSEDED.to_string()));
    }
}

/// ログ sink の貼り替え (reconfigure) が必要かを判定する。出力先 (conn/event) や粒度
/// だけでなく、ローテーション方針の変更でも貼り替える。`build_and_spawn` のインライン条件を純粋
/// 関数に切り出し、rotation のみ変更時に reconfigure が走る結線をユニットテストで固定する。
#[allow(clippy::too_many_arguments)]
fn needs_log_reconfigure(
    cur_conn: &Option<PathBuf>,
    cur_event: &Option<PathBuf>,
    cur_level: EventLogLevel,
    cur_rotation: RotationPolicy,
    new_conn: &Option<PathBuf>,
    new_event: &Option<PathBuf>,
    new_level: EventLogLevel,
    new_rotation: RotationPolicy,
) -> bool {
    new_conn != cur_conn
        || new_event != cur_event
        || new_level != cur_level
        || new_rotation != cur_rotation
}

impl Daemon {
    /// 設定解決前の暫定値で常駐状態を初期化する (`run` の初期化フェーズ)。暫定ログ出力先は
    /// CLI 引数のみから導出し (`initial_log_targets`)、`logs` の構築に使った値と一致させる
    /// (config 解決後に `build_and_spawn` が差分を検知して reconfigure する)。
    pub(super) fn new(
        args: &RunArgs,
        logs: Arc<LogManager>,
        init_log_error: Option<String>,
        signals: StatusSignals,
        event_tx: mpsc::UnboundedSender<ProxyEvent>,
    ) -> Daemon {
        let has_overrides = args.has_non_config_overrides() || args.config.is_some();
        // conn/event/dir は同じ sinks から導出する。
        let (initial_sinks, initial_level) = initial_log_targets(args);
        let live_traffic = Arc::new(crate::live_traffic::LiveTrafficCtx::new());
        // `/report` 系の入力パスの初期値。以後は apply_log_reconfigure が同期する。
        live_traffic.set_conn_log(initial_sinks.conn().map(|p| p.to_path_buf()));
        Daemon {
            config_arg: args.config.clone(),
            overrides: CliOverrides::from(args),
            has_overrides,
            config: None,
            log_dir: initial_sinks.dir().map(|p| p.to_path_buf()),
            conn_log_path: initial_sinks.conn().map(|p| p.to_path_buf()),
            event_log_path: initial_sinks.event().map(|p| p.to_path_buf()),
            event_log_level: initial_level,
            // 初期 sink は RunArgs から build (config 未解決)。policy は off で開始し、最初の
            // build_and_spawn(reload) で config の rotation を reconfigure に反映する。
            rotation: RotationPolicy::off(),
            logs,
            tap: Arc::new(crate::tap::ConnTap::new()),
            live_traffic,
            source_path: None,
            epoch: None,
            live_traffic_task: None,
            state: AppState::Starting,
            last_error: init_log_error,
            wait_reason: None,
            pending_rebind: None,
            listen: None,
            eff_mode: None,
            eff_allow_cidr: None,
            port: 8080,
            event_tx,
            pending: None,
            signals,
        }
    }

    /// 現在の状態と詳細 (Error 理由 / 待機理由) を共有シグナルへ書き込む (トレイ UI が読む)。
    /// Error 時はエラー理由、Waiting 時は出現待ち理由をトレイが提示できるようにする。
    /// `degraded_count` には劣化件数 (write+drop の合算) を共有し、トレイが「ログ劣化 累積N件」
    /// で注意表示できるようにする (ADR-0007)。`stopped_sinks` には現在停止 sink の bitmask を
    /// 共有し、トレイが「ログ停止あり」を点灯する (件数と別軸の current state)。`stdout_fallback`
    /// には stdout 縮退 (ファイル書込不可で監査ログ未保存) の恒久 degraded を共有する。**3 つとも
    /// 単一読取点 `stats()` から投影する** (status() との二重 load を避ける。ADR-0007 / FR-L7)。
    pub(super) fn publish_status(&self) {
        self.signals
            .state
            .store(self.state.to_u8(), Ordering::Relaxed);
        // 単一読取点: status() と同じ stats() を読む (二重の正を避ける。ADR-0007)。3 signal への射影は
        // `tray_signals` に集約し (合算ロジックを純関数として単体検証する)、ここは store のみ。
        let sig = self.logs.stats().tray_signals();
        self.signals
            .degraded_count
            .store(sig.degraded_total, Ordering::Relaxed);
        self.signals
            .stopped_sinks
            .store(sig.stopped.bits(), Ordering::Relaxed);
        self.signals
            .stdout_fallback
            .store(sig.stdout_fallback, Ordering::Relaxed);
        // config 未解決 (restart で壊れた TOML を読んだ直後など) は listener 実態へフォールバック
        // する: listener はプロセス寿命で config エラーでは畳まれないため、設定値だけを見て
        // false を publish するとトレイの「ライブトラフィック」導線だけが消え、稼働中の listener /
        // status の URL と食い違う — トラブルシュート時にこそ /report を開けるという意図 (ADR-0012) に
        // 反する。task の生存自体は見ない (bind 失敗中も導線を出し、クリック時に
        // live_traffic_error で実原因を案内する既存の分岐に合わせる)。
        self.signals.live_traffic_enabled.store(
            self.config
                .as_ref()
                .map_or_else(|| self.live_traffic_task.is_some(), |c| c.live_traffic),
            Ordering::Relaxed,
        );
        if let Ok(mut g) = self.signals.error.lock() {
            *g = self.detail();
        }
        // 切替保留。Running 維持のままの保留理由をトレイの「切替待ち」表示へ共有する。
        if let Ok(mut g) = self.signals.pending.lock() {
            *g = self.pending_rebind.clone();
        }
        // ライブトラフィックの SSE snapshot 用に現在状態を共有する (FR-D3)。publish_status は
        // 状態変化のたびに呼ばれるため、snapshot は常に直近の状態を映す。
        self.live_traffic.set_state(self.state.to_u8());
        self.live_traffic
            .set_listen(self.listen.map(|(a, p)| format!("{a}:{p}")));
    }

    /// 設定ファイル探索のための既定ポート (resolve 失敗時の status 用)。
    fn build_config(&self) -> Result<(Config, Option<PathBuf>), String> {
        let loaded = FileConfig::load_or_search(self.config_arg.as_deref())?;
        let source = loaded.source_path.clone();
        // 相対 `log_dir` は設定ファイルのあるディレクトリ基準で絶対化する (FR-C5・FR-A2)。
        // 設定ファイルが見つかっていれば其の dir を渡す。`Config::resolve` (config_dir=None) のままだと
        // 相対 `log_dir` の config で常駐 (`start`) / `restart` が fail-closed で起動失敗し、同じ config の
        // `run` (ctl 側は resolve_with_config_dir で絶対化) と挙動が食い違う。
        let config_dir = source.as_deref().and_then(|p| p.parent());
        let cfg =
            Config::resolve_with_config_dir(loaded.config, self.overrides.clone(), config_dir)?;
        Ok((cfg, source))
    }

    /// 設定を (再) 読み込みし、必要ならロガーを作り直し、epoch を起動する。
    /// `reload=true` で設定ファイルから読み直す (初期起動 / restart)。
    /// `reply` があれば Listening / BindError で応答する。
    /// 再読込フェーズ (`reload_config`) と起動フェーズ (`spawn_epoch`) の 2 段構成。
    pub(super) async fn build_and_spawn(
        &mut self,
        reload: bool,
        reply: Option<oneshot::Sender<Reply>>,
    ) {
        let reply = if reload || self.config.is_none() {
            match self.reload_config(reply) {
                Ok(r) => r,
                // 失敗は reload_config 側で state=Error + 応答済み。
                Err(()) => return,
            }
        } else {
            reply
        };
        self.spawn_epoch(reply).await;
    }

    /// 起動失敗を `state=Error` に反映し、保留応答があればエラーで返す。
    fn fail_start(&mut self, e: String, reply: Option<oneshot::Sender<Reply>>) {
        self.state = AppState::Error;
        self.last_error = Some(e.clone());
        if let Some(tx) = reply {
            let _ = tx.send(Reply::Error(e));
        }
    }

    /// 再読込フェーズ: 設定を解決し、ログ sink を貼り替え、`self.config` を更新する。
    /// 失敗時は `state=Error` へ反映し `reply` を消費してエラー応答済みで `Err(())` を返す。
    fn reload_config(
        &mut self,
        reply: Option<oneshot::Sender<Reply>>,
    ) -> Result<Option<oneshot::Sender<Reply>>, ()> {
        match self.build_config() {
            Ok((cfg, source)) => {
                self.source_path = source;
                self.port = cfg.port;
                // ログ出力先 / 粒度が変わったら sink を貼り替える (FR-L)。常駐は log_dir 未指定
                // で `%APPDATA%\wslproxy` 既定、`%APPDATA%` 未解決時は stdout。conn/event/
                // dir はすべて同じ sinks から導出し、log_dir の再導出による drift を避ける。
                let sinks = logging::effective_log_paths(
                    cfg.log_dir.as_deref(),
                    logging::RunMode::Background,
                );
                // fail-closed: 常駐で実効出力先が解決できないなら起動失敗させる
                // (書き込み先が無いので event ログには残せない)。
                if let Err(e) = require_persistent_background_sink(&sinks) {
                    self.fail_start(e, reply);
                    return Err(());
                }
                if let Err(e) = self.apply_log_reconfigure(&cfg, &sinks) {
                    // ログ初期化失敗でも即終了しない (AC-18)。
                    self.fail_start(e, reply);
                    return Err(());
                }
                self.log_config_loaded(&cfg);
                self.log_dns_snapshot();
                self.config = Some(cfg);
                Ok(reply)
            }
            Err(e) => {
                // 設定不備でも即終了しない (AC-18)。serve 不能 → always-on 診断。
                self.config = None;
                self.listen = None;
                self.eff_mode = None;
                self.eff_allow_cidr = None;
                self.logs.event(
                    EventLogLevel::Info,
                    true,
                    "config.error",
                    None,
                    &e,
                    EventFields::new(),
                );
                self.fail_start(e, reply);
                Err(())
            }
        }
    }

    /// ログ sink の貼り替え (reconfigure) が必要なら適用し、現在値 (変更検知用) を更新する。
    fn apply_log_reconfigure(
        &mut self,
        cfg: &Config,
        sinks: &logging::LogSinks,
    ) -> Result<(), String> {
        let new_conn = sinks.conn().map(|p| p.to_path_buf());
        let new_event = sinks.event().map(|p| p.to_path_buf());
        if needs_log_reconfigure(
            &self.conn_log_path,
            &self.event_log_path,
            self.event_log_level,
            self.rotation,
            &new_conn,
            &new_event,
            cfg.event_log_level,
            cfg.rotation,
        ) {
            self.logs.reconfigure(
                new_conn.as_deref(),
                new_event.as_deref(),
                cfg.event_log_level,
                true,
                cfg.rotation,
            )?;
            self.conn_log_path = new_conn;
            // `/report` 系の入力パスを同期する。listener がプロセス寿命のため、config
            // 再読込で log_dir が変わっても稼働中の listener が古いパスを読み続けないようにする。
            self.live_traffic.set_conn_log(self.conn_log_path.clone());
            self.event_log_path = new_event;
            self.event_log_level = cfg.event_log_level;
            self.rotation = cfg.rotation;
            // log_dir 行補完用の実効フォルダ。conn/event と同じ sinks から導出し
            // 二重計算を避ける (stdout = %APPDATA% 未解決なら None)。
            self.log_dir = sinks.dir().map(|p| p.to_path_buf());
        }
        Ok(())
    }

    /// DNS 環境スナップショット (FR-L8)。設定解決 (起動 / restart 再読込) のたびに
    /// info で 1 回記録し、`dns_error` 急増時の環境要因 (VPN/通常網の DNS 併存等) を
    /// timestamp 突合で事後推定できるようにする。取得失敗は fields 内 `adapters_error` に残り、
    /// 常駐は継続する (fail-soft)。
    fn log_dns_snapshot(&self) {
        self.logs.event(
            EventLogLevel::Info,
            false,
            "dns.context.snapshot",
            None,
            "DNS 環境スナップショット",
            crate::dnsdiag::snapshot_fields(),
        );
    }

    /// 設定読込結果と起動時警告を動作ログへ残す。
    fn log_config_loaded(&self, cfg: &Config) {
        self.logs.event(
            EventLogLevel::Info,
            false,
            "config.loaded",
            None,
            "設定を読み込みました",
            EventFields::new()
                .with(
                    "source",
                    self.source_path
                        .as_ref()
                        .map(|p| p.display().to_string())
                        .unwrap_or_else(|| "(既定値のみ)".into()),
                )
                .with("has_overrides", self.has_overrides),
        );
        for w in &cfg.warnings {
            self.logs.event(
                EventLogLevel::Info,
                false,
                "config.warning",
                None,
                w,
                EventFields::new(),
            );
        }
    }

    /// live_traffic listener を「望ましい状態」(設定) に一致させる (FR-D5)。
    ///
    /// listener はプロセス寿命で、ここが唯一の起動・再起動点 (spawn_epoch = start/restart から
    /// 呼ばれる)。判定:
    /// - 無効 (`live_traffic = false`): 稼働中なら停止し、状態 (URL / エラー) を捨てる
    /// - 有効で未稼働 (初回 / bind 失敗で task 終了済み): 起動する — bind 失敗後の restart が
    ///   再試行になり、設定を直して restart すれば復帰する性質を保つ
    /// - 有効・稼働中・設定ポート不変: 何もしない (pause / restart を跨いで稼働し続け URL 不変)
    /// - 有効・稼働中・設定ポート変更: 停止 → 新設定で再起動 (FR-D1 の「反映は restart」)
    async fn ensure_live_traffic(&mut self, cfg: &Config) {
        let desired = cfg.live_traffic;
        let needs_stop = self.live_traffic_task.as_ref().is_some_and(|t| {
            !desired || t.config_port != cfg.live_traffic_port || t.join.is_finished()
        });
        if needs_stop {
            self.stop_live_traffic().await;
        }
        if desired && self.live_traffic_task.is_none() {
            // (再) 起動直前に古い URL / bind エラーを捨てる (bind 失敗後の restart で古い
            // エラーを「起動中」窓へ持ち越さない)。記憶ポート / token は保持 (FR-D6/D7)。
            self.live_traffic.reset_listener_state();
            let (stop_tx, stop_rx) = watch::channel(false);
            let join = tokio::spawn(crate::live_traffic::serve(
                Arc::clone(&self.live_traffic),
                cfg.live_traffic_port,
                Arc::clone(&self.tap),
                stop_rx,
                Arc::clone(&self.logs),
            ));
            self.live_traffic_task = Some(LiveTrafficTask {
                stop_tx,
                join,
                config_port: cfg.live_traffic_port,
            });
        } else if !desired {
            // 無効 (稼働の有無に依らず): 古い URL / bind エラーを永続させない。
            self.live_traffic.reset_listener_state();
        }
    }

    /// live_traffic listener を停止して join する。呼び出しは daemon 終了時 (`run`
    /// ループの終端) と `ensure_live_traffic` の再起動・無効化経路のみ — pause / proxy の
    /// `BindError` からは呼ばない (プロセス寿命の要点)。
    pub(super) async fn stop_live_traffic(&mut self) {
        if let Some(t) = self.live_traffic_task.take() {
            let _ = t.stop_tx.send(true);
            let _ = t.join.await;
        }
    }

    /// 起動フェーズ: 現在の解決済み設定で listener epoch を spawn する。
    async fn spawn_epoch(&mut self, reply: Option<oneshot::Sender<Reply>>) {
        let Some(cfg) = self.config.clone() else {
            let e = "設定が未解決です".to_string();
            if let Some(tx) = reply {
                let _ = tx.send(Reply::Error(e));
            }
            return;
        };

        // ライブトラフィック (FR-D) はプロセス寿命。epoch とは独立に、設定との
        // 差分 (有効/無効・ポート変更・bind 失敗による task 終了) があるときだけ反映する。
        // daemon 専用機能のため foreground `run` (proxy::run_server 経路) には無い。
        self.ensure_live_traffic(&cfg).await;

        let (stop_tx, stop_rx) = watch::channel(false);
        let logs = Arc::clone(&self.logs);
        let tap = Arc::clone(&self.tap);
        let etx = self.event_tx.clone();
        let join =
            tokio::spawn(async move { proxy::serve(cfg, logs, tap, stop_rx, Some(etx)).await });
        self.epoch = Some(Epoch { stop_tx, join });
        self.last_error = None;
        self.state = AppState::Starting;
        supersede_pending(&mut self.pending, reply);
    }

    /// 現在の epoch を停止し drain する。残存 proxy イベントを掃く。live_traffic listener は
    /// プロセス寿命のため触らない — Paused でも `/report` が生きる (ADR-0012)。
    pub(super) async fn stop_epoch(&mut self, event_rx: &mut mpsc::UnboundedReceiver<ProxyEvent>) {
        if let Some(epoch) = self.epoch.take() {
            let _ = epoch.stop_tx.send(true);
            let _ = epoch.join.await;
            // 停止済み epoch の残イベント (Stopped 等) を掃いて stale 反映を防ぐ。
            while event_rx.try_recv().is_ok() {}
        }
        self.listen = None;
        // (B) のライフサイクルを self.listen と一致させる。pause/restart/stop で
        // 古い実効ネット値を残さない (未確定表示)。
        self.eff_mode = None;
        self.eff_allow_cidr = None;
        // epoch 停止で watcher も終了するため、切替保留も残さない。
        self.pending_rebind = None;
    }

    /// proxy 状態イベントを状態へ反映する。
    pub(super) fn handle_event(&mut self, ev: ProxyEvent) {
        match ev {
            ProxyEvent::Listening {
                addr,
                port,
                network_mode,
                allow_cidr,
            } => {
                self.listen = Some((addr, port));
                self.port = port;
                // bind 時は実効ネット値 (B) を相乗りで原子的に更新する。
                self.eff_mode = Some(network_mode);
                self.eff_allow_cidr = Some(allow_cidr);
                // bind 成功 = 現在 bind エラー無し。Running 中の rebind 成功でも stale な
                // last_error (例: 直前の RebindError) を消す (auto 稼働中の Mirrored→NAT 貼り
                // 替え成功時に残る診断を残さない)。
                self.last_error = None;
                // 貼り替え確定 = 切替保留の解消 (FR-A10)。
                self.pending_rebind = None;
                if matches!(
                    self.state,
                    AppState::Starting | AppState::Restarting | AppState::Waiting
                ) {
                    self.state = AppState::Running;
                    self.wait_reason = None;
                    if let Some(tx) = self.pending.take() {
                        let _ = tx.send(Reply::Message(format!("実行中 ({addr}:{port})")));
                    }
                }
            }
            ProxyEvent::EffectiveNetParams {
                network_mode,
                listen_addr,
                allow_cidr,
            } => {
                // same-address 再判定: 状態遷移は伴わず (B) のみ更新する。
                self.eff_mode = Some(network_mode);
                self.eff_allow_cidr = Some(allow_cidr);
                if let Some((_, p)) = self.listen {
                    self.listen = Some((listen_addr, p));
                }
                // same-address で実効値が確定 = 健全。watcher の pending→settled 再送
                // (rebind/Listening を伴わない回復) でも stale last_error を消す。
                self.last_error = None;
                // 定常復帰 = 切替保留の解消 (FR-A10)。
                self.pending_rebind = None;
            }
            ProxyEvent::Waiting { reason } => {
                // auto NAT で vEthernet 出現待ち。Error ではなく待機中とする。
                self.state = AppState::Waiting;
                self.listen = None;
                self.eff_mode = None;
                self.eff_allow_cidr = None;
                self.last_error = None;
                self.wait_reason = Some(reason.clone());
                // 待機中 (listener なし) は待機理由側で表現する。切替保留は持ち越さない。
                self.pending_rebind = None;
                if let Some(tx) = self.pending.take() {
                    let _ = tx.send(Reply::Message(format!("待機中 ({reason})")));
                }
            }
            ProxyEvent::RebindPending { reason } => {
                // auto 稼働中の再判定が未解決 (切替保留)。状態遷移は伴わず
                // (`Running` 維持)、保留理由だけを status/トレイへ出す (FR-A10/FR-A13)。
                self.pending_rebind = Some(reason);
            }
            ProxyEvent::BindError(e) => {
                self.state = AppState::Error;
                self.last_error = Some(e.clone());
                self.wait_reason = None;
                self.pending_rebind = None;
                self.listen = None;
                self.eff_mode = None;
                self.eff_allow_cidr = None;
                // Epoch を畳む。live_traffic listener はプロセス寿命で epoch と独立の
                // ため触らない — Error の間も `/report` が生きる (ADR-0012)。proxy join は
                // BindError の発生源で既に終了しているため drop (detach) でよい。
                if let Some(epoch) = self.epoch.take() {
                    let _ = epoch.stop_tx.send(true);
                }
                if let Some(tx) = self.pending.take() {
                    let _ = tx.send(Reply::Error(e));
                }
            }
            ProxyEvent::RebindError(e) => {
                self.last_error = Some(e);
            }
            // Stopped は drain 側 (stop_epoch) が管理するので無視。
            ProxyEvent::Stopped => {}
        }
    }

    /// Error の理由または待機中の理由 (トレイ/status へ出す詳細)。
    fn detail(&self) -> Option<String> {
        match self.state {
            AppState::Waiting => self.wait_reason.clone(),
            _ => self.last_error.clone(),
        }
    }

    pub(super) fn status(&self) -> StatusResponse {
        // 待機中は listener が無いため listen アドレスは「未確定」を返す。
        let listen_addr = match self.state {
            AppState::Waiting => Some("未確定".to_string()),
            _ => self.listen.map(|(a, _)| a.to_string()),
        };
        // 設定パラメータ表 (A)。config 未解決なら空。log_dir 行は resolve 時点で値未確定の
        // ため、既定適用後の実効フォルダで補完する (source は維持)。conn/event の
        // 実効フルパスは summary 欄で別に表示する (params 行には出さない)。
        let mut params = self
            .config
            .as_ref()
            .map(|c| c.params.clone())
            .unwrap_or_default();
        if let Some(row) = params.iter_mut().find(|p| p.name == "log_dir") {
            row.value = match &self.log_dir {
                Some(dir) => dir.display().to_string(),
                // default_background_log_dir() が None → 実効 sink は stdout。
                None => "(stdout)".to_string(),
            };
        }
        let stats: LogStats = self.logs.stats();
        // 実効ログパス表示: None は stdout (default_background_log_dir None 相当)。
        let log_path_display = |p: &Option<PathBuf>| match p {
            Some(path) => path.display().to_string(),
            None => "(stdout)".to_string(),
        };
        StatusResponse {
            running: matches!(self.state, AppState::Running),
            state: self.state.label().to_string(),
            listen_addr,
            port: self.listen.map(|(_, p)| p).unwrap_or(self.port),
            active_connections: self.tap.active() as u64,
            config_path: self.source_path.as_ref().map(|p| p.display().to_string()),
            last_error: self.detail(),
            has_overrides: self.has_overrides,
            conn_log_path: Some(log_path_display(&self.conn_log_path)),
            event_log_path: Some(log_path_display(&self.event_log_path)),
            event_log_level: self.event_log_level.as_str().to_string(),
            conn_log_last_error: stats.conn_last_error,
            event_log_last_error: stats.event_last_error,
            degraded_write: stats.degraded_write,
            degraded_drop: stats.degraded_drop,
            stopped_sinks: stats.stopped_sinks,
            stdout_fallback: stats.stdout_fallback,
            conn_queue_len: stats.conn_queue_len,
            event_queue_len: stats.event_queue_len,
            conn_queue_capacity: stats.conn_queue_capacity,
            event_queue_capacity: stats.event_queue_capacity,
            params,
            effective_network_mode: self.eff_mode.map(|m| match m {
                NetworkMode::Nat => "NAT".to_string(),
                NetworkMode::Mirrored => "Mirrored".to_string(),
            }),
            effective_allow_cidr: self.eff_allow_cidr.clone(),
            pending_rebind: self.pending_rebind.clone(),
            live_traffic_url: self.live_traffic.url(),
            live_traffic_error: self.live_traffic.last_error(),
        }
    }

    /// 現在有効なハートビート間隔。`None` = 無効。config 未解決 (Error 常駐等) でも
    /// 「最後に生きていた時刻」の記録には価値があるため、既定間隔で継続する。
    pub(super) fn heartbeat_interval(&self) -> Option<std::time::Duration> {
        match &self.config {
            Some(c) => c.heartbeat_interval(),
            None => Some(std::time::Duration::from_secs(
                crate::config::DEFAULT_HEARTBEAT_INTERVAL_MIN * 60,
            )),
        }
    }

    /// 低頻度ハートビート `daemon.heartbeat` (info) を 1 行記録する。非 graceful 終了
    /// (ログオフ kill / クラッシュ / Task Manager) 時に events.jsonl から生存期間の下限を推定する
    /// ための定期マーカー。稼働状況 (state / listen) を fields に載せ、status 相当の後追いにも使える。
    pub(super) fn log_heartbeat(&self) {
        let listen = self
            .listen
            .map(|(a, p)| format!("{a}:{p}"))
            .unwrap_or_else(|| "-".to_string());
        self.logs.event(
            EventLogLevel::Info,
            false,
            "daemon.heartbeat",
            None,
            "稼働中です",
            EventFields::new()
                .with("state", self.state.label())
                .with("listen", listen),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    /// 保留応答が後続の要求へ置き換わるとき、先行の待機者が**理由を受け取る**。
    ///
    /// 素朴な代入 (`self.pending = reply`) だと前の `Sender` が drop され、待機者は
    /// `RecvError` を受ける。呼び出し側から見ると「なぜか失敗した」としか読めず、
    /// タイムアウト待ちに落ちる実装なら**理由のわからない待ち**になる。
    #[tokio::test]
    async fn superseded_pending_reply_gets_reason_not_recv_error() {
        let (tx1, rx1) = oneshot::channel();
        let (tx2, rx2) = oneshot::channel();
        let mut pending = Some(tx1);

        supersede_pending(&mut pending, Some(tx2));

        match rx1.await {
            Ok(Reply::Error(m)) => assert_eq!(m, SUPERSEDED, "置き換えの理由が返る"),
            other => panic!("先行の待機者が理由を受け取れていない: {other:?}"),
        }
        // 後続はまだ待たされたまま (席を引き継いでいる)。
        assert!(pending.is_some(), "席は後続が持つ");
        supersede_pending(&mut pending, None);
        assert!(
            matches!(rx2.await, Ok(Reply::Error(_))),
            "さらに置き換えても同じ"
        );
    }

    /// 席が空のときの置き換えは誰にも影響しない (通常の起動経路)。
    #[test]
    fn supersede_pending_on_empty_slot_is_noop() {
        let (tx, _rx) = oneshot::channel();
        let mut pending: Option<oneshot::Sender<Reply>> = None;
        supersede_pending(&mut pending, Some(tx));
        assert!(pending.is_some());
    }

    #[test]
    fn rotation_only_change_triggers_log_reconfigure() {
        // path/level が同一でも rotation policy が変われば reconfigure する
        // (rotation のみ変更した restart で sink が貼り替わらない回帰を防ぐ)。
        let conn = Some(PathBuf::from("c.jsonl"));
        let event = Some(PathBuf::from("e.jsonl"));
        let off = RotationPolicy::off();
        let size = RotationPolicy::size(1024, 3).unwrap();
        let info = EventLogLevel::Info;
        // すべて同一 → 貼り替え不要。
        assert!(!needs_log_reconfigure(
            &conn, &event, info, off, &conn, &event, info, off
        ));
        // rotation のみ off→size → 必要。
        assert!(needs_log_reconfigure(
            &conn, &event, info, off, &conn, &event, info, size
        ));
        // conn path 変更 → 必要。
        assert!(needs_log_reconfigure(
            &conn,
            &event,
            info,
            off,
            &Some(PathBuf::from("c2.jsonl")),
            &event,
            info,
            off
        ));
        // level 変更 → 必要。
        assert!(needs_log_reconfigure(
            &conn,
            &event,
            info,
            off,
            &conn,
            &event,
            EventLogLevel::Debug,
            off
        ));
    }

    // --- 実効ネット値 (B) の直接ハンドリング ---

    /// handle_event / status() を直接叩くための最小 Daemon (epoch なし)。
    fn test_daemon() -> Daemon {
        let (event_tx, _rx) = mpsc::unbounded_channel();
        Daemon {
            config_arg: None,
            overrides: CliOverrides::default(),
            has_overrides: false,
            config: None,
            log_dir: None,
            conn_log_path: None,
            event_log_path: None,
            event_log_level: EventLogLevel::Info,
            rotation: RotationPolicy::off(),
            logs: Arc::new(LogManager::stdout()),
            tap: Arc::new(crate::tap::ConnTap::new()),
            live_traffic: Arc::new(crate::live_traffic::LiveTrafficCtx::new()),
            source_path: None,
            epoch: None,
            live_traffic_task: None,
            state: AppState::Running,
            last_error: None,
            wait_reason: None,
            pending_rebind: None,
            listen: Some(("127.0.0.1".parse().unwrap(), 8080)),
            eff_mode: None,
            eff_allow_cidr: None,
            port: 8080,
            event_tx,
            pending: None,
            signals: StatusSignals::default(),
        }
    }

    #[tokio::test]
    async fn stop_live_traffic_awaits_task_to_completion() {
        // ADR-0012: 停止は task を await して完走させる (drop=detach しない)。
        // #[tokio::test] 既定の current-thread runtime では、spawn したタスクは await されるまで
        // poll されないことを利用し、「await 実装なら完了 (true) / drop 実装なら未 poll (false)」
        // を決定論的に判別する。
        let mut d = test_daemon();
        let ran = Arc::new(AtomicBool::new(false));
        let ran2 = Arc::clone(&ran);
        let (stop_tx, mut stop_rx) = watch::channel(false);
        d.live_traffic_task = Some(LiveTrafficTask {
            stop_tx,
            join: tokio::spawn(async move {
                // 本物の listener と同じく stop 信号を受けてから完了する形。
                let _ = stop_rx.changed().await;
                ran2.store(true, Ordering::SeqCst);
            }),
            config_port: 0,
        });

        d.stop_live_traffic().await;

        assert!(
            ran.load(Ordering::SeqCst),
            "停止は task を完了まで await する"
        );
        assert!(d.live_traffic_task.is_none(), "停止後は field を空にする");
    }

    #[tokio::test]
    async fn ensure_live_traffic_keeps_listener_across_epochs_and_follows_config() {
        // AC-D4: 設定不変なら listener は epoch (start/restart) を跨いで生き続け URL も
        // 不変。無効化で停止 + 状態破棄、再有効化では記憶ポート (FR-D6) へ再 bind し同一 URL。
        let file: FileConfig = toml::from_str("network_mode = \"mirrored\"").unwrap();
        let cfg_on = Config::resolve(file, CliOverrides::default()).unwrap();
        let file: FileConfig =
            toml::from_str("network_mode = \"mirrored\"\nlive_traffic = false").unwrap();
        let cfg_off = Config::resolve(file, CliOverrides::default()).unwrap();

        let mut d = test_daemon();
        d.ensure_live_traffic(&cfg_on).await;
        assert!(d.live_traffic_task.is_some(), "有効なら起動する");
        for _ in 0..200 {
            if d.live_traffic.url().is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let url1 = d.live_traffic.url().expect("bind して URL が立つ");

        // 設定不変の再 ensure (restart 相当) は listener を触らない = URL 不変。
        d.ensure_live_traffic(&cfg_on).await;
        assert_eq!(
            d.live_traffic.url(),
            Some(url1.clone()),
            "設定不変なら listener 継続 (URL 不変)"
        );

        // 無効化: 停止して URL / エラーを捨てる。
        d.ensure_live_traffic(&cfg_off).await;
        assert!(d.live_traffic_task.is_none(), "無効化で停止");
        assert_eq!(d.live_traffic.url(), None, "URL を捨てる");

        // 再有効化: 記憶ポートへ再 bind (FR-D6) = 同一 URL (token もプロセス寿命)。
        d.ensure_live_traffic(&cfg_on).await;
        for _ in 0..200 {
            if d.live_traffic.url().is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(
            d.live_traffic.url(),
            Some(url1),
            "記憶ポートへ再 bind し同一 URL"
        );
        d.stop_live_traffic().await;
    }

    #[tokio::test]
    async fn ensure_live_traffic_restarts_listener_on_port_change() {
        // FR-D1「反映は restart」: `live_traffic_port` の変更は停止 → 新設定での再起動になる
        // (この分岐 (`t.config_port != cfg.live_traffic_port`) の回帰ガード)。
        let file: FileConfig = toml::from_str("network_mode = \"mirrored\"").unwrap();
        let cfg_eph = Config::resolve(file, CliOverrides::default()).unwrap();
        let mut d = test_daemon();
        d.ensure_live_traffic(&cfg_eph).await;
        for _ in 0..200 {
            if d.live_traffic.url().is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let url1 = d.live_traffic.url().expect("bind して URL が立つ");

        // 固定ポートを選んで再 bind させる。**空きポートを OS に採らせて即解放する**手口は、
        // 解放から再 bind までの窓を他プロセスに横取りされうる TOCTOU で、`cargo test` は
        // 多数の結合テストを並列実行しどれも同じ ephemeral 範囲を掴むため実際に落ちた。
        // 取り直して数回試す — 検証したいのは「`config_port` が変わると再起動する」ことで、
        // **どのポートで成立しても構わない**。毎回違う番号を選ぶので分岐は試行ごとに立つ。
        // (同じ対処が proxy::tunnel の closed-port テストに先例としてある。)
        let mut bound = None;
        for _ in 0..8 {
            let probe = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let fixed = probe.local_addr().unwrap().port();
            drop(probe);
            let file: FileConfig = toml::from_str(&format!(
                "network_mode = \"mirrored\"\nlive_traffic_port = {fixed}"
            ))
            .unwrap();
            let cfg_fixed = Config::resolve(file, CliOverrides::default()).unwrap();
            d.ensure_live_traffic(&cfg_fixed).await;
            assert!(d.live_traffic_task.is_some(), "ポート変更で再起動する");
            for _ in 0..200 {
                if d.live_traffic.url().is_some() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            if let Some(u) = d.live_traffic.url() {
                bound = Some((fixed, u));
                break;
            }
            // 横取りされて bind に失敗した。別のポートで取り直す。
        }
        let (fixed, url2) = bound.expect("固定ポートへの bind が 8 回とも横取りされた");
        assert_ne!(url1, url2, "新設定が反映される (URL が変わる)");
        assert!(
            url2.contains(&format!(":{fixed}/")),
            "固定ポートへ bind: {url2}"
        );
        d.stop_live_traffic().await;
    }

    #[tokio::test]
    async fn publish_status_live_traffic_signal_falls_back_to_listener_when_config_unresolved() {
        // restart で config が壊れた (config=None) とき、プロセス
        // 寿命の listener は畳まれないのにトレイ導線シグナルだけが false へ落ち、status の
        // URL・稼働実態と食い違っていた。config 未解決時は listener 実態 (task の有無) へ
        // フォールバックする。
        let mut d = test_daemon();
        let (stop_tx, mut stop_rx) = watch::channel(false);
        d.live_traffic_task = Some(LiveTrafficTask {
            stop_tx,
            join: tokio::spawn(async move {
                let _ = stop_rx.changed().await;
            }),
            config_port: 0,
        });
        d.publish_status();
        assert!(
            d.signals.live_traffic_enabled.load(Ordering::Relaxed),
            "config 未解決でも listener 実態で導線を維持する"
        );

        // config 未解決 + listener 不在 (初回起動前 / 明示停止後) は従来どおり false。
        d.stop_live_traffic().await;
        d.publish_status();
        assert!(!d.signals.live_traffic_enabled.load(Ordering::Relaxed));

        // config 解決済みなら設定値が正 (明示 opt-out は listener 実態に依らず反映する)。
        let file: FileConfig =
            toml::from_str("network_mode = \"mirrored\"\nlive_traffic = false").unwrap();
        d.config = Some(Config::resolve(file, CliOverrides::default()).unwrap());
        d.publish_status();
        assert!(!d.signals.live_traffic_enabled.load(Ordering::Relaxed));
    }

    #[test]
    fn heartbeat_interval_follows_config_and_defaults_when_unresolved() {
        // config 解決済みなら実効値 (0=無効=None)、未解決 (Error 常駐等) でも既定間隔で
        // 継続する (生存時刻の記録は Error 常駐でも価値がある)。
        let mut d = test_daemon();
        assert_eq!(
            d.heartbeat_interval(),
            Some(Duration::from_secs(
                crate::config::DEFAULT_HEARTBEAT_INTERVAL_MIN * 60
            )),
            "config 未解決は既定間隔"
        );
        let file: FileConfig =
            toml::from_str("network_mode = \"mirrored\"\nheartbeat_interval_min = 5").unwrap();
        d.config = Some(Config::resolve(file, CliOverrides::default()).unwrap());
        assert_eq!(d.heartbeat_interval(), Some(Duration::from_secs(300)));
        let file: FileConfig =
            toml::from_str("network_mode = \"mirrored\"\nheartbeat_interval_min = 0").unwrap();
        d.config = Some(Config::resolve(file, CliOverrides::default()).unwrap());
        assert_eq!(d.heartbeat_interval(), None, "0 は無効化");
    }

    #[test]
    fn heartbeat_logs_state_and_listen() {
        // daemon.heartbeat (info) に稼働状況 (state / listen) が載り、events.jsonl から
        // 「最後に生きていた時刻」と稼働状態を後追いできる。
        let dir = std::env::temp_dir().join(format!(
            "wnp-app-heartbeat-{:?}",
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
        let mut d = test_daemon();
        d.logs = Arc::new(logs);
        d.log_heartbeat();
        d.logs.shutdown();
        let text = std::fs::read_to_string(&event).unwrap();
        let line: serde_json::Value = serde_json::from_str(text.lines().next().unwrap()).unwrap();
        assert_eq!(line["event"], "daemon.heartbeat");
        assert_eq!(line["fields"]["state"], "実行中");
        assert_eq!(line["fields"]["listen"], "127.0.0.1:8080");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn effective_netparams_event_updates_and_clears() {
        let mut d = test_daemon();
        // Listening は (B) を相乗りで set する (bind 時の原子更新)。
        d.handle_event(ProxyEvent::Listening {
            addr: "127.0.0.1".parse().unwrap(),
            port: 8080,
            network_mode: NetworkMode::Mirrored,
            allow_cidr: "127.0.0.0/8".into(),
        });
        assert_eq!(d.eff_mode, Some(NetworkMode::Mirrored));
        assert_eq!(d.eff_allow_cidr.as_deref(), Some("127.0.0.0/8"));
        // same-address 再判定: allow_cidr のみ変化でも EffectiveNetParams で最新値が流れる。
        d.handle_event(ProxyEvent::EffectiveNetParams {
            network_mode: NetworkMode::Mirrored,
            listen_addr: "127.0.0.1".parse().unwrap(),
            allow_cidr: "127.0.0.0/8,10.0.0.0/8".into(),
        });
        assert_eq!(d.eff_allow_cidr.as_deref(), Some("127.0.0.0/8,10.0.0.0/8"));
        // BindError は (B) をクリアする (未確定表示)。
        d.handle_event(ProxyEvent::BindError("bind 失敗".into()));
        assert_eq!(d.eff_mode, None);
        assert_eq!(d.eff_allow_cidr, None);
    }

    #[test]
    fn rebind_pending_sets_and_clears_on_resolution() {
        // 切替保留 (稼働中 pending): RebindPending で Running のまま理由を保持し、
        // 貼り替え確定 (Listening) / 定常復帰 (EffectiveNetParams) / 待機遷移 (Waiting) /
        // BindError で解消する (FR-A10/FR-A13)。
        let mut d = test_daemon();
        d.handle_event(ProxyEvent::RebindPending {
            reason: "NAT と判定しましたが vEthernet(WSL) アダプタが未検出です".into(),
        });
        assert_eq!(d.state, AppState::Running, "状態遷移は伴わない");
        let s = d.status();
        assert!(
            s.pending_rebind.as_deref().unwrap().contains("vEthernet"),
            "status に保留理由が載る"
        );

        // 貼り替え確定で解消。
        d.handle_event(ProxyEvent::Listening {
            addr: "172.28.64.1".parse().unwrap(),
            port: 3128,
            network_mode: NetworkMode::Nat,
            allow_cidr: "172.28.64.0/20".into(),
        });
        assert_eq!(d.status().pending_rebind, None);

        // 定常復帰 (settle 再送) でも解消。
        d.handle_event(ProxyEvent::RebindPending {
            reason: "再判定不能: 候補アダプタが複数あります".into(),
        });
        assert!(d.status().pending_rebind.is_some());
        d.handle_event(ProxyEvent::EffectiveNetParams {
            network_mode: NetworkMode::Nat,
            listen_addr: "172.28.64.1".parse().unwrap(),
            allow_cidr: "172.28.64.0/20".into(),
        });
        assert_eq!(d.status().pending_rebind, None);

        // Waiting (起動時待機) へ遷移したら待機理由側で表現し、保留は持ち越さない。
        d.handle_event(ProxyEvent::RebindPending {
            reason: "保留".into(),
        });
        d.handle_event(ProxyEvent::Waiting {
            reason: "vEthernet 出現待ち".into(),
        });
        assert_eq!(d.status().pending_rebind, None);

        // BindError でも解消 (Error 側の理由で表現する)。
        d.handle_event(ProxyEvent::RebindPending {
            reason: "保留".into(),
        });
        d.handle_event(ProxyEvent::BindError("bind 失敗".into()));
        assert_eq!(d.status().pending_rebind, None);
    }

    #[test]
    fn waiting_event_clears_effective_netparams() {
        let mut d = test_daemon();
        d.eff_mode = Some(NetworkMode::Nat);
        d.eff_allow_cidr = Some("172.28.64.0/20".into());
        d.handle_event(ProxyEvent::Waiting {
            reason: "vEthernet 出現待ち".into(),
        });
        assert_eq!(d.eff_mode, None);
        assert_eq!(d.eff_allow_cidr, None);
    }

    #[test]
    fn status_completes_log_dir_value() {
        let mut d = test_daemon();
        d.config = Some(Config::resolve(FileConfig::default(), CliOverrides::default()).unwrap());
        // 実効ログフォルダありなら resolve の (実行時に決定) を実フォルダで補完する。
        let p = PathBuf::from("C:/logs");
        d.log_dir = Some(p.clone());
        let s = d.status();
        let row = s.params.iter().find(|p| p.name == "log_dir").unwrap();
        assert_eq!(row.value, p.display().to_string());
        // None (default_background_log_dir None 相当) → (stdout) 表示。
        d.log_dir = None;
        let s = d.status();
        let row = s.params.iter().find(|p| p.name == "log_dir").unwrap();
        assert_eq!(row.value, "(stdout)");
    }

    #[test]
    fn build_config_absolutizes_relative_log_dir_against_config_dir() {
        // 回帰: 常駐 daemon の build_config は、設定ファイルに相対 log_dir が書かれていても
        // その設定ファイル dir 基準で絶対化する (resolve_with_config_dir を通すこと)。`Config::resolve`
        // (config_dir=None) のままだと相対指定が fail-closed で起動失敗し、同じ config の `run` と
        // 挙動が食い違うため。
        let base =
            std::env::temp_dir().join(format!("wnp-buildcfg-{:?}", std::thread::current().id()));
        let _ = std::fs::create_dir_all(&base);
        let cfg_path = base.join("config.toml");
        std::fs::write(
            &cfg_path,
            "network_mode = \"mirrored\"\nlog_dir = \"logs\"\n",
        )
        .unwrap();
        let mut d = test_daemon();
        d.config_arg = Some(cfg_path.clone());
        let (cfg, source) = d.build_config().expect("相対 log_dir でも起動失敗しない");
        assert_eq!(cfg.log_dir, Some(base.join("logs")));
        assert_eq!(source.as_deref(), Some(cfg_path.as_path()));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn status_without_config_has_empty_params() {
        let d = test_daemon(); // config: None
        let s = d.status();
        assert!(s.params.is_empty());
    }
}
