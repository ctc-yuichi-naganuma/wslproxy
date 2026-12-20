//! タスクトレイ UI (FR-A9/A10/A35)。
//!
//! 右クリックメニュー (`開始` / `一時停止` / `再起動` / `終了`) から、プロセス内の制御
//! 経路 (`control_tx` → app 状態機械) へ要求を送る。状態は `state_signal` (共有 atomic)
//! から読み、ツールチップとメニューの enable/disable を更新する。
//! 制御項目とは別に、状態を変えない読み取り専用項目として `状態` (status 取得) と
//! `バージョン情報` (ビルド版数表示) を持つ。どちらも常時有効 (enable/disable しない)。
//!
//! GUI イベントループは tokio runtime とは別スレッドで回す (UI スレッドをブロックしない)。
//! 初期化に失敗してもプロキシ常駐は継続する (FR-A12)。

use crate::app::{AppState, Command, ControlRequest, Reply, StatusResponse};
use crate::logging::{EventFields, EventLogLevel, LogManager, StoppedSinks};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, oneshot};
use tray_icon::menu::{CheckMenuItem, Menu, MenuEvent, MenuItem, PredefinedMenuItem};

/// 「接続ログレポート」の spawn 失敗 / status 取得失敗 / 入力パス未確定をツールチップへ
/// 縮退表示しておく時間 (二重起動通知と同じ「一定時間ホールドする notice」枠, FR-R / FR-A12)。
const REPORT_NOTICE_HOLD: Duration = Duration::from_secs(6);

/// 「ログオン時に自動起動」トグルの HKCU 書込失敗 / 登録状態取得失敗をツールチップへ縮退表示
/// しておく時間 (接続ログレポート通知と同じホールド枠, FR-A9 / AC-45 / FR-A12)。失敗はダイアログを
/// 出さず notice + 動作ログへ縮退する (②不採用 / ADR-0008)。
const STARTUP_NOTICE_HOLD: Duration = Duration::from_secs(6);

/// 「ライブトラフィック」の status 取得失敗 / URL 不在 (無効・listener なし) / ブラウザ起動
/// 失敗をツールチップへ縮退表示しておく時間 (report と同じ notice 枠, FR-D7 / FR-A12)。
const LIVE_TRAFFIC_NOTICE_HOLD: Duration = Duration::from_secs(6);

/// 「状態」ダイアログの status 取得の上限待ち時間。daemon が生存していても即応答
/// できない窓 (例: `stop_epoch().await` で滞留中)
/// (5 秒) と整合させ、daemon が生存するが即応答しない (例: `stop_epoch().await` 滞留中) 場合の
/// 上限とする。通常は数 ms で応答する。
const STATUS_TIMEOUT: Duration = Duration::from_secs(5);

/// トレイ UI を別スレッドで起動する。失敗しても daemon は継続する。
/// `error_signal` は app からの `last_error` 共有。Error 時にツールチップへ理由を出す。
/// `pending_signal` は app からの切替保留 (auto 稼働中 pending) の理由共有。保留中は
/// `Running` のままツールチップへ「実行中 (切替待ち: …)」を併記し、バッジをツートーンにする
/// (FR-A10)。
/// `degraded_count_signal` は app からのログ劣化件数 (write+drop の合算)。>0 のとき「ログ劣化
/// 累積N件」を出す (ADR-0007)。`stopped_sinks_signal` は現在停止 sink の bitmask。!=0 で「ログ停止
/// あり」を点灯する (件数と別軸)。`stdout_fallback_signal` は app からの stdout 縮退フラグ。常駐で監査ログがファイルへ残せず
/// stdout (GUI では不可視) へ縮退した恒久 degraded を、件数とは別の専用文言で出す (FR-L7)。
/// `handle` は GUI バイナリの tokio runtime ハンドル。「状態」クリック時の短命ワーカーが、
/// 非 tokio の UI スレッドから `Command::Status` の応答を async タイムアウト付きで待つために
/// 使う。
/// `startup_config` は常駐プロセスの起動時 `--config` (`args.config`)。「ログオン時に自動起動」
/// トグルが HKCU Run 値へ焼き込む `--config` に使う (FR-A9 / AC-45)。焼き込むのは
/// 呼び出し時の `--config` を焼くのに対し、トレイは起動時 config を焼くため両者は食い違いうる。
/// `logs` は daemon と共有する `LogManager` (reconfigure で同一 Arc のまま sink が貼り替わる)。
/// 登録/解除/修復の成功記録 `startup.enabled`/`startup.disabled` を、既定ディレクトリではなく
/// **実効の event ログ** (custom `log_dir` を含む) へ書くために使う。
/// `live_traffic_enabled_signal` は config `live_traffic = true` のときだけ「ライブトラフィック」を
/// メニューに出すために使う (FR-D7)。
#[allow(clippy::too_many_arguments)]
pub fn spawn(
    control_tx: mpsc::Sender<ControlRequest>,
    state_signal: Arc<AtomicU8>,
    error_signal: Arc<Mutex<Option<String>>>,
    pending_signal: Arc<Mutex<Option<String>>>,
    degraded_count_signal: Arc<AtomicU64>,
    stopped_sinks_signal: Arc<AtomicU8>,
    stdout_fallback_signal: Arc<AtomicBool>,
    live_traffic_enabled_signal: Arc<AtomicBool>,
    handle: tokio::runtime::Handle,
    startup_config: Option<PathBuf>,
    logs: Arc<LogManager>,
) {
    let _ = spawn_worker("tray-ui", move || {
        if let Err(e) = run_tray(
            control_tx,
            state_signal,
            error_signal,
            pending_signal,
            degraded_count_signal,
            stopped_sinks_signal,
            stdout_fallback_signal,
            live_traffic_enabled_signal,
            handle,
            startup_config,
            logs,
        ) {
            // GUI バイナリは stdout/stderr が不可視 (FR-A15)。eprintln! では診断が
            // 消えるため、早期失敗と同じく既定の動作ログ (events.jsonl) へ best-effort で
            // 残す (AC-36)。
            if let Some(p) = crate::logging::default_background_log_dir()
                .map(|d| d.join(crate::logging::EVENT_LOG_FILENAME))
            {
                let _ = crate::logging::append_event_line(
                    &p,
                    "tray.init_failed",
                    &format!("タスクトレイの初期化に失敗しました: {e} (常駐は継続)"),
                );
            }
        }
    });
}

/// 短命ワーカースレッドの起動口。tao の UI イベントループは 1 本しかないため、
/// ダイアログのモーダル・status 応答待ち・レジストリ書込のようにブロックしうる処理は
/// すべてここから別スレッドへ出す。`JoinHandle` は全呼び出し側が detach するので返さない。
///
/// **spawn 失敗時の縮退は呼び出し側に残す** (`io::Result` のまま返す)。失敗を helper 内で
/// 握り潰すと、in-flight フラグを巻き戻さないと項目が恒久的に無効化される
/// `spawn_startup_worker` / `spawn_repair_worker` の復旧が書けなくなる。
fn spawn_worker<F>(name: &str, body: F) -> std::io::Result<()>
where
    F: FnOnce() + Send + 'static,
{
    std::thread::Builder::new()
        .name(name.to_string())
        .spawn(body)
        .map(|_| ())
}

/// 埋め込みブランドアイコン (assets/wslproxy.ico)。トレイ表示とバッジ合成の基底にする。
/// build.rs が同じ .ico を exe アイコンにも埋め込む (両者は独立)。
const BRAND_ICO: &[u8] = include_bytes!("../assets/wslproxy.ico");

/// トレイ表示の基底解像度。.ico の 32x32 エントリを採用する (低 DPI は Windows が縮小)。
const TRAY_ICON_SIZE: u32 = 32;

/// 埋め込みブランドアイコンを `size` に最も近いエントリで RGBA へデコードする。
/// 失敗時は呼び出し側が単色フォールバックへ縮退する (FR-A12)。
fn decode_brand(size: u32) -> Result<(Vec<u8>, u32, u32), String> {
    let dir = ico::IconDir::read(std::io::Cursor::new(BRAND_ICO)).map_err(|e| e.to_string())?;
    let entry = dir
        .entries()
        .iter()
        .min_by_key(|e| (e.width() as i64 - size as i64).abs())
        .ok_or_else(|| "ico にエントリがありません".to_string())?;
    let img = entry.decode().map_err(|e| e.to_string())?;
    Ok((img.rgba_data().to_vec(), img.width(), img.height()))
}

/// バッジ半径の短辺比。縮小表示でも状態色が潰れない下限として選んだ値。
const BADGE_RADIUS_RATIO: f32 = 0.28;
/// バッジのふち幅の半径比。ふちは太め (基底アイコンとの分離を優先)。
const BADGE_BORDER_RATIO: f32 = 0.20;

/// バッジの半径 (px)。短辺基準。
fn badge_radius(w: u32, h: u32) -> i32 {
    (w.min(h) as f32 * BADGE_RADIUS_RATIO).round() as i32
}

/// バッジのふち幅 (px)。半径基準で、最低 1px は確保する。
fn badge_border(radius: i32) -> i32 {
    ((radius as f32) * BADGE_BORDER_RATIO).round().max(1.0) as i32
}

/// バッジ中心 (px)。右下隅へ寄せ、外周にほぼ接する位置。
/// **テストもこの関数から中心を得る** — 幾何をテスト側で再計算すると、係数を変えても
/// テストが同じ式で追随して配置の回帰を検出できなくなる。
fn badge_center(w: u32, h: u32) -> (i32, i32) {
    let r = badge_radius(w, h);
    (w as i32 - r, h as i32 - r)
}

/// ブランドアイコン (RGBA, w×h) の右下に状態色の丸バッジを合成する (FR-A10)。
/// バッジは状態色の塗り + 状態色を明るくした同系色のふちを、外縁と塗り/ふち境界を
/// アンチエイリアスして合成し、縮小表示でも一目で状態が分かるようにする。
/// `second` があるときは縦割りツートーン (左=`rgb` / 右=`second`) で塗り、切替保留
/// (Running + 出現待ち) を一目で判別できるようにする。
fn composite_badge(base: &[u8], w: u32, h: u32, rgb: [u8; 3], second: Option<[u8; 3]>) -> Vec<u8> {
    let mut out = base.to_vec();
    let r = badge_radius(w, h);
    let border = badge_border(r);
    let (cx, cy) = badge_center(w, h);
    let (cx, cy) = (cx as f32, cy as f32);
    let rf = r as f32;
    let inner = (r - border) as f32;
    for y in 0..h as i32 {
        for x in 0..w as i32 {
            let dx = x as f32 - cx;
            let dy = y as f32 - cy;
            let df = (dx * dx + dy * dy).sqrt();
            // 外縁 1px をアンチエイリアスした被覆率 (0=バッジ外, 1=完全に内側)。
            let coverage = (rf + 0.5 - df).clamp(0.0, 1.0);
            if coverage <= 0.0 {
                continue;
            }
            // 内側=状態色 / 外側=ふち を 1px 幅で滑らかに混ぜる。ふちは白ではなく
            // 状態色を明るくした同系色 (255 方向へ 40%) で、視認性を保ちつつ馴染ませる。
            let bt = (df - inner + 0.5).clamp(0.0, 1.0);
            let fill = match second {
                Some(s) if dx >= 0.0 => s,
                _ => rgb,
            };
            let light = |c: u8| c as f32 + (255.0 - c as f32) * 0.4;
            let col = [
                fill[0] as f32 * (1.0 - bt) + light(fill[0]) * bt,
                fill[1] as f32 * (1.0 - bt) + light(fill[1]) * bt,
                fill[2] as f32 * (1.0 - bt) + light(fill[2]) * bt,
            ];
            // ベース (ブランドアイコン) へ被覆率をアルファとしてオーバー合成し、端のにじみを防ぐ。
            let idx = ((y as u32 * w + x as u32) * 4) as usize;
            let base_a = out[idx + 3] as f32 / 255.0;
            let oa = coverage + base_a * (1.0 - coverage);
            let blend = |top: f32, base_c: u8| -> u8 {
                if oa <= 0.0 {
                    return 0;
                }
                let v = (top * coverage + base_c as f32 * base_a * (1.0 - coverage)) / oa;
                v.round().clamp(0.0, 255.0) as u8
            };
            out[idx] = blend(col[0], out[idx]);
            out[idx + 1] = blend(col[1], out[idx + 1]);
            out[idx + 2] = blend(col[2], out[idx + 2]);
            out[idx + 3] = (oa * 255.0).round().clamp(0.0, 255.0) as u8;
        }
    }
    out
}

/// ブランドアイコンを読めない場合の単色フォールバック (状態色で塗り分け, FR-A12)。
/// `second` があるときは縦割りツートーン (左=`rgb` / 右=`second`) で塗る。
fn solid_icon(rgb: [u8; 3], second: Option<[u8; 3]>) -> Result<tray_icon::Icon, String> {
    let (w, h) = (TRAY_ICON_SIZE, TRAY_ICON_SIZE);
    let mut rgba = Vec::with_capacity((w * h * 4) as usize);
    for y in 0..h {
        for x in 0..w {
            // 外周 2px は濃いふち。
            let border = x < 2 || y < 2 || x >= w - 2 || y >= h - 2;
            if border {
                rgba.extend_from_slice(&[20, 20, 20, 255]);
            } else {
                let fill = match second {
                    Some(s) if x >= w / 2 => s,
                    _ => rgb,
                };
                rgba.extend_from_slice(&[fill[0], fill[1], fill[2], 255]);
            }
        }
    }
    tray_icon::Icon::from_rgba(rgba, w, h).map_err(|e| e.to_string())
}

/// 状態に応じたトレイアイコンを作る。ブランドアイコン + 状態色バッジが基本で、
/// `brand` が None (デコード失敗) のときは単色アイコンへ縮退する (FR-A12)。
/// `pending` (切替保留) のときは Running を維持したまま、バッジを実行中 (緑) と
/// 待機中 (水色) のツートーンにして貼り替え保留中であることを示す (FR-A10)。
fn make_icon(
    brand: &Option<(Vec<u8>, u32, u32)>,
    state: AppState,
    pending: bool,
) -> Result<tray_icon::Icon, String> {
    let rgb = state_color(state);
    let second = (pending && state == AppState::Running).then(|| state_color(AppState::Waiting));
    match brand {
        Some((base, w, h)) => {
            let rgba = composite_badge(base, *w, *h, rgb, second);
            tray_icon::Icon::from_rgba(rgba, *w, *h).map_err(|e| e.to_string())
        }
        None => solid_icon(rgb, second),
    }
}

/// 状態に対応するアイコン色。
fn state_color(state: AppState) -> [u8; 3] {
    match state {
        AppState::Running => [40, 160, 70],                          // 緑
        AppState::Waiting => [80, 180, 200],                         // 水色 (出現待ち)
        AppState::Paused => [200, 160, 40],                          // 黄
        AppState::Starting | AppState::Restarting => [60, 120, 200], // 青
        AppState::Error => [200, 60, 60],                            // 赤
        AppState::Stopping => [120, 120, 120],                       // 灰
    }
}

/// タスクトレイのメニューと、その UI スレッドから操作する項目をまとめたもの。
///
/// Windows のネイティブメニューは、項目のテキスト変更や削除だけでは一度広がった幅を
/// 再計算しないことがある。診断項目の出入り時にメニュー全体を新しい HMENU として作り直し、
/// `TrayIcon::set_menu` で差し替えることで、現在表示する項目に合わせた幅を毎回使わせる。
struct TrayMenu {
    menu: Menu,
    item_start: MenuItem,
    item_pause: MenuItem,
    item_restart: MenuItem,
    item_stop: MenuItem,
    item_startup: CheckMenuItem,
    item_repair: MenuItem,
}

impl TrayMenu {
    fn new(startup_diag: &StartupDiag, live_traffic_enabled: bool) -> Result<Self, String> {
        let menu = Menu::new();
        let item_status = MenuItem::with_id("status", "状態", true, None);
        let item_report = MenuItem::with_id("report", "接続ログレポート", true, None);
        // 「ライブトラフィック」導線 (FR-D7) は `状態` の直下に置く。live_traffic は既定 ON
        // のため通常は表示し、opt-out (`live_traffic = false`) のときだけメニューから外す。
        let item_live_traffic = MenuItem::with_id("live_traffic", "ライブトラフィック", true, None);
        let separator = PredefinedMenuItem::separator();
        let item_start = MenuItem::with_id("start", "開始", true, None);
        let item_pause = MenuItem::with_id("pause", "一時停止", true, None);
        let item_restart = MenuItem::with_id("restart", "再起動", true, None);
        let item_startup = CheckMenuItem::with_id(
            "startup",
            "ログオン時に自動起動",
            true,
            startup_diag.registered,
            None,
        );
        let item_repair = MenuItem::with_id(
            "startup_repair",
            startup_repair_text(startup_diag),
            true,
            None,
        );
        let separator2 = PredefinedMenuItem::separator();
        let item_about = MenuItem::with_id("about", "バージョン情報", true, None);
        let item_stop = MenuItem::with_id("stop", "終了", true, None);

        menu.append(&item_status).map_err(|e| e.to_string())?;
        if live_traffic_enabled {
            menu.append(&item_live_traffic).map_err(|e| e.to_string())?;
        }
        menu.append(&item_report).map_err(|e| e.to_string())?;
        menu.append(&separator).map_err(|e| e.to_string())?;
        menu.append(&item_start).map_err(|e| e.to_string())?;
        menu.append(&item_pause).map_err(|e| e.to_string())?;
        menu.append(&item_restart).map_err(|e| e.to_string())?;
        menu.append(&separator2).map_err(|e| e.to_string())?;
        menu.append(&item_startup).map_err(|e| e.to_string())?;
        if startup_diag.needs_path_update() {
            menu.insert(&item_repair, repair_menu_pos(live_traffic_enabled))
                .map_err(|e| e.to_string())?;
        }
        menu.append(&item_about).map_err(|e| e.to_string())?;
        menu.append(&item_stop).map_err(|e| e.to_string())?;

        Ok(Self {
            menu,
            item_start,
            item_pause,
            item_restart,
            item_stop,
            item_startup,
            item_repair,
        })
    }

    fn apply_enabled(&self, state: AppState) {
        apply_menu_enabled(
            state,
            &self.item_start,
            &self.item_pause,
            &self.item_restart,
            &self.item_stop,
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn run_tray(
    control_tx: mpsc::Sender<ControlRequest>,
    state_signal: Arc<AtomicU8>,
    error_signal: Arc<Mutex<Option<String>>>,
    pending_signal: Arc<Mutex<Option<String>>>,
    degraded_count_signal: Arc<AtomicU64>,
    stopped_sinks_signal: Arc<AtomicU8>,
    stdout_fallback_signal: Arc<AtomicBool>,
    live_traffic_enabled_signal: Arc<AtomicBool>,
    handle: tokio::runtime::Handle,
    startup_config: Option<PathBuf>,
    logs: Arc<LogManager>,
) -> Result<(), String> {
    use tao::event_loop::{ControlFlow, EventLoopBuilder};
    use tao::platform::windows::EventLoopBuilderExtWindows;
    use tray_icon::TrayIconBuilder;
    // 登録診断は起動時に一度読み、以後 worker 完了時に再検査する。Run キーを開けない場合は
    // unchecked + notice へ縮退する (不定にしない)。
    let initial_registration =
        crate::startup::check_registration(std::env::current_exe().ok().as_deref());
    let mut startup_diag = initial_registration
        .as_ref()
        .ok()
        .map(StartupDiag::of)
        .unwrap_or_default();
    let mut live_traffic_in_menu = live_traffic_enabled_signal.load(Ordering::Relaxed);
    let mut tray_menu = TrayMenu::new(&startup_diag, live_traffic_in_menu)?;

    // ブランドアイコンは一度だけデコードし、以降は状態色バッジだけ合成し直す。
    // デコード失敗 (None) でも単色アイコンへ縮退してトレイ常駐は維持する (FR-A12)。
    let brand = decode_brand(TRAY_ICON_SIZE).ok();

    let mut last_state = AppState::from_u8(state_signal.load(Ordering::Relaxed));
    let initial_pending = shared_text(&pending_signal);
    let mut last_pending = initial_pending.is_some();
    let mut last_tooltip = tooltip(
        last_state,
        shared_text(&error_signal).as_deref(),
        initial_pending.as_deref(),
        degraded_count_signal.load(Ordering::Relaxed),
        StoppedSinks::from_bits(stopped_sinks_signal.load(Ordering::Relaxed)),
        stdout_fallback_signal.load(Ordering::Relaxed),
        startup_warn(&startup_diag),
    );
    let tray = TrayIconBuilder::new()
        .with_menu(Box::new(tray_menu.menu.clone()))
        .with_tooltip(last_tooltip.clone())
        .with_icon(make_icon(&brand, last_state, last_pending)?)
        .build()
        .map_err(|e| e.to_string())?;

    tray_menu.apply_enabled(last_state);

    // 二重起動通知。tray-icon 0.19 は balloon 非対応のため、ツールチップを
    // 一定時間だけ「既に起動済み」表示へ縮退する (ログは app 側で残す, AC-36)。

    // 「接続ログレポート」の失敗通知 (FR-R)。report worker が spawn 失敗 / status 取得失敗 /
    // 入力パス未確定をこの共有スロットへ書き、UI ループがポーリングで拾って一定時間
    // ツールチップへ縮退表示する (二重起動通知と同じホールド枠)。worker は別スレッドのため
    // 共有 Mutex で受け渡す。
    let report_notice = Arc::new(Mutex::new(None::<String>));
    let mut report_notice_msg: Option<String> = None;
    let mut report_notice_until: Option<Instant> = None;

    // 「ライブトラフィック」の失敗通知 (FR-D7)。report と同じ「一定時間ホールドする notice」
    // 枠で、status 取得失敗 / URL 不在 (live_traffic 無効・listener なし) / ブラウザ起動失敗を
    // ツールチップへ縮退表示する。
    let live_traffic_notice = Arc::new(Mutex::new(None::<String>));
    let mut live_traffic_notice_msg: Option<String> = None;
    let mut live_traffic_notice_until: Option<Instant> = None;

    // 「ログオン時に自動起動」トグルの worker→UI 往復 (FR-A9 / AC-45)。CheckMenuItem は !Send の
    // ため、HKCU 書込は短命ワーカーで行い、チェック反映だけを UI スレッドへ戻す。
    //   - `startup_inflight`: 再入抑止フラグ。トグル処理中の連打 (ダブルクリック) で、表示中
    //     チェック状態から導くトグル方向がずれるのを防ぐ。
    //   - `startup_check`: worker が確定したチェック状態を UI へ渡すワンショット (0=保留なし /
    //     1=checked / 2=unchecked)。UI ループが拾って set_checked し、0 へ戻す。
    //   - `startup_notice`: 失敗理由スロット (report_notice と同型。ツールチップ縮退 + 動作ログ)。
    let startup_inflight = Arc::new(AtomicBool::new(false));
    let startup_check = Arc::new(AtomicU8::new(0));
    let startup_notice = Arc::new(Mutex::new(None::<String>));
    let mut startup_notice_msg: Option<String> = None;
    let mut startup_notice_until: Option<Instant> = None;
    // worker の診断とチェック結果は別スロットで届くため、チェック結果を UI が受信するまで
    // メニューの操作を抑止する。これをポーリング間で保持し、診断が後着する場合も扱う。
    let mut startup_check_pending = false;
    // worker が再検査した登録診断を UI へ渡すワンショットスロット。UI ループが拾って
    // 項目テキスト・修復項目の挿入/除去・常設ツールチップ注意を反映する (StartupDiag は
    // Send だが CheckMenuItem / Menu が !Send のため反映は UI スレッドで行う)。
    let startup_diag_slot = Arc::new(Mutex::new(None::<StartupDiag>));
    // 起動時の登録状態取得に失敗した場合は unchecked のまま notice + ログへ理由を残す (不定に
    // しない)。最初の UI ループでスロットを拾い、ツールチップへ縮退表示する。
    if let Err(e) = &initial_registration {
        set_startup_notice(&startup_notice, &format!("登録状態を取得できません: {e}"));
    }

    // メニュークリックを **user event としてループへ叩き込む**。tray-icon / muda は
    // メニューイベントを tao とは別チャネルで配送するため、`MenuEvent::receiver()` を周期
    // ドレインするだけでは tao が起きる保証が無く、クリックから処理まで最大 400ms
    // (平均 200ms) 遅れていた。`send_event` は対象ウィンドウへポストしてループを即時に
    // 起こすので、クリックの体感遅延が消える。状態反映は下の周期起床のままでよい。
    //
    // muda は handler を設定すると `MenuEvent::receiver()` へ配送しなくなる (経路は二択)
    // ため、ドレインは残さずハンドラ側へ一本化する。handler はプロセスグローバルで、
    // `tray::spawn` は常駐プロセスで 1 回しか呼ばれない前提。
    let event_loop = EventLoopBuilder::<MenuEvent>::with_user_event()
        .with_any_thread(true)
        .build();
    let proxy = event_loop.create_proxy();
    MenuEvent::set_event_handler(Some(move |ev: MenuEvent| {
        // 送信失敗 = ループが既に終了している (`終了` 後のシャットダウン中)。その時点で
        // 処理する相手がいないので握りつぶす。
        let _ = proxy.send_event(ev);
    }));

    // 反復 1 回ぶんのパニック境界。
    //
    // **トレイはプロセス唯一の制御面**である (CLI 撤去 ADR-0014 / 制御 IPC
    // 撤去 ADR-0015)。ここでパニックがスレッドの外へ抜けると、利用者には「トレイアイコンが
    // 消えた」だけが見え、daemon は走り続けたまま **停止手段が Task Manager しか無くなる**。
    // しかも tao のイベントループは Windows のメッセージループ (FFI) を跨ぐため、捕まえずに
    // unwind させると abort になり得る。捕まえて 1 回ぶんを捨て、次の反復から続ける。
    //
    // 反復の中身は「状態を読んでアイコン・ツールチップ・メニューへ反映する」だけで、
    // 途中で捨てても壊れる状態を持たない (次の反復が現在値から作り直す)。
    let mut panics: u64 = 0;
    event_loop.run(move |event, _target, control_flow| {
        // 周期的に起きて状態を反映する。メニュークリックは UserEvent で即時に届く。
        *control_flow = ControlFlow::WaitUntil(Instant::now() + Duration::from_millis(400));

        let iteration = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {

        // メニュークリック → 制御要求。
        if let tao::event::Event::UserEvent(ev) = &event {
            match ev.id.as_ref() {
                // 状態: 読み取り専用。短命ワーカーで status を取得しダイアログ表示する。
                // UI ループとモーダルダイアログを分離するため別スレッドへ委譲する。
                "status" => spawn_status_worker(control_tx.clone(), handle.clone()),
                // 接続ログレポート: 読み取り専用。短命ワーカーで status から live_traffic URL を
                // 取得し、パスを /report へ差し替えて既定ブラウザで開く (FR-R6 / ADR-0013。
                // 子プロセスは起動しない)。失敗・URL 不在は notice/ログへ。
                "report" => spawn_view_worker(
                    BrowserView::Report,
                    control_tx.clone(),
                    handle.clone(),
                    report_notice.clone(),
                ),
                // ライブトラフィック: 読み取り専用。短命ワーカーで status から URL を取得し、
                // 既定ブラウザで開く (FR-D7)。失敗・無効は notice/ログへ。
                "live_traffic" => spawn_view_worker(
                    BrowserView::Live,
                    control_tx.clone(),
                    handle.clone(),
                    live_traffic_notice.clone(),
                ),
                // バージョン情報: 読み取り専用。async も不要なローカル表示だが、
                // MessageBox がモーダルで呼び出しスレッドを塞ぐため、status と同様に短命
                // ワーカースレッドへ逃がして tao イベントループをブロックしない。
                "about" => spawn_about_worker(),
                // ログオン時に自動起動: HKCU Run 登録のトグル (FR-A9 / AC-45)。muda は Check 項目の
                // クリックで MenuEvent 発火前にチェック状態を自動反転する (muda menu_selected) ため、
                // ここで読む `is_checked()` は既にユーザ所望の新状態を指す。これをそのまま登録目標
                // (target) に使う (反転すると二重反転になり、登録済みをクリックしても解除されない)。
                // 再入中 (in-flight) は無視し、UI 反映前の連打で方向がずれるのを防ぐ。処理中は項目を
                // 無効化し、worker 完了時に UI ループが再有効化する (失敗時は worker が実レジストリ状態を
                // 読み直して muda の楽観的反転を補正する)。HKCU 書込は短命ワーカーへ逃がす
                // (CheckMenuItem は !Send)。
                "startup" => {
                    if !startup_inflight.swap(true, Ordering::SeqCst) {
                        startup_check_pending = true;
                        let target = tray_menu.item_startup.is_checked();
                        tray_menu.item_startup.set_enabled(false);
                        tray_menu.item_repair.set_enabled(false);
                        spawn_startup_worker(
                            target,
                            startup_config.clone(),
                            startup_inflight.clone(),
                            startup_check.clone(),
                            startup_notice.clone(),
                            startup_diag_slot.clone(),
                            logs.clone(),
                        );
                    }
                }
                // 自動起動のパス更新: 登録先 exe の不在・相違時だけ表示される導線。
                // 明示クリック時のみ `startup::enable()` の冪等上書きで Run 値を現行 exe へ更新
                // する (レジストリの自動更新はしない)。トグルと同じ in-flight で再入を弾き、
                // HKCU 書込は短命ワーカーへ逃がす。
                "startup_repair" => {
                    if !startup_inflight.swap(true, Ordering::SeqCst) {
                        startup_check_pending = true;
                        tray_menu.item_startup.set_enabled(false);
                        tray_menu.item_repair.set_enabled(false);
                        spawn_repair_worker(
                            startup_config.clone(),
                            startup_inflight.clone(),
                            startup_check.clone(),
                            startup_notice.clone(),
                            startup_diag_slot.clone(),
                            logs.clone(),
                        );
                    }
                }
                "start" => send_control(&control_tx, Command::Start),
                "pause" => send_control(&control_tx, Command::Pause),
                "restart" => send_control(&control_tx, Command::Restart),
                "stop" => send_control(&control_tx, Command::Stop),
                _ => {}
            }
        }
        // 接続ログレポートの失敗通知をポーリングで拾う (report worker が書いた共有スロット)。
        if let Some(msg) = lock_slot(&report_notice).take() {
            report_notice_msg = Some(msg);
            report_notice_until = Some(Instant::now() + REPORT_NOTICE_HOLD);
        }

        // ライブトラフィックの失敗通知をポーリングで拾う (report と同じ枠, FR-D7)。
        if let Some(msg) = lock_slot(&live_traffic_notice).take() {
            live_traffic_notice_msg = Some(msg);
            live_traffic_notice_until = Some(Instant::now() + LIVE_TRAFFIC_NOTICE_HOLD);
        }

        // スタートアップ登録トグル/修復の worker 結果をポーリングで拾う。worker が確定した
        // チェック状態を UI スレッドで反映し (CheckMenuItem は !Send)、処理中に無効化した項目を
        // 再有効化する。失敗理由スロットも拾い、一定時間ツールチップへ縮退表示する (report と
        // 同じ枠)。
        if let Some(checked) = decode_check(startup_check.swap(0, Ordering::SeqCst)) {
            startup_check_pending = false;
            tray_menu.item_startup.set_checked(checked);
            tray_menu.item_startup.set_enabled(true);
            tray_menu.item_repair.set_enabled(true);
        }
        // worker が再検査した登録診断と live_traffic の表示切替を反映する。診断項目の
        // 出入りでネイティブメニューの幅を確実に再計算させるため、Menu::insert/remove ではなく
        // メニュー全体を新規作成して TrayIcon::set_menu で差し替える。
        let mut rebuild_menu = false;
        if let Some(diag) = lock_slot(&startup_diag_slot).take()
            && diag != startup_diag
        {
            startup_diag = diag;
            rebuild_menu = true;
        }
        let live_traffic_enabled = live_traffic_enabled_signal.load(Ordering::Relaxed);
        if live_traffic_enabled != live_traffic_in_menu {
            live_traffic_in_menu = live_traffic_enabled;
            rebuild_menu = true;
        }
        if rebuild_menu {
            let checked = tray_menu.item_startup.is_checked();
            if let Ok(new_menu) = TrayMenu::new(&startup_diag, live_traffic_in_menu) {
                new_menu.item_startup.set_checked(checked);
                // worker は診断を先に publish するため、診断だけ先に届く窓がある。チェック結果を
                // 受信するまで新メニューを無効にし、古いチェック値での操作を防ぐ。
                if startup_menu_should_be_disabled(
                    startup_inflight.load(Ordering::SeqCst),
                    startup_check_pending,
                ) {
                    new_menu.item_startup.set_enabled(false);
                    new_menu.item_repair.set_enabled(false);
                }
                new_menu.apply_enabled(last_state);
                tray.set_menu(Some(Box::new(new_menu.menu.clone())));
                tray_menu = new_menu;
            }
        }
        if let Some(msg) = lock_slot(&startup_notice).take() {
            startup_notice_msg = Some(msg);
            startup_notice_until = Some(Instant::now() + STARTUP_NOTICE_HOLD);
        }

        // 状態変化と切替保留の出入りはアイコン / メニューへ反映 (アイコンはブランド +
        // 状態色バッジ。保留中は緑/水色ツートーン, FR-A10)。
        let state = AppState::from_u8(state_signal.load(Ordering::Relaxed));
        let pending = shared_text(&pending_signal);
        if state != last_state || pending.is_some() != last_pending {
            last_pending = pending.is_some();
            if let Ok(icon) = make_icon(&brand, state, last_pending) {
                let _ = tray.set_icon(Some(icon));
            }
        }
        if state != last_state {
            last_state = state;
            tray_menu.apply_enabled(state);
        }

        // ツールチップは「接続ログレポート/二重起動の通知中は専用メッセージ、それ以外は状態ラベル
        // (Error 時は理由、切替保留中は保留理由を付す)」。変化したときだけ set_tooltip して
        // 無駄な更新を避ける。期限切れの notice はクリアする。
        let now = Instant::now();
        if report_notice_until.is_some_and(|u| now >= u) {
            report_notice_until = None;
            report_notice_msg = None;
        }
        if live_traffic_notice_until.is_some_and(|u| now >= u) {
            live_traffic_notice_until = None;
            live_traffic_notice_msg = None;
        }
        if startup_notice_until.is_some_and(|u| now >= u) {
            startup_notice_until = None;
            startup_notice_msg = None;
        }
        // 優先度: 接続ログレポート通知 → ライブトラフィック通知 → スタートアップ登録通知 (いずれも
        // 直近のユーザ操作の結果) → 二重起動通知 → 通常状態。
        let desired = if report_notice_until.is_some() {
            report_tooltip(state, report_notice_msg.as_deref().unwrap_or(""))
        } else if live_traffic_notice_until.is_some() {
            live_traffic_tooltip(state, live_traffic_notice_msg.as_deref().unwrap_or(""))
        } else if startup_notice_until.is_some() {
            startup_tooltip(state, startup_notice_msg.as_deref().unwrap_or(""))
        } else {
            tooltip(
                state,
                shared_text(&error_signal).as_deref(),
                pending.as_deref(),
                degraded_count_signal.load(Ordering::Relaxed),
                StoppedSinks::from_bits(stopped_sinks_signal.load(Ordering::Relaxed)),
                stdout_fallback_signal.load(Ordering::Relaxed),
                startup_warn(&startup_diag),
            )
        };
        if desired != last_tooltip {
            last_tooltip = desired.clone();
            let _ = tray.set_tooltip(Some(desired));
        }
        }));

        if iteration.is_err() {
            panics += 1;
            // 初回は必ず残す。以後は 150 回ごと (400ms 周期 = 約 1 分に 1 行) に留める —
            // 毎反復で失敗し続ける状態のとき、events.jsonl を 400ms ごとに埋めないため。
            if panics == 1 || panics.is_multiple_of(150) {
                logs.event(
                    EventLogLevel::Info,
                    false,
                    "tray.iteration_panicked",
                    None,
                    &format!(
                        "タスクトレイの更新でパニックが発生しました (累計 {panics} 回)。                         トレイは動作を継続します"
                    ),
                    EventFields::default(),
                );
            }
        }
    });
}

/// 制御コマンドを fire-and-forget で送る (応答受信端は捨て、UI をブロックしない)。
fn send_control(control_tx: &mpsc::Sender<ControlRequest>, command: Command) {
    let (reply, _rx) = oneshot::channel();
    let _ = control_tx.try_send(ControlRequest { command, reply });
}

/// 「状態」クリックで短命ワーカースレッドを起動する。tao イベントループとダイアログの
/// モーダルで UI ループを塞がないよう、status 取得 → 整形 → ダイアログ表示を別スレッドで行う。
/// 多重起動は許容 (各 worker は try_send + 受信タイムアウトで上限化され積み上がらない)。
fn spawn_status_worker(control_tx: mpsc::Sender<ControlRequest>, handle: tokio::runtime::Handle) {
    let _ = spawn_worker("tray-status", move || status_worker(control_tx, handle));
}

/// status を取得しダイアログ表示する。送信は `try_send` (非ブロッキング)、受信は
/// runtime `Handle` 上で `timeout(reply_rx)` (async 待ち)。いずれの失敗・タイムアウトでも
/// 無音にせずダイアログを出す (FR-A12)。
fn status_worker(control_tx: mpsc::Sender<ControlRequest>, handle: tokio::runtime::Handle) {
    let (reply_tx, reply_rx) = oneshot::channel();
    let req = ControlRequest {
        command: Command::Status,
        reply: reply_tx,
    };
    // 送信は非ブロッキング。制御ループが stop_epoch().await で滞留 + 連打でバッファ満杯でも
    // 永久ブロックしない (blocking_send 回避)。
    match control_tx.try_send(req) {
        Ok(()) => {}
        Err(mpsc::error::TrySendError::Full(_)) => {
            show_error_dialog("処理中のため状態を取得できませんでした");
            return;
        }
        Err(mpsc::error::TrySendError::Closed(_)) => {
            show_error_dialog("状態を取得できませんでした");
            return;
        }
    }
    // 受信は async タイムアウト。タイムアウト時は future ごと drop されて reply_rx も即解放され、
    // 残留スレッドが発生しない (内側 blocking_recv スレッドを作る方式だと残る)。
    let received =
        handle.block_on(async move { tokio::time::timeout(STATUS_TIMEOUT, reply_rx).await });
    match received {
        Ok(Ok(Reply::Status(s))) => show_status_report(&s),
        // daemon が Status に Status 以外を返すことはないが、無音にしない。
        Ok(Ok(_)) => show_error_dialog("状態を取得できませんでした (想定外の応答)"),
        // sender drop = daemon 停止中。
        Ok(Err(_)) => show_error_dialog("状態を取得できませんでした"),
        // 応答なし: 生存するが即応答しない異常時の上限 (stop_epoch().await 中など)。
        Err(_) => show_error_dialog("状態の取得がタイムアウトしました (応答なし)"),
    }
}

/// トレイから既定ブラウザで開く読み取り専用ビュー (ADR-0013)。
///
/// 「ライブトラフィック」と「接続ログレポート」は **status から live_traffic URL を取り、
/// 既定ブラウザで開く**という同一経路で、違うのは開くパス (`/live` か `/report`) と、失敗を出す
/// notice スロット・動作ログのイベント名・文言だけ。静的生成の撤去でレポートが子プロセス
/// 起動をやめ両者が同じ形になったため、1 つの worker へ寄せている。
#[derive(Clone, Copy)]
enum BrowserView {
    Live,
    Report,
}

impl BrowserView {
    /// notice 文言の主語。
    fn label(self) -> &'static str {
        match self {
            BrowserView::Live => "ライブトラフィック",
            BrowserView::Report => "接続ログレポート",
        }
    }

    /// worker スレッド名 (診断用。従来の名前を保つ)。
    fn thread_name(self) -> &'static str {
        match self {
            BrowserView::Live => "tray-live_traffic",
            BrowserView::Report => "tray-report",
        }
    }

    /// 動作ログのイベント名 (従来の名前を保つ)。
    fn event(self) -> &'static str {
        match self {
            BrowserView::Live => "tray.live_traffic_failed",
            BrowserView::Report => "tray.report_failed",
        }
    }

    /// status の live_traffic URL から、このビューで開く URL を導く。組み立ては live_traffic 側
    /// (`report_url`) に閉じ、トレイでは文字列連結しない — URL 源は named-pipe squatting で
    /// 攻撃者制御になり得るため、厳格判定を通さない素材を継ぎ足す口を作らない (ADR-0010)。
    fn url_from(self, live_url: &str) -> Option<String> {
        match self {
            BrowserView::Live => Some(live_url.to_string()),
            BrowserView::Report => crate::live_traffic::report_url(live_url),
        }
    }

    /// listener が「有効なのに起動できていない」ときの文言 (bind 失敗等, FR-D5)。
    fn listener_error(self, e: &str) -> String {
        match self {
            BrowserView::Live => format!("ライブトラフィックを起動できませんでした: {e}"),
            BrowserView::Report => format!(
                "接続ログレポートを開けません \
                 (ライブトラフィックの listener を起動できませんでした: {e})"
            ),
        }
    }

    /// `live_traffic = false` (明示 opt-out) の文言。レポートの入口も listener の上にあるため、
    /// レポート側でも「無効です」で終わらせず復旧手順まで出す (FR-R8 / AC-R9)。
    fn disabled(self) -> String {
        let hint = "config.toml の live_traffic = false を削除し再起動してください";
        match self {
            BrowserView::Live => format!("ライブトラフィックは無効です ({hint})"),
            BrowserView::Report => {
                format!("接続ログレポートを開けません (ライブトラフィックが無効です。{hint})")
            }
        }
    }
}

/// ビュー項目のクリックで短命ワーカースレッドを起動する。status 取得 (async タイムアウト付き)
/// とブラウザ起動が tao イベントループを塞がないよう別スレッドで行う (`status` と同方針)。
/// 多重起動は許容 (各 worker は try_send + 受信タイムアウトで上限化され積み上がらない)。
/// スレッド生成失敗も無音にせず notice へ出す (クリックしたのに何も起きない状態を作らない)。
fn spawn_view_worker(
    view: BrowserView,
    control_tx: mpsc::Sender<ControlRequest>,
    handle: tokio::runtime::Handle,
    notice: Arc<Mutex<Option<String>>>,
) {
    let notice_on_fail = Arc::clone(&notice);
    if let Err(e) = spawn_worker(view.thread_name(), move || {
        view_worker(view, control_tx, handle, notice)
    }) {
        set_view_notice(
            view,
            &notice_on_fail,
            &format!("ワーカースレッドを起動できません: {e}"),
        );
    }
}

/// 稼働中 daemon の live_traffic URL を Status から取得し、ビューに対応する URL を既定ブラウザで
/// 開く (FR-D7 / FR-R6)。URL 不在 (config で無効 / bind 失敗) や取得失敗は notice + 既定ログへ
/// 理由を出して止める (無音にしない, FR-A12)。
fn view_worker(
    view: BrowserView,
    control_tx: mpsc::Sender<ControlRequest>,
    handle: tokio::runtime::Handle,
    notice: Arc<Mutex<Option<String>>>,
) {
    use std::time::{Duration, Instant};

    // spawn_epoch は live-traffic listener を proxy とは別 task で起動するため、start 直後は
    // 一時的に running=true・url/error 未確定の窓が成立する。この窓を即「無効」と誤案内しない
    // よう、URL / error が確定するまで短時間ポーリングする。
    let deadline = Instant::now() + Duration::from_millis(1500);
    loop {
        // status を取得する (status_worker と同じ try_send + async タイムアウト経路)。
        let (reply_tx, reply_rx) = oneshot::channel();
        let req = ControlRequest {
            command: Command::Status,
            reply: reply_tx,
        };
        match control_tx.try_send(req) {
            Ok(()) => {}
            Err(mpsc::error::TrySendError::Full(_)) => {
                return set_view_notice(view, &notice, "処理中のため状態を取得できませんでした");
            }
            Err(mpsc::error::TrySendError::Closed(_)) => {
                return set_view_notice(view, &notice, "状態を取得できませんでした");
            }
        }
        let received =
            handle.block_on(async move { tokio::time::timeout(STATUS_TIMEOUT, reply_rx).await });
        let status = match received {
            Ok(Ok(Reply::Status(s))) => s,
            Ok(Ok(_)) => {
                return set_view_notice(view, &notice, "状態を取得できませんでした (想定外の応答)");
            }
            Ok(Err(_)) => return set_view_notice(view, &notice, "状態を取得できませんでした"),
            Err(_) => {
                return set_view_notice(
                    view,
                    &notice,
                    "状態の取得がタイムアウトしました (応答なし)",
                );
            }
        };
        if let Some(live_url) = status.live_traffic_url {
            match view.url_from(&live_url) {
                Some(url) => {
                    if let Err(e) = crate::live_traffic::open_url(&url) {
                        set_view_notice(view, &notice, &e);
                    }
                }
                // 自前生成形式に合わない URL は開かずに止める (ADR-0010 の厳格判定と同じ扱い)。
                None => set_view_notice(
                    view,
                    &notice,
                    &format!(
                        "{}を開けません (想定外のライブトラフィック URL です: {live_url})",
                        view.label()
                    ),
                ),
            }
            return;
        }
        // `!running` を `live_traffic_error` より先に判定する: listener はプロセス寿命の
        // ため URL があれば未稼働 (Paused / Error) でも上の分岐で開ける。URL が無いのに bind
        // エラーが残っているのは「bind 失敗のまま proxy も止まっている」ケースで、実原因は
        // 「未稼働」なので古いエラーではなく再開を案内する。
        if !status.running {
            return set_view_notice(
                view,
                &notice,
                &format!(
                    "{}を開けません (プロキシが実行中ではありません)",
                    view.label()
                ),
            );
        }
        // 「有効だが起動失敗」(bind 失敗等) は live_traffic_error で判別し、実原因を出す
        // (「live_traffic を有効化してください」という誤案内をしない。FR-D5)。
        if let Some(e) = &status.live_traffic_error {
            return set_view_notice(view, &notice, &view.listener_error(e));
        }
        // running=true だが url/error 未確定 = listener 起動中の窓かも。deadline まで待つ。
        if Instant::now() >= deadline {
            // 既定 ON。無効化は明示 opt-out (live_traffic = false) のときだけ。
            return set_view_notice(view, &notice, &view.disabled());
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// ビュー操作の失敗を notice スロットへ書き、既定ログへ best-effort で残す (無音にしない,
/// FR-D7 / FR-R8 / FR-A12 / AC-36)。notice スロットはビューごとに別で、ツールチップの縮退表示は
/// UI ループが担う。
fn set_view_notice(view: BrowserView, notice: &Mutex<Option<String>>, msg: &str) {
    *lock_slot(notice) = Some(msg.to_string());
    if let Some(p) = crate::logging::default_background_log_dir()
        .map(|d| d.join(crate::logging::EVENT_LOG_FILENAME))
    {
        let _ = crate::logging::append_event_line(&p, view.event(), msg);
    }
}

/// 「ログオン時に自動起動」トグルで短命ワーカースレッドを起動する。HKCU 書込が tao イベント
/// ループを塞がないよう別スレッドで行う (`status` / `report` と同方針)。`target` は登録 (true) /
/// 解除 (false) の方向 (呼び出し側 UI スレッドが表示中チェックの反転で確定済み)。
fn spawn_startup_worker(
    target: bool,
    config: Option<PathBuf>,
    inflight: Arc<AtomicBool>,
    check: Arc<AtomicU8>,
    notice: Arc<Mutex<Option<String>>>,
    diag: Arc<Mutex<Option<StartupDiag>>>,
    logs: Arc<LogManager>,
) {
    let spawned = spawn_worker("tray-startup", {
        let inflight = inflight.clone();
        let check = check.clone();
        let notice = notice.clone();
        move || startup_worker(target, config, &inflight, &check, &notice, &diag, &logs)
    });
    // worker スレッドを起動できなかった場合 (OS のスレッド生成失敗等): 呼び出し側は既に
    // in-flight を立て項目を無効化しているため、ここで巻き戻さないと in-flight が立ったまま・
    // 項目が無効のままになり、トグルが恒久的に死ぬ (worker が check を返さず UI ループが再有効化
    // しない)。in-flight を解除し、変更前の表示状態 (= !target) を check ワンショットで戻して UI
    // ループに項目を再有効化させ、理由を notice + ログへ残す (無音にしない, FR-A12)。
    if spawned.is_err() {
        set_startup_notice(&notice, "自動起動の処理スレッドを起動できませんでした");
        inflight.store(false, Ordering::SeqCst);
        check.store(encode_check(!target), Ordering::SeqCst);
    }
}

/// HKCU Run 値を登録/解除し (`startup::enable` / `disable`)、確定したチェック状態を UI へ戻す
/// (FR-A9 / AC-45)。`target=true` で登録 (起動時 config を `--config` に焼く)、`false` で解除。
/// 成功時は `startup.enabled` / `startup.disabled` (`source="tray"`) を既定ログへ best-effort で
/// 記録する (誤クリックによる無音解除をインシデント調査で後追い可能にする)。
/// 失敗時はダイアログを出さず notice + 動作ログへ理由を残し (②不採用 / ADR-0008)、チェックを
/// 不定にせず**実際の登録状態を読み直して**反映する (読み直しも失敗したら変更前の状態を保つ)。
/// 完了時に登録診断を再検査して UI へ渡し、最後に in-flight を解除して UI ループが項目を
/// 再有効化できるようにする。
fn startup_worker(
    target: bool,
    config: Option<PathBuf>,
    inflight: &AtomicBool,
    check: &AtomicU8,
    notice: &Mutex<Option<String>>,
    diag: &Mutex<Option<StartupDiag>>,
    logs: &LogManager,
) {
    let result = if target {
        crate::startup::enable(config.as_deref()).map(|cmd| {
            log_startup_change(
                logs,
                "startup.enabled",
                "自動起動を登録しました",
                EventFields::new()
                    .with("source", "tray")
                    .with("command", cmd),
            );
        })
    } else {
        crate::startup::disable().inspect(|()| {
            log_startup_change(
                logs,
                "startup.disabled",
                "自動起動を解除しました",
                EventFields::new().with("source", "tray"),
            );
        })
    };
    // 失敗時のみ理由を notice へ縮退する (ダイアログは出さない, ②不採用 / ADR-0008)。理由文字列
    // `e` は副作用 (notice) 側にのみ要るため、確定チェック状態を導く純判定 `resolve_checked` には
    // 渡さず、ここで `&result` を借りて消費前に書き出す。
    if let Err(e) = &result {
        let op = if target { "登録" } else { "解除" };
        set_startup_notice(notice, &format!("自動起動の{op}に失敗: {e}"));
    }
    // 確定チェック状態は純判定へ委譲する。status() の読み直しは resolve_checked が失敗経路でのみ
    // 遅延起動する (成功時は呼ばれない = コストのあるレジストリ読みを増やさない)。
    let checked = resolve_checked(target, result, crate::startup::status);
    // 登録内容が変わったので診断を再検査して UI へ渡す (項目テキスト / 修復項目 /
    // 常設ツールチップ注意の更新)。
    publish_startup_diag(diag);
    // in-flight を先に解除してから check をワンショット送出する (UI が check を拾った時点で
    // worker は確実に完了済み)。
    inflight.store(false, Ordering::SeqCst);
    check.store(encode_check(checked), Ordering::SeqCst);
}

/// 「自動起動のパスを更新」(更新) で短命ワーカースレッドを起動する。トグルと同じ
/// in-flight / check / notice / diag の受け渡しを使う。
fn spawn_repair_worker(
    config: Option<PathBuf>,
    inflight: Arc<AtomicBool>,
    check: Arc<AtomicU8>,
    notice: Arc<Mutex<Option<String>>>,
    diag: Arc<Mutex<Option<StartupDiag>>>,
    logs: Arc<LogManager>,
) {
    let spawned = spawn_worker("tray-startup-repair", {
        let inflight = inflight.clone();
        let check = check.clone();
        let notice = notice.clone();
        move || repair_worker(config, &inflight, &check, &notice, &diag, &logs)
    });
    // spawn 失敗時の巻き戻しは spawn_startup_worker と同方針 (修復前はチェック済み表示のため
    // checked=true を戻す)。
    if spawned.is_err() {
        set_startup_notice(&notice, "自動起動の処理スレッドを起動できませんでした");
        inflight.store(false, Ordering::SeqCst);
        check.store(encode_check(true), Ordering::SeqCst);
    }
}

/// パス切れの Run 値を現行 exe へ更新する。`startup::enable()` の冪等上書きを明示
/// クリック時のみ実行し、成功を `startup.enabled` (`source="repair"`) として記録する。焼き込む
/// `--config` は現セッションの起動時 config で、旧 Run 値と異なる場合は `previous` field に
/// 旧値を残す (どの config が焼かれていたかの追跡材料)。
fn repair_worker(
    config: Option<PathBuf>,
    inflight: &AtomicBool,
    check: &AtomicU8,
    notice: &Mutex<Option<String>>,
    diag: &Mutex<Option<StartupDiag>>,
    logs: &LogManager,
) {
    let previous = crate::startup::status().ok().flatten();
    let result = crate::startup::enable(config.as_deref()).map(|cmd| {
        let mut fields = EventFields::new()
            .with("source", "repair")
            .with("command", cmd.as_str());
        if let Some(prev) = previous.filter(|p| *p != cmd) {
            fields = fields.with("previous", prev);
        }
        log_startup_change(
            logs,
            "startup.enabled",
            "自動起動の登録を更新しました",
            fields,
        );
    });
    if let Err(e) = &result {
        set_startup_notice(notice, &format!("自動起動の登録の更新に失敗: {e}"));
    }
    let checked = resolve_checked(true, result, crate::startup::status);
    publish_startup_diag(diag);
    inflight.store(false, Ordering::SeqCst);
    check.store(encode_check(checked), Ordering::SeqCst);
}

/// 登録診断を再検査して UI 受け渡しスロットへ置く。検査失敗 (Run キーを開けない一過性
/// 失敗) 時は何も置かず、UI は直前の表示を保つ (不定にしない)。
fn publish_startup_diag(diag: &Mutex<Option<StartupDiag>>) {
    if let Ok(check) = crate::startup::check_registration(std::env::current_exe().ok().as_deref()) {
        *lock_slot(diag) = Some(StartupDiag::of(&check));
    }
}

/// 登録/解除/修復の成功を **daemon と共有する `LogManager`** 経由で実効の event ログへ記録
/// する。既定ディレクトリへのステートレス追記だと、`log_dir` を
/// 設定した環境で daemon 側イベント (`startup.registration` 等) と別ファイルに分裂し、無音
/// 解除の後追いという目的が崩れるため。別プロセスから登録する経路は ADR-0014 で撤去済みで、
/// 登録操作は必ずこの経路を通る。
fn log_startup_change(logs: &LogManager, event: &str, message: &str, fields: EventFields) {
    logs.event(EventLogLevel::Info, false, event, None, message, fields);
}

/// 自動起動登録の診断のうち UI 表示に必要な軸だけの要約。`RegistrationCheck` から
/// UI スレッドへ渡す (パス等の詳細はログ側が持つ)。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct StartupDiag {
    /// Run 値が登録されているか (チェック状態の正)。
    registered: bool,
    /// パス切れ: 登録先 exe が実在しない (修復導線の対象)。
    dangling: bool,
    /// 登録先は実在するが現行 exe と異なる (控えめな情報提示のみ)。
    mismatch: bool,
    /// Windows (タスクマネージャ / IT ポリシー) により無効化されている。
    disabled: bool,
}

impl StartupDiag {
    fn of(check: &crate::startup::RegistrationCheck) -> Self {
        StartupDiag {
            registered: check.registered(),
            dangling: check.dangling(),
            mismatch: check.mismatch(),
            disabled: check.disabled_by_windows(),
        }
    }

    fn needs_path_update(self) -> bool {
        self.dangling || self.mismatch
    }
}

/// 登録先 exe の不在・相違時だけ表示する更新項目のテキスト。dangling を優先するのは、
/// 実在しない登録先に対して「相違」と案内するより、直接的な理由を示すため。
fn startup_repair_text(d: &StartupDiag) -> &'static str {
    if d.dangling {
        "自動起動のパスを更新 (自動起動で指定された実行ファイルが見つかりません)"
    } else if d.mismatch {
        "自動起動のパスを更新 (自動起動で指定された実行ファイルが異なります)"
    } else {
        "自動起動のパスを更新"
    }
}

/// 自動起動 worker の診断とチェック結果が別ポーリングで届く窓では、チェック結果を受信する
/// まで新しく差し替えたメニューを操作不可にする。
fn startup_menu_should_be_disabled(startup_inflight: bool, startup_check_pending: bool) -> bool {
    startup_inflight || startup_check_pending
}

/// ツールチップへ常設併記する自動起動の注意。確実に壊れている dangling と、利用者が
/// 気づきにくい Windows 無効化のみ出す (mismatch は意図的かもしれないため項目テキストの
/// 情報提示に留める)。
fn startup_warn(d: &StartupDiag) -> Option<&'static str> {
    if d.dangling {
        Some("自動起動: 登録先が見つかりません")
    } else if d.disabled {
        Some("自動起動: Windows により無効化")
    } else {
        None
    }
}

/// スタートアップ登録トグルの確定チェック状態を導く純判定 (テスト可能, FR-A9 / AC-45)。`result` は
/// `enable`/`disable` の結果で、成功時は要求方向 `target` をそのまま採用する。失敗時のみ `reread`
/// (実レジストリ状態の読み直し) を **遅延** 評価し、チェックを不定にせず実状態へ寄せる:
/// `Ok(Some(_))=登録済→true` / `Ok(None)=未登録→false` / `Err(_)=読み直しも失敗→変更前の表示状態
/// (= !target) を保つ`。`reread` は成功時には呼ばない (status() のレジストリ読みを成功経路で増やさ
/// ない不変条件を、型 (`FnOnce` を Err 経路でのみ起動) で保証する)。
fn resolve_checked(
    target: bool,
    result: Result<(), String>,
    reread: impl FnOnce() -> Result<Option<String>, String>,
) -> bool {
    match result {
        Ok(()) => target,
        Err(_) => match reread() {
            Ok(Some(_)) => true,
            Ok(None) => false,
            Err(_) => !target,
        },
    }
}

/// スタートアップ登録トグルの worker→UI ワンショット (`startup_check` AtomicU8) の符号化
/// (`1=checked` / `2=unchecked`)。worker (成功/失敗) と spawn 失敗ロールバックの 3 箇所に散って
/// いた `if .. { 1 } else { 2 }` を 1 箇所へ集約し、UI 側 `decode_check` と対で意味の取り違えを防ぐ。
const fn encode_check(checked: bool) -> u8 {
    if checked { 1 } else { 2 }
}

/// `encode_check` の逆。`1→Some(true)` / `2→Some(false)` / それ以外 (`0` = swap 後の保留なし。
/// 生産者は `encode_check` のみで 1/2 しか書かないため 3 以上は到達しない) →`None` (UI は何もしない)。
const fn decode_check(v: u8) -> Option<bool> {
    match v {
        1 => Some(true),
        2 => Some(false),
        _ => None,
    }
}

/// スタートアップ登録トグルの失敗を notice スロットへ書き、既定ログへ best-effort で残す
/// (無音にしない, FR-A12 / AC-36)。HKCU 書込失敗・登録状態取得失敗の共通処理 (`set_report_notice`
/// と同型)。
fn set_startup_notice(notice: &Mutex<Option<String>>, msg: &str) {
    *lock_slot(notice) = Some(msg.to_string());
    if let Some(p) = crate::logging::default_background_log_dir()
        .map(|d| d.join(crate::logging::EVENT_LOG_FILENAME))
    {
        let _ = crate::logging::append_event_line(&p, "tray.startup_failed", msg);
    }
}

/// 「バージョン情報」クリックで短命ワーカースレッドを起動する。`MessageBox` のモーダルで
/// tao イベントループを塞がないよう、ダイアログ表示を別スレッドで行う (`status` と同方針だが
/// async を伴わないため `control_tx` / `Handle` は渡さない)。多重起動は許容 (各 worker は
/// 自スレッドでダイアログを出して終わるだけで積み上がらない)。
fn spawn_about_worker() {
    let _ = spawn_worker("tray-about", show_version_info);
}

/// バージョン情報ダイアログのタイトル。
const VERSION_TITLE: &str = "wslproxy - バージョン情報";

/// バージョン情報ダイアログの本文を組み立てる (純関数, テスト可能)。稼働中バイナリの
/// ビルド版数 (`CARGO_PKG_VERSION`) と製品名・一行説明を併記する (FR-A9)。
/// `--version` もこれを共有し、トレイ `バージョン情報` と同一の本文を出す。
pub fn version_info_body() -> String {
    format!(
        "wslproxy {}\n\nWSL からの通信を Windows のネットワーク経由で外部へ中継するプロキシ",
        env!("CARGO_PKG_VERSION")
    )
}

/// `CreateIconIndirect` が返した `HICON` の RAII ガード。Drop で `DestroyIcon` する。HICON は
/// モーダルな `TaskDialog` 呼び出しの間だけ生存させ、戻り後に破棄する (リーク防止)。
struct OwnedHicon(windows_sys::Win32::UI::WindowsAndMessaging::HICON);

impl Drop for OwnedHicon {
    fn drop(&mut self) {
        // SAFETY: 自身が保持する有効な HICON を 1 回だけ破棄する。
        unsafe { windows_sys::Win32::UI::WindowsAndMessaging::DestroyIcon(self.0) };
    }
}

/// GDI ビットマップ (`HBITMAP`) の RAII ガード。Drop で `DeleteObject` する。生成途中のカラー
/// DIB / マスクを包み、後続呼び出しが失敗する early return でも GDI オブジェクトをリークさせない。
/// `CreateIconIndirect` は両ビットマップのコピーを取るため、成功・失敗いずれの経路でも関数末尾の
/// drop で元ビットマップは解放される。
struct OwnedBitmap(windows_sys::Win32::Graphics::Gdi::HBITMAP);

impl Drop for OwnedBitmap {
    fn drop(&mut self) {
        // SAFETY: 自身が保持する有効な HBITMAP を HGDIOBJ として 1 回だけ削除する。
        unsafe { windows_sys::Win32::Graphics::Gdi::DeleteObject(self.0) };
    }
}

/// バージョン情報ダイアログのメインアイコン寸法。`GetSystemMetrics(SM_CXICON)` (システムの
/// 大アイコン寸法) を使い、0/失敗時は `TRAY_ICON_SIZE` (32) へフォールバックする。`decode_brand`
/// が最も近い .ico エントリを選ぶため、この寸法でブランドアイコンが鮮明に出る。SM_CXICON は
/// per-monitor DPI 値ではない (本アプリは dpiAware 未宣言) が、版数ダイアログ用途では十分。
fn main_icon_size() -> u32 {
    use windows_sys::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_CXICON};
    // SAFETY: 副作用のない単純なシステムメトリクス取得。
    let cx = unsafe { GetSystemMetrics(SM_CXICON) };
    if cx > 0 { cx as u32 } else { TRAY_ICON_SIZE }
}

/// 状態ダイアログのキャプション (タイトルバー左端) アイコン寸法。`GetSystemMetrics(SM_CXSMICON)`
/// (システムの小アイコン寸法 ≒ 16) を使い、0/失敗時は `TRAY_ICON_SIZE` へフォールバックする。
/// `decode_brand` が最も近い .ico エントリを選ぶため、この寸法でタイトルバーアイコンが鮮明に出る。
/// SM_CXSMICON は per-monitor DPI 値ではない (本アプリは dpiAware 未宣言) が、キャプション用途では
/// 十分。
fn small_icon_size() -> u32 {
    use windows_sys::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_CXSMICON};
    // SAFETY: 副作用のない単純なシステムメトリクス取得。
    let cx = unsafe { GetSystemMetrics(SM_CXSMICON) };
    if cx > 0 { cx as u32 } else { TRAY_ICON_SIZE }
}

/// RGBA(R,G,B,A) バイト列を BGRA(B,G,R,A) へ並べ替える (R↔B 入替、A は保持)。Windows の 32bpp
/// DIB は BGRA 順のため、`CreateDIBSection` のビットへ書く前に変換する。
fn rgba_to_bgra(rgba: &[u8]) -> Vec<u8> {
    let mut out = rgba.to_vec();
    for px in out.chunks_exact_mut(4) {
        px.swap(0, 2);
    }
    out
}

/// 埋め込みブランド .ico から、サイズ `size` 近傍のカスタム `HICON` を実行時生成する (FR-A9)。
/// RGBA → BGRA を 32bpp トップダウン DIB に書き、不透明マスクと合わせて `CreateIconIndirect` で
/// アイコン化する。カスタム HICON は標準アイコンと違いシステム音を鳴らさないため、無音のまま
/// 自アイコンを提示できる。いずれかの段で失敗したら `None` (呼び出し側が無音 MessageBox へ縮退)。
fn brand_hicon(size: u32) -> Option<OwnedHicon> {
    use windows_sys::Win32::Graphics::Gdi::{
        BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateBitmap, CreateDIBSection, DIB_RGB_COLORS,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{CreateIconIndirect, ICONINFO};

    let (rgba, w, h) = decode_brand(size).ok()?;
    if w == 0 || h == 0 {
        return None;
    }
    let bgra = rgba_to_bgra(&rgba);

    // SAFETY: 後続の Win32 呼び出しは生存中のローカルから借りたポインタで 1 回ずつ行う。生成した
    // HBITMAP は OwnedBitmap で必ず解放し、CreateIconIndirect はコピーを取る。pv_bits は直後に
    // 検証する color DIB のビットを指し、bgra.len()(= w*h*4) は DIB の確保量と一致する。
    unsafe {
        // カラー: トップダウン 32bpp DIB。全必須ヘッダフィールドを明示設定する (設定漏れは
        // HBITMAP 生成失敗・不定動作の原因)。bmi は zeroed 済みなので残りは 0 のまま。
        let mut bmi: BITMAPINFO = std::mem::zeroed();
        bmi.bmiHeader.biSize = std::mem::size_of::<BITMAPINFOHEADER>() as u32;
        bmi.bmiHeader.biWidth = w as i32;
        bmi.bmiHeader.biHeight = -(h as i32); // 負 = トップダウン (RGBA は先頭行が上端)
        bmi.bmiHeader.biPlanes = 1;
        bmi.bmiHeader.biBitCount = 32;
        bmi.bmiHeader.biCompression = BI_RGB;

        let mut pv_bits: *mut core::ffi::c_void = std::ptr::null_mut();
        let color = CreateDIBSection(
            std::ptr::null_mut(),
            &bmi,
            DIB_RGB_COLORS,
            &mut pv_bits,
            std::ptr::null_mut(),
            0,
        );
        if color.is_null() || pv_bits.is_null() {
            return None;
        }
        let color = OwnedBitmap(color);
        // BGRA を DIB のビットへコピー。
        std::ptr::copy_nonoverlapping(bgra.as_ptr(), pv_bits.cast::<u8>(), bgra.len());

        // マスク: 1bpp モノクロ。CreateBitmap は lpvBits=null だとビット内容が未定義のため、
        // 明示的にゼロ埋めしたバッファを渡す (全 0 = 全面不透明。32bpp アルファアイコンなので
        // マスクは形式上必要なだけ)。stride は WORD 整列の 1bpp 行バイト数。
        let stride = (w.div_ceil(16) as usize) * 2;
        let mask_bits = vec![0u8; stride * h as usize];
        let mask = CreateBitmap(w as i32, h as i32, 1, 1, mask_bits.as_ptr().cast());
        if mask.is_null() {
            return None; // color は OwnedBitmap の drop で解放される
        }
        let mask = OwnedBitmap(mask);

        let info = ICONINFO {
            fIcon: 1, // TRUE = アイコン (カーソルではない)
            xHotspot: 0,
            yHotspot: 0,
            hbmMask: mask.0,
            hbmColor: color.0,
        };
        let hicon = CreateIconIndirect(&info);
        // color / mask は関数末尾の drop で解放 (CreateIconIndirect はコピー済み)。
        if hicon.is_null() {
            return None;
        }
        Some(OwnedHicon(hicon))
    }
}

/// バージョン情報を提示する (FR-A9)。製品ブランドアイコンを据えたカスタムアイコン付き
/// `TaskDialog` で出す (標準アイコンと違いシステム音は鳴らない)。HICON を作れない / comctl32 v6
/// 不在の場合は、アイコン無し・無音の `MessageBox` へ縮退する (本文・OK は出し無反応にしない,
/// FR-A12)。`icon` は `try_version_dialog` がモーダルに返るまで生存し、その後 drop で破棄される。
fn show_version_info() {
    let body = version_info_body();
    // let-chain: icon は if 式の評価が終わるまで (= try_version_dialog のモーダル呼び出し中も)
    // 生存し、その後 drop で DestroyIcon される。条件が false (縮退) の場合も drop 後に MessageBox。
    if let Some(icon) = brand_hicon(main_icon_size())
        && try_version_dialog(VERSION_TITLE, &body, icon.0)
    {
        return;
    }
    message_box(VERSION_TITLE, &body, false);
}

/// **トレイ常駐前**に呼べるテキストダイアログ。`--help` / `--version` のように stdout が
/// 無いせいで無音になってしまう出力を、`バージョン情報` と同じ経路 (ブランドアイコン付きの
/// `TaskDialog`。comctl32 v6 不在は `MessageBox` へ縮退) で提示する (AC-54 / FR-A15)。
///
/// 呼び出しスレッドで**そのままモーダル表示**する — tao イベントループもトレイもまだ無いため、
/// ワーカースレッドへ逃がす理由 (`spawn_about_worker` の趣旨) が無い。呼び出し側はダイアログを
/// 閉じた後にプロセスを終了する想定。
pub fn show_text_dialog(title: &str, body: &str) {
    // `show_version_info` と同じ let-chain。icon は try_version_dialog がモーダルに返るまで
    // 生存し、その後 drop で DestroyIcon される。
    if let Some(icon) = brand_hicon(main_icon_size())
        && try_version_dialog(title, body, icon.0)
    {
        return;
    }
    message_box(title, body, false);
}

/// status を TaskDialog (展開セクション) で提示する。標準表示 (状態サマリ + 実効ネットワーク) で
/// 開き、ダイアログ内の展開で設定パラメータ表まで広げる。comctl32 v6 が無効
/// (GetProcAddress null) / 呼び出し失敗時は MessageBox に全文を一括表示してフォールバックする
/// (無音回避 FR-A12)。
fn show_status_report(s: &StatusResponse) {
    const TITLE: &str = "wslproxy - 状態";
    // ダイアログはプロポーショナルフォントのため `Plain` (桁揃え用空白なし) で出す。
    use crate::app::StatusLayout::Plain;
    let summary = crate::app::format_status_summary(s, Plain);
    let params = crate::app::format_status_params(s, Plain);
    // タイトルバー (キャプション) 用のブランド小アイコン。生成できなければ null を渡し、callback
    // 未設定でタイトルバーアイコン無しへ縮退する (FR-A12)。`icon` は `try_task_dialog` がモーダルに
    // 返るまで (= callback の TDN_CREATED / TDN_DIALOG_CONSTRUCTED 発火後も) 生存させ、その後 drop で DestroyIcon
    // する。コンテンツのメインアイコンは付けない (無音維持, FR-A9 / AC-40)。
    let icon = brand_hicon(small_icon_size());
    let caption_icon = icon.as_ref().map_or(std::ptr::null_mut(), |h| h.0);
    if try_task_dialog(TITLE, &summary, &params, caption_icon) {
        return;
    }
    // フォールバック: 展開できないため全文 (summary + params) を一括表示する。
    let full = crate::app::format_status_report(s, true, Plain);
    message_box(TITLE, &full, false);
}

/// status 取得失敗 / タイムアウトを MessageBox (警告) で出す (無音回避)。
fn show_error_dialog(msg: &str) {
    message_box("wslproxy - 状態", msg, true);
}

/// NUL 終端ワイド文字列。Win32 ダイアログ API へ渡すポインタの生存期間は呼び出し側 Vec が持つ。
fn wide(s: &str) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    std::ffi::OsStr::new(s)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

/// `TaskDialogIndirect` を comctl32.dll から **動的解決**して 1 回呼ぶ共通ヘルパ。`状態` と
/// `バージョン情報` の両ダイアログが組み立てた `TASKDIALOGCONFIG` を共有経路で実行する。
/// comctl32 v6 を解決できない (LoadLibrary 失敗 / v5 で GetProcAddress null) 場合は `None` を返し
/// 呼び出し側がフォールバックする。呼べた場合は `Some(hr == S_OK)`。windows-sys の同名関数を直接
/// 呼ぶと comctl32 への静的 import になり、v6 が無効な環境では呼び出し失敗を捕まえる前に**プロセス
/// 起動時の import 解決で落ちる** (フォールバック不成立) ため、必ず `LoadLibraryW` +
/// `GetProcAddress` で解決する。
///
/// # Safety
/// `config` 内のポインタ (ワイド文字列 / HICON) は、本関数が返るまで生存していること
/// (呼び出し側が `wide()` の Vec / `OwnedHicon` を保持する)。
unsafe fn task_dialog_indirect(
    config: &windows_sys::Win32::UI::Controls::TASKDIALOGCONFIG,
) -> Option<bool> {
    use windows_sys::Win32::Foundation::S_OK;
    use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
    use windows_sys::Win32::UI::Controls::TASKDIALOGCONFIG;
    // windows-sys 0.61 で BOOL は Win32::Foundation から core へ移動した (`pub type BOOL = i32`)。
    use windows_sys::core::{BOOL, HRESULT};

    // windows-sys の link! と同一シグネチャの関数ポインタ型。
    type TaskDialogIndirectFn = unsafe extern "system" fn(
        *const TASKDIALOGCONFIG,
        *mut i32,
        *mut i32,
        *mut BOOL,
    ) -> HRESULT;

    unsafe {
        let lib = LoadLibraryW(wide("comctl32.dll").as_ptr());
        if lib.is_null() {
            return None;
        }
        // comctl32 v5 (manifest 無効環境) は TaskDialogIndirect を export しない → None で縮退。
        let proc = GetProcAddress(lib, c"TaskDialogIndirect".as_ptr().cast())?;
        let task_dialog =
            std::mem::transmute::<unsafe extern "system" fn() -> isize, TaskDialogIndirectFn>(proc);
        let hr = task_dialog(
            config,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        );
        Some(hr == S_OK)
    }
}

/// 状態ダイアログ用 `TaskDialog` callback。`TDN_CREATED` / `TDN_DIALOG_CONSTRUCTED` で、
/// 呼び出し側が `lpCallbackData` に渡したブランド HICON をキャプション (タイトルバー左端) の
/// アイコンとして据える。標準コンテンツアイコンと違い `WM_SETICON` はシステム音を鳴らさないため、
/// 無音のままタイトルバーへ自アイコンを出せる (FR-A9 / AC-40)。それ以外の通知は何もせず `S_OK` を
/// 返す (TaskDialog の既定挙動を変えない)。
///
/// `WM_SETICON` だけではアイコンが描画されない: `TaskDialog` ウィンドウは `WS_EX_DLGMODALFRAME`
/// 拡張スタイルを持ち、この拡張スタイルはキャプションアイコンを抑止する (KB179373)。そのため
/// `GWL_STYLE` に `WS_SYSMENU` を足してシステムメニュー領域を持たせ、`GWL_EXSTYLE` から
/// `WS_EX_DLGMODALFRAME` を外し、`SWP_FRAMECHANGED` で非クライアント領域を再計算させてアイコンを
/// 描画させる。`WS_EX_DLGMODALFRAME` は二重境界という見た目のみで modality はメッセージループ側が
/// 担うため、除去しても動作 (モーダル性) には影響しない。
///
/// # Safety
/// `TaskDialogIndirect` から呼ばれる。`hwnd` は構築済みダイアログの有効ハンドル。`lprefdata` は
/// 呼び出し側が `lpCallbackData` に渡したブランド HICON の isize 表現で、`task_dialog_indirect` が
/// モーダルに返る (= 呼び出し側 `OwnedHicon` が drop される) まで生存している。0 のときは何もしない。
unsafe extern "system" fn status_caption_icon_callback(
    hwnd: windows_sys::Win32::Foundation::HWND,
    // windows-sys 0.61 で PFTASKDIALOGCALLBACK の通知コードは u32 になった (定数 TDN_* は i32 のまま)。
    msg: u32,
    _wparam: windows_sys::Win32::Foundation::WPARAM,
    _lparam: windows_sys::Win32::Foundation::LPARAM,
    lprefdata: isize,
) -> windows_sys::core::HRESULT {
    use windows_sys::Win32::Foundation::{S_OK, WPARAM};
    use windows_sys::Win32::UI::Controls::{TDN_CREATED, TDN_DIALOG_CONSTRUCTED};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GWL_EXSTYLE, GWL_STYLE, GetWindowLongPtrW, ICON_BIG, ICON_SMALL, ICON_SMALL2,
        SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, SendMessageW,
        SetWindowLongPtrW, SetWindowPos, WM_SETICON, WS_EX_DLGMODALFRAME, WS_SYSMENU,
    };
    if (msg == TDN_CREATED as u32 || msg == TDN_DIALOG_CONSTRUCTED as u32) && lprefdata != 0 {
        // SAFETY: hwnd は構築済みダイアログの有効ハンドル。lprefdata は呼び出し側が保持する有効な
        // HICON の isize 表現で、WM_SETICON の lparam にそのまま渡す (WM_SETICON は HICON のコピーを
        // 取らないが、HICON はモーダル復帰まで生存する)。標準アイコン描画ではないため無音。
        unsafe {
            // (1) キャプションアイコンはシステムメニュー領域に描かれるため、WS_SYSMENU を明示する。
            let style = GetWindowLongPtrW(hwnd, GWL_STYLE);
            SetWindowLongPtrW(hwnd, GWL_STYLE, style | (WS_SYSMENU as isize));
            // (2) WS_EX_DLGMODALFRAME を外してアイコン抑止を解除し、フレーム変更を通知して描画させる。
            let ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
            SetWindowLongPtrW(hwnd, GWL_EXSTYLE, ex & !(WS_EX_DLGMODALFRAME as isize));
            SetWindowPos(
                hwnd,
                std::ptr::null_mut(),
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED,
            );
            // (3) キャプション用に小・大アイコンを据える。ICON_SMALL2 も入れて、DPI-aware caption
            // 経路が ICON_SMALL ではなく SMALL2 を問い合わせる環境でも同じ HICON を返せるようにする。
            SendMessageW(hwnd, WM_SETICON, ICON_SMALL as WPARAM, lprefdata);
            SendMessageW(hwnd, WM_SETICON, ICON_SMALL2 as WPARAM, lprefdata);
            SendMessageW(hwnd, WM_SETICON, ICON_BIG as WPARAM, lprefdata);
            SetWindowPos(
                hwnd,
                std::ptr::null_mut(),
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED,
            );
        }
    }
    S_OK
}

/// `状態` ダイアログを `TaskDialogIndirect` の展開可能ダイアログで出す。コンテンツのメインアイコン
/// は付けない (無音維持) が、`caption_icon` が非 null のときはタイトルバー (キャプション) へ
/// ブランド小アイコンを `WM_SETICON` 経由で据える (FR-A9 / AC-40。無音)。`caption_icon` が null
/// (生成失敗時) は従来どおりタイトルバーアイコン無しで描画する (縮退, FR-A12)。成功時 `true`、
/// comctl32 v6 不在時は `false` (→ MessageBox フォールバック)。`caption_icon` は本関数がモーダルに
/// 返るまで生存している必要がある (呼び出し側 `OwnedHicon` が保持)。
fn try_task_dialog(
    title: &str,
    content: &str,
    expanded: &str,
    caption_icon: windows_sys::Win32::UI::WindowsAndMessaging::HICON,
) -> bool {
    use windows_sys::Win32::UI::Controls::{
        TASKDIALOGCONFIG, TDCBF_OK_BUTTON, TDF_ALLOW_DIALOG_CANCELLATION,
    };

    let title_w = wide(title);
    let content_w = wide(content);
    let expanded_w = wide(expanded);
    let collapsed_text = wide("全パラメータを表示");
    let expanded_text = wide("全パラメータを隠す");

    // SAFETY: 生存中の Vec から借りたワイド文字列ポインタで TASKDIALOGCONFIG を埋め、
    // task_dialog_indirect が返るまで各ポインタは有効。caption_icon (非 null のとき) も呼び出し側が
    // モーダル復帰まで保持する。
    unsafe {
        let mut config: TASKDIALOGCONFIG = std::mem::zeroed();
        config.cbSize = std::mem::size_of::<TASKDIALOGCONFIG>() as u32;
        config.pszWindowTitle = title_w.as_ptr();
        // コンテンツのメインアイコンは設定しない (pszMainIcon=NULL のまま、TDF_USE_HICON_MAIN も
        // 付けない)。標準情報アイコンを指定すると対応するシステム音 (アスタリスク) が鳴るため、
        // 無音化のため意図的に未設定にする。タイトルバー (キャプション) アイコンは下の callback が
        // TDN_CREATED / TDN_DIALOG_CONSTRUCTED で WM_SETICON により後付けする (これは無音, FR-A9 / AC-40)。
        config.pszContent = content_w.as_ptr();
        config.pszExpandedInformation = expanded_w.as_ptr();
        config.pszCollapsedControlText = collapsed_text.as_ptr();
        config.pszExpandedControlText = expanded_text.as_ptr();
        config.dwCommonButtons = TDCBF_OK_BUTTON;
        // 読み取り専用の状態表示なので、タイトルバーの閉じるボタン / Esc で閉じても OK と同じ扱い。
        // WS_SYSMENU がある通常の caption として構成され、キャプションアイコンの描画条件も満たす。
        config.dwFlags = TDF_ALLOW_DIALOG_CANCELLATION;
        // ブランド HICON があるときだけ callback を据え、キャプションへ小アイコンを設定する。null
        // (生成失敗時) は callback を付けず従来どおりタイトルバーアイコン無しで描画する (縮退)。
        if !caption_icon.is_null() {
            config.pfCallback = Some(status_caption_icon_callback);
            config.lpCallbackData = caption_icon as isize;
        }
        // 展開部はコンテンツ領域下に出す (TDF_EXPAND_FOOTER_AREA を付けないことでダイアログ本体が
        // 下方向へ広がる)。
        task_dialog_indirect(&config).unwrap_or(false)
    }
}

/// `バージョン情報` ダイアログを `TaskDialogIndirect` でカスタムアイコン付き表示する (FR-A9)。
/// `hicon` をメインアイコン (`TDF_USE_HICON_MAIN`) に据えるため、標準アイコンと違いシステム音は
/// 鳴らない。展開部は持たない。成功時 `true`、comctl32 v6 不在時は `false` (→ MessageBox 縮退)。
/// `hicon` は本関数がモーダルに返るまで生存している必要がある (呼び出し側 `OwnedHicon` が保持)。
fn try_version_dialog(
    title: &str,
    content: &str,
    hicon: windows_sys::Win32::UI::WindowsAndMessaging::HICON,
) -> bool {
    use windows_sys::Win32::UI::Controls::{
        TASKDIALOGCONFIG, TASKDIALOGCONFIG_0, TDCBF_OK_BUTTON, TDF_USE_HICON_MAIN,
    };

    let title_w = wide(title);
    let content_w = wide(content);

    // SAFETY: 生存中の Vec から借りたワイド文字列ポインタと、呼び出し側が保持する HICON で
    // TASKDIALOGCONFIG を埋め、task_dialog_indirect が返るまで有効。
    unsafe {
        let mut config: TASKDIALOGCONFIG = std::mem::zeroed();
        config.cbSize = std::mem::size_of::<TASKDIALOGCONFIG>() as u32;
        config.pszWindowTitle = title_w.as_ptr();
        // メインアイコンにカスタム HICON を据える (union はまとめて代入し、packed フィールドへの
        // 参照生成を避ける)。TDF_USE_HICON_MAIN で「標準アイコンではなく HICON」を指示する。
        // カスタム HICON はシステム音を鳴らさない (標準情報アイコンとの決定的な違い, FR-A9)。
        config.Anonymous1 = TASKDIALOGCONFIG_0 { hMainIcon: hicon };
        config.dwFlags = TDF_USE_HICON_MAIN;
        config.pszContent = content_w.as_ptr();
        config.dwCommonButtons = TDCBF_OK_BUTTON;
        task_dialog_indirect(&config).unwrap_or(false)
    }
}

/// MessageBox を出す (TaskDialog フォールバック / エラー通知)。`warn=true` で警告
/// アイコン (+警告音)、`false` ではアイコンを付けない。標準情報アイコンは対応するシステム音
/// (アスタリスク) を鳴らすため、無音化目的で情報ダイアログにはアイコンを付けない。owner HWND は
/// null のトップレベルモーダル。
fn message_box(title: &str, text: &str, warn: bool) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{MB_ICONWARNING, MB_OK, MessageBoxW};
    let text_w = wide(text);
    let title_w = wide(title);
    // 情報ダイアログ (warn=false) はアイコン無し = 無音。警告のみ警告アイコン + 音を残す。
    let style = if warn { MB_OK | MB_ICONWARNING } else { MB_OK };
    // SAFETY: 生存中の Vec から借りたワイド文字列ポインタで MessageBox を 1 回呼ぶ。
    unsafe {
        MessageBoxW(
            std::ptr::null_mut(),
            text_w.as_ptr(),
            title_w.as_ptr(),
            style,
        );
    }
}

/// 共有された文字列シグナル (`last_error` / 切替保留理由) を読み取る
/// (UI スレッドから tokio 側 Mutex を短くロック)。
fn shared_text(signal: &Mutex<Option<String>>) -> Option<String> {
    lock_slot(signal).clone()
}

/// poison を無視して中身へ触る。
///
/// トレイが握る `Mutex` はどれも **文字列 1 個 / 小さな値 1 個の受け渡し口**で、保持中に
/// パニックしても壊れる不変条件を持たない。それを素の `lock().ok()` / `if let Ok` で扱うと、
/// **一度でも poison した口が永久に沈黙する** — 通知が二度と出ない、ツールチップが Error の
/// 理由を失う、メニューが自動起動の診断を反映しなくなる、といった無診断の機能停止になる。
/// 「壊れていないデータを、壊れたかもしれないという理由だけで捨てる」側の危険のほうが大きい。
fn lock_slot<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// 状態ラベルのツールチップ。Error / Waiting 時は詳細 (エラー理由 / 出現待ち理由) を
/// 付して赤・水色アイコンを自己診断可能にする (詳細不明なら付さない)。
/// Running で切替保留 (`pending`) があるときは「実行中 (切替待ち: 理由)」を併記し、
/// 稼働継続のまま `.wslconfig` 変更の貼り替えが保留中であることを伝える (FR-A10)。
/// ログ書込失敗が累積している場合は、状態に関わらず注意表示を付す (FR-L7)。
/// stdout 縮退 (`stdout_fallback`) は「件数」ではなく恒久 degraded の状態なので、合算件数とは別の
/// 専用文言で併記する (監査ログがファイルへ残っていない旨。常駐の GUI subsystem では stdout 不可視)。
/// `startup_warn` は自動起動登録の常設注意 (パス切れ / Windows 無効化)。一定時間で消える
/// notice と違い、状態が解消するまで出し続ける。
fn tooltip(
    state: AppState,
    detail: Option<&str>,
    pending: Option<&str>,
    degraded_count: u64,
    stopped: StoppedSinks,
    stdout_fallback: bool,
    startup_warn: Option<&str>,
) -> String {
    let base = match (state, pending, detail) {
        (AppState::Running, Some(reason), _) => {
            format!(
                "wslproxy - {} (切替待ち: {})",
                state.label(),
                truncate_reason(reason)
            )
        }
        (AppState::Error | AppState::Waiting, _, Some(reason)) => {
            format!("wslproxy - {}: {}", state.label(), truncate_reason(reason))
        }
        _ => format!("wslproxy - {}", state.label()),
    };
    // 件数 (累積) と停止 (現在状態) を別語彙で示す (ADR-0007: 足し合わせない)。sink 名は出さず
    // 「停止あり」までとし、どの sink かは「状態」ダイアログ側に寄せる (表示責務を重複させない)。
    let mut warn = String::new();
    if degraded_count > 0 {
        warn.push_str(&format!("ログ劣化 累積{degraded_count}件"));
    }
    if stopped.any() {
        if !warn.is_empty() {
            warn.push_str(" / ");
        }
        warn.push_str("ログ停止あり");
    }
    let mut out = if warn.is_empty() {
        base
    } else {
        format!("{base} ⚠ {warn}")
    };
    // stdout 縮退は件数でも停止でもない別軸の恒久 degraded のため専用文言で併記する。
    if stdout_fallback {
        out.push_str(" ⚠ 監査ログ未保存 (stdout 縮退)");
    }
    // 自動起動登録の常設注意。dup/report notice (一定時間ホールド) とは別軸で、
    // パス切れ / Windows 無効化が解消するまで出し続ける。
    if let Some(w) = startup_warn {
        out.push_str(" ⚠ ");
        out.push_str(w);
    }
    out
}

/// ツールチップ長 (NOTIFYICONDATA szTip は ~128 文字) に収まるよう理由を 1 行へ丸める。
fn truncate_reason(reason: &str) -> String {
    const MAX_CHARS: usize = 80;
    let one_line: String = reason
        .chars()
        .map(|c| if c == '\n' || c == '\r' { ' ' } else { c })
        .collect();
    if one_line.chars().count() <= MAX_CHARS {
        one_line
    } else {
        let mut t: String = one_line.chars().take(MAX_CHARS).collect();
        t.push('…');
        t
    }
}

/// 接続ログレポートの失敗通知中のツールチップ (balloon 縮退表示, FR-R)。
fn report_tooltip(state: AppState, msg: &str) -> String {
    format!(
        "wslproxy - {} (接続ログレポート: {})",
        state.label(),
        truncate_reason(msg)
    )
}

/// 「ライブトラフィック」の失敗通知中のツールチップ (balloon 縮退表示, FR-D7)。
fn live_traffic_tooltip(state: AppState, msg: &str) -> String {
    format!(
        "wslproxy - {} (ライブトラフィック: {})",
        state.label(),
        truncate_reason(msg)
    )
}

/// 更新項目は `ログオン時に自動起動` の直下。live_traffic 導線があるとその分だけ後ろへずれる。
fn repair_menu_pos(live_traffic_in_menu: bool) -> usize {
    if live_traffic_in_menu { 9 } else { 8 }
}

/// スタートアップ登録トグルの失敗通知中のツールチップ (balloon 縮退表示, FR-A9 / AC-45)。
fn startup_tooltip(state: AppState, msg: &str) -> String {
    format!(
        "wslproxy - {} (自動起動: {})",
        state.label(),
        truncate_reason(msg)
    )
}

fn apply_menu_enabled(
    state: AppState,
    start: &tray_icon::menu::MenuItem,
    pause: &tray_icon::menu::MenuItem,
    restart: &tray_icon::menu::MenuItem,
    _stop: &tray_icon::menu::MenuItem,
) {
    // 開始: 一時停止中 / エラー時に有効 (未起動からの再開・再試行)。
    start.set_enabled(matches!(state, AppState::Paused | AppState::Error));
    // 一時停止: 実行中 / 出現待ち中 (待機を止める)。
    pause.set_enabled(matches!(state, AppState::Running | AppState::Waiting));
    // 再起動: 実行中 / 一時停止中 / エラー / 出現待ち中。
    restart.set_enabled(matches!(
        state,
        AppState::Running | AppState::Paused | AppState::Error | AppState::Waiting
    ));
    // 終了: 常に有効 (_stop は変更しない)。
}

#[cfg(test)]
mod tests {
    use super::*;

    /// poison した Mutex からでも値を読み書きできること。
    ///
    /// トレイの受け渡し口は素の `lock().ok()` で扱われていたため、**一度 poison すると
    /// その口が永久に沈黙**していた — 通知が二度と出ない / ツールチップが Error の理由を
    /// 失う、という無診断の機能停止になる。しかも「見た目は普通に動いているのに、ある
    /// 種類の情報だけが出なくなる」ので気づけない。
    #[test]
    fn lock_slot_recovers_from_poison() {
        let slot: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(Some("before".into())));
        let poisoner = Arc::clone(&slot);
        // ロックを保持したままパニックさせて poison させる。
        let _ = std::thread::spawn(move || {
            let _g = poisoner.lock().unwrap();
            panic!("poison させるための意図的なパニック");
        })
        .join();
        assert!(slot.lock().is_err(), "前提: poison している");

        assert_eq!(
            shared_text(&slot).as_deref(),
            Some("before"),
            "poison 後も直前の値を読める (素の lock().ok() では None になっていた)"
        );
        *lock_slot(&slot) = Some("after".into());
        assert_eq!(
            shared_text(&slot).as_deref(),
            Some("after"),
            "poison 後も書き込める (通知の口が沈黙しない)"
        );
        assert_eq!(
            lock_slot(&slot).take().as_deref(),
            Some("after"),
            "poison 後も take できる (UI ループが 1 回だけ消費する経路)"
        );
        assert!(shared_text(&slot).is_none(), "take 後は空");
    }

    #[test]
    fn error_tooltip_includes_reason() {
        let t = tooltip(
            AppState::Error,
            Some("network_mode が未指定です"),
            None,
            0,
            StoppedSinks::default(),
            false,
            None,
        );
        assert!(t.contains("エラー"));
        assert!(t.contains("network_mode が未指定です"));
    }

    #[test]
    fn error_tooltip_without_reason_is_label_only() {
        let t = tooltip(
            AppState::Error,
            None,
            None,
            0,
            StoppedSinks::default(),
            false,
            None,
        );
        assert_eq!(t, "wslproxy - エラー");
    }

    #[test]
    fn non_error_state_ignores_reason() {
        // Running などでは理由を付さない (stale な last_error を出さない)。
        let t = tooltip(
            AppState::Running,
            Some("古いエラー"),
            None,
            0,
            StoppedSinks::default(),
            false,
            None,
        );
        assert_eq!(t, "wslproxy - 実行中");
        assert!(!t.contains("古いエラー"));
    }

    #[test]
    fn waiting_tooltip_includes_reason() {
        // 出現待ち中は理由を付して水色アイコンを自己診断可能にする。
        let t = tooltip(
            AppState::Waiting,
            Some("vEthernet(WSL) 出現待ち"),
            None,
            0,
            StoppedSinks::default(),
            false,
            None,
        );
        assert!(t.contains("待機中"));
        assert!(t.contains("vEthernet(WSL) 出現待ち"));
    }

    #[test]
    fn running_pending_tooltip_shows_rebind_reason() {
        // 切替保留 (稼働中 pending): 実行中のまま保留理由を併記する (FR-A10)。
        // 本件シナリオ: Mirrored bind 稼働中に .wslconfig を NAT 化、vEthernet 出現待ち。
        let t = tooltip(
            AppState::Running,
            None,
            Some("NAT と判定しましたが vEthernet(WSL) アダプタが未検出です"),
            0,
            StoppedSinks::default(),
            false,
            None,
        );
        assert!(t.contains("実行中"), "{t}");
        assert!(t.contains("切替待ち"), "{t}");
        assert!(t.contains("vEthernet"), "{t}");
        // Running 以外 (例: 待機中) では pending を付さない (待機理由側で表現する)。
        let w = tooltip(
            AppState::Waiting,
            Some("出現待ち"),
            Some("保留"),
            0,
            StoppedSinks::default(),
            false,
            None,
        );
        assert!(!w.contains("切替待ち"));
    }

    #[test]
    fn tooltip_surfaces_degradation_count_and_stopped_distinctly() {
        // ログ劣化件数 (write+drop の累積) は「ログ劣化 累積N件」で出す (ADR-0007)。
        let none = StoppedSinks::default();
        let t = tooltip(AppState::Running, None, None, 3, none, false, None);
        assert!(t.contains("実行中"));
        assert!(t.contains("ログ劣化 累積3件"), "{t}");
        assert!(
            !t.contains("停止"),
            "停止 sink が無ければ停止表示は出さない: {t}"
        );
        // 現在停止 sink (件数とは別軸の current state) は「ログ停止あり」で出す (sink 名は出さない)。
        let stopped = tooltip(
            AppState::Running,
            None,
            None,
            0,
            StoppedSinks::from_bits(0b01),
            false,
            None,
        );
        assert!(stopped.contains("ログ停止あり"), "{stopped}");
        assert!(
            !stopped.contains("conn"),
            "tray は sink 名を出さない: {stopped}"
        );
        assert!(
            !stopped.contains("累積"),
            "件数 0 なら劣化件数は出さない: {stopped}"
        );
        // 両方あるときは件数と停止を別語彙で併記する (足し合わせない)。
        let both = tooltip(
            AppState::Running,
            None,
            None,
            3,
            StoppedSinks::from_bits(0b10),
            false,
            None,
        );
        assert!(both.contains("ログ劣化 累積3件"), "{both}");
        assert!(both.contains("ログ停止あり"), "{both}");
        // どちらも無ければ注意表示は出さない。
        let clean = tooltip(AppState::Running, None, None, 0, none, false, None);
        assert!(!clean.contains("ログ劣化"));
        assert!(!clean.contains("停止"));
    }

    #[test]
    fn tooltip_surfaces_stdout_fallback_distinctly() {
        // stdout 縮退は「件数」でも「停止」でもない別軸の恒久 degraded のため、専用文言で出す。
        // 件数・停止 0 でも単独で surface する (FR-L7)。
        let none = StoppedSinks::default();
        let t = tooltip(AppState::Running, None, None, 0, none, true, None);
        assert!(t.contains("監査ログ未保存"), "{t}");
        assert!(!t.contains("ログ劣化"), "件数表示とは独立: {t}");
        // 件数も縮退も両方あるときは両方併記する。
        let both = tooltip(AppState::Running, None, None, 2, none, true, None);
        assert!(both.contains("ログ劣化 累積2件"), "{both}");
        assert!(both.contains("監査ログ未保存"), "{both}");
        // 縮退なしでは出さない。
        let clean = tooltip(AppState::Running, None, None, 0, none, false, None);
        assert!(!clean.contains("監査ログ未保存"));
    }

    #[test]
    fn tooltip_surfaces_startup_warn_persistently() {
        // 自動起動の常設注意 (パス切れ / Windows 無効化) は他の注意と独立の軸で併記する。
        let none = StoppedSinks::default();
        let t = tooltip(
            AppState::Running,
            None,
            None,
            0,
            none,
            false,
            Some("自動起動: 登録先が見つかりません"),
        );
        assert!(t.contains("実行中"), "{t}");
        assert!(t.contains("⚠ 自動起動: 登録先が見つかりません"), "{t}");
        // ログ劣化と併存しても両方出る。
        let both = tooltip(
            AppState::Running,
            None,
            None,
            2,
            none,
            false,
            Some("自動起動: Windows により無効化"),
        );
        assert!(both.contains("ログ劣化 累積2件"), "{both}");
        assert!(both.contains("自動起動: Windows により無効化"), "{both}");
        // 注意なしでは出さない。
        let clean = tooltip(AppState::Running, None, None, 0, none, false, None);
        assert!(!clean.contains("自動起動"), "{clean}");
    }

    #[test]
    fn startup_repair_item_shows_only_exe_path_problems() {
        // トグル名は常に固定し、登録先 exe の不在・相違時だけ更新項目へ理由を付ける。
        let normal = StartupDiag {
            registered: true,
            ..Default::default()
        };
        assert!(!normal.needs_path_update());
        assert_eq!(startup_repair_text(&normal), "自動起動のパスを更新");
        let dangling = StartupDiag {
            registered: true,
            dangling: true,
            disabled: true, // 併発時はパス切れを優先する
            ..Default::default()
        };
        assert!(dangling.needs_path_update());
        assert_eq!(
            startup_repair_text(&dangling),
            "自動起動のパスを更新 (自動起動で指定された実行ファイルが見つかりません)"
        );
        let disabled = StartupDiag {
            registered: true,
            disabled: true,
            ..Default::default()
        };
        assert!(!disabled.needs_path_update());
        let mismatch = StartupDiag {
            registered: true,
            mismatch: true,
            ..Default::default()
        };
        assert!(mismatch.needs_path_update());
        assert_eq!(
            startup_repair_text(&mismatch),
            "自動起動のパスを更新 (自動起動で指定された実行ファイルが異なります)"
        );
    }

    /// メニュー項目の ID 列 (separator も 1 項目として並ぶ)。位置の契約をマジックナンバーでは
    /// なく**並び**で確かめるために使う。
    fn menu_item_ids(menu: &Menu) -> Vec<String> {
        menu.items()
            .iter()
            .map(|k| k.id().as_ref().to_string())
            .collect()
    }

    /// `自動起動のパスを更新` は **`ログオン時に自動起動` の直下**に入る (導線設計)。
    ///
    /// 挿入位置は `repair_menu_pos` のマジックナンバー (9 / 8) で、`TrayMenu::new` の append 順に
    /// 暗黙依存している。**既存テストは第 2 引数がすべて `false` で、live_traffic は既定 ON
    /// なので production の主経路 (`true`) が未検証だった**。
    ///
    /// ずれたときの壊れ方が重い: 起動時は `run_tray` の `TrayMenu::new(..)?` が Err を返して
    /// **トレイが一切出ず** (daemon だけ走る)、診断変更に伴う再構築時は `if let Ok(new_menu)` が
    /// 黙って旧メニューを保持して**更新項目が二度と現れない**。しかも位置が「範囲内だが違う場所」
    /// へずれた場合は Err にすらならないので、件数ではなく並びで固定する。
    #[test]
    fn repair_item_sits_directly_below_startup_toggle() {
        let needs_update = StartupDiag {
            registered: true,
            dangling: true,
            ..Default::default()
        };
        for live_traffic_in_menu in [false, true] {
            let menu = TrayMenu::new(&needs_update, live_traffic_in_menu)
                .unwrap_or_else(|e| panic!("live_traffic={live_traffic_in_menu}: {e}"));
            let ids = menu_item_ids(&menu.menu);
            let startup = ids
                .iter()
                .position(|id| id == "startup")
                .unwrap_or_else(|| panic!("startup が無い: {ids:?}"));
            let repair = ids
                .iter()
                .position(|id| id == "startup_repair")
                .unwrap_or_else(|| panic!("startup_repair が無い: {ids:?}"));
            assert_eq!(
                repair,
                startup + 1,
                "live_traffic={live_traffic_in_menu}: 更新項目はトグルの直下: {ids:?}"
            );
            // `live_traffic` の有無で 1 つずれる、という前提そのものも固定する。
            assert_eq!(
                repair,
                repair_menu_pos(live_traffic_in_menu),
                "live_traffic={live_traffic_in_menu}: repair_menu_pos が実配置と一致する"
            );
        }
    }

    /// live_traffic 導線の有無で項目数が 1 つだけ変わる (既定 ON 側も含めて固定する)。
    #[test]
    fn live_traffic_entry_adds_exactly_one_item() {
        let normal = StartupDiag {
            registered: true,
            ..Default::default()
        };
        let off = TrayMenu::new(&normal, false).unwrap().menu.items().len();
        let on = TrayMenu::new(&normal, true).unwrap().menu.items().len();
        assert_eq!(on, off + 1, "導線 1 つぶんだけ増える (off={off} on={on})");
        assert!(
            menu_item_ids(&TrayMenu::new(&normal, true).unwrap().menu)
                .contains(&"live_traffic".to_string()),
            "既定 ON では導線がメニューに出る"
        );
        assert!(
            !menu_item_ids(&TrayMenu::new(&normal, false).unwrap().menu)
                .contains(&"live_traffic".to_string()),
            "opt-out ではメニューから外れる (FR-A)"
        );
    }

    #[test]
    fn tray_menu_keeps_toggle_name_and_filters_update_item() {
        let normal = StartupDiag {
            registered: true,
            ..Default::default()
        };
        let normal_menu = TrayMenu::new(&normal, false).unwrap();
        assert_eq!(normal_menu.item_startup.text(), "ログオン時に自動起動");
        assert_eq!(normal_menu.menu.items().len(), 10);

        let mismatch = StartupDiag {
            registered: true,
            mismatch: true,
            ..Default::default()
        };
        let mismatch_menu = TrayMenu::new(&mismatch, false).unwrap();
        assert_eq!(mismatch_menu.item_startup.text(), "ログオン時に自動起動");
        assert_eq!(
            mismatch_menu.item_repair.text(),
            "自動起動のパスを更新 (自動起動で指定された実行ファイルが異なります)"
        );
        assert_eq!(mismatch_menu.menu.items().len(), 11);

        let disabled = StartupDiag {
            registered: true,
            disabled: true,
            ..Default::default()
        };
        let disabled_menu = TrayMenu::new(&disabled, false).unwrap();
        assert_eq!(disabled_menu.menu.items().len(), 10);
    }

    #[test]
    fn startup_menu_waits_for_check_result_after_diag_update() {
        // 診断だけ先着した場合は、チェック結果を受信するまで操作不可にする。
        assert!(startup_menu_should_be_disabled(false, true));
        assert!(startup_menu_should_be_disabled(true, false));
        assert!(!startup_menu_should_be_disabled(false, false));
    }

    #[test]
    fn startup_warn_covers_dangling_and_disabled_only() {
        // 常設ツールチップ注意はパス切れと Windows 無効化のみ。mismatch は意図的かも
        // しれないため項目テキストの情報提示に留める (注意は出さない)。
        assert_eq!(startup_warn(&StartupDiag::default()), None);
        let dangling = StartupDiag {
            registered: true,
            dangling: true,
            ..Default::default()
        };
        assert_eq!(
            startup_warn(&dangling),
            Some("自動起動: 登録先が見つかりません")
        );
        let disabled = StartupDiag {
            registered: true,
            disabled: true,
            ..Default::default()
        };
        assert_eq!(
            startup_warn(&disabled),
            Some("自動起動: Windows により無効化")
        );
        let mismatch = StartupDiag {
            registered: true,
            mismatch: true,
            ..Default::default()
        };
        assert_eq!(startup_warn(&mismatch), None);
    }

    #[test]
    fn long_reason_is_truncated_and_single_line() {
        let long = "あ".repeat(200);
        let out = truncate_reason(&format!("先頭\n{long}"));
        // 改行は潰れ、80 文字 + 省略記号に丸まる。
        assert!(!out.contains('\n'));
        assert!(out.ends_with('…'));
        assert_eq!(out.chars().count(), 81);
    }

    #[test]
    fn short_reason_is_preserved() {
        assert_eq!(truncate_reason("bind 失敗"), "bind 失敗");
    }

    #[test]
    fn report_tooltip_includes_reason_and_state() {
        // 接続ログレポート失敗通知は状態ラベルと理由を 1 行で出す (FR-R / FR-A12)。
        let t = report_tooltip(AppState::Running, "CLI を解決できません: not found");
        assert!(t.contains("実行中"), "{t}");
        assert!(t.contains("接続ログレポート"), "{t}");
        assert!(t.contains("CLI を解決できません"), "{t}");
    }

    #[test]
    fn live_traffic_tooltip_includes_reason_and_state() {
        // ライブトラフィック操作の失敗通知は状態ラベルと理由を 1 行で出す (FR-D7 / FR-A12)。
        let t = live_traffic_tooltip(AppState::Running, "ライブトラフィックは無効です");
        assert!(t.contains("実行中"), "{t}");
        assert!(t.contains("ライブトラフィック"), "{t}");
        assert!(t.contains("無効"), "{t}");
    }

    #[test]
    fn startup_tooltip_includes_reason_and_state() {
        // スタートアップ登録トグルの失敗通知は状態ラベルと理由を 1 行で出す (FR-A9 / AC-45 /
        // FR-A12)。ダイアログではなく notice 縮退表示で surface する。
        let t = startup_tooltip(
            AppState::Running,
            "自動起動の登録に失敗: Run キーを開けません",
        );
        assert!(t.contains("実行中"), "{t}");
        assert!(t.contains("自動起動"), "{t}");
        assert!(t.contains("Run キーを開けません"), "{t}");
    }

    #[test]
    fn version_info_body_includes_pkg_version() {
        // バージョン情報ダイアログ本文に、ビルド版数 (CARGO_PKG_VERSION) と製品名が載る。
        let body = version_info_body();
        assert!(body.contains(env!("CARGO_PKG_VERSION")));
        assert!(body.contains("wslproxy"));
    }

    #[test]
    fn rgba_to_bgra_swaps_red_blue_keeps_alpha() {
        // 2px: (R,G,B,A) を (B,G,R,A) へ。R↔B を入替え、A は不変。
        let rgba = [10u8, 20, 30, 40, 50, 60, 70, 80];
        let bgra = rgba_to_bgra(&rgba);
        assert_eq!(bgra, vec![30, 20, 10, 40, 70, 60, 50, 80]);
    }

    #[test]
    fn brand_hicon_builds_from_embedded_ico() {
        // 埋め込み .ico をデコードして CreateDIBSection + CreateIconIndirect まで通る (GDI 健全性の
        // 番兵)。ウィンドウ生成を伴わない GDI 呼び出しのため GUI セッション不要。drop で DestroyIcon。
        let icon =
            brand_hicon(TRAY_ICON_SIZE).expect("brand HICON should build from embedded .ico");
        assert!(!icon.0.is_null());
    }

    #[test]
    fn brand_decodes_to_requested_size() {
        // 埋め込み .ico に 32x32 エントリがあり RGBA へ復号できる (アセット存在の番兵)。
        let (rgba, w, h) = decode_brand(TRAY_ICON_SIZE).expect("brand ico should decode");
        assert_eq!((w, h), (TRAY_ICON_SIZE, TRAY_ICON_SIZE));
        assert_eq!(rgba.len(), (w * h * 4) as usize);
    }

    #[test]
    fn small_icon_size_is_positive() {
        // 状態ダイアログのキャプションアイコン寸法。SM_CXSMICON が 0/失敗でも TRAY_ICON_SIZE へ
        // フォールバックするため、常に正の寸法が返る (FR-A9 / AC-40)。
        assert!(small_icon_size() > 0);
    }

    #[test]
    fn brand_hicon_builds_at_caption_size() {
        // 状態ダイアログのタイトルバー用に、小アイコン寸法でもブランド HICON を生成できる
        // (キャプションアイコン経路の番兵)。drop で DestroyIcon。
        let icon =
            brand_hicon(small_icon_size()).expect("brand HICON should build at caption icon size");
        assert!(!icon.0.is_null());
    }

    #[test]
    fn badge_geometry_is_pinned_at_representative_sizes() {
        // `badge_center` を実装と共有しただけでは、係数を変えてもテストが同じ式で追随して
        // 配置の回帰を検出できない。代表サイズの**実数値**をここで固定する。
        // 32px: r=round(32*0.28)=9 / border=round(9*0.20)=2 / 中心=(32-9, 32-9)。
        let r = badge_radius(TRAY_ICON_SIZE, TRAY_ICON_SIZE);
        assert_eq!(r, 9, "トレイ既定サイズのバッジ半径");
        assert_eq!(badge_border(r), 2, "トレイ既定サイズのふち幅");
        assert_eq!(badge_center(TRAY_ICON_SIZE, TRAY_ICON_SIZE), (23, 23));
        // 非正方は短辺基準。
        assert_eq!(badge_radius(64, 32), 9);
        // 極小でもふちは最低 1px (round では 0 に落ちる領域)。
        assert_eq!(badge_border(badge_radius(8, 8)), 1);
    }

    #[test]
    fn badge_is_composited_at_corner_and_preserves_base() {
        let (w, h) = (32u32, 32u32);
        // 基底は一様 (10,10,10,10)。バッジ外は不変、右下中心は状態色になることを確認する。
        let base = vec![10u8; (w * h * 4) as usize];
        let rgb = state_color(AppState::Error); // 赤
        let out = composite_badge(&base, w, h, rgb, None);
        assert_eq!(out.len(), base.len());
        // 左上隅 (バッジ外) は基底のまま。
        assert_eq!(&out[0..4], &[10, 10, 10, 10]);
        // 右下バッジ中心は状態色 + 不透明。中心は composite_badge と同じ `badge_center` から得る
        // (式を再掲すると係数変更に追随してしまい、配置の回帰を検出できない)。
        let (cx, cy) = badge_center(w, h);
        let (cx, cy) = (cx as u32, cy as u32);
        let idx = ((cy * w + cx) * 4) as usize;
        assert_eq!(&out[idx..idx + 4], &[rgb[0], rgb[1], rgb[2], 255]);
    }

    #[test]
    fn pending_badge_is_two_tone() {
        // 切替保留 (FR-A10): バッジは縦割りツートーン (左=実行中の緑 / 右=待機中の
        // 水色)。バッジ中心 (cx,cy) の左右 1px で塗り分けを確認する (ふち幅より内側)。
        let (w, h) = (32u32, 32u32);
        let base = vec![10u8; (w * h * 4) as usize];
        let green = state_color(AppState::Running);
        let cyan = state_color(AppState::Waiting);
        let out = composite_badge(&base, w, h, green, Some(cyan));
        let (cx, cy) = badge_center(w, h);
        let (cx, cy) = (cx as u32, cy as u32);
        let left = ((cy * w + (cx - 1)) * 4) as usize;
        let right = ((cy * w + cx) * 4) as usize;
        assert_eq!(&out[left..left + 4], &[green[0], green[1], green[2], 255]);
        assert_eq!(&out[right..right + 4], &[cyan[0], cyan[1], cyan[2], 255]);
    }

    #[test]
    fn resolve_checked_success_adopts_target_without_reread() {
        // 成功時は target をそのまま採用し、reread (status 読み直し) は呼ばない。呼ばれたら panic
        // するクロージャで「成功経路ではレジストリを読まない」遅延不変条件を assert する。
        let panic_reread =
            || -> Result<Option<String>, String> { panic!("status() must not run on success") };
        assert!(resolve_checked(true, Ok(()), panic_reread));
        let panic_reread2 =
            || -> Result<Option<String>, String> { panic!("status() must not run on success") };
        assert!(!resolve_checked(false, Ok(()), panic_reread2));
    }

    #[test]
    fn resolve_checked_failure_registered_is_checked() {
        // 失敗 + 読み直しが登録済 (Ok(Some)) なら、target に依らず checked=true。
        assert!(resolve_checked(true, Err("x".into()), || Ok(Some(
            "p".into()
        ))));
        assert!(resolve_checked(false, Err("x".into()), || Ok(Some(
            "p".into()
        ))));
    }

    #[test]
    fn resolve_checked_failure_unregistered_is_unchecked() {
        // 失敗 + 読み直しが未登録 (Ok(None)) なら、target に依らず checked=false。
        assert!(!resolve_checked(true, Err("x".into()), || Ok(None)));
        assert!(!resolve_checked(false, Err("x".into()), || Ok(None)));
    }

    #[test]
    fn resolve_checked_failure_reread_err_keeps_pre_toggle_state() {
        // 失敗 + 読み直しも失敗 (Err) なら、変更前の表示状態 (= !target) を保つ。target=true で
        // false、target=false で true となり、Ok(None) 経路 (常に false) と区別できる。
        assert!(!resolve_checked(true, Err("x".into()), || Err(
            "reread".into()
        )));
        assert!(resolve_checked(false, Err("x".into()), || Err(
            "reread".into()
        )));
    }

    #[test]
    fn encode_decode_check_round_trips() {
        // 1=checked / 2=unchecked / 0=保留なし のワンショット符号化が往復する。
        assert_eq!(encode_check(true), 1);
        assert_eq!(encode_check(false), 2);
        for b in [true, false] {
            assert_eq!(decode_check(encode_check(b)), Some(b));
            // spawn 失敗ロールバックは encode_check(!target) で変更前状態を戻す。
            assert_eq!(decode_check(encode_check(!b)), Some(!b));
        }
        // 0 (swap 後の保留なし) と生産者が書かない値は None (UI ループは何もしない)。
        assert_eq!(decode_check(0), None);
        assert_eq!(decode_check(3), None);
    }
}
