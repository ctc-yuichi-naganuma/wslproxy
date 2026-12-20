// GUI サブシステムでビルドし、ダブルクリック起動でもコンソールウィンドウを生成しない
// (FR-A15)。bin crate ルート属性のため stdout/stderr は不可視になる前提で、診断はログ +
// トレイへ出す。非 Windows ではサブシステム属性を付けない。
#![cfg_attr(windows, windows_subsystem = "windows")]

//! GUI 常駐バイナリ `wslproxy.exe` (FR-A14/A15)。
//!
//! トレイ + プロキシを持つ常駐本体。ダブルクリック / スタートアップ登録の
//! 対象で、**無引数エントリが daemon 本体を兼ねる** (隠し `run-daemon` は撤去済み)。
//! 無引数 (ダブルクリック) なら全 None で FR-C4 探索順に委ね、コマンドラインでは
//! `--config` / `--wslconfig-path` / `--port` / `--listen-addr` / `--network-mode` /
//! `--allow-cidr` / `--log-dir` を `RunArgs::try_parse()` で受ける (FR-C3)。
//!
//! GUI サブシステムは stderr が無いため、トレイが立つ前の早期失敗 (引数パース失敗・
//! tokio runtime 初期化失敗・二重起動経路の `instance::acquire`) は既定ログパスへ
//! best-effort で 1 行残す (AC-36)。設定ファイルの解決・検証失敗は早期失敗ではなく、
//! トレイ起動後の Error 状態 + `last_error` + `config_error` ログで扱う (AC-18)。

#[cfg(windows)]
fn main() -> std::process::ExitCode {
    use clap::Parser;
    use std::process::ExitCode;
    use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;
    use wslproxy::cli::RunArgs;
    use wslproxy::{app, instance, logging, tray};

    // 早期診断: 既定の動作ログ (`%APPDATA%\wslproxy\events.jsonl`) へ best-effort で 1 行残す
    // ステートレス追記ヘルパ。出力先は `%APPDATA%` のみで決まり、`--config` / `--log-dir` の
    // パース結果に依存しないため、パース失敗時でも呼べる。`%APPDATA%` 未解決時は残せない。
    let early_log = |msg: &str| {
        if let Some(p) =
            logging::default_background_log_dir().map(|d| d.join(logging::EVENT_LOG_FILENAME))
        {
            let _ = logging::append_event_line(&p, "gui", msg);
        }
    };

    // 引数パース。GUI には stderr が無いため、`parse()` の process::exit によるサイレント
    // 終了を避け、`try_parse()` で受けてパース失敗だけは早期ログへ 1 行残す (AC-36)。
    let args = match RunArgs::try_parse() {
        Ok(a) => a,
        Err(e) => {
            use clap::error::ErrorKind;
            // clap は本文を stdout / stderr へ書くが、GUI サブシステムには届かない。無音で
            // 終わらせず、`バージョン情報` と同じダイアログ経路で提示する (AC-54)。
            // 常駐は開始しないので、モーダルを呼び出しスレッドでそのまま出して構わない。
            match e.kind() {
                ErrorKind::DisplayHelp | ErrorKind::DisplayHelpOnMissingArgumentOrSubcommand => {
                    tray::show_text_dialog("wslproxy - ヘルプ", &wslproxy::cli::help_body());
                    return ExitCode::SUCCESS;
                }
                ErrorKind::DisplayVersion => {
                    tray::show_text_dialog("wslproxy - バージョン情報", &tray::version_info_body());
                    return ExitCode::SUCCESS;
                }
                // 解析失敗 (不明なフラグ・値の型違い等) も同様に無音にしない。ログだけでは
                // ターミナルから打った利用者に届かず、「起動しない」としか見えないため
                // (FR-A12 / AC-36 の趣旨)。ダイアログには clap の理由をそのまま載せ、
                // 続けてヘルプ本文を出す。ログ 1 行は従来どおり残す (無音回避の保険)。
                _ => {
                    early_log(&format!("引数の解析に失敗したため終了します: {e}"));
                    tray::show_text_dialog(
                        "wslproxy - 引数エラー",
                        &format!("{e}\n\n{}", wslproxy::cli::help_body()),
                    );
                    return ExitCode::from(2);
                }
            }
        }
    };

    // 単一インスタンス保証 (FR-A7)。既に常駐していれば、**自分で**「既に起動済み」を提示して
    // 終了する (ADR-0015)。既存インスタンスへ通知は送らない (制御 IPC は撤去済み)。
    // ① (必須・無音回避の最終保険): 提示の成否に関わらず終了理由を早期ログへ 1 行残す。
    // ② 操作した本人のフォアグラウンドへダイアログを出す — 旧方式 (1st 側のトレイ通知) は
    //    気づかれにくく、通知が IPC 経由で race により届かないこともあった (AC-36)。
    let _guard = match instance::acquire() {
        instance::Acquire::Acquired { guard, degraded } => {
            // mutex を作れなかった場合はガード無しで続行するが、**二重起動を検出できない**
            // 状態なので必ず 1 行残す (AC-36)。ここを無音にすると、利用者から見て
            // 「なぜか 2 つ動いている」— listener が 2 つ上がり、同じ JSONL へ 2 プロセスが
            // 追記する — の原因に辿り着く手掛かりが一切なくなる。
            if let Some(code) = degraded {
                early_log(&format!(
                    "単一インスタンス mutex を作成できませんでした (GetLastError={code})。\
                     二重起動を検出できない状態のまま常駐を続けます"
                ));
            }
            guard
        }
        instance::Acquire::AlreadyRunning => {
            early_log("既に常駐プロセスが起動しているため終了します");
            tray::show_text_dialog(
                "wslproxy",
                "wslproxy は既に起動しています。\n\n\
                 開始 / 一時停止 / 再起動 / 終了 / 状態の確認は、\
                 タスクトレイのアイコンを右クリックして行ってください。",
            );
            return ExitCode::SUCCESS;
        }
    };

    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            early_log(&format!(
                "tokio runtime の初期化に失敗したため終了します: {e}"
            ));
            return ExitCode::FAILURE;
        }
    };

    // 現在の状態・直近エラー・切替保留・トレイ通知カウンタを UI スレッドと共有する
    // (FR-A10)。`error_signal` は Error 時のツールチップへ理由を出すため
    // (赤アイコンの自己診断)。`pending_signal` は auto 稼働中の切替保留の理由を
    // 「実行中 (切替待ち: …)」表示へ出すため。
    let state_signal = Arc::new(AtomicU8::new(0));
    let error_signal = Arc::new(Mutex::new(None));
    let pending_signal = Arc::new(Mutex::new(None));
    let degraded_count_signal = Arc::new(AtomicU64::new(0));
    let stopped_sinks_signal = Arc::new(AtomicU8::new(0));
    let stdout_fallback_signal = Arc::new(AtomicBool::new(false));
    let live_traffic_enabled_signal = Arc::new(AtomicBool::new(false));
    let tray_state = Arc::clone(&state_signal);
    let tray_error = Arc::clone(&error_signal);
    let tray_pending = Arc::clone(&pending_signal);
    let tray_degraded = Arc::clone(&degraded_count_signal);
    let tray_stopped = Arc::clone(&stopped_sinks_signal);
    let tray_stdout_fallback = Arc::clone(&stdout_fallback_signal);
    let tray_live_traffic_enabled = Arc::clone(&live_traffic_enabled_signal);

    // 設定解決前の暫定ログ基盤を作り、app ループと tray で同一 Arc を共有する
    // (restart 時は reconfigure で sink を貼り替えるため、保持者が stale にならない。FR-L)。
    // 構築失敗時は stdout フォールバック + エラー文言を app へ渡し `Error` 状態で扱う。
    let (logs, init_log_error) = app::initial_log_manager(&args);

    // セッション終了 (ログオフ / シャットダウン) の観測。専用スレッドの非表示ウィンドウで
    // WM_ENDSESSION を受け、`daemon.stopped` (reason 付き) を best-effort で残す。同一 Arc を
    // 共有するため restart の reconfigure 後も実効 sink へ書ける。
    wslproxy::endsession::spawn(std::sync::Arc::clone(&logs));

    runtime.block_on(async move {
        let (control_tx, control_rx) = app::control_channel();

        // タスクトレイ UI を起動。別スレッドの UI ループから制御要求を送る。runtime ハンドルも
        // 渡し、「状態」クリック時のワーカーが非 tokio の UI スレッドから Status 応答を async
        // タイムアウト付きで待てるようにする。`args.config` (起動時の `--config`) は
        // 「ログオン時に自動起動」トグルが HKCU Run 値へ焼き込む config として渡す (FR-A9 /
        // AC-45)。args は直後に app::run へ move されるため、ここで clone しておく。共有
        // `LogManager` も渡し、登録/解除/修復の記録を実効 event ログへ書けるようにする。
        tray::spawn(
            control_tx.clone(),
            tray_state,
            tray_error,
            tray_pending,
            tray_degraded,
            tray_stopped,
            tray_stdout_fallback,
            tray_live_traffic_enabled,
            tokio::runtime::Handle::current(),
            args.config.clone(),
            std::sync::Arc::clone(&logs),
        );

        // app 状態機械の常駐ループ (Stop まで)。設定解決前に開いた暫定ロガーを共有し、
        // 解決後に conn/event の実効パスへ reconfigure する (同一 Arc を貼り替える)。
        app::run(
            args,
            control_rx,
            state_signal,
            error_signal,
            pending_signal,
            degraded_count_signal,
            stopped_sinks_signal,
            stdout_fallback_signal,
            live_traffic_enabled_signal,
            logs,
            init_log_error,
        )
        .await;
    });

    // 残存タスク (live_traffic listener / SSE 接続等) があってもプロセス終了を無期限に待たせない。ランタイム破棄を
    // bounded に待ち、超過したら見切って終了する (プロセス終了で OS が資源を回収する)。
    runtime.shutdown_timeout(Duration::from_secs(2));

    ExitCode::SUCCESS
}

// 非 Windows は常駐非対応。サブシステム属性を付けないコンソールスタブにする。
#[cfg(not(windows))]
fn main() -> std::process::ExitCode {
    eprintln!(
        "[fatal] GUI 常駐モードは Windows でのみ利用できます \
         (開発用のフォアグラウンド実行は examples/smoke-run を使ってください)"
    );
    std::process::ExitCode::FAILURE
}
