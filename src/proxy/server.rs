use super::*;

// Windows Sockets の bind 失敗コード。`tunnel.rs` の `WSAHOST_NOT_FOUND` と同じく、
// 数値を直に散らさず名前で照合する (実装とテストの双方が同じ定数を見る)。
/// 別プロセスが排他 bind 済み、または Windows/Hyper-V の予約レンジ。
const WSAEACCES: i32 = 10013;
/// ポート使用中。
const WSAEADDRINUSE: i32 = 10048;
/// 指定アドレスがこのホストに存在しない。
const WSAEADDRNOTAVAIL: i32 = 10049;

/// bind 失敗の `io::Error` を、原因と対処が伝わるメッセージに整形する。
/// Windows のソケットエラーは生メッセージが分かりにくい (特に `WSAEACCES` は
/// 「アクセス許可で禁じられた方法で…」と出るが、実際の主因はポート使用中/予約レンジ)
/// ため、raw OS コードから利用者向けのヒントを補う。該当しないコードは生メッセージのまま。
fn explain_bind_error(bind: &SocketAddr, e: &std::io::Error) -> String {
    let port = bind.port();
    let hint = match e.raw_os_error() {
        Some(WSAEACCES) => Some(format!(
            "ポート {port} が他プロセスに使用されているか、Windows/Hyper-V の予約レンジに\
             含まれています。使用中プロセスは `netstat -ano | findstr :{port}`、予約レンジは \
             `netsh int ipv4 show excludedportrange protocol=tcp` で確認できます。\
             空きポートを設定の `port` に指定してください"
        )),
        Some(WSAEADDRINUSE) => Some(format!(
            "ポート {port} は既に使用されています。`netstat -ano | findstr :{port}` で\
             使用中プロセスを確認して停止するか、設定の `port` を変更してください\
             (本プロキシの常駐が起動中ならトレイの `終了` で止められます)"
        )),
        Some(WSAEADDRNOTAVAIL) => Some(format!(
            "listen アドレス {} がこのホストに存在しません。vEthernet(WSL) が未生成か IP が\
             変わった可能性があります。`network_mode` / `listen_addr` を確認してください",
            bind.ip()
        )),
        _ => None,
    };
    match hint {
        Some(h) => format!("bind に失敗しました ({bind}): {e} - {h}"),
        None => format!("bind に失敗しました ({bind}): {e}"),
    }
}

/// app 層 (常駐アプリ) へ通知する listener epoch の状態イベント。
/// フォアグラウンド `run` では使わない (`events = None`)。
#[derive(Debug, Clone)]
pub enum ProxyEvent {
    /// listener が bind に成功し受付を開始した。bind 時の実効ネット値 (network_mode /
    /// allow_cidr) を相乗りさせ、Running 遷移と (B) 更新を 1 イベントで原子的に届ける。
    Listening {
        addr: Ipv4Addr,
        port: u16,
        network_mode: NetworkMode,
        allow_cidr: String,
    },
    /// bind を伴わない same-address 再判定で実効ネット値だけ更新する。
    /// `listen_addr` 不変で `allow_cidr` / `network_mode` のみ変化した場合、`Listening` が
    /// 再発火しないため (B) が stale になる。これを別途 emit して補う。状態遷移は伴わない。
    EffectiveNetParams {
        network_mode: NetworkMode,
        listen_addr: Ipv4Addr,
        allow_cidr: String,
    },
    /// auto NAT 判定だが vEthernet(WSL) 未検出で、bind せず出現待ち中。
    /// listener は無い。アダプタ出現で `Listening`、`mirrored` 変更で loopback bind。
    Waiting { reason: String },
    /// 起動時の bind に失敗した (この後 `serve` は `Err` を返す)。
    BindError(String),
    /// 再判定後の rebind に失敗し、直前の bind を維持した。
    RebindError(String),
    /// auto 稼働中の再判定が未解決 (切替保留)。現行 listener は
    /// 維持したまま (`Running` のまま)、保留理由 (例: `.wslconfig` は NAT 化済みだが
    /// vEthernet(WSL) 出現待ち) を app へ届け、トレイ/`status` で可視化する (FR-A10/FR-A13)。
    /// 理由変化時のみ emit する。解消は `Listening` (貼り替え確定) または
    /// `EffectiveNetParams` (定常復帰の settle 再送) が届くことで表現する。
    RebindPending { reason: String },
    /// listener epoch が停止し drain を完了した。
    Stopped,
}

/// 待機ログの間引き間隔。毎ポーリングではなく数分ごとに「待機継続」を記録する。
const WAIT_LOG_THROTTLE: Duration = Duration::from_secs(180);

/// `accept()` 失敗の always-on ログを間引く窓。EMFILE 等で連続失敗しても窓内は 1 行へ畳む。
const ACCEPT_ERR_LOG_THROTTLE: Duration = Duration::from_secs(5);
/// `accept()` 連続失敗時の小 backoff。tight loop で 1 コアを焼かないための譲歩。
const ACCEPT_ERR_BACKOFF: Duration = Duration::from_millis(50);

/// フォアグラウンド `run` 用の互換入口。状態イベントを使わずに `serve` を回す。
/// tap の購読者を持たないため、その場で生成した `ConnTap` を渡す (受信者 0 の発行は無負荷)。
pub async fn run_server(
    config: Config,
    logs: Arc<LogManager>,
    external_shutdown: watch::Receiver<bool>,
) -> Result<(), String> {
    serve(
        config,
        logs,
        Arc::new(ConnTap::new()),
        external_shutdown,
        None,
    )
    .await
}

/// listener epoch を起動し、停止通知まで accept する (graceful shutdown 付き)。
///
/// `external_shutdown` は外部 (Ctrl+C / app 層の pause/stop/restart) からの停止
/// トリガ。`watch<bool>` が `true` になると listener を停止し既存接続を drain する。
/// `events` を渡すと bind/rebind/stop の状態を app 層へ通知する。
/// `tap` は接続イベントの broadcast 基盤。app が生成して epoch を跨いで保持し、
/// ライブトラフィック等の可視化が購読する。
pub async fn serve(
    config: Config,
    logs: Arc<LogManager>,
    tap: Arc<ConnTap>,
    mut external_shutdown: watch::Receiver<bool>,
    events: Option<mpsc::UnboundedSender<ProxyEvent>>,
) -> Result<(), String> {
    let emit = |ev: ProxyEvent| {
        if let Some(tx) = &events {
            let _ = tx.send(ev);
        }
    };
    let poll = config.auto_poll_interval();

    // 起動時の NetParams を確定する。auto NAT で vEthernet 不在なら bind せず
    // 出現までポーリング待機する。判定不能 (読取不可・未対応値・候補複数)
    // は fail-closed で BindError + Err。
    let initial =
        match obtain_initial_params(&config, &logs, poll, &mut external_shutdown, &emit).await {
            ObtainResult::Params { params, warnings } => {
                for w in &warnings {
                    logs.event(
                        EventLogLevel::Info,
                        false,
                        "net.auto_decided",
                        None,
                        w,
                        EventFields::new(),
                    );
                }
                params
            }
            // 待機中に停止要求 (pause/stop) を受けた。bind せず正常終了する。
            ObtainResult::Shutdown => {
                logs.event(
                    EventLogLevel::Info,
                    false,
                    "listener.stopped",
                    None,
                    "待機中に停止要求を受信しました",
                    EventFields::new(),
                );
                emit(ProxyEvent::Stopped);
                return Ok(());
            }
            ObtainResult::Fatal(e) => {
                // 起動時の判定不能は serve 不能 → always-on の致命診断として残す。
                logs.event(
                    EventLogLevel::Info,
                    true,
                    "listener.bind_error",
                    None,
                    &e,
                    EventFields::new(),
                );
                emit(ProxyEvent::BindError(e.clone()));
                return Err(e);
            }
        };

    let port = config.port;
    let max_conns = config.max_connections;
    let shutdown_timeout = Duration::from_millis(config.shutdown_timeout_ms);
    let host_addrs = match InternalDestPolicy::collect_host_addrs() {
        Ok(addrs) => addrs,
        Err(e) => {
            let message = format!("内部宛先フィルタの初期化に失敗しました: {e}");
            logs.event(
                EventLogLevel::Info,
                true,
                "net.host_addrs_collect_failed",
                None,
                &message,
                EventFields::new().with("error", e),
            );
            emit(ProxyEvent::BindError(message.clone()));
            return Err(message);
        }
    };
    let internal_policy = InternalDestPolicy::new(
        config.reject_private_destinations,
        host_addrs,
        config.allow_private_dest_cidrs.clone(),
    );
    let is_auto = config.is_auto();

    let shared = Arc::new(Shared {
        config,
        logs,
        tap,
        internal_policy,
        src_proc: crate::srcproc::SrcProcResolver::new(),
        conn_seq: AtomicU64::new(1),
    });
    let sem = Arc::new(Semaphore::new(max_conns));

    // 接続の停止トリガ。各接続はこれを購読し graceful shutdown 時に終了する。
    let (conn_shutdown_tx, conn_shutdown_rx) = watch::channel(false);

    // 現行 NetParams (auto では再判定で差し替わる)。新規接続が許可判定に使う。
    let (params_tx, mut params_rx) = watch::channel(Arc::new(initial));
    // 実 bind 確定値の feedback (watcher の送信可否判定の基準)。初期値 `None` =
    // 「初回 bind 前 (未確定)」。実 bind 確定で `announce_bound` が Some を公開する。
    let (bound_tx, bound_rx) = watch::channel(None::<Arc<NetParams>>);

    let mut current = params_rx.borrow().clone();
    let mut last_bound: Option<Arc<NetParams>> = None;
    // `RebindError` 反復ログの throttle 状態 (target + 原因)。bind 成功で None に戻す。
    let mut last_rebind_err: Option<(String, String)> = None;
    // `accept()` 失敗 always-on ログの throttle (前回 emit 時刻 + 窓内に抑止した件数)。
    let mut accept_err_last: Option<Instant> = None;
    let mut accept_err_suppressed: u64 = 0;

    // --- 初回 bind。失敗は致命 (fail-closed)。serve 不能 → always-on 診断。 ---
    let first_bind = SocketAddr::new(IpAddr::V4(current.listen_addr), port);
    shared.event(
        EventLogLevel::Debug,
        false,
        "listener.binding",
        None,
        "listener を bind します",
        EventFields::new().with("bind", first_bind.to_string()),
    );
    let mut listener = match TcpListener::bind(first_bind).await {
        Ok(l) => l,
        Err(e) => {
            let msg = explain_bind_error(&first_bind, &e);
            shared.event(
                EventLogLevel::Info,
                true,
                "listener.bind_error",
                None,
                &msg,
                EventFields::new().with("bind", first_bind.to_string()),
            );
            emit(ProxyEvent::BindError(msg.clone()));
            return Err(msg);
        }
    };
    announce_bound(
        &listener,
        &current,
        &mut last_bound,
        &bound_tx,
        &shared,
        &emit,
        max_conns,
    );

    // auto: `.wslconfig` 監視タスクを **初回 bind 成功後に一度だけ** spawn する。
    // 初回 bind 失敗 (上の return Err) では spawn せず、detached watcher の残留を防ぐ。停止は
    // `external_shutdown` を渡して watcher 側 select で行う (pending 中も確実に終了)。
    if is_auto {
        let shared_w = Arc::clone(&shared);
        let params_tx_w = params_tx.clone();
        let bound_rx_w = bound_rx.clone();
        let shutdown_w = external_shutdown.clone();
        let events_w = events.clone();
        tokio::spawn(async move {
            watch_wslconfig(
                shared_w,
                params_tx_w,
                bound_rx_w,
                shutdown_w,
                poll,
                events_w,
            )
            .await;
        });
    }

    // --- accept ループ。rebind は bind-before-drop で inline 処理する (決定 A)。 ---
    loop {
        tokio::select! {
        _ = external_shutdown.changed() => {
            if *external_shutdown.borrow() {
                shared.event(
                    EventLogLevel::Info,
                    false,
                    "listener.stopping",
                    None,
                    "停止要求を受信。新規接続の受付を停止します",
                    EventFields::new(),
                );
                let _ = conn_shutdown_tx.send(true);
                break;
            }
        }
        _ = params_rx.changed() => {
            let new = params_rx.borrow().clone();
            if new.listen_addr != current.listen_addr {
                // bind-before-drop: 新アドレスを先に bind し、成功時だけ差し替える (決定 A)。
                // 失敗時は旧 listener を無中断で維持し、次ポーリングの再送で再試行する。
                let new_bind = SocketAddr::new(IpAddr::V4(new.listen_addr), port);
                match try_rebind_listener(new_bind).await {
                    Ok(new_listener) => {
                        shared.event(
                            EventLogLevel::Info,
                            false,
                            "listener.rebinding",
                            None,
                            &format!(
                                "listen_addr を {} から {} へ貼り替えます",
                                current.listen_addr, new.listen_addr
                            ),
                            EventFields::new()
                                .with("from", current.listen_addr.to_string())
                                .with("to", new.listen_addr.to_string()),
                        );
                        listener = new_listener; // 旧 listener を drop して差し替え (確立済み接続は維持)。
                        current = new;
                        announce_bound(
                            &listener,
                            &current,
                            &mut last_bound,
                            &bound_tx,
                            &shared,
                            &emit,
                            max_conns,
                        );
                        last_rebind_err = None; // 成功で throttle をリセット。
                    }
                    Err(e) => {
                        // 旧 listener を維持して継続。current / bound は変えない
                        // (実 bind は旧のまま → watcher が次ポーリングで再送し自己回復)。
                        // 同一 target + 同一原因の連続失敗だけ間引く。
                        let key = (new_bind.to_string(), bind_error_key(&e));
                        if last_rebind_err.as_ref() != Some(&key) {
                            let msg = format!(
                                "{}（前の bind を維持して継続します）",
                                explain_bind_error(&new_bind, &e)
                            );
                            shared.event(
                                EventLogLevel::Info,
                                false,
                                "listener.rebind_error",
                                None,
                                &msg,
                                EventFields::new().with("bind", new_bind.to_string()),
                            );
                            emit(ProxyEvent::RebindError(msg));
                            last_rebind_err = Some(key);
                        }
                    }
                }
            } else {
                // listen_addr は不変だが許可条件が更新された場合: そのまま継続。
                // Listening は再発火しないため、実効ネット値の更新を専用イベントで補う
                // (same-address 再判定)。あわせて
                // bound feedback も更新し、watcher が同値を毎ポーリング再送しないようにする。
                current = new;
                let _ = bound_tx.send(Some(current.clone()));
                emit(ProxyEvent::EffectiveNetParams {
                    network_mode: current.network_mode,
                    listen_addr: current.listen_addr,
                    allow_cidr: current.allow_cidrs_str(),
                });
            }
        }
        accepted = listener.accept() => {
                let (stream, peer) = match accepted {
                    Ok(v) => v,
                    Err(e) => {
                        // accept 失敗は serve 不能の兆候のため always-on で surface する (off でも
                        // 消さない)。ただし fd 枯渇 (EMFILE) 等で連続失敗すると tight loop になり
                        // always-on queue を flood するため、初回即時 + 窓内は抑止して抑止件数を
                        // 次回 emit へ畳む。さらに小 backoff で busy-spin を抑える。
                        let now = Instant::now();
                        let emit_now = accept_err_last
                            .map(|t| now.duration_since(t) >= ACCEPT_ERR_LOG_THROTTLE)
                            .unwrap_or(true);
                        if emit_now {
                            shared.event(
                                EventLogLevel::Info,
                                true,
                                "listener.accept_error",
                                None,
                                &e.to_string(),
                                EventFields::new()
                                    .with("suppressed", accept_err_suppressed),
                            );
                            accept_err_last = Some(now);
                            accept_err_suppressed = 0;
                        } else {
                            accept_err_suppressed += 1;
                        }
                        tokio::time::sleep(ACCEPT_ERR_BACKOFF).await;
                        continue;
                    }
                };
                // accept 直後・semaphore 取得判定の前に conn_id を採番する。
                // これにより上限拒否を含む全経路が conn_id を持ち接続ログと突合できる。
                let conn_id = shared.next_conn_id();
                let ctx = ConnContext::new(
                    conn_id,
                    peer.to_string(),
                    Instant::now(),
                    Arc::clone(&shared.tap),
                );
                if shared.logs.event_enabled(EventLogLevel::Debug) {
                    shared.event(
                        EventLogLevel::Debug,
                        false,
                        "conn.accepted",
                        Some(conn_id),
                        "TCP accept",
                        EventFields::new().with("peer", peer.to_string()),
                    );
                }
                let permit = match Arc::clone(&sem).try_acquire_owned() {
                    Ok(p) => p,
                    Err(_) => {
                        // 上限拒否も 1 接続 1 レコードを守る: 接続ログ outcome=rejected を
                        // 残し (現行の drop を廃止)、動作ログに conn.rejected_overload。
                        shared.event(
                            EventLogLevel::Info,
                            false,
                            "conn.rejected_overload",
                            Some(conn_id),
                            &format!("max_connections {max_conns} 上限到達のため拒否"),
                            EventFields::new()
                                .with("peer", peer.to_string())
                                .with("max_connections", max_conns as u64),
                        );
                        ctx.finish_fault(
                            &shared.logs,
                            ConnFault::rejected(Reason::Overload, "max_connections 上限到達"),
                            None,
                            0,
                            0,
                        );
                        drop(stream);
                        continue;
                    }
                };
                let shared = Arc::clone(&shared);
                let conn_shutdown = conn_shutdown_rx.clone();
                let np = current.clone();
                // 各接続を spawn 単位で隔離 (NFR-2)。
                tokio::spawn(async move {
                    handle_connection(shared, stream, peer, ctx, np, conn_shutdown).await;
                    drop(permit);
                });
            }
        }
    }
    // 既存接続を drain する (AC-7)。permit がすべて返るまで待つ。
    let drain_start = Instant::now();
    loop {
        if sem.available_permits() >= max_conns {
            break;
        }
        if drain_start.elapsed() >= shutdown_timeout {
            shared.event(
                EventLogLevel::Info,
                false,
                "listener.drain_timeout",
                None,
                &format!(
                    "drain タイムアウト ({} ms)。残接続を強制終了します",
                    shutdown_timeout.as_millis()
                ),
                EventFields::new(),
            );
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    shared.event(
        EventLogLevel::Info,
        false,
        "listener.stopped",
        None,
        "プロキシを停止しました",
        EventFields::new(),
    );
    emit(ProxyEvent::Stopped);
    Ok(())
}

/// `obtain_initial_params` の結果。
enum ObtainResult {
    /// bind すべきパラメータが確定した。
    Params {
        params: NetParams,
        warnings: Vec<String>,
    },
    /// 待機中に停止要求 (pause/stop) を受けた。bind せず終了する。
    Shutdown,
    /// 判定不能 (読取不可・未対応値・候補複数)。fail-closed で Error にする。
    Fatal(String),
}

/// 起動時の NetParams を得る。auto NAT で vEthernet 不在なら出現までポーリング待機する。
/// 待機は起動時 (まだ一度も bind していない) のみで、外部停止要求で中断できる。
async fn obtain_initial_params(
    config: &Config,
    logs: &LogManager,
    poll: Duration,
    external_shutdown: &mut watch::Receiver<bool>,
    emit: &impl Fn(ProxyEvent),
) -> ObtainResult {
    match config.start_netparams() {
        Ok(AutoOutcome::Resolved { params, warnings }) => ObtainResult::Params { params, warnings },
        Ok(AutoOutcome::Waiting { reason, warnings }) => {
            for w in &warnings {
                logs.event(
                    EventLogLevel::Info,
                    false,
                    "net.auto_decided",
                    None,
                    w,
                    EventFields::new(),
                );
            }
            wait_for_adapter(config, logs, poll, external_shutdown, emit, reason).await
        }
        Err(e) => ObtainResult::Fatal(e),
    }
}

/// vEthernet(WSL) が一意に出現するまで (または `.wslconfig` が `mirrored` へ変わるまで)
/// `poll` 間隔でポーリング待機する。bind は一切しない (待機のみ)。
async fn wait_for_adapter(
    config: &Config,
    logs: &LogManager,
    poll: Duration,
    external_shutdown: &mut watch::Receiver<bool>,
    emit: &impl Fn(ProxyEvent),
    first_reason: String,
) -> ObtainResult {
    emit(ProxyEvent::Waiting {
        reason: first_reason.clone(),
    });
    logs.event(
        EventLogLevel::Info,
        false,
        "net.waiting_adapter",
        None,
        &format!(
            "vEthernet(WSL) 出現待ちを開始 ({first_reason})。{}ms 間隔でポーリングします",
            poll.as_millis()
        ),
        EventFields::new().with("poll_ms", poll.as_millis() as u64),
    );
    let mut last_log = Instant::now();
    loop {
        tokio::select! {
            biased;
            _ = external_shutdown.changed() => {
                if *external_shutdown.borrow() {
                    return ObtainResult::Shutdown;
                }
            }
            _ = tokio::time::sleep(poll) => {
                match config.start_netparams() {
                    Ok(AutoOutcome::Resolved { params, warnings }) => {
                        logs.event(
                            EventLogLevel::Info,
                            false,
                            "net.auto_decided",
                            None,
                            &format!(
                                "検出により待機を終了し bind に進みます (mode={:?} listen_addr={})",
                                params.network_mode, params.listen_addr
                            ),
                            EventFields::new()
                                .with("network_mode", format!("{:?}", params.network_mode))
                                .with("listen_addr", params.listen_addr.to_string()),
                        );
                        return ObtainResult::Params { params, warnings };
                    }
                    Ok(AutoOutcome::Waiting { reason, .. }) => {
                        // 待機継続。ログは間引く (状態遷移ではないので毎回は出さない)。
                        if last_log.elapsed() >= WAIT_LOG_THROTTLE {
                            logs.event(
                                EventLogLevel::Info,
                                false,
                                "net.waiting_adapter",
                                None,
                                &format!("vEthernet(WSL) 出現待ち継続: {reason}"),
                                EventFields::new(),
                            );
                            last_log = Instant::now();
                        }
                    }
                    Err(e) => {
                        // 候補複数 (ambiguous) 等。待機を終えて Error。serve 不能 →
                        // always-on の致命診断として残す。
                        logs.event(
                            EventLogLevel::Info,
                            true,
                            "listener.bind_error",
                            None,
                            &format!("待機を終了します (判定不能): {e}"),
                            EventFields::new(),
                        );
                        return ObtainResult::Fatal(e);
                    }
                }
            }
        }
    }
}

/// auto 稼働中の 1 回の再評価で確定する動作 (純関数 `reeval_step` の出力)。poll を跨いだ
/// 状態遷移 (pending / 実 bind 値 / 再送) を副作用から分離し単体テストで固定する。
/// `NetParams` は `PartialEq` 未 derive のため `PartialEq` は導出しない (テストはフィールド比較)。
#[derive(Debug, Clone)]
struct ReevalStep {
    /// `Some(np)` なら `params_tx` へ送る。`Resolved` で実 bind 値と差異あり (= (再)bind 要求)、
    /// または pending→settled 遷移時の same-address 再送 (`notify_settled`) で立つ。
    rebind: Option<NetParams>,
    /// ターゲットが実 bind 未確定なら true (毎ポーリング再評価を継続する)。
    pending: bool,
    /// 新ターゲットの警告 / `net.auto_decided` を記録するか (新ターゲット時のみ true)。
    log_target: bool,
    /// pending→settled で stale `last_error` を消すため same-address 再送するか。
    notify_settled: bool,
}

/// `NetParams` の「変化」の定義を 1 本化する (mode / listen_addr / allow_cidr のいずれか差異)。
/// `NetParams` は `PartialEq` 未 derive のため、送信可否・bind 差分・`sent_target` 同一性判定の
/// すべてでこれを使う (derive 追加ではなく「変化の定義」を 1 箇所に集約する)。
fn netparams_changed(a: &NetParams, b: &NetParams) -> bool {
    a.network_mode != b.network_mode
        || a.listen_addr != b.listen_addr
        || a.allow_cidrs_str() != b.allow_cidrs_str()
}

/// 再評価ゲート: mtime 変化・pending 継続・初回のいずれかで再評価する。
/// `should_reevaluate(false, false, true) == true` (初回 mtime レース対策)、
/// `should_reevaluate(false, false, false) == false` (定常スキップ) を回帰固定する。
fn should_reevaluate(file_changed: bool, pending: bool, first: bool) -> bool {
    file_changed || pending || first
}

/// auto 稼働中の 1 再評価の判定 (副作用なし)。送信可否は **resolve 値 vs 実 bind 値 (`bound`)**
/// で決める。`bound=None` は初回 bind 前で「未確定」= 差分あり扱い。
fn reeval_step(
    outcome: &Result<AutoOutcome, String>,
    bound: Option<&NetParams>,
    sent_target: Option<&NetParams>,
    was_pending: bool,
) -> ReevalStep {
    match outcome {
        Ok(AutoOutcome::Resolved { params: np, .. }) => {
            // 実 bind 値と差異あり (None=未確定も差分扱い) → (再)bind 要求。bind 確定まで pending。
            if bound.is_none_or(|b| netparams_changed(np, b)) {
                let new_target = sent_target.is_none_or(|s| netparams_changed(np, s));
                ReevalStep {
                    rebind: Some(np.clone()),
                    pending: true,
                    log_target: new_target,
                    notify_settled: false,
                }
            } else {
                // 解決値 = 実 bind → 確定 (定常へ)。pending からの復帰なら same-address 再送で
                // app の stale last_error を消す (rebind/Listening を伴わない回復)。
                // アドレス変更は無いので `rebind=None`。same-address 再送は `notify_settled` で表す。
                ReevalStep {
                    rebind: None,
                    pending: false,
                    log_target: false,
                    notify_settled: was_pending,
                }
            }
        }
        // Waiting / 継続対象 Err: 現行 bind 維持 + pending (毎ポーリング再評価を継続)。
        Ok(AutoOutcome::Waiting { .. }) | Err(_) => ReevalStep {
            rebind: None,
            pending: true,
            log_target: false,
            notify_settled: false,
        },
    }
}

/// 稼働中 pending (切替保留) の表示理由 (純関数)。`step.pending` でなければ `None`。
/// `Waiting` はアダプタ出現待ちの理由、`Err` は再判定不能の理由、`Resolved` (実 bind と差異
/// あり) は新ターゲットへの貼り替え待ちを示す。`RebindPending` の emit 判定に使う。
fn pending_reason(outcome: &Result<AutoOutcome, String>, step: &ReevalStep) -> Option<String> {
    if !step.pending {
        return None;
    }
    match outcome {
        Ok(AutoOutcome::Waiting { reason, .. }) => Some(reason.clone()),
        Err(e) => Some(format!("再判定不能: {e}")),
        Ok(AutoOutcome::Resolved { params, .. }) => Some(format!(
            "{} ({}) へ貼り替え待ち",
            match params.network_mode {
                NetworkMode::Nat => "NAT",
                NetworkMode::Mirrored => "Mirrored",
            },
            params.listen_addr
        )),
    }
}

/// rebind の bind 試行のみを行う (bind-before-drop の前半)。成功で新 listener、
/// 失敗で `io::Error` を返す。**呼び出し側の旧 listener には触れない** (失敗時は旧 listener が
/// そのまま維持される)。状態更新は `announce_bound` が別途行い、更新漏れを構造的に防ぐ。
async fn try_rebind_listener(target: SocketAddr) -> std::io::Result<TcpListener> {
    TcpListener::bind(target).await
}

/// bind 成功後の状態更新一式 (初回 bind と rebind 成功の共通経路)。
/// `last_bound` / `bound_tx` (実 bind feedback) / `listener.bound` ログ /
/// `ProxyEvent::Listening` emit を**一括で**行い、どれか 1 つでも欠ける事故を防ぐ。
fn announce_bound(
    listener: &TcpListener,
    current: &Arc<NetParams>,
    last_bound: &mut Option<Arc<NetParams>>,
    bound_tx: &watch::Sender<Option<Arc<NetParams>>>,
    shared: &Arc<Shared>,
    emit: &impl Fn(ProxyEvent),
    max_conns: usize,
) {
    *last_bound = Some(current.clone());
    // 実 bind 確定値を watcher へ公開する (watcher の送信可否判定の基準)。
    let _ = bound_tx.send(Some(current.clone()));
    // 実際に bind したアドレス / ポート (port=0 の OS 割当も反映する)。
    let local = listener
        .local_addr()
        .unwrap_or_else(|_| SocketAddr::new(IpAddr::V4(current.listen_addr), 0));
    shared.event(
        EventLogLevel::Info,
        false,
        "listener.bound",
        None,
        &format!("{:?} で {local} を listen します", current.network_mode),
        EventFields::new()
            .with("network_mode", format!("{:?}", current.network_mode))
            .with("listen", local.to_string())
            .with("allow_cidr", current.allow_cidrs_str())
            .with("max_connections", max_conns as u64),
    );
    emit(ProxyEvent::Listening {
        addr: current.listen_addr,
        port: local.port(),
        network_mode: current.network_mode,
        allow_cidr: current.allow_cidrs_str(),
    });
}

/// `RebindError` 反復ログの throttle key (bind target + 原因)。同一 target でも原因が変われば
/// (例: `WSAEADDRNOTAVAIL`→`WSAEADDRINUSE`) 即ログし診断情報を落とさない。同一 target かつ
/// 同一原因の連続失敗だけ間引く。
fn bind_error_key(e: &std::io::Error) -> String {
    match e.raw_os_error() {
        Some(code) => format!("os:{code}"),
        None => format!("kind:{:?}", e.kind()),
    }
}

/// `.wslconfig` をポーリングし、稼働中の auto 再判定で NetParams を差し替える。
///
/// **「現行 bind を維持 (flapping 回避)」と「アダプタ出現を再評価し続ける」を両立**させる:
/// 再評価ゲートは `mtime 変化 || pending || 初回` で、`Waiting` / 継続対象 `Err` / `Resolved`
/// だが実 bind 未確定の間は `pending=true` として mtime 変化が無くても毎ポーリング再評価
/// (アダプタ列挙) を続ける (起動時 `wait_for_adapter` と同じ継続性)。送信可否は watcher 自前値
/// ではなく **実 listener が bind 確定した値 (`bound_rx`)** で決め、NAT 送信 → bind 失敗 →
/// listener が Mirrored へ fallback でも再送し続けて自己回復する。停止は `external_shutdown`
/// を `select!` で監視し、pending 中 (送信なし) でも serve 停止で確実に終了する。
async fn watch_wslconfig(
    shared: Arc<Shared>,
    params_tx: watch::Sender<Arc<NetParams>>,
    bound_rx: watch::Receiver<Option<Arc<NetParams>>>,
    mut external_shutdown: watch::Receiver<bool>,
    poll: Duration,
    events: Option<mpsc::UnboundedSender<ProxyEvent>>,
) {
    use crate::config::NetSource;
    let (explicit_listen, explicit_cidr, path) = match &shared.config.net {
        NetSource::Auto {
            explicit_listen_addr,
            explicit_allow_cidr,
            wslconfig_path,
        } => (
            *explicit_listen_addr,
            *explicit_allow_cidr,
            wslconfig_path.clone(),
        ),
        // 明示モードでは呼ばれない。
        NetSource::Fixed(_) => return,
    };

    let mut last_mtime = wslconfig_mtime(path.as_deref());
    let mut pending = false; // ターゲット未 bind 確定なら毎ポーリング再評価を続ける。
    let mut first = true; // 初回 poll は必ず一度再評価 (mtime 初期化レース対策)。
    let mut sent_target: Option<NetParams> = None; // 警告/auto_decided を新ターゲット時のみに絞る記録。
    let mut last_waiting_log: Option<Instant> = None; // Waiting 継続の throttle (過渡)。
    let mut last_err_reason: Option<String> = None; // Err は初回 + reason 変化のみ info。
    let mut last_host_n: Option<usize> = None; // host_addrs_refreshed の debug 間引き。
    let mut last_host_err: Option<String> = None; // 列挙失敗は理由変化時のみ always-on。
    let mut last_pending_reason: Option<String> = None; // RebindPending は理由変化時のみ emit。

    loop {
        tokio::select! {
            biased;
            _ = external_shutdown.changed() => {
                if *external_shutdown.borrow() {
                    break; // serve 停止/pause/restart/error で watcher 終了。
                }
                continue; // false 通知は再 select。
            }
            _ = tokio::time::sleep(poll) => {}
        }

        let mtime = wslconfig_mtime(path.as_deref());
        let file_changed = mtime != last_mtime;
        last_mtime = mtime; // 役割はファイル編集検知のみ。
        if !should_reevaluate(file_changed, pending, first) {
            continue; // 定常 (解決=bind 確定): .wslconfig の stat だけで安価に抜ける。
        }
        first = false;
        let was_pending = pending;

        // AC-33: 再評価に入ったら結果に関係なく毎回ホスト自 IP を再収集する。
        // Waiting/Err pending 中も listener は稼働し新規接続を処理するため freshness を保つ。
        match shared.internal_policy.refresh_host_addrs() {
            Ok(host_n) => {
                last_host_err = None;
                if last_host_n != Some(host_n) {
                    shared.event(
                        EventLogLevel::Debug,
                        false,
                        "net.host_addrs_refreshed",
                        None,
                        &format!("再評価でホスト自IPを再収集しました ({host_n} 件)"),
                        EventFields::new().with("count", host_n as u64),
                    );
                    last_host_n = Some(host_n);
                }
            }
            Err(e) => {
                if last_host_err.as_deref() != Some(e.as_str()) {
                    shared.event(
                        EventLogLevel::Info,
                        true,
                        "net.host_addrs_refresh_failed",
                        None,
                        "ホスト自IPの再収集に失敗したため直前の正常値を維持します",
                        EventFields::new().with("error", e.clone()),
                    );
                    last_host_err = Some(e);
                }
            }
        }

        let bound = bound_rx.borrow().clone(); // Option<Arc<NetParams>>: None=初回 bind 前。
        let outcome = resolve_auto_netparams(path.as_deref(), explicit_listen, explicit_cidr);
        let step = reeval_step(
            &outcome,
            bound.as_deref(),
            sent_target.as_ref(),
            was_pending,
        );

        // --- 切替保留の可視化 (FR-A10): 理由変化時のみ app へ通知 ---
        // 解消側のイベントは epoch ループが emit する (貼り替え確定の Listening / 定常復帰の
        // EffectiveNetParams) ため、ここでは Some への変化・理由の変化だけを送る。
        let reason = pending_reason(&outcome, &step);
        if reason != last_pending_reason {
            if let (Some(r), Some(tx)) = (&reason, &events) {
                let _ = tx.send(ProxyEvent::RebindPending { reason: r.clone() });
            }
            last_pending_reason = reason;
        }

        // --- ログ (outcome 種別 + step.log_target。状態遷移は毎回・継続は種別で間引く) ---
        match &outcome {
            Ok(AutoOutcome::Resolved {
                params: np,
                warnings,
            }) => {
                if step.log_target {
                    for w in warnings {
                        shared.event(
                            EventLogLevel::Info,
                            false,
                            "net.auto_decided",
                            None,
                            w,
                            EventFields::new(),
                        );
                    }
                    shared.event(
                        EventLogLevel::Info,
                        false,
                        "net.auto_decided",
                        None,
                        &format!(
                            "再判定: mode={:?} listen_addr={} allow_cidr={}",
                            np.network_mode,
                            np.listen_addr,
                            np.allow_cidrs_str()
                        ),
                        EventFields::new()
                            .with("network_mode", format!("{:?}", np.network_mode))
                            .with("listen_addr", np.listen_addr.to_string())
                            .with("allow_cidr", np.allow_cidrs_str()),
                    );
                } else if step.notify_settled {
                    // pending→settled の回復 (rebind/Listening を伴わない例: NAT bind 失敗で
                    // last_error が立った後 .wslconfig を Mirrored へ戻し resolve==bound) を
                    // 状態遷移として記録する。app へは same-address 再送で stale error を消す。
                    shared.event(
                        EventLogLevel::Info,
                        false,
                        "net.auto_decided",
                        None,
                        &format!(
                            "再評価が解決し定常へ復帰 (mode={:?} listen_addr={})",
                            np.network_mode, np.listen_addr
                        ),
                        EventFields::new()
                            .with("network_mode", format!("{:?}", np.network_mode))
                            .with("listen_addr", np.listen_addr.to_string()),
                    );
                }
                last_waiting_log = None;
                last_err_reason = None;
            }
            Ok(AutoOutcome::Waiting { reason, .. }) => {
                // 過渡状態 (ユーザーの wsl --shutdown までの窓)。WAIT_LOG_THROTTLE で間引く。
                let now = Instant::now();
                if last_waiting_log.is_none_or(|t| now.duration_since(t) >= WAIT_LOG_THROTTLE) {
                    shared.event(
                        EventLogLevel::Info,
                        false,
                        "net.reevaluate_error",
                        None,
                        &format!(
                            "再判定で NAT だがアダプタ不在 (現行 bind 維持・出現待ち継続): {reason}"
                        ),
                        EventFields::new(),
                    );
                    last_waiting_log = Some(now);
                }
                last_err_reason = None;
            }
            Err(e) => {
                // 情報量ベース: 初回 + reason 変化のみ info、継続は長間隔 debug (完全無音を避ける)。
                if last_err_reason.as_deref() != Some(e.as_str()) {
                    shared.event(
                        EventLogLevel::Info,
                        false,
                        "net.reevaluate_error",
                        None,
                        &format!("再判定に失敗 (現行 bind 維持・再評価継続): {e}"),
                        EventFields::new(),
                    );
                    last_err_reason = Some(e.clone());
                } else {
                    shared.event(
                        EventLogLevel::Debug,
                        false,
                        "net.reevaluate_error",
                        None,
                        &format!("再判定の失敗が継続 (現行 bind 維持): {e}"),
                        EventFields::new(),
                    );
                }
                last_waiting_log = None;
            }
        }

        // --- sent_target 更新 (新ターゲット時のみ記録。間引きは警告/auto_decided 用) ---
        match &outcome {
            Ok(AutoOutcome::Resolved { params: np, .. }) if step.pending => {
                // differs (= (再)bind 要求中)。新ターゲット時のみ sent_target を進める。
                if step.log_target {
                    sent_target = Some(np.clone());
                }
            }
            _ => sent_target = None, // settled / Waiting / Err。
        }

        // --- 送信 (rebind 要求 or settle 再送) + pending 更新 ---
        // `rebind` はアドレス差異ありの (再)bind 要求。`notify_settled` は pending→settled の
        // same-address 再送 (解決値 == 実 bind 値なので listen_addr 不変。epoch ループ側で
        // EffectiveNetParams を emit し app の stale last_error を消す)。
        let to_send = step.rebind.or_else(|| {
            if step.notify_settled {
                match &outcome {
                    Ok(AutoOutcome::Resolved { params: np, .. }) => Some(np.clone()),
                    _ => None,
                }
            } else {
                None
            }
        });
        if let Some(np) = to_send
            && params_tx.send(Arc::new(np)).is_err()
        {
            break; // listener 停止済み。
        }
        pending = step.pending;
    }
}

fn wslconfig_mtime(path: Option<&std::path::Path>) -> Option<std::time::SystemTime> {
    let p = path?;
    std::fs::metadata(p).ok()?.modified().ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proxy::test_support::*;

    // ===== auto 稼働中の再評価 (Mirrored→NAT 固着の解消) =====

    /// テスト用 NetParams を組む。
    fn mk_np(mode: NetworkMode, addr: &str, cidr: &str) -> NetParams {
        NetParams {
            network_mode: mode,
            listen_addr: addr.parse().unwrap(),
            allow_cidrs: vec![cidr.parse().unwrap()],
        }
    }
    fn resolved(np: NetParams) -> Result<AutoOutcome, String> {
        Ok(AutoOutcome::Resolved {
            params: np,
            warnings: Vec::new(),
        })
    }
    fn waiting() -> Result<AutoOutcome, String> {
        Ok(AutoOutcome::Waiting {
            reason: "vEthernet 未検出".into(),
            warnings: Vec::new(),
        })
    }
    fn err_ambiguous() -> Result<AutoOutcome, String> {
        Err("候補アダプタが複数あります".to_string())
    }

    /// 再評価ゲート: 初回は必ず再評価 (mtime 初期化レース対策)、定常はスキップ。
    #[test]
    fn should_reevaluate_gate() {
        assert!(should_reevaluate(false, false, true), "初回は再評価");
        assert!(!should_reevaluate(false, false, false), "定常はスキップ");
        assert!(should_reevaluate(true, false, false), "mtime 変化で再評価");
        assert!(
            should_reevaluate(false, true, false),
            "pending 継続で再評価"
        );
    }

    /// netparams_changed は mode / listen_addr / allow_cidr のいずれの差異も検知する。
    #[test]
    fn netparams_changed_detects_each_dimension() {
        let base = mk_np(NetworkMode::Mirrored, "127.0.0.1", "127.0.0.0/8");
        assert!(!netparams_changed(
            &base,
            &mk_np(NetworkMode::Mirrored, "127.0.0.1", "127.0.0.0/8")
        ));
        assert!(netparams_changed(
            &base,
            &mk_np(NetworkMode::Nat, "127.0.0.1", "127.0.0.0/8")
        ));
        assert!(netparams_changed(
            &base,
            &mk_np(NetworkMode::Mirrored, "127.0.0.2", "127.0.0.0/8")
        ));
        assert!(netparams_changed(
            &base,
            &mk_np(NetworkMode::Mirrored, "127.0.0.1", "10.0.0.0/8")
        ));
    }

    /// 本件固着: bound=Mirrored で Waiting→Waiting→Resolved(NAT)。Waiting 中は現行維持
    /// (pending=true・rebind=None)、Resolved(NAT) で rebind=Some(NAT)・pending=true。
    /// bind 確定 (bound=NAT) 後は pending=false・rebind=None に収束する。
    #[test]
    fn reeval_step_core_stuck_mirrored_to_nat() {
        let mirrored = mk_np(NetworkMode::Mirrored, "127.0.0.1", "127.0.0.0/8");
        let nat = mk_np(NetworkMode::Nat, "172.28.64.1", "172.28.64.0/20");

        let s = reeval_step(&waiting(), Some(&mirrored), None, false);
        assert!(
            s.pending && s.rebind.is_none(),
            "Waiting: 現行維持で再評価継続"
        );

        let s = reeval_step(&waiting(), Some(&mirrored), None, true);
        assert!(s.pending && s.rebind.is_none(), "Waiting 継続: 同様");

        let s = reeval_step(&resolved(nat.clone()), Some(&mirrored), None, true);
        let rb = s.rebind.as_ref().expect("NAT へ rebind 要求");
        assert!(!netparams_changed(rb, &nat));
        assert!(
            s.pending && s.log_target && !s.notify_settled,
            "新ターゲットを記録"
        );

        let s = reeval_step(&resolved(nat.clone()), Some(&nat), Some(&nat), true);
        assert!(!s.pending && s.rebind.is_none(), "bind 確定で定常へ");
    }

    /// rebind 失敗の二次固着回避: NAT 送信後も bound が Mirrored のまま (bind 失敗で
    /// fallback) なら、次も rebind=Some(NAT)・pending=true で再送し続ける。同一ターゲット
    /// 再送は log_target=false。bound=NAT 確定で pending=false に収束する。
    #[test]
    fn reeval_step_resends_until_bound_confirms() {
        let mirrored = mk_np(NetworkMode::Mirrored, "127.0.0.1", "127.0.0.0/8");
        let nat = mk_np(NetworkMode::Nat, "172.28.64.1", "172.28.64.0/20");

        let s = reeval_step(&resolved(nat.clone()), Some(&mirrored), None, true);
        assert!(
            s.rebind.is_some() && s.pending && s.log_target,
            "初回は新ターゲット"
        );

        // bind 失敗で bound はまだ Mirrored、sent_target=NAT。
        let s = reeval_step(&resolved(nat.clone()), Some(&mirrored), Some(&nat), true);
        let rb = s.rebind.as_ref().expect("再送が継続する");
        assert!(!netparams_changed(rb, &nat));
        assert!(
            s.pending && !s.log_target,
            "同一ターゲット再送は log_target=false"
        );

        let s = reeval_step(&resolved(nat.clone()), Some(&nat), Some(&nat), true);
        assert!(!s.pending && s.rebind.is_none(), "bound=NAT 確定で収束");
    }

    /// 初回 bind 前 (bound=None) は未確定扱い → rebind=Some(X)・pending=true。
    #[test]
    fn reeval_step_none_bound_is_unconfirmed() {
        let x = mk_np(NetworkMode::Nat, "172.28.64.1", "172.28.64.0/20");
        let s = reeval_step(&resolved(x.clone()), None, None, false);
        assert!(
            s.rebind.is_some() && s.pending,
            "None は未確定 = 差分あり扱い"
        );
    }

    /// flapping 回避: bound=NAT で同値 Resolved / 一瞬消失 Waiting では rebind=None。
    #[test]
    fn reeval_step_no_flapping_on_same_or_transient() {
        let nat = mk_np(NetworkMode::Nat, "172.28.64.1", "172.28.64.0/20");
        let s = reeval_step(&resolved(nat.clone()), Some(&nat), None, false);
        assert!(
            s.rebind.is_none() && !s.pending && !s.notify_settled,
            "同値 Resolved は貼り替えない"
        );
        let s = reeval_step(&waiting(), Some(&nat), None, false);
        assert!(
            s.rebind.is_none() && s.pending,
            "NAT 維持中の一瞬消失は現行維持 (落とさない)"
        );
    }

    /// Err 自己回復: bound=NAT で Err(ambiguous) は現行維持 + pending、一意・異値 Resolved で rebind。
    #[test]
    fn reeval_step_err_then_resolve_recovers() {
        let nat = mk_np(NetworkMode::Nat, "172.28.64.1", "172.28.64.0/20");
        let nat2 = mk_np(NetworkMode::Nat, "172.30.0.1", "172.30.0.0/20");
        let s = reeval_step(&err_ambiguous(), Some(&nat), None, false);
        assert!(s.rebind.is_none() && s.pending, "Err は現行維持 + pending");
        let s = reeval_step(&resolved(nat2.clone()), Some(&nat), None, true);
        assert!(s.rebind.is_some() && s.pending, "一意・異値で rebind 要求");
    }

    /// revert-to-match の settle 再送: was_pending=true で resolve==bound のとき
    /// rebind=None だが notify_settled=true (same-address 再送で stale last_error を消す)。
    /// was_pending=false の同一解決では再送しない (定常で毎回再送しない)。
    #[test]
    fn reeval_step_revert_to_match_resends_once_on_settle() {
        let mirrored = mk_np(NetworkMode::Mirrored, "127.0.0.1", "127.0.0.0/8");
        let s = reeval_step(&resolved(mirrored.clone()), Some(&mirrored), None, true);
        assert!(
            s.rebind.is_none() && !s.pending && s.notify_settled,
            "pending→settled は same-address 再送 (notify_settled)"
        );
        let s = reeval_step(&resolved(mirrored.clone()), Some(&mirrored), None, false);
        assert!(
            s.rebind.is_none() && !s.pending && !s.notify_settled,
            "定常 (was_pending=false) は再送しない"
        );
    }

    /// 切替保留の表示理由 (FR-A10): pending でなければ None、
    /// Waiting は出現待ち理由そのまま、Err は「再判定不能」、Resolved (差分あり) は
    /// 新ターゲットへの貼り替え待ちを示す。
    #[test]
    fn pending_reason_reflects_outcome_kind() {
        let mirrored = mk_np(NetworkMode::Mirrored, "127.0.0.1", "127.0.0.0/8");
        let nat = mk_np(NetworkMode::Nat, "172.28.64.1", "172.28.64.0/20");

        // 本件シナリオ: Mirrored bind 中に .wslconfig が NAT 化され vEthernet 出現待ち。
        let s = reeval_step(&waiting(), Some(&mirrored), None, false);
        let r = pending_reason(&waiting(), &s).expect("Waiting 中は理由あり");
        assert!(r.contains("vEthernet"), "出現待ち理由を伝える: {r}");

        // 再判定不能 (ambiguous 等) の継続。
        let s = reeval_step(&err_ambiguous(), Some(&mirrored), None, false);
        let r = pending_reason(&err_ambiguous(), &s).expect("Err 中は理由あり");
        assert!(r.contains("再判定不能"), "{r}");
        assert!(r.contains("候補アダプタ"), "{r}");

        // 新ターゲットへ貼り替え待ち (bind 未確定)。
        let s = reeval_step(&resolved(nat.clone()), Some(&mirrored), None, true);
        let r = pending_reason(&resolved(nat.clone()), &s).expect("差分ありは理由あり");
        assert!(r.contains("NAT") && r.contains("172.28.64.1"), "{r}");
        assert!(r.contains("貼り替え待ち"), "{r}");

        // 定常 (解決値 = 実 bind) は表示なし。
        let s = reeval_step(&resolved(nat.clone()), Some(&nat), None, false);
        assert_eq!(pending_reason(&resolved(nat.clone()), &s), None);
    }

    /// try_rebind_listener は **bind 試行のみ**で旧 listener に触れない。
    /// 失敗しても、別途保持した旧 listener は引き続き accept できる。
    #[tokio::test]
    async fn try_rebind_listener_failure_keeps_old_listener() {
        let old = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let old_addr = old.local_addr().unwrap();
        // このホストに存在しないアドレス (TEST-NET-1) への rebind は bind 失敗する。
        let bad: SocketAddr = "192.0.2.1:9".parse().unwrap();
        assert!(
            try_rebind_listener(bad).await.is_err(),
            "不在アドレスへの rebind は失敗する"
        );
        // 旧 listener は無傷で accept 可能 (bind-before-drop の安全性)。
        let client = TcpStream::connect(old_addr).await.unwrap();
        let (accepted, _) = old.accept().await.unwrap();
        drop(client);
        drop(accepted);
    }

    /// テスト用 Shared を組む (mirrored 固定設定)。
    fn test_shared(tag: &str) -> Arc<Shared> {
        let log = std::env::temp_dir().join(format!("wnp-{tag}.jsonl"));
        let _ = std::fs::remove_file(&log);
        let logs = Arc::new(
            LogManager::build(
                Some(&log),
                Some(&log),
                EventLogLevel::Info,
                false,
                crate::logging::RotationPolicy::off(),
            )
            .unwrap(),
        );
        let cfg = test_config(32_768);
        let internal_policy = InternalDestPolicy::new(
            cfg.reject_private_destinations,
            InternalDestPolicy::collect_host_addrs().expect("test host address enumeration"),
            cfg.allow_private_dest_cidrs.clone(),
        );
        Arc::new(Shared {
            config: cfg,
            logs,
            tap: Arc::new(crate::tap::ConnTap::new()),
            internal_policy,
            src_proc: crate::srcproc::SrcProcResolver::new(),
            conn_seq: AtomicU64::new(1),
        })
    }

    /// announce_bound は初回 bind / rebind 成功の共通経路として、last_bound 更新・
    /// bound_tx (実 bind feedback) 更新・ProxyEvent::Listening emit を**一括で**行う
    /// (どれか 1 つでも欠けると本件の再固着や status 不整合を招く)。
    #[tokio::test]
    async fn announce_bound_updates_all_state_atomically() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let shared = test_shared("announce");
        let (bound_tx, bound_rx) = watch::channel(None::<Arc<NetParams>>);
        let (ev_tx, mut ev_rx) = mpsc::unbounded_channel();
        let emit = |ev: ProxyEvent| {
            let _ = ev_tx.send(ev);
        };
        let mut last_bound: Option<Arc<NetParams>> = None;
        let current = Arc::new(mk_np(NetworkMode::Mirrored, "127.0.0.1", "127.0.0.0/8"));

        announce_bound(
            &listener,
            &current,
            &mut last_bound,
            &bound_tx,
            &shared,
            &emit,
            16,
        );

        assert!(last_bound.is_some(), "last_bound を更新する");
        assert!(
            bound_rx.borrow().is_some(),
            "bound_tx (実 bind feedback) を更新する"
        );
        match ev_rx.try_recv() {
            Ok(ProxyEvent::Listening { addr, port: p, .. }) => {
                assert_eq!(addr, "127.0.0.1".parse::<Ipv4Addr>().unwrap());
                assert_eq!(p, port);
            }
            other => panic!("Listening を emit すべき: {other:?}"),
        }
    }

    /// テスト用 auto Shared (NetSource::Auto)。
    fn test_auto_shared(tag: &str) -> Arc<Shared> {
        use crate::config::{CliOverrides, FileConfig};
        let log = std::env::temp_dir().join(format!("wnp-{tag}.jsonl"));
        let _ = std::fs::remove_file(&log);
        let logs = Arc::new(
            LogManager::build(
                Some(&log),
                Some(&log),
                EventLogLevel::Info,
                false,
                crate::logging::RotationPolicy::off(),
            )
            .unwrap(),
        );
        let cfg = Config::resolve(
            FileConfig {
                network_mode: Some("auto".into()),
                // 固定ポート。port=0 は config 検証で拒否されるため使えない。
                // この helper は Shared を組むだけで bind しないので値は使われない。
                // bind するテストでこの helper を使う場合は固定値 3128 (DEFAULT_PORT) の衝突に注意。
                port: Some(3128),
                ..Default::default()
            },
            CliOverrides::default(),
        )
        .unwrap();
        assert!(cfg.is_auto(), "auto 設定であること");
        let internal_policy = InternalDestPolicy::new(
            cfg.reject_private_destinations,
            InternalDestPolicy::collect_host_addrs().expect("test host address enumeration"),
            cfg.allow_private_dest_cidrs.clone(),
        );
        Arc::new(Shared {
            config: cfg,
            logs,
            tap: Arc::new(crate::tap::ConnTap::new()),
            internal_policy,
            src_proc: crate::srcproc::SrcProcResolver::new(),
            conn_seq: AtomicU64::new(1),
        })
    }

    /// watcher は external_shutdown で **pending 中 (送信なし) でも確実に終了する**。
    /// serve 停止後に polling を継続しない不変条件を固定する。
    #[tokio::test]
    async fn watcher_stops_on_external_shutdown() {
        let shared = test_auto_shared("watcher-stop");
        let init = Arc::new(mk_np(NetworkMode::Mirrored, "127.0.0.1", "127.0.0.0/8"));
        let (params_tx, _params_rx) = watch::channel(init.clone());
        let (_bound_tx, bound_rx) = watch::channel(Some(init));
        let (stop_tx, stop_rx) = watch::channel(false);
        let poll = Duration::from_millis(30);
        let handle = tokio::spawn(watch_wslconfig(
            shared, params_tx, bound_rx, stop_rx, poll, None,
        ));

        // 数 poll 動かして (pending になり得る) から停止通知 → 終了するはず。
        tokio::time::sleep(Duration::from_millis(120)).await;
        stop_tx.send(true).unwrap();

        let res = tokio::time::timeout(Duration::from_secs(2), handle).await;
        assert!(
            res.is_ok(),
            "external_shutdown で watcher が pending 中でも終了すべき"
        );
        res.unwrap().unwrap();
    }

    /// bind 失敗の整形: Windows のソケットエラーは原因と対処を補い、該当外コードは
    /// 生メッセージのまま (ヒントを付けない)。raw_os_error のマッチは全 OS で同じ。
    #[test]
    fn bind_error_explains_common_windows_codes() {
        use std::io::Error;
        let addr: SocketAddr = "127.0.0.1:3128".parse().unwrap();

        // WSAEACCES: ポート使用中/予約レンジ。番号と診断コマンドを案内する。
        let acces = explain_bind_error(&addr, &Error::from_raw_os_error(WSAEACCES));
        assert!(acces.contains("3128"));
        assert!(acces.contains("使用"));
        assert!(acces.contains("netstat"));

        // WSAEADDRINUSE: 使用中。
        let inuse = explain_bind_error(&addr, &Error::from_raw_os_error(WSAEADDRINUSE));
        assert!(inuse.contains("使用されています"));

        // WSAEADDRNOTAVAIL: アドレス不在。
        let notavail = explain_bind_error(&addr, &Error::from_raw_os_error(WSAEADDRNOTAVAIL));
        assert!(notavail.contains("listen アドレス"));

        // 該当しないコードはヒントを付けず生メッセージのみ。
        let other = explain_bind_error(&addr, &Error::from_raw_os_error(12345));
        assert!(other.starts_with("bind に失敗しました"));
        assert!(!other.contains("netstat"));
    }

    /// max_connections 上限到達時、現行 drop ではなく接続ログを `outcome="rejected"` で
    /// 1 件残し、動作ログに `conn.rejected_overload` を出すこと。
    /// 接続ログは `method="UNKNOWN"` / `dest="-"` (request line 未到達経路)。
    #[tokio::test]
    async fn max_connections_rejection_logs_connection_record() {
        use crate::config::{CliOverrides, FileConfig};

        let log = std::env::temp_dir().join("wnp-proxy-overload.jsonl");
        let _ = std::fs::remove_file(&log);
        // conn/event を同一ファイルへ (type で弁別)。event_log_level=info で overload を拾う。
        let logs = Arc::new(
            LogManager::build(
                Some(&log),
                Some(&log),
                EventLogLevel::Info,
                false,
                crate::logging::RotationPolicy::off(),
            )
            .unwrap(),
        );
        // max_connections=1。header timeout を長くし、最初の接続が permit を保持し続ける。
        // テストはエフェメラルポート (127.0.0.1:0) に bind する。本番では port=0 は
        // resolve で拒否されるため、resolve 後に直接差し替える。
        let mut cfg = Config::resolve(
            FileConfig {
                network_mode: Some("mirrored".into()),
                max_connections: Some(1),
                header_timeout_ms: Some(30_000),
                header_total_timeout_ms: Some(30_000),
                shutdown_timeout_ms: Some(300),
                ..Default::default()
            },
            CliOverrides::default(),
        )
        .unwrap();
        cfg.port = 0;

        let (stop_tx, stop_rx) = watch::channel(false);
        let (ev_tx, mut ev_rx) = mpsc::unbounded_channel();
        let tap = Arc::new(crate::tap::ConnTap::new());
        // 接続 (送信) より前に購読し、overload 拒否の tap 挙動も同時に観測する。
        let mut tap_rx = tap.subscribe();
        let server = tokio::spawn(serve(cfg, logs, Arc::clone(&tap), stop_rx, Some(ev_tx)));

        // Listening で実 bind ポートを得る。
        let port = loop {
            match ev_rx.recv().await {
                Some(ProxyEvent::Listening { port, .. }) => break port,
                Some(_) => continue,
                None => panic!("listener が起動しませんでした"),
            }
        };
        let addr = format!("127.0.0.1:{port}");

        // client1: 接続して何も送らず保持 → permit を占有する (header 読みでブロック)。
        let c1 = TcpStream::connect(&addr).await.unwrap();
        // accept ループが client1 を受理し permit を取得するのを待つ。
        tokio::time::sleep(Duration::from_millis(150)).await;
        // client2: 接続 → semaphore full で即拒否。接続ログに rejected が 1 件残るはず。
        let c2 = TcpStream::connect(&addr).await.unwrap();

        // 接続ログに rejected (type=connection / method=UNKNOWN / dest=-) が出るまでポーリング。
        let mut found_conn = false;
        let mut found_event = false;
        for _ in 0..50 {
            tokio::time::sleep(Duration::from_millis(40)).await;
            if let Ok(text) = std::fs::read_to_string(&log) {
                for line in text.lines() {
                    let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else {
                        continue;
                    };
                    if v["type"] == "connection"
                        && v["outcome"] == "rejected"
                        && v["method"] == "UNKNOWN"
                        && v["dest"] == "-"
                    {
                        found_conn = true;
                    }
                    if v["type"] == "event" && v["event"] == "conn.rejected_overload" {
                        found_event = true;
                    }
                }
            }
            if found_conn && found_event {
                break;
            }
        }

        // client を閉じて permit を解放し、drain を速める。
        drop(c1);
        drop(c2);
        let _ = stop_tx.send(true);
        let _ = server.await;
        let _ = std::fs::remove_file(&log);

        assert!(
            found_conn,
            "max_connections 上限拒否で接続ログ outcome=rejected が残るべき"
        );
        assert!(
            found_event,
            "max_connections 上限拒否で動作ログ conn.rejected_overload が出るべき"
        );

        // overload 拒否は `Opened` を伴わない `Finished` になる (`Opened` はフィルタ通過後
        // = spawn 後のみで、上限拒否は spawn 前に確定する)。server 停止後に buffered イベントを
        // drain し、拒否レコードの conn_id が Opened 集合に現れないことを固定する。
        use crate::tap::TapEvent;
        let mut opened_ids = Vec::new();
        let mut rejected = Vec::new();
        while let Ok(ev) = tap_rx.try_recv() {
            match ev {
                TapEvent::Opened { conn_id, .. } => opened_ids.push(conn_id),
                TapEvent::Finished(line) => {
                    let v: serde_json::Value = serde_json::from_str(&line).unwrap();
                    if v["outcome"] == "rejected" {
                        rejected.push(v["conn_id"].as_u64().unwrap());
                    }
                }
                // 宛先確定イベントはこの検証 (Opened/Finished の対応) の対象外。
                TapEvent::Dest { .. } => {}
            }
        }
        assert!(
            !rejected.is_empty(),
            "overload 拒否も tap の Finished として届くべき (全接続ログ行 = 1 Finished)"
        );
        for id in &rejected {
            assert!(
                !opened_ids.contains(id),
                "overload 拒否 conn_id={id} に Opened は出ないはず (opened={opened_ids:?})"
            );
        }
        // permit を保持した client1 側はフィルタ通過済みのため Opened が出ている。
        assert!(
            !opened_ids.is_empty(),
            "受理された接続には Opened が出るはず"
        );
    }
}
