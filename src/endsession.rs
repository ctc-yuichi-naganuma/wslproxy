//! セッション終了 (ログオフ / シャットダウン) の観測。
//!
//! GUI 常駐バイナリは WM_ENDSESSION を処理しないとログオフ時に無音で kill され、
//! events.jsonl に終了イベントが残らない (graceful stop の `daemon.stopped` はトレイ
//! 経由でしか出ない)。ここでは専用スレッドに**非表示のトップレベルウィンドウ** + メッセージ
//! ポンプを立て、WM_QUERYENDSESSION / WM_ENDSESSION を受けたら `daemon.stopped`
//! (`reason=logoff|shutdown`) を best-effort で 1 行書いて flush する。
//!
//! - message-only window (`HWND_MESSAGE`) はブロードキャストを受け取れないため、
//!   非表示の通常トップレベルウィンドウを使う。
//! - WM_ENDSESSION 後の書き込み猶予は短い (数百 ms) 前提のため、`LogManager::shutdown()`
//!   (drain + flush + writer join) の同期経路で durable 化する。以後このプロセスは OS に
//!   終了されるので、ロガーが閉じることは問題にならない。
//! - wParam=FALSE (セッション終了の中止) では何もしない。稀に TRUE 通知後へ中止された場合は
//!   終了イベントだけが残り、さらに `shutdown()` 済みのため生き残った daemon の以後のログは
//!   drop (degraded_drop 計上 = トレイの「ログ劣化」表示) になる。観測性の縮退であり接続処理
//!   (プロキシ本体) には影響しない (best-effort と `docs/spec/non-functional.md` に明記)。

use crate::logging::{EventFields, EventLogLevel, LogManager};
use std::sync::{Arc, OnceLock};

/// wndproc (自由関数) から共有ロガーへ到達するためのスロット。`LogManager` は reconfigure で
/// 同一 `Arc` のまま sink を貼り替えるため、起動時に 1 回 set すれば stale にならない。
static LOGS: OnceLock<Arc<LogManager>> = OnceLock::new();

/// セッション終了の監視スレッドを起動する。失敗しても常駐は継続する (FR-A12)。
/// 二重 spawn は無視する (スロットが埋まっていれば何もしない)。
pub fn spawn(logs: Arc<LogManager>) {
    if LOGS.set(logs).is_err() {
        return;
    }
    // スレッド生成失敗も後続の window 初期化失敗と同じく無音にしない (LOGS は set 済み)。
    if std::thread::Builder::new()
        .name("endsession-watch".into())
        .spawn(run_watcher)
        .is_err()
    {
        log_watcher_failure("監視スレッドを起動できませんでした");
    }
}

/// `WM_ENDSESSION` の `lParam` から終了理由を分類する (純関数)。
/// `ENDSESSION_LOGOFF` ビットが立っていればログオフ、それ以外はシャットダウン/再起動。
fn endsession_reason(lparam: usize) -> &'static str {
    // windows-sys の ENDSESSION_LOGOFF (0x80000000) と同値。lParam はビットフラグ。
    const ENDSESSION_LOGOFF: usize = 0x8000_0000;
    if lparam & ENDSESSION_LOGOFF != 0 {
        "logoff"
    } else {
        "shutdown"
    }
}

/// セッション終了イベントを記録して flush する。always-on で送出し (有界 retry)、
/// `shutdown()` で writer を drain + join して durable 化する (プロセスはこの後 OS に
/// 終了されるため、ロガーが閉じても以後の書き込みは発生しない)。
fn record_session_end(logs: &LogManager, lparam: usize) {
    logs.event(
        EventLogLevel::Info,
        true,
        "daemon.stopped",
        None,
        "セッション終了により停止します (WM_ENDSESSION)",
        EventFields::new().with("reason", endsession_reason(lparam)),
    );
    logs.shutdown();
}

/// 非表示ウィンドウを作りメッセージポンプを回す。ウィンドウクラス登録・生成に失敗したら
/// 理由を動作ログへ残して諦める (観測性の補助機構であり、常駐本体には影響させない)。
fn run_watcher() {
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DispatchMessageW, GetMessageW, MSG, RegisterClassW, TranslateMessage,
        WNDCLASSW, WS_OVERLAPPED,
    };

    let class_name = wide("wslproxy-endsession");
    // SAFETY: ウィンドウクラス登録 → 非表示トップレベルウィンドウ生成 → GetMessage ループ。
    // ポインタはすべて生存中のローカルから借りる。ウィンドウとクラスはプロセス終了時に OS が
    // 回収する (このスレッドはプロセス寿命いっぱい回り続ける)。
    unsafe {
        let hinstance = GetModuleHandleW(std::ptr::null());
        let mut wc: WNDCLASSW = std::mem::zeroed();
        wc.lpfnWndProc = Some(wndproc);
        wc.hInstance = hinstance;
        wc.lpszClassName = class_name.as_ptr();
        if RegisterClassW(&wc) == 0 {
            log_watcher_failure("ウィンドウクラスの登録に失敗しました");
            return;
        }
        // 非表示 (WS_VISIBLE なし) のトップレベルウィンドウ。message-only (HWND_MESSAGE 親)
        // では WM_ENDSESSION のブロードキャストが届かないため使わない。
        let hwnd = CreateWindowExW(
            0,
            class_name.as_ptr(),
            class_name.as_ptr(),
            WS_OVERLAPPED,
            0,
            0,
            0,
            0,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            hinstance,
            std::ptr::null(),
        );
        if hwnd.is_null() {
            log_watcher_failure("監視ウィンドウの生成に失敗しました");
            return;
        }
        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

/// 監視スレッドの初期化失敗を動作ログへ best-effort で残す (無音にしない, FR-A12)。
fn log_watcher_failure(reason: &str) {
    if let Some(logs) = LOGS.get() {
        logs.event(
            EventLogLevel::Info,
            false,
            "endsession.watch_failed",
            None,
            &format!(
                "セッション終了の監視を開始できません: {reason} (終了イベントの記録なしで継続)"
            ),
            EventFields::new(),
        );
    }
}

/// 監視ウィンドウの wndproc。WM_QUERYENDSESSION には TRUE を返して終了をブロックせず、
/// WM_ENDSESSION (wParam=TRUE) で終了イベントを書いて flush する。
///
/// # Safety
/// OS のメッセージディスパッチから呼ばれる標準的な wndproc。共有状態へは `LOGS`
/// (`OnceLock`) 経由でのみ触れる。
unsafe extern "system" fn wndproc(
    hwnd: windows_sys::Win32::Foundation::HWND,
    msg: u32,
    wparam: windows_sys::Win32::Foundation::WPARAM,
    lparam: windows_sys::Win32::Foundation::LPARAM,
) -> windows_sys::Win32::Foundation::LRESULT {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        DefWindowProcW, WM_ENDSESSION, WM_QUERYENDSESSION,
    };
    match msg {
        // 終了をブロックしない (TRUE = 終了してよい)。
        WM_QUERYENDSESSION => 1,
        WM_ENDSESSION => {
            // wParam=TRUE のときだけセッションが実際に終了する。FALSE は中止。
            if wparam != 0
                && let Some(logs) = LOGS.get()
            {
                record_session_end(logs, lparam as usize);
            }
            0
        }
        // SAFETY: 既定処理へ委譲するだけ。
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

/// NUL 終端ワイド文字列。
fn wide(s: &str) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    std::ffi::OsStr::new(s)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::logging::RotationPolicy;

    #[test]
    fn endsession_reason_distinguishes_logoff_and_shutdown() {
        // lParam の ENDSESSION_LOGOFF ビットでログオフとシャットダウンを分類する。
        assert_eq!(endsession_reason(0x8000_0000), "logoff");
        assert_eq!(endsession_reason(0), "shutdown");
        // ENDSESSION_CRITICAL (0x40000000) が併立してもログオフ判定は変わらない。
        assert_eq!(endsession_reason(0x8000_0000 | 0x4000_0000), "logoff");
        assert_eq!(endsession_reason(0x4000_0000), "shutdown");
    }

    #[test]
    fn record_session_end_writes_reason_and_flushes() {
        // WM_ENDSESSION 相当の呼び出しで daemon.stopped (reason 付き) が durable に残る。
        // shutdown() が writer を join するため、読み戻しは 1 回で決定論的。
        let dir =
            std::env::temp_dir().join(format!("wnp-endsession-{:?}", std::thread::current().id()));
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
        record_session_end(&logs, 0x8000_0000);
        let text = std::fs::read_to_string(&event).unwrap();
        let line: serde_json::Value = serde_json::from_str(text.lines().next().unwrap()).unwrap();
        assert_eq!(line["event"], "daemon.stopped");
        assert_eq!(line["fields"]["reason"], "logoff");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
