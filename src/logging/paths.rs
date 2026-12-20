use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};

use serde_json::Value;

use super::schema::{EventFields, LOG_SCHEMA_VERSION, now_timestamp, write_kv_num, write_kv_str};

/// 接続ログの固定ファイル名。利用者は `log_dir` (出力先フォルダ) のみ指定でき、
/// ファイル名は変更できない。フォルダ→フルパス導出 (`dir.join(filename)`) はこの定数経由に
/// 一本化する。
pub const CONN_LOG_FILENAME: &str = "connections.jsonl";
/// 動作ログの固定ファイル名。[`CONN_LOG_FILENAME`] と対。
pub const EVENT_LOG_FILENAME: &str = "events.jsonl";

/// バックグラウンド常駐時の既定ログ出力**フォルダ** `%APPDATA%\wslproxy` (FR-L3)。
/// この配下に固定名 (`connections.jsonl` / `events.jsonl`) で 2 ファイルを分離出力する。
/// `%APPDATA%` 未解決時は `None` (= stdout フォールバック)。
pub fn default_background_log_dir() -> Option<PathBuf> {
    std::env::var_os("APPDATA").map(|p| PathBuf::from(p).join("wslproxy"))
}

/// `log_dir` から導出した実効ログ出力先。出力先は **stdout か、`log_dir` 配下の固定名
/// 2 ファイルか**の二択しかなく、「conn だけ Some・event だけ None」のような中間状態を型として
/// 排除する。内部 enum を newtype で包んでフィールドを非公開にし、「conn/event の親が食い違う」
/// 「conn==event」「固定名でない」といった不正な `Files` 値も構築不能にする。生成は
/// [`LogSinks::stdout`] / [`LogSinks::files`] (`dir` へ固定名を join する唯一の入口) と
/// [`effective_log_paths`] に限る。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogSinks(SinkLayout);

/// [`LogSinks`] の内部表現。フィールド非公開を保つため module 内 private にする。
#[derive(Debug, Clone, PartialEq, Eq)]
enum SinkLayout {
    /// stdout 出力 (foreground `run` の `log_dir` 未指定 / `%APPDATA%` 未解決)。
    Stdout,
    /// `dir` 配下の固定名 2 ファイルへ分離出力する。conn/event は [`LogSinks::files`] のみが
    /// `dir` へ固定名を join して作るため、常に同一フォルダ配下・別 stem に保たれる。
    Files {
        dir: PathBuf,
        conn: PathBuf,
        event: PathBuf,
    },
}

impl LogSinks {
    /// stdout 出力の実効出力先。
    pub fn stdout() -> Self {
        LogSinks(SinkLayout::Stdout)
    }

    /// `dir` 配下の固定名 2 ファイル (`connections.jsonl` / `events.jsonl`) へ分離出力する実効
    /// 出力先を作る。conn/event/dir をここで一意に確定させ、以後の派生 (drift) と
    /// 不正状態の構築を防ぐ唯一の入口。
    pub fn files(dir: PathBuf) -> Self {
        let conn = dir.join(CONN_LOG_FILENAME);
        let event = dir.join(EVENT_LOG_FILENAME);
        LogSinks(SinkLayout::Files { dir, conn, event })
    }

    /// 接続ログ (`connections.jsonl`) のパス。stdout なら `None`。
    pub fn conn(&self) -> Option<&Path> {
        match &self.0 {
            SinkLayout::Stdout => None,
            SinkLayout::Files { conn, .. } => Some(conn),
        }
    }
    /// 動作ログ (`events.jsonl`) のパス。stdout なら `None`。
    pub fn event(&self) -> Option<&Path> {
        match &self.0 {
            SinkLayout::Stdout => None,
            SinkLayout::Files { event, .. } => Some(event),
        }
    }
    /// 出力先フォルダ (`log_dir` の実効値)。stdout なら `None`。`Files` 構築時に確定した `dir` を
    /// そのまま返す (conn の親を再解析しないため全域・無謬。status の `log_dir` 行補完に使う)。
    pub fn dir(&self) -> Option<&Path> {
        match &self.0 {
            SinkLayout::Stdout => None,
            SinkLayout::Files { dir, .. } => Some(dir),
        }
    }
    /// stdout へ縮退しているか (background fail-closed 判定用)。
    pub fn is_stdout(&self) -> bool {
        matches!(self.0, SinkLayout::Stdout)
    }
}

/// ログ出力先フォルダ (`log_dir`) を実行モードに応じた実効ログ出力先 ([`LogSinks`]) へ導出する。
/// `make_logger` (foreground `run`) と daemon 初期化 / reconfigure (background) の両方から
/// 呼び、`log_dir` → 出力先の導出を 1 箇所に集約する (foreground/background で既定が違うため別
/// 実装に分岐させない)。
/// - `Some(d)` → `Files { d/connections.jsonl, d/events.jsonl }` (両モード共通)。
/// - `None` + `Background` → `default_background_log_dir()` 配下の 2 ファイル。未解決なら `Stdout`。
/// - `None` + `Foreground` → `Stdout` (background 既定は適用しない)。
pub fn effective_log_paths(log_dir: Option<&Path>, mode: RunMode) -> LogSinks {
    let dir = match (log_dir, mode) {
        (Some(d), _) => Some(d.to_path_buf()),
        (None, RunMode::Background) => default_background_log_dir(),
        (None, RunMode::Foreground) => None,
    };
    match dir {
        Some(d) => LogSinks::files(d),
        None => LogSinks::stdout(),
    }
}

/// `effective_log_paths` の実行モード。foreground `run` は `log_dir` 未指定で stdout、
/// background 常駐は `%APPDATA%\wslproxy` 既定と、未指定時の挙動が異なる。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunMode {
    /// フォアグラウンド `run`。`log_dir` 未指定は stdout (観測性・スモーク前提を維持)。
    Foreground,
    /// バックグラウンド常駐 `start`。`log_dir` 未指定は `%APPDATA%\wslproxy` 既定。
    Background,
}

/// 保持ハンドルを持たないステートレスな JSONL イベント追記ヘルパ (FR-A15 / AC-36)。
///
/// GUI 常駐バイナリの早期診断 (トレイが立つ前の引数パース失敗・runtime 初期化失敗・
/// 二重起動など) と、always_on イベントの event sink 書込失敗時のフォールバックで使う。
/// `LogManager` を生成せず、呼ぶたびに open → 1 行 → close するため、本ロガーと同一ファイルを
/// 開きっぱなしにせず行混在を避ける。親ディレクトリが無ければ作成を試みる。動作ログの
/// `type="event"` と弁別可能なよう `type` を付す。
///
/// 呼び出し側は best-effort (失敗を握りつぶす) で使うのが基本だが、テストが環境フレーク
/// (AV の一時的な共有違反など) と本物のバグを弁別できるよう、open / write / flush の失敗を
/// `io::Result` として返す。
pub fn append_event_line(path: &Path, event: &str, message: &str) -> std::io::Result<()> {
    append_event_line_fields(path, event, message, EventFields::new())
}

/// [`append_event_line`] の fields 付き版。ロガー非保持スレッド
/// (トレイ worker) が `startup.enabled` / `startup.disabled` 等の構造化 field
/// (`source` / `command`) を残すために使う。`fields` が空なら従来の封筒と同一行になる。
pub fn append_event_line_fields(
    path: &Path,
    event: &str,
    message: &str,
    fields: EventFields,
) -> std::io::Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
        && !parent.is_dir()
    {
        let _ = std::fs::create_dir_all(parent);
    }
    let mut f = OpenOptions::new().create(true).append(true).open(path)?;
    let mut line = String::with_capacity(128);
    line.push('{');
    write_kv_num(&mut line, "v", LOG_SCHEMA_VERSION as u128);
    line.push(',');
    write_kv_str(&mut line, "timestamp", &now_timestamp());
    line.push(',');
    write_kv_str(&mut line, "type", "event");
    line.push(',');
    write_kv_str(&mut line, "event", event);
    line.push(',');
    write_kv_str(&mut line, "message", message);
    if !fields.is_empty() {
        // 任意型の fields のみ serde_json で直列化する (format_event_line と同方針。失敗時は
        // 封筒を壊さず sentinel を残す)。
        line.push_str(",\"fields\":");
        let fields_json = serde_json::to_string(&Value::Object(fields.0))
            .unwrap_or_else(|_| String::from("{\"_serialize_error\":true}"));
        line.push_str(&fields_json);
    }
    line.push('}');
    line.push('\n');
    f.write_all(line.as_bytes())?;
    f.flush()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_background_log_dir_and_effective_paths() {
        // 既定フォルダは %APPDATA%\wslproxy。effective_log_paths がモード別に固定名へ導出する。
        // Foreground 未指定は stdout。Some(dir) は両モードで固定名 2 ファイル。
        assert_eq!(
            effective_log_paths(None, RunMode::Foreground),
            LogSinks::stdout()
        );
        let dir = std::env::temp_dir().join("wnp-eff");
        let s = effective_log_paths(Some(&dir), RunMode::Foreground);
        assert_eq!(s.conn(), Some(dir.join(CONN_LOG_FILENAME).as_path()));
        assert_eq!(s.event(), Some(dir.join(EVENT_LOG_FILENAME).as_path()));
        // dir() は conn の親 = 指定フォルダ。
        assert_eq!(s.dir(), Some(dir.as_path()));
        // Some(dir) は両モードで同一。
        assert_eq!(effective_log_paths(Some(&dir), RunMode::Background), s);
        // Background 未指定は %APPDATA%\wslproxy 配下の固定名 (APPDATA がある環境)。
        if let Some(d) = default_background_log_dir() {
            assert!(d.ends_with("wslproxy"));
            let sb = effective_log_paths(None, RunMode::Background);
            assert_eq!(sb.conn(), Some(d.join(CONN_LOG_FILENAME).as_path()));
            assert_eq!(sb.event(), Some(d.join(EVENT_LOG_FILENAME).as_path()));
            assert_eq!(sb.dir(), Some(d.as_path()));
        }
    }

    #[test]
    fn append_event_line_fields_writes_structured_fields() {
        // ステートレス追記の fields 付き版。トレイ worker が startup.enabled 等の
        // source / command を残す経路。空 fields では従来封筒と同一 (fields キーなし)。
        let dir = std::env::temp_dir();
        let tid = format!("{:?}", std::thread::current().id());
        let path = dir.join(format!("wnp-append-fields-{tid}.jsonl"));
        let _ = std::fs::remove_file(&path);
        append_event_line_fields(
            &path,
            "startup.enabled",
            "自動起動を登録しました",
            EventFields::new()
                .with("source", "tray")
                .with("command", "\"C:\\Tools\\wslproxy.exe\""),
        )
        .unwrap();
        append_event_line(&path, "startup.disabled", "解除しました").unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        let mut lines = text.lines();
        let first: serde_json::Value = serde_json::from_str(lines.next().unwrap()).unwrap();
        assert_eq!(first["type"], "event");
        assert_eq!(first["event"], "startup.enabled");
        assert_eq!(first["fields"]["source"], "tray");
        assert_eq!(first["fields"]["command"], "\"C:\\Tools\\wslproxy.exe\"");
        let second: serde_json::Value = serde_json::from_str(lines.next().unwrap()).unwrap();
        assert_eq!(second["event"], "startup.disabled");
        assert!(
            second.get("fields").is_none(),
            "空 fields は従来封筒のまま (fields キーを足さない)"
        );
        let _ = std::fs::remove_file(&path);
    }
}
