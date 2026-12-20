//! ログオン時自動起動の登録 (HKCU Run キー, FR-A11/A14)。
//!
//! 管理者権限を前提にしない。`HKCU\Software\Microsoft\Windows\CurrentVersion\Run` に
//! 常駐バイナリを `"<exe>" [--config <path>]` (subcommand 無し) で登録する。
//! 登録対象は `current_exe()` — 実行ファイルは `wslproxy.exe` 1 つで、その無引数エントリが
//! daemon 本体を兼ねるため `start` は付けない (FR-A14 / ADR-0014)。config-file-first 方針の
//! ため、登録値に焼き込むのは `--config` のみ。その他の CLI 上書きは設定ファイルへ寄せる。

use std::path::{Path, PathBuf};

const RUN_SUBKEY: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\Run";
/// タスクマネージャ「スタートアップ アプリ」/ IT ポリシーによる有効/無効の状態キー。
/// Run 値が存在しても、ここで無効化されていると Windows は起動しない。値は非公開形式の
/// REG_BINARY のため判定は best-effort とする。
const APPROVED_SUBKEY: &str =
    "Software\\Microsoft\\Windows\\CurrentVersion\\Explorer\\StartupApproved\\Run";
const VALUE_NAME: &str = "wslproxy";

fn wide(s: &str) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    std::ffi::OsStr::new(s)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

/// 登録するコマンドライン文字列を組み立てる。パスはスペース対応で quote する。
/// GUI バイナリの無引数エントリが daemon 本体を兼ねるため subcommand は付けない (FR-A14)。
pub fn build_command_line(exe: &Path, config: Option<&Path>) -> String {
    let mut s = format!("\"{}\"", exe.display());
    if let Some(cfg) = config {
        s.push_str(&format!(" --config \"{}\"", cfg.display()));
    }
    s
}

/// 自動起動を登録する (既存値は上書き = 冪等更新)。
pub fn enable(config: Option<&Path>) -> Result<String, String> {
    use windows_sys::Win32::System::Registry::{
        HKEY_CURRENT_USER, KEY_SET_VALUE, REG_SZ, RegCloseKey, RegOpenKeyExW, RegSetValueExW,
    };

    // 登録対象は実行中の自分自身 (FR-A14)。実行ファイルが `wslproxy.exe` 1 つになったため、
    // 同フォルダの兄弟 exe を解決する間接は不要 (ADR-0014)。
    let exe = std::env::current_exe().map_err(|e| format!("exe パス取得失敗: {e}"))?;
    let command = build_command_line(&exe, config);

    let subkey = wide(RUN_SUBKEY);
    let value_name = wide(VALUE_NAME);
    let data = wide(&command); // REG_SZ は NUL 終端ワイド文字列。

    // SAFETY: HKCU の Run キーを開いて REG_SZ 値を書くだけ。
    unsafe {
        let mut hkey = std::ptr::null_mut();
        let rc = RegOpenKeyExW(
            HKEY_CURRENT_USER,
            subkey.as_ptr(),
            0,
            KEY_SET_VALUE,
            &mut hkey,
        );
        if rc != 0 {
            return Err(format!("Run キーを開けません (エラー {rc})"));
        }
        let byte_len = (data.len() * std::mem::size_of::<u16>()) as u32;
        let rc = RegSetValueExW(
            hkey,
            value_name.as_ptr(),
            0,
            REG_SZ,
            data.as_ptr().cast(),
            byte_len,
        );
        RegCloseKey(hkey);
        if rc != 0 {
            return Err(format!("登録値の書き込みに失敗 (エラー {rc})"));
        }
    }
    Ok(command)
}

/// 自動起動を解除する。未登録なら冪等成功扱いにする。
pub fn disable() -> Result<(), String> {
    use windows_sys::Win32::Foundation::ERROR_FILE_NOT_FOUND;
    use windows_sys::Win32::System::Registry::{
        HKEY_CURRENT_USER, KEY_SET_VALUE, RegCloseKey, RegDeleteValueW, RegOpenKeyExW,
    };

    let subkey = wide(RUN_SUBKEY);
    let value_name = wide(VALUE_NAME);
    // SAFETY: HKCU の Run キーから値を削除するだけ。
    unsafe {
        let mut hkey = std::ptr::null_mut();
        let rc = RegOpenKeyExW(
            HKEY_CURRENT_USER,
            subkey.as_ptr(),
            0,
            KEY_SET_VALUE,
            &mut hkey,
        );
        if rc != 0 {
            return Err(format!("Run キーを開けません (エラー {rc})"));
        }
        let rc = RegDeleteValueW(hkey, value_name.as_ptr());
        RegCloseKey(hkey);
        if rc != 0 && rc != ERROR_FILE_NOT_FOUND {
            return Err(format!("登録値の削除に失敗 (エラー {rc})"));
        }
    }
    Ok(())
}

/// 現在の登録値 (`REG_SZ`) を返す。未登録なら `None`。
pub fn status() -> Result<Option<String>, String> {
    use windows_sys::Win32::System::Registry::{
        HKEY_CURRENT_USER, KEY_QUERY_VALUE, RegCloseKey, RegOpenKeyExW, RegQueryValueExW,
    };

    let subkey = wide(RUN_SUBKEY);
    let value_name = wide(VALUE_NAME);
    // SAFETY: HKCU の Run キーから値を読むだけ。
    unsafe {
        let mut hkey = std::ptr::null_mut();
        let rc = RegOpenKeyExW(
            HKEY_CURRENT_USER,
            subkey.as_ptr(),
            0,
            KEY_QUERY_VALUE,
            &mut hkey,
        );
        if rc != 0 {
            return Err(format!("Run キーを開けません (エラー {rc})"));
        }
        let mut byte_len: u32 = 0;
        // サイズ取得。
        let rc = RegQueryValueExW(
            hkey,
            value_name.as_ptr(),
            std::ptr::null(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut byte_len,
        );
        if rc != 0 {
            RegCloseKey(hkey);
            // 値が無い場合も含めて未登録扱い。
            return Ok(None);
        }
        let mut buf = vec![0u8; byte_len as usize];
        let rc = RegQueryValueExW(
            hkey,
            value_name.as_ptr(),
            std::ptr::null(),
            std::ptr::null_mut(),
            buf.as_mut_ptr(),
            &mut byte_len,
        );
        RegCloseKey(hkey);
        if rc != 0 {
            return Ok(None);
        }
        // バイト列を u16 列へ。NUL 終端を落とす。
        let u16_len = (byte_len as usize) / 2;
        let mut wbuf = Vec::with_capacity(u16_len);
        for i in 0..u16_len {
            let lo = buf[i * 2] as u16;
            let hi = buf[i * 2 + 1] as u16;
            wbuf.push(lo | (hi << 8));
        }
        while matches!(wbuf.last(), Some(0)) {
            wbuf.pop();
        }
        Ok(Some(String::from_utf16_lossy(&wbuf)))
    }
}

/// `StartupApproved\Run` による有効/無効の判定結果。値は非公開形式 (先頭バイト
/// 0x02=有効 / 0x03=無効 が通例) のため best-effort とし、未知の値は `Unknown` で断定しない。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApprovedState {
    /// 有効 (値が無い = 無効化されたことがない、または先頭バイト 0x02)。
    Enabled,
    /// タスクマネージャ「スタートアップ アプリ」/ IT ポリシーで無効化されている (先頭 0x03)。
    Disabled,
    /// 判定できない (未知の値形式・読み取り失敗)。断定しない。
    Unknown,
}

impl ApprovedState {
    /// ログ (`startup.registration` の `approved` field) 用の安定文字列。
    pub fn as_str(self) -> &'static str {
        match self {
            ApprovedState::Enabled => "enabled",
            ApprovedState::Disabled => "disabled",
            ApprovedState::Unknown => "unknown",
        }
    }
}

/// `StartupApproved\Run` の `wslproxy` バイナリ値を読んで有効/無効を best-effort 判定する。
/// 値が存在しない (一度も無効化されていない) 場合は `Enabled` 扱い。キーを開けない・
/// 読めない・空値は `Unknown` (断定しない)。
pub fn approved_state() -> ApprovedState {
    match read_hkcu_binary(APPROVED_SUBKEY, VALUE_NAME) {
        // 値なし = Windows が承認エントリを作っていない → 既定で有効。
        Ok(None) => ApprovedState::Enabled,
        Ok(Some(bytes)) => classify_approved_bytes(&bytes),
        Err(_) => ApprovedState::Unknown,
    }
}

/// `StartupApproved` バイナリ値の先頭バイトによる best-effort 判定 (純関数)。
/// 0x02=有効 / 0x03=無効 が通例。それ以外の形式は `Unknown` で断定しない。
fn classify_approved_bytes(bytes: &[u8]) -> ApprovedState {
    match bytes.first() {
        Some(0x02) => ApprovedState::Enabled,
        Some(0x03) => ApprovedState::Disabled,
        _ => ApprovedState::Unknown,
    }
}

/// HKCU 配下のバイナリ値を読む。値が無い (`ERROR_FILE_NOT_FOUND`) ときだけ `Ok(None)`、
/// キーを開けない・値は存在するのに読めない失敗は `Err` で区別する。「読めなかった」を
/// 「値なし = 有効」へ畳むと、無効化されている登録が transient な読み取り失敗で「正常」と
/// 誤報される (呼び出し側 `approved_state` の契約: 読み取り失敗は `Unknown` で断定しない)。
fn read_hkcu_binary(subkey: &str, value: &str) -> Result<Option<Vec<u8>>, String> {
    use windows_sys::Win32::Foundation::ERROR_FILE_NOT_FOUND;
    use windows_sys::Win32::System::Registry::{
        HKEY_CURRENT_USER, KEY_QUERY_VALUE, RegCloseKey, RegOpenKeyExW, RegQueryValueExW,
    };

    let subkey = wide(subkey);
    let value_name = wide(value);
    // SAFETY: HKCU のキーから値を読むだけ。
    unsafe {
        let mut hkey = std::ptr::null_mut();
        let rc = RegOpenKeyExW(
            HKEY_CURRENT_USER,
            subkey.as_ptr(),
            0,
            KEY_QUERY_VALUE,
            &mut hkey,
        );
        if rc == ERROR_FILE_NOT_FOUND {
            // キー自体が無い = 値も無い。
            return Ok(None);
        }
        if rc != 0 {
            return Err(format!("レジストリキーを開けません (エラー {rc})"));
        }
        let mut byte_len: u32 = 0;
        let rc = RegQueryValueExW(
            hkey,
            value_name.as_ptr(),
            std::ptr::null(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut byte_len,
        );
        if rc == ERROR_FILE_NOT_FOUND {
            RegCloseKey(hkey);
            return Ok(None);
        }
        if rc != 0 {
            RegCloseKey(hkey);
            return Err(format!("レジストリ値のサイズ取得に失敗 (エラー {rc})"));
        }
        let mut buf = vec![0u8; byte_len as usize];
        let rc = RegQueryValueExW(
            hkey,
            value_name.as_ptr(),
            std::ptr::null(),
            std::ptr::null_mut(),
            buf.as_mut_ptr(),
            &mut byte_len,
        );
        RegCloseKey(hkey);
        if rc != 0 {
            // サイズ取得成功後の読み失敗 = 値は存在するのに読めない。None (=有効の既定) に
            // 畳まず Err にする。
            return Err(format!("レジストリ値の読み取りに失敗 (エラー {rc})"));
        }
        buf.truncate(byte_len as usize);
        Ok(Some(buf))
    }
}

/// Run 値のコマンドラインから登録先 exe パスを取り出す (`build_command_line` の逆パース)。
///自前で焼いた形式 (`"<exe>" [--config "<path>"]`) の先頭 quoted トークンを取る。
/// 手書き等の非 quote 形式にも寛容に対応する (先頭空白まで)。空なら `None`。
pub fn parse_registered_exe(command: &str) -> Option<PathBuf> {
    let s = command.trim();
    let path = if let Some(rest) = s.strip_prefix('"') {
        rest.split('"').next().unwrap_or("")
    } else {
        s.split(' ').next().unwrap_or("")
    };
    if path.is_empty() {
        None
    } else {
        Some(PathBuf::from(path))
    }
}

/// パスの等価判定。`fs::canonicalize` を best-effort で通し (`\\?\` プレフィクスを
/// 剥がす)、区切り文字と大文字小文字を正規化して比較する。canonicalize 失敗 (対象不在等)
/// 時は字句正規化のみで比較する。
fn paths_equivalent(a: &Path, b: &Path) -> bool {
    fn norm(p: &Path) -> String {
        let c = std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
        let s = c.to_string_lossy().into_owned();
        let s = s.strip_prefix(r"\\?\").map(str::to_string).unwrap_or(s);
        s.replace('/', "\\")
            .trim_end_matches('\\')
            .to_ascii_lowercase()
    }
    norm(a) == norm(b)
}

/// 自動起動登録の読み取り専用検査の結果。レジストリは一切書き換えない。
#[derive(Debug, Clone)]
pub struct RegistrationCheck {
    /// 現在の Run 値 (未登録なら `None`)。
    pub command: Option<String>,
    /// Run 値から逆パースした登録先 exe (未登録・パース不能なら `None`)。
    pub target: Option<PathBuf>,
    /// 登録先 exe が実在するか (未登録・パース不能なら `false`)。
    pub target_exists: bool,
    /// 登録先 exe が期待 exe (= 実行中の自分自身 `current_exe()`) と一致するか。
    /// `expected_known=false` (期待 exe を解決できなかった) のときは常に `false` で、比較の
    /// 意味を持たない。
    pub exe_match: bool,
    /// 期待 exe を解決できたか。`false` のときは exe 一致/相違を判定できない (mismatch 分類を
    /// 抑止し、「別の実行ファイルが登録されています」の誤報を防ぐ)。
    pub expected_known: bool,
    /// `StartupApproved\Run` の best-effort 判定。
    pub approved: ApprovedState,
}

impl RegistrationCheck {
    /// Run 値が登録されているか。
    pub fn registered(&self) -> bool {
        self.command.is_some()
    }

    /// パス切れ: 登録はあるが登録先 exe が実在しない (フォルダ移動・更新の残骸)。
    /// 確実に壊れているため修復導線の対象。
    pub fn dangling(&self) -> bool {
        self.registered() && self.target.is_some() && !self.target_exists
    }

    /// 登録先 exe は実在するが期待 exe と異なる (旧バージョン併存 / テストコピー起動中)。
    /// 意図的な可能性があるため控えめな情報提示のみ (修復は提供しない)。期待 exe を解決
    /// できなかった場合は比較不能であり、相違とは断定しない。
    pub fn mismatch(&self) -> bool {
        self.registered() && self.target_exists && self.expected_known && !self.exe_match
    }

    /// Windows (タスクマネージャ / IT ポリシー) により無効化されている。
    pub fn disabled_by_windows(&self) -> bool {
        self.registered() && self.approved == ApprovedState::Disabled
    }
}

/// 自動起動登録の読み取り専用検査。`expected_exe` は登録先が指すべきバイナリ
/// (呼び出し側が `current_exe()` を渡す。取得できなければ `None` で、実在確認だけ行い
/// 一致判定はしない)。Run キーを開けない一過性失敗のみ `Err` (呼び出し側が notice / ログへ縮退する)。
pub fn check_registration(expected_exe: Option<&Path>) -> Result<RegistrationCheck, String> {
    let command = status()?;
    Ok(evaluate_registration(
        command,
        expected_exe,
        approved_state(),
    ))
}

/// 検査結果を組み立てる純関数 (テスト可能)。レジストリを読まず、`command` (Run 値) と
/// `expected_exe`・`approved` から分類する。`target_exists` の実在確認のみファイルシステムを
/// 参照する。
fn evaluate_registration(
    command: Option<String>,
    expected_exe: Option<&Path>,
    approved: ApprovedState,
) -> RegistrationCheck {
    let target = command.as_deref().and_then(parse_registered_exe);
    let target_exists = target.as_deref().is_some_and(Path::exists);
    let exe_match = match (&target, expected_exe) {
        (Some(t), Some(e)) => paths_equivalent(t, e),
        _ => false,
    };
    RegistrationCheck {
        command,
        target,
        target_exists,
        exe_match,
        expected_known: expected_exe.is_some(),
        approved,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn quotes_paths_with_spaces() {
        // 登録対象は GUI 常駐バイナリで、subcommand (`start`) は付けない (FR-A14)。
        let exe = PathBuf::from("C:\\Program Files\\wslproxy\\wslproxy.exe");
        let cfg = PathBuf::from("C:\\My Configs\\config.toml");
        let cmd = build_command_line(&exe, Some(&cfg));
        assert_eq!(
            cmd,
            "\"C:\\Program Files\\wslproxy\\wslproxy.exe\" --config \"C:\\My Configs\\config.toml\""
        );
    }

    #[test]
    fn no_config_omits_flag() {
        let exe = PathBuf::from("C:\\Tools\\wslproxy.exe");
        let cmd = build_command_line(&exe, None);
        assert_eq!(cmd, "\"C:\\Tools\\wslproxy.exe\"");
    }

    #[test]
    fn parse_registered_exe_inverts_build_command_line() {
        // 逆パース: build_command_line で焼いた形式から exe パスを取り出せる。
        // スペース入りパス + --config 付きでも先頭 quoted トークンだけを取る。
        let exe = PathBuf::from("C:\\Program Files\\wslproxy\\wslproxy.exe");
        let cfg = PathBuf::from("C:\\My Configs\\config.toml");
        let cmd = build_command_line(&exe, Some(&cfg));
        assert_eq!(parse_registered_exe(&cmd), Some(exe.clone()));
        // --config なしでも同様。
        let cmd = build_command_line(&exe, None);
        assert_eq!(parse_registered_exe(&cmd), Some(exe));
    }

    #[test]
    fn parse_registered_exe_tolerates_unquoted_and_rejects_empty() {
        // 手書き等の非 quote 形式は先頭空白まで。空値は None。
        assert_eq!(
            parse_registered_exe("C:\\Tools\\wslproxy.exe --config c.toml"),
            Some(PathBuf::from("C:\\Tools\\wslproxy.exe"))
        );
        assert_eq!(parse_registered_exe(""), None);
        assert_eq!(parse_registered_exe("\"\""), None);
    }

    #[test]
    fn classify_approved_bytes_is_best_effort() {
        // 先頭 0x02=有効 / 0x03=無効。未知形式・空は Unknown で断定しない。
        assert_eq!(
            classify_approved_bytes(&[0x02, 0, 0, 0]),
            ApprovedState::Enabled
        );
        assert_eq!(
            classify_approved_bytes(&[0x03, 0, 0, 0, 1, 2, 3]),
            ApprovedState::Disabled
        );
        assert_eq!(classify_approved_bytes(&[0x06]), ApprovedState::Unknown);
        assert_eq!(classify_approved_bytes(&[]), ApprovedState::Unknown);
    }

    #[test]
    fn approved_state_strings_are_stable() {
        // ログ (`approved` field) の安定文字列 (grep 運用の契約)。
        assert_eq!(ApprovedState::Enabled.as_str(), "enabled");
        assert_eq!(ApprovedState::Disabled.as_str(), "disabled");
        assert_eq!(ApprovedState::Unknown.as_str(), "unknown");
    }

    #[test]
    fn paths_equivalent_ignores_case_and_separators() {
        // 実在しないパス同士でも字句正規化 (大小文字・区切り・末尾 separator) で比較できる。
        assert!(paths_equivalent(
            Path::new("C:\\Tools\\WSLProxy.exe"),
            Path::new("c:/tools/wslproxy.exe")
        ));
        assert!(!paths_equivalent(
            Path::new("C:\\Tools\\wslproxy.exe"),
            Path::new("C:\\Other\\wslproxy.exe")
        ));
    }

    #[test]
    fn paths_equivalent_canonicalizes_existing_paths() {
        // 実在パスは canonicalize で \\?\ プレフィクスを剥がして比較する。current_exe は
        // 常に実在するので自分自身との一致で検証する (レジストリ非依存)。
        let me = std::env::current_exe().unwrap();
        let canon = std::fs::canonicalize(&me).unwrap();
        assert!(paths_equivalent(&me, &canon));
    }

    #[test]
    fn evaluate_registration_classifies_unregistered() {
        // 未登録: 何も検出しない (正常)。
        let c = evaluate_registration(None, Some(Path::new("C:\\x.exe")), ApprovedState::Enabled);
        assert!(!c.registered());
        assert!(!c.dangling());
        assert!(!c.mismatch());
        assert!(!c.disabled_by_windows());
    }

    #[test]
    fn evaluate_registration_classifies_self_registered() {
        // 登録 = 自分 (実在する current_exe を焼いた Run 値): 正常。
        let me = std::env::current_exe().unwrap();
        let cmd = build_command_line(&me, None);
        let c = evaluate_registration(Some(cmd), Some(&me), ApprovedState::Enabled);
        assert!(c.registered());
        assert!(c.exe_match);
        assert!(c.target_exists);
        assert!(!c.dangling());
        assert!(!c.mismatch());
    }

    #[test]
    fn evaluate_registration_detects_dangling_target() {
        // パス切れ: 登録先 exe が実在しない → dangling (修復導線の対象)。
        let gone = PathBuf::from("C:\\definitely\\not\\here\\wslproxy-146.exe");
        let cmd = build_command_line(&gone, None);
        let me = std::env::current_exe().unwrap();
        let c = evaluate_registration(Some(cmd), Some(&me), ApprovedState::Enabled);
        assert!(c.dangling());
        assert!(
            !c.mismatch(),
            "実在しない登録先は mismatch ではなく dangling"
        );
        assert_eq!(c.target, Some(gone));
    }

    #[test]
    fn evaluate_registration_detects_mismatch_with_existing_target() {
        // 登録 ≠ 自分・登録先が実在: mismatch (意図的かもしれないため情報提示のみ)。
        // 実在する別ファイルとして自分の exe を登録先、期待 exe を別パスにして再現する。
        let me = std::env::current_exe().unwrap();
        let cmd = build_command_line(&me, None);
        let other = PathBuf::from("C:\\Tools\\wslproxy.exe");
        let c = evaluate_registration(Some(cmd), Some(&other), ApprovedState::Enabled);
        assert!(c.mismatch());
        assert!(!c.dangling());
    }

    #[test]
    fn evaluate_registration_unknown_expected_suppresses_mismatch() {
        // 期待 exe を解決できない (`current_exe()` 失敗) ときは比較不能であり、
        // 正しい登録を「別の実行ファイルが登録されています」と誤報しない。
        let me = std::env::current_exe().unwrap();
        let cmd = build_command_line(&me, None);
        let c = evaluate_registration(Some(cmd), None, ApprovedState::Enabled);
        assert!(!c.expected_known);
        assert!(!c.mismatch(), "期待 exe 不明では mismatch と断定しない");
        // dangling (登録先の実在) は期待 exe と独立に判定できるため抑止しない。
        let gone = build_command_line(Path::new("C:\\not\\here\\wslproxy-146.exe"), None);
        let c = evaluate_registration(Some(gone), None, ApprovedState::Enabled);
        assert!(c.dangling());
    }

    #[test]
    fn evaluate_registration_detects_windows_disabled() {
        // StartupApproved 無効: 登録の有無・exe 一致と独立の軸として報告される。
        let me = std::env::current_exe().unwrap();
        let cmd = build_command_line(&me, None);
        let c = evaluate_registration(Some(cmd), Some(&me), ApprovedState::Disabled);
        assert!(c.disabled_by_windows());
        assert!(!c.dangling());
        // 未登録なら無効化も報告しない (登録が無ければ意味を持たない)。
        let c = evaluate_registration(None, Some(&me), ApprovedState::Disabled);
        assert!(!c.disabled_by_windows());
    }

    #[test]
    fn evaluate_registration_unparsable_command_is_not_dangling() {
        // パース不能な Run 値 (空 quote 等) は target 不明 → dangling とは断定しない
        // (自前形式ではない値を「壊れている」と誤報しない)。
        let c = evaluate_registration(
            Some("\"\"".into()),
            Some(Path::new("C:\\x.exe")),
            ApprovedState::Enabled,
        );
        assert!(c.registered());
        assert_eq!(c.target, None);
        assert!(!c.dangling());
        assert!(!c.mismatch());
    }
}
