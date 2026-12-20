//! 単一インスタンス保証 (Windows named mutex, FR-A7)。
//!
//! 同一ユーザー (SID) のセッション内で 1 つの常駐プロセスだけが mutex を保持する。
//! 既存インスタンスがあれば 2nd プロセスは自分で「既に起動済み」を提示して終了する
//! (ADR-0015。制御 IPC を撤去したので既存インスタンスへ通知は送らない)。
//!
//! **この mutex はプロセス外に残った唯一の名前付きカーネルオブジェクト**で、二重起動を防ぐ
//! 仕組みはこれしかない。取得できなかったときに黙って続けないこと (AC-36)。

use std::ffi::c_void;

/// 取得した単一インスタンス mutex のガード。Drop で解放する。
pub struct InstanceGuard {
    handle: *mut c_void,
}

// CloseHandle は別スレッドからでも安全。
unsafe impl Send for InstanceGuard {}
unsafe impl Sync for InstanceGuard {}

impl Drop for InstanceGuard {
    fn drop(&mut self) {
        use windows_sys::Win32::Foundation::CloseHandle;
        if !self.handle.is_null() {
            // SAFETY: 取得した mutex ハンドルを解放するだけ。
            unsafe {
                CloseHandle(self.handle);
            }
        }
    }
}

/// 取得結果。
pub enum Acquire {
    /// このプロセスが単一インスタンスを取得した。
    ///
    /// `degraded` が `Some(code)` のときは **mutex の作成自体に失敗**し、ガード無しで続行して
    /// いる (`code` は `GetLastError`)。この状態では二重起動を検出できない — 呼び出し側は
    /// **必ず surface すること** (AC-36)。struct variant にしてあるのは、単なる bool の
    /// 返り値だと分解時に読み飛ばせてしまい、無診断の degrade がまた生まれるため。
    Acquired {
        guard: InstanceGuard,
        degraded: Option<u32>,
    },
    /// 既に別プロセスが保持している (常駐中)。
    AlreadyRunning,
}

fn mutex_name() -> String {
    let id = current_user_sid()
        .or_else(|| std::env::var("USERNAME").ok())
        .unwrap_or_else(|| "default".into());
    // セッション内 (Local) で十分。ログインユーザー単位の常駐のため。
    format!("Local\\wslproxy-instance-{id}")
}

fn wide(s: &str) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    std::ffi::OsStr::new(s)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

/// 単一インスタンス mutex を取得する。
pub fn acquire() -> Acquire {
    use windows_sys::Win32::Foundation::{CloseHandle, ERROR_ALREADY_EXISTS, GetLastError};
    use windows_sys::Win32::System::Threading::CreateMutexW;

    let name = wide(&mutex_name());
    // SAFETY: 名前付き mutex を作成。既存なら ERROR_ALREADY_EXISTS。
    unsafe {
        let handle = CreateMutexW(std::ptr::null(), 1, name.as_ptr());
        if handle.is_null() {
            // 作成自体の失敗を `AlreadyRunning` にはしない — 「mutex を作れない」と「既に
            // 常駐している」は別の事象で、前者で起動を止めると **一度も起動できなくなる**。
            // ガード無しで続行するが、単一インスタンス保証は効いていないので degrade として
            // 呼び出し側へ返す。制御 IPC の撤去 (ADR-0015) 以降、この mutex は
            // **唯一残ったプロセス外オブジェクト** = 二重起動を防ぐ最後の砦になっている。
            return Acquire::Acquired {
                guard: InstanceGuard {
                    handle: std::ptr::null_mut(),
                },
                degraded: Some(GetLastError()),
            };
        }
        if GetLastError() == ERROR_ALREADY_EXISTS {
            CloseHandle(handle);
            return Acquire::AlreadyRunning;
        }
        Acquire::Acquired {
            guard: InstanceGuard { handle },
            degraded: None,
        }
    }
}

/// 現在のユーザー SID を文字列 (`S-1-5-...`) で返す。単一インスタンス mutex の名前へ含め、
/// 同一ユーザー内に閉じるために使う (FR-A7)。制御 IPC の撤去 (ADR-0015) までは `ipc.rs` に
/// あったが、用途が IPC 固有ではないためここへ移した。
pub fn current_user_sid() -> Option<String> {
    use windows_sys::Win32::Foundation::{CloseHandle, LocalFree};
    use windows_sys::Win32::Security::Authorization::ConvertSidToStringSidW;
    use windows_sys::Win32::Security::{GetTokenInformation, TOKEN_QUERY, TOKEN_USER, TokenUser};
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    // SAFETY: 現プロセストークンからユーザー SID を取り出し文字列化するだけ。
    unsafe {
        let mut token = std::ptr::null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
            return None;
        }
        let mut len: u32 = 0;
        // 必要サイズ取得 (失敗するが len が返る)。
        GetTokenInformation(token, TokenUser, std::ptr::null_mut(), 0, &mut len);
        if len == 0 {
            CloseHandle(token);
            return None;
        }
        let mut buf = vec![0u8; len as usize];
        let ok = GetTokenInformation(token, TokenUser, buf.as_mut_ptr().cast(), len, &mut len);
        CloseHandle(token);
        if ok == 0 {
            return None;
        }
        let tu = buf.as_ptr() as *const TOKEN_USER;
        let sid = (*tu).User.Sid;
        let mut pstr: *mut u16 = std::ptr::null_mut();
        if ConvertSidToStringSidW(sid, &mut pstr) == 0 || pstr.is_null() {
            return None;
        }
        // pstr は NUL 終端ワイド文字列。
        let mut n = 0isize;
        while *pstr.offset(n) != 0 {
            n += 1;
        }
        let slice = std::slice::from_raw_parts(pstr, n as usize);
        let s = String::from_utf16_lossy(slice);
        LocalFree(pstr.cast());
        Some(s)
    }
}
