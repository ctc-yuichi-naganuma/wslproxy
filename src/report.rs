//! 接続ログ分析レポート生成 (FR-R)。
//!
//! 接続ログ (`log_dir/connections.jsonl` の JSONL) を **単一 HTML** にまとめ、オフラインで開ける分析
//! レポートを生成する。Rust 側の責務は「JSONL 読み込み → 必要なら期間フィルタ → gzip →
//! Base64 → HTML テンプレートへ埋め込み」に限定し、集計・描画 (KPI / 各軸チャート / 明細
//! ページネーション) は同梱テンプレートのクライアント JS が担う (重い解析ロジックを Rust に
//! 持たない = テンプレート 1 枚で表現を完結させる)。
//!
//! データ規模対策: 接続ログは反復の多いテキスト (同一ドメイン・固定 UA・近接 timestamp) のため
//! gzip がよく効く。**常に gzip + Base64 内蔵**で、ブラウザの `DecompressionStream('gzip')` が
//! 起動時に展開する (無圧縮で内蔵する経路は持たない)。
//!
//! 不正行 (壊れた JSON) は内蔵データにそのまま含め、テンプレートの JS に読み飛ばさせて
//! 件数を画面へ注記させる (AC-R5)。期間フィルタ指定時は `timestamp_ms` での突合が必要なため、
//! 解析できない行は出力から除外する (フィルタは有効な `timestamp_ms` を持つレコードにのみ適用できる)。

use crate::logging::{LOG_SCHEMA_VERSION, parse_timestamp_to_ms, rotated_name};
use std::collections::HashSet;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// report (HTML/meta) 形式自体の版。ログの `v` (`LOG_SCHEMA_VERSION`) とは別物。
const REPORT_SCHEMA_VERSION: u32 = 1;

/// この report が解釈できるログ `v` の集合 (meta の `accepted_log_versions`)。
const ACCEPTED_LOG_VERSIONS: &[u32] = &[LOG_SCHEMA_VERSION];

/// 採用に至らなかった行の理由別件数。0 件エラー時はメッセージへ、HTML 生成時は
/// meta `skipped_by_reason` へ載せて無音にしない。
#[derive(Debug, Clone, Default)]
struct SkipCounts {
    bad_json: usize,
    legacy_missing_version: usize,
    unknown_version: usize,
    bad_timestamp: usize,
    missing_conn_id: usize,
}

impl SkipCounts {
    fn total(&self) -> usize {
        self.bad_json
            + self.legacy_missing_version
            + self.unknown_version
            + self.bad_timestamp
            + self.missing_conn_id
    }

    /// 世代単位の部分集計 (並列 parse) を合算する。
    fn merge(&mut self, other: &SkipCounts) {
        self.bad_json += other.bad_json;
        self.legacy_missing_version += other.legacy_missing_version;
        self.unknown_version += other.unknown_version;
        self.bad_timestamp += other.bad_timestamp;
        self.missing_conn_id += other.missing_conn_id;
    }

    fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "bad_json": self.bad_json,
            "legacy_missing_version": self.legacy_missing_version,
            "unknown_version": self.unknown_version,
            "bad_timestamp": self.bad_timestamp,
            "missing_conn_id": self.missing_conn_id,
        })
    }

    /// 0 件エラーメッセージ用の内訳 (非ゼロのみ)。
    fn nonzero_summary(&self) -> String {
        let mut parts = Vec::new();
        let mut push = |label: &str, n: usize| {
            if n > 0 {
                parts.push(format!("{label}={n}"));
            }
        };
        push("bad_json", self.bad_json);
        push("legacy_missing_version", self.legacy_missing_version);
        push("unknown_version", self.unknown_version);
        push("bad_timestamp", self.bad_timestamp);
        push("missing_conn_id", self.missing_conn_id);
        parts.join(", ")
    }
}

/// 走査中に世代横断で共有する集計状態。`lines` は採用レコードの (timestamp_ms, 正規化
/// NDJSON 行)。`seen` は (conn_id, timestamp_ms) の境界レース dedup。`seen_versions` は入力に
/// 現れたログ `v` の集合 (版混在検知)。`coerced` は取込必須を満たしつつ一部を既定補完した行数。
struct ScanState {
    lines: Vec<(i64, String)>,
    skips: SkipCounts,
    coerced: usize,
    seen: HashSet<(i64, i64)>,
    seen_versions: std::collections::BTreeSet<u64>,
}

/// ビルド時に同梱する HTML テンプレート。`__WSLPROXY_META_JSON__` と
/// `__WSLPROXY_LOGDATA__` の 2 箇所を生成時に差し替える。
///
/// 取り込むのは `build.rs` が `OUT_DIR` へ書いた**展開後**で、`templates/conn-report.html` が
/// `<link rel="stylesheet" href="shared/*.css">` で参照する 2 画面共有の CSS がインライン
/// `<style>` へ畳まれている (ADR-0016)。展開漏れは `build.rs` がビルドごと止める。
/// `docs/samples/conn-report-sample.html` はこの展開後と同一のデザイン/JS で、データ部の
/// 2 行だけが実データに置き換わったもの (`sample_matches_expanded_template` で固定)。
const TEMPLATE: &str = include_str!(concat!(env!("OUT_DIR"), "/conn-report.html"));

const META_PLACEHOLDER: &str = "__WSLPROXY_META_JSON__";
const LOGDATA_PLACEHOLDER: &str = "__WSLPROXY_LOGDATA__";

const MS_PER_DAY: i64 = 86_400_000;

/// レポート生成の入力オプション。
pub struct ReportOptions {
    /// 入力 JSONL (接続ログ)。呼び出し側が実効パスを確定して渡す。
    pub input: PathBuf,
    /// 期間下限 (`YYYY-MM-DD` の UTC 日 / 整数 N = now-N 日)。`None` で無制限。
    pub since: Option<String>,
    /// 期間上限 (`YYYY-MM-DD` の UTC 日末 / 整数 N = now-N 日)。`None` で無制限。
    pub until: Option<String>,
}

/// 組み立て済みレポート HTML。
#[derive(Debug)]
pub struct ReportHtml {
    /// placeholder 置換済みの完成 HTML。
    pub html: String,
    /// 内蔵した有効接続レコード数 (期間フィルタ適用後)。
    pub records: usize,
    /// 生成時点由来の既定ファイル名 (`conn-report-YYYYMMDD.html`)。期間解釈・meta の生成時刻と
    /// **同一の `now_ms`** から導き、`/report/export` の attachment 名が
    /// 双方がこれを使う (UTC 日跨ぎ生成でファイル名だけ別日付になる別クロック読みを塞ぐ)。
    pub filename: String,
}

/// レポートの**データ部**だけを組み立てた結果。テンプレートへ埋めれば `ReportHtml` になる
/// (可搬ファイルの内蔵専用。同一オリジン配信 `GET /report/data` は [`ReportWire`] を使う)。
#[derive(Debug)]
pub struct ReportData {
    /// meta JSON (テンプレートの `#meta` に入る形。エスケープは呼び出し側の文脈で行う)。
    pub meta: String,
    /// 接続ログ本体 (gzip → Base64)。
    pub logdata: String,
    /// 有効接続レコード数 (期間フィルタ適用後)。
    pub records: usize,
}

/// レポート HTML を文字列として組み立てる (書き出しなし)。
///
/// **データ内蔵の自己完結 HTML** を作る唯一の経路で、可搬エクスポート (`GET /report/export`。FR-R1/R5) が
/// 使う。同一オリジン配信 (live_traffic) は代わりに [`build_wire`] を呼び、テンプレートを
/// 先に返してデータだけ後から配る。有効レコード 0 件・読込不能はエラー文字列で返す
/// (呼び出し側が終了コード / HTTP エラー応答へ反映する。無音にしない, FR-A12)。
pub fn build_html(opts: &ReportOptions) -> Result<ReportHtml, String> {
    build_html_at(opts, now_millis())
}

/// `GET /report/data` の転送本文: 「1 行目 = meta JSON、以降 = 正規化 NDJSON」を
/// まとめて gzip したバイト列。`Content-Encoding: gzip` の応答本文にそのまま載る。
pub struct ReportWire {
    /// gzip 済み本文 (meta 行 + NDJSON)。
    pub gz: Vec<u8>,
    /// 有効接続レコード数 (期間フィルタ適用後)。
    pub records: usize,
}

/// レポートのデータ部を転送用に組み立てる (Base64 を挟まない)。
///
/// live_traffic の `GET /report/data` が `spawn_blocking` から呼ぶ。読込〜集計〜gzip という
/// **重い工程はここに閉じており**、テンプレートの配信 (`GET /report`) はこれを待たない。
/// 内容 (世代横断・dedup・meta 注記) は [`build_html`] と同一で、輸送形式だけが違う:
///
/// - Base64 を挟まず gzip バイト列を返す — 展開はブラウザ fetch の透過展開 (`Content-Encoding`)
///   に委ね、ページ側の `atob` / `DecompressionStream` の手動展開を不要にする (FR-D2)
/// - meta は本文 1 行目に同梱する — 1 応答のまま、meta JSON を JSON 文字列へ再エスケープする
///   往復を避ける (meta は serde_json 由来の 1 行 JSON で生の改行を含まない)
/// - 圧縮レベルは fast — loopback ではサイズより CPU 時間が高価 (実測 45 MB / 14 万件で
///   default 圧縮が生成時間の 4〜5 割を占め、fast は同比 4〜5 倍速・サイズ +6 割)。可搬
///   ファイル (内蔵データ = [`build_html`]) は従来どおり default 圧縮のまま
///
/// エラーの意味論は [`build_html`] と同一 (0 件・読込不能はエラー文字列)。
pub fn build_wire(opts: &ReportOptions) -> Result<ReportWire, String> {
    let ReportParts {
        meta,
        ndjson,
        records,
    } = build_parts_at(opts, now_millis())?;
    debug_assert!(
        !meta.contains('\n'),
        "meta は 1 行 JSON (行区切りが輸送形式)"
    );
    // meta 行と NDJSON は連結 String を作らず encoder へ順に書く — 設計上限 (実測 45 MB / 14 万件)
    // では連結が数十 MB の再確保 + memcpy になり、fast 圧縮を選んだ趣旨 (CPU 時間の節約) に反する。
    Ok(ReportWire {
        gz: gzip_parts(
            &[meta.as_bytes(), b"\n", ndjson.as_bytes()],
            flate2::Compression::fast(),
        )?,
        records,
    })
}

/// テンプレートの**データ抜き**の姿。placeholder を空へ置換した HTML で、これを受けた
/// クライアント JS は「データが内蔵されていない = サーバ配信」と判定してプレースホルダを描き、
/// `GET /report/data` を取りに行く。接続ログを一切読まないので即座に返せる。
pub fn shell_html() -> String {
    TEMPLATE
        .replace(META_PLACEHOLDER, "")
        .replace(LOGDATA_PLACEHOLDER, "")
}

/// `build_html` の実体。`now_ms` を注入可能にして単一時刻を共有する
/// (期間解釈・meta の生成時刻・ファイル名の日付が同一時点から導かれる性質を保つ)。
fn build_html_at(opts: &ReportOptions, now_ms: i64) -> Result<ReportHtml, String> {
    let ReportData {
        meta,
        logdata,
        records,
    } = build_data_at(opts, now_ms)?;
    // placeholder 置換。Base64 は [A-Za-z0-9+/=] のみで placeholder トークンや `<` を含まない。
    // meta JSON は serde_json でエスケープ済みだが、万一の `</script>` ブレイクアウトを防ぐため
    // `</` を JSON 上等価な `<\/` へ退避する (JSON.parse 後は元の文字に戻る)。この退避は
    // **`<script>` へ埋める HTML 経路だけの都合**なので、NDJSON をそのまま配る `build_wire`
    // (`GET /report/data`) 側には持ち込まない。
    let meta = meta.replace("</", "<\\/");
    let html = TEMPLATE
        .replace(META_PLACEHOLDER, &meta)
        .replace(LOGDATA_PLACEHOLDER, &logdata);
    Ok(ReportHtml {
        html,
        records,
        filename: default_report_name(now_ms),
    })
}

/// 可搬ファイル内蔵 (`build_html_at`) 用のデータ部: [`build_parts_at`] の素材を default gzip + Base64 で
/// 内蔵形式 (`#logdata`) へ組み立てる薄い層。常に gzip + Base64 (無圧縮の経路は持たない)。
fn build_data_at(opts: &ReportOptions, now_ms: i64) -> Result<ReportData, String> {
    let ReportParts {
        meta,
        ndjson,
        records,
    } = build_parts_at(opts, now_ms)?;
    let payload = gzip(ndjson.as_bytes(), flate2::Compression::default())?;
    Ok(ReportData {
        meta,
        logdata: base64_encode(&payload),
        records,
    })
}

/// レポートのデータ部の生素材 (meta JSON + 正規化 NDJSON)。輸送形式 (内蔵データの default gzip +
/// Base64 / `/report/data` 転送の fast gzip) は経路ごとに違うため、共通部を生のまま返す。
struct ReportParts {
    meta: String,
    ndjson: String,
    records: usize,
}

/// [`ReportParts`] の組み立て実体 (`build_html_at` と同じく `now_ms` 注入可能)。読込 →
/// 期間フィルタ → 正規化 → meta 組み立てまでを担い、圧縮とテンプレートには触れない。
fn build_parts_at(opts: &ReportOptions, now_ms: i64) -> Result<ReportParts, String> {
    let since_ms = opts
        .since
        .as_deref()
        .map(|s| parse_bound(s, now_ms, false))
        .transpose()
        // 文言は経路中立にする (内部の引数名を URL パラメータの利用者へ出さない)。
        .map_err(|e| format!("since の解釈に失敗: {e}"))?;
    let until_ms = opts
        .until
        .as_deref()
        .map(|s| parse_bound(s, now_ms, true))
        .transpose()
        .map_err(|e| format!("until の解釈に失敗: {e}"))?;

    // 入力世代の列挙 → 読込 → 正規化集計 → 境界レース対策 → 注記合流を scan_generations に
    // 集約する。本番は列挙子に collect_input_files、読取子に read_to_string_retry_notfound を渡す
    // 薄いラッパで、この呼び出し経路の観測可能な振る舞い (dedup / 世代集約 / 0 件 / meta 注記) は
    // 既存の `build_html` 経路テストが回帰ガードする。列挙子/読取子を注入可能にすることで、
    // RESCAN 追補読込・rotation_unconverged・dedup をディスク非依存に決定論検証できる。
    let ScanOutcome {
        state,
        sources_read,
        generations_unreadable,
        active_read_error,
        active_note_idx,
        unreadable_notes,
    } = scan_generations(
        &ScanInputs { since_ms, until_ms },
        || collect_input_files(&opts.input),
        read_to_string_retry_notfound,
    );

    // active を読めず、かつ読める世代も 1 つも無い場合は読込エラーを致命扱いにする (実効パスは
    // daemon が確定して渡すので、読めない = 環境異常。「0 件」より理由を出す)。読める世代が
    // あれば注記して続行する。
    if sources_read == 0
        && let Some(mut e) = active_read_error
    {
        // この致命経路でも rotated 世代の読込失敗理由を捨てない (records==0 経路と同様に
        // 無音にしない)。active の理由は e に含むので active 注記は除き、残りを結合する。除外は可読
        // 文字列の "(active)" 部分文字列でなく scan_generations が捕えた添字で弁別する (
        // active 注記をローカライズ/整形しても制御フローが壊れないようにする)。
        let others: Vec<&str> = unreadable_notes
            .iter()
            .enumerate()
            .filter(|(i, _)| Some(*i) != active_note_idx)
            .map(|(_, n)| n.as_str())
            .collect();
        if !others.is_empty() {
            e.push_str(&format!(
                " — 他に読み込めなかった世代があります: {}",
                others.join("; ")
            ));
        }
        return Err(e);
    }

    let records = state.lines.len();

    if records == 0 {
        // 0 件のときは HTML を書かずエラーで返すため meta 経由の注記経路を通らない。読めなかった
        // 世代と skip 内訳をエラーに含めて無音にしない (0 件が「データ無し」なのか
        // 「全行が読めない異物だった」のかをエラー本文から区別できるようにする)。
        let mut msg = format!(
            "有効な接続レコードがありません (0 件): {}",
            opts.input.display()
        );
        if state.skips.total() > 0 {
            msg.push_str(&format!(
                " — 読み飛ばした行: {}",
                state.skips.nonzero_summary()
            ));
        }
        if state.coerced > 0 {
            msg.push_str(&format!(" — 既定補完 (coerced): {}", state.coerced));
        }
        if !unreadable_notes.is_empty() {
            msg.push_str(&format!(
                " — 読み込めなかった世代があります: {}",
                unreadable_notes.join("; ")
            ));
        }
        return Err(msg);
    }

    let ndjson = state
        .lines
        .iter()
        .map(|(_, l)| l.as_str())
        .collect::<Vec<_>>()
        .join("\n");

    let meta = build_meta(
        &opts.input,
        now_ms,
        since_ms,
        until_ms,
        &state.skips,
        state.coerced,
        &state.seen_versions,
        sources_read,
        generations_unreadable,
        &unreadable_notes,
    );

    Ok(ReportParts {
        meta,
        ndjson,
        records,
    })
}

/// `scan_generations` の走査条件。`since_ms`/`until_ms` は
/// 期間フィルタ (parse + 正規化 (`parse_log_text_partial`) へ渡す)。
struct ScanInputs {
    since_ms: Option<i64>,
    until_ms: Option<i64>,
}

/// `scan_generations` の結果。`state` に採用レコード・skip 内訳・coerce・版集合・dedup 集合を、
/// 残りに読込メタ (読込ファイル数 / 読込不能世代数 / active 致命エラー退避 / 合流済み
/// 注記) を持つ。上位の組み立て層はこれらを 0 件判定・meta 生成・致命判定へそのまま流す。
struct ScanOutcome {
    state: ScanState,
    sources_read: usize,
    generations_unreadable: usize,
    active_read_error: Option<String>,
    /// active 読込失敗注記の `unreadable_notes` 内添字。致命ゲート (`build_parts_at`) が「他の世代」一覧から
    /// active 注記を除外する際、可読 (かつ将来ローカライズしうる) 文字列の "(active)" 部分文字列でなく
    /// 添字で弁別するため。active 読込失敗が無ければ `None`。
    active_note_idx: Option<usize>,
    unreadable_notes: Vec<String>,
}

/// 入力世代の「列挙 → 読込 → 正規化集計 → 境界レース対策 → 注記合流」の中核。上位層
/// から切り出し、列挙子 `enumerate` と読取子 `read` を注入可能にすることで、ディスク・タイミングに
/// 依存せず RESCAN 追補読込・`rotation_unconverged`・dedup を決定論的に単体検証できる。本番は
/// `enumerate = || collect_input_files(input)`、`read = read_to_string_retry_notfound` を
/// 渡す薄いラッパで、観測可能な振る舞い (出力 HTML・meta・エラー文言) は既存の `build_html` 経路テストが
/// 回帰ガードする (本切り出しはそれを崩さないことを目標とする)。
///
/// 保存する不変条件 (抽出で壊しやすい): (1) `is_active` は初回リストの idx==0 のみ真で、再走査
/// newcomer は決して active 扱いにしない。(2) active 読込失敗のみ `active_read_error` を設定し
/// "(active)" 注記を残し、その添字を `active_note_idx` に退避する。(3) `unreadable_notes` は
/// 「初期列挙 seed → 読込失敗 append →
/// rescan_notes 合流 → 未収束注記」の順で確定する (meta で観測可能なため順序を保つ)。
///
/// 分類しつつ内蔵行を組み立てる。有効な接続レコード (type 省略 or "connection") は
/// `state.lines` へ、動作ログ (type="event") や旧形式 event は除外、解析不能・ts 欠落は `skips` へ
/// 積む。読込 (逐次) と parse + 正規化 (世代単位で並列) の
/// 2 段で、text は読込確定順に保持して parse 後にまとめて破棄する。
fn scan_generations(
    inp: &ScanInputs,
    mut enumerate: impl FnMut() -> (Vec<PathBuf>, Vec<String>),
    mut read: impl FnMut(&Path) -> std::io::Result<String>,
) -> ScanOutcome {
    // 初回列挙: active + 現存 rotated 世代 (FR-R9)。探索段階の失敗 (read_dir /
    // entry 列挙) も無音にしないため、注記の初期値として受け取る。
    let (input_files, mut unreadable_notes) = enumerate();

    let mut state = ScanState {
        lines: Vec::new(),
        skips: SkipCounts::default(),
        coerced: 0,
        seen: HashSet::new(),
        seen_versions: std::collections::BTreeSet::new(),
    };
    // 読込できた入力ファイル数 / 読込不能だった rotated 世代数 (無音にしないための注記用)。
    let mut sources_read: usize = 0;
    let mut generations_unreadable: usize = 0;
    // active 読込失敗は (世代が無いとき) 最終的に致命扱いにするため退避する。
    let mut active_read_error: Option<String> = None;
    // active 注記を push した位置。致命ゲート (`build_parts_at`) が「他の世代」一覧から active 注記を除外する
    // 際、可読文字列の "(active)" 部分文字列でなく添字で弁別できるようにする。以降
    // unreadable_notes は追記のみで active 注記より前へ挿入・削除しないため、一度捕えた添字は最後まで
    // 有効 (active は idx==0 で 1 度だけ処理され再走査で再読しないため注記も添字も 1 つ)。
    let mut active_note_idx: Option<usize> = None;
    // 読込 settled 済み path。NotFound は settled にせず再走査で再試行する。
    let mut processed: HashSet<PathBuf> = HashSet::new();
    let mut rotation_unconverged = false;
    // 読込済み text の置き場。読込オーケストレーション (retry / 再走査 / settled)
    // は逐次のまま、parse + 正規化だけを後段でまとめて並列化するため、text は確定順に貯める
    // (順序が merge の決定論を担保する)。全世代同時保持のメモリは保持上限 (実効 5MiB ×
    // 世代数 + active) に有界。
    let mut texts: Vec<String> = Vec::new();
    // 再走査時の列挙失敗注記を退避する (closure が unreadable_notes を可変借用中のため、ブロック後に
    // 合流する)。再走査の read_dir が一過性失敗すると newcomers が空に見え、シフト世代を読まず無音
    // 成功しうるため、その理由を無音にしない。
    let mut rescan_notes: Vec<String> = Vec::new();
    {
        // 戻り値 = この path を `processed` に確定してよいか (settled)。NotFound だけは settled に
        // せず、再走査で同名 path を再試行できるようにする。読取子 `read` は本番では
        // read_to_string_retry_notfound で、rename 窓の一過性 NotFound を内部で 3 回まで retry 済み。
        let mut handle_file = |file: &Path, is_active: bool| -> bool {
            let text = match read(file) {
                Ok(t) => t,
                Err(e) => {
                    if is_active {
                        // active 読込失敗。読める世代が 1 つも無ければ後段で致命扱いにするため退避し、
                        // 読める rotated 世代があって続行する場合も active 欠落を無音にしないよう注記へ
                        // 載せる (rotated だけの不完全レポートを無記録で成功させない)。
                        active_read_error = Some(format!(
                            "接続ログを読み込めません ({}): {e}",
                            file.display()
                        ));
                        active_note_idx = Some(unreadable_notes.len());
                        unreadable_notes.push(format!("{} (active): {e}", display_name(file)));
                        // active は常に settled: 再走査で sibling として再読しない (active 専用処理を維持)。
                        return true;
                    } else if e.kind() == std::io::ErrorKind::NotFound {
                        // rotated 世代が読込時に NotFound = rename 窓で一瞬消えた (retry 後もなお) か、
                        // 列挙後の外部削除による欠番。SPEC FR-R9 はどちらも無音スキップと規定する
                        // (rename 窓を「読込不能世代」と誤警報しない)。settled にせず再走査での
                        // 再試行に委ねる: rename 窓が抜けた後に同名 path が読めれば取りこぼさない。
                        return false;
                    } else {
                        // 権限 / sharing violation 等の本物の読込失敗は無音にせず注記する。settled に
                        // して再走査で再注記・二重計上しない (1 度だけ generations_unreadable へ計上)。
                        generations_unreadable += 1;
                        unreadable_notes.push(format!("{}: {e}", display_name(file)));
                        return true;
                    }
                }
            };
            sources_read += 1;
            texts.push(text);
            true
        };

        // 本走査: 列挙時点の active + rotated 世代を読む。読込が settled したものだけ processed に
        // 確定する (NotFound は未確定のまま残し再走査で再試行する)。
        for (idx, file) in input_files.iter().enumerate() {
            if handle_file(file, idx == 0) {
                processed.insert(file.clone());
            }
        }

        // 再走査: 列挙〜読込の間に daemon が回転すると、列挙時に未生成だった上位世代へ既存
        // データがシフトし、本走査の固定リストから漏れて無音欠落しうる (リング未充填時の最古世代)。
        // 読込後にディレクトリを再列挙し、新たに現れた世代を追補読込する。dedup (seen) が重複を
        // 吸収するため二重計上しない。窓はサブミリ秒で 1 回転がほぼ即収束するが、読込中も回転が
        // 続いて収束しない場合だけスナップショットが不完全になりうる旨を注記する (無音にしない)。
        // 同期ブロックの上限: RESCAN_ROUNDS(4) × 新規世代ごとの NotFound retry (3×30ms) で最悪
        // 数百 ms オーダー。この経路は `spawn_blocking` へ隔離済みで proxy の tokio ワーカを
        // 塞がない (NFR-2) ため許容範囲。
        {
            const RESCAN_ROUNDS: usize = 4;
            for round in 0..RESCAN_ROUNDS {
                let (current, notes) = enumerate();
                // 再走査の探索失敗 (read_dir / entry 列挙) を捨てない。これを無視すると一過性の権限 /
                // sharing 失敗で current が active だけに見え、シフト世代を読まず無音成功しうる。
                for n in notes {
                    if !rescan_notes.contains(&n) {
                        rescan_notes.push(n);
                    }
                }
                let newcomers: Vec<PathBuf> = current
                    .into_iter()
                    .filter(|p| !processed.contains(p))
                    .collect();
                if newcomers.is_empty() {
                    break;
                }
                for file in &newcomers {
                    if handle_file(file, false) {
                        processed.insert(file.clone());
                    }
                }
                if round + 1 == RESCAN_ROUNDS {
                    rotation_unconverged = true;
                }
            }
        }
    }
    // 読込を終えた全 text を並列で parse + 正規化し、確定順の逐次 merge で合流する。
    for part in parse_texts_parallel(&texts, inp.since_ms, inp.until_ms) {
        merge_partial(&mut state, part);
    }
    // 再走査の探索失敗を本注記へ合流する (初期列挙と同一理由の重複は避ける)。
    for n in rescan_notes {
        if !unreadable_notes.contains(&n) {
            unreadable_notes.push(n);
        }
    }
    if rotation_unconverged {
        // 再走査上限まで新規世代が現れ続けた = 読込中もローテーションが継続。取りこぼしの可能性を
        // 無音にしないため注記へ載せる (実害が出るのは手動レポート中に連続回転する病的ケースのみ)。
        unreadable_notes.push(
            "読込中にローテーションが継続し世代集合が収束しませんでした (一部世代が欠落した可能性)"
                .to_string(),
        );
    }
    ScanOutcome {
        state,
        sources_read,
        generations_unreadable,
        active_read_error,
        active_note_idx,
        unreadable_notes,
    }
}

/// 1 ファイル分の JSONL を解析し、新スキーマの接続レコードを正規化して `state.lines` へ
/// 積む (本走査 / 再走査で共有)。分類は定義済みの評価順に従い、最初に該当した分類で
/// 確定する (重複計上しない)。採用行は `timestamp_ms` (UTC epoch ms) を埋めた正規化 NDJSON にして
/// viewer へ渡す (viewer は `new Date(timestamp_ms)` で時刻を得る。browser に lenient RFC 3339 を
/// 食わせない)。取込必須を満たした行で他フィールドが欠落・型不一致なら捨てず既定補完する (coerce)。
/// 1 世代ぶんの parse + 正規化の部分結果 (並列 parse)。dedup (`seen`) と `coerced` の
/// 計上は行わず、[`merge_partial`] が**採用確定時**に行う — 並列 parse でも逐次実装と観測可能な
/// 挙動 (dedup の勝者 = ファイル順で先の行 / coerced は採用行のみ計上) を厳密に一致させるため、
/// レコードは dedup キー (conn_id, ts_ms) と coerced フラグを添えて運ぶ。
struct FilePartial {
    /// (timestamp_ms, conn_id, 正規化済み行, coerced)。
    recs: Vec<(i64, i64, String, bool)>,
    skips: SkipCounts,
    seen_versions: std::collections::BTreeSet<u64>,
}

/// 1 世代の text を parse + 正規化して部分結果を返す (状態非依存の純関数 = 並列実行可能)。
fn parse_log_text_partial(text: &str, since_ms: Option<i64>, until_ms: Option<i64>) -> FilePartial {
    use serde_json::Value;
    let mut part = FilePartial {
        recs: Vec::new(),
        skips: SkipCounts::default(),
        seen_versions: std::collections::BTreeSet::new(),
    };
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() {
            continue;
        }
        // (1) JSON parse 不能 → bad_json。
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            part.skips.bad_json += 1;
            continue;
        };
        // (2) event フィールドあり、または type が "connection" 以外 (動作ログ等) → 除外
        //     (skipped に数えない)。type 欠落行は旧 connection の可能性があるため次の v 判定へ。
        let type_val = v.get("type");
        if v.get("event").is_some()
            || (type_val.is_some() && type_val.and_then(|t| t.as_str()) != Some("connection"))
        {
            continue;
        }
        // (3) v 欠落 (旧 connection 形式) → legacy_missing_version (互換不要だが可視化)。
        let Some(ver) = v.get("v").and_then(|x| x.as_u64()) else {
            part.skips.legacy_missing_version += 1;
            continue;
        };
        part.seen_versions.insert(ver);
        // (4) v が accepted_log_versions 外 → unknown_version。`ver` は u64 のまま比較する
        // (u32 へ cast すると 2^32+1 のような巨大値が 1 へ切り詰められ v1 と誤受理されるため)。
        if !ACCEPTED_LOG_VERSIONS.iter().any(|&a| u64::from(a) == ver) {
            part.skips.unknown_version += 1;
            continue;
        }
        // (5) timestamp が RFC 3339 として parse 不能 → bad_timestamp。
        let Some(ts_ms) = v
            .get("timestamp")
            .and_then(|t| t.as_str())
            .and_then(parse_timestamp_to_ms)
        else {
            part.skips.bad_timestamp += 1;
            continue;
        };
        // (6) conn_id 欠落 / 不正 → missing_conn_id。
        let Some(conn_id) = v.get("conn_id").and_then(|c| c.as_i64()) else {
            part.skips.missing_conn_id += 1;
            continue;
        };
        // (7) 境界レース dedup は merge 段 (採用確定) へ委ねる。同一 (conn_id, ts_ms) の重複は
        // 内容も同一 (回転レースの複写) で、期間判定は ts のみに依存するため、dedup を後置しても
        // 逐次実装と観測可能な差は生じない。
        // 期間フィルタは timestamp_ms で行う。期間外は意図的除外 (skip に数えない)。
        if since_ms.is_some_and(|s| ts_ms < s) || until_ms.is_some_and(|u| ts_ms > u) {
            continue;
        }
        // フィールド coerce (取込必須は満たしたので捨てず既定補完)。coerced の計上は
        // dedup を通った採用行だけが対象なので merge 段で行う (ここではフラグで運ぶ)。
        let (record, coerced) = normalize_record(&v, ver, ts_ms, conn_id);
        part.recs
            .push((ts_ms, conn_id, record.to_string(), coerced));
    }
    part
}

/// 部分結果を `ScanState` へ合流する。dedup (`(conn_id, ts_ms)` 既出なら落とす) と coerced の
/// 計上をここで行う。呼び出しは text の確定順 (ファイル順) の逐次 — dedup の勝者と行順の
/// 決定論はこの順序が担保する。
fn merge_partial(state: &mut ScanState, part: FilePartial) {
    state.skips.merge(&part.skips);
    state.seen_versions.extend(part.seen_versions);
    for (ts_ms, conn_id, line, coerced) in part.recs {
        if !state.seen.insert((conn_id, ts_ms)) {
            continue;
        }
        if coerced {
            state.coerced += 1;
        }
        state.lines.push((ts_ms, line));
    }
}

/// チャンク分割の目標サイズ。小さすぎるとスレッド間の受け渡し・partial 合流の固定費が勝ち、
/// 大きすぎると並列単位が減って最大チャンクが wall time の下限になる。1MiB は 107k 件 / 38.9MB の
/// 実測で総チャンク数 ≈ 40 (物理並列度の数倍) になり、負荷の偏りを吸収できる粒度。
const PARSE_CHUNK_TARGET_BYTES: usize = 1 << 20;

/// text 群を parse + 正規化する (ファイル単位に並列化し、さらに**ファイル内チャンク**へ
/// 細分化する)。プロファイル実測 (107k 件 / 11 世代 / 38.9MB) では行 parse + 正規化が全体の 8 割
/// (1.5 秒) を占め、ディスク読込は 49ms — 並列化すべきはこちらで、読込の並列化は不要。
/// ファイル単位の並列は「世代数 ≒ 11 単位」が上限で最大ファイル 1 個分が wall time の
/// 下限になるため、各 text を**行境界で** `PARSE_CHUNK_TARGET_BYTES` 目標に分割してコア数へ
/// 線形にスケールさせる。チャンクは (text 順, ファイル内 offset 順) で構築し、結果も同順で
/// 返す — 行順・dedup の勝者・coerced 計上は merge 段 (逐次) がこの順序で確定するため、
/// 分割粒度に依らず逐次実装と同一結果になる。`std::thread::scope` のみで依存を増やさず、
/// スレッド数は物理並列度とチャンク数の小さい方、割当は stride。1 チャンク以下はスレッドを
/// 立てない。
fn parse_texts_parallel(
    texts: &[String],
    since_ms: Option<i64>,
    until_ms: Option<i64>,
) -> Vec<FilePartial> {
    // 行境界を跨がないチャンク分割 (text 順 → ファイル内 offset 順)。
    let mut chunks: Vec<&str> = Vec::new();
    for text in texts {
        let mut rest = text.as_str();
        while rest.len() > PARSE_CHUNK_TARGET_BYTES {
            // 目標サイズ以降の最初の改行まで含めて 1 チャンク。改行が無ければ末尾まで。
            // 探索は**バイト列**で行う — 目標サイズの byte 位置はマルチバイト文字 (和文の
            // error 等) の途中に落ち得るため、&str のスライスで探すと char 境界 panic になる。
            // 改行 (ASCII) の直後で切るため cut は常に char 境界。
            let cut = match rest.as_bytes()[PARSE_CHUNK_TARGET_BYTES..]
                .iter()
                .position(|&b| b == b'\n')
            {
                Some(i) => PARSE_CHUNK_TARGET_BYTES + i + 1,
                None => rest.len(),
            };
            let (head, tail) = rest.split_at(cut);
            chunks.push(head);
            rest = tail;
        }
        if !rest.is_empty() {
            chunks.push(rest);
        }
    }
    if chunks.len() <= 1 {
        return chunks
            .iter()
            .map(|c| parse_log_text_partial(c, since_ms, until_ms))
            .collect();
    }
    let threads = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1)
        .min(chunks.len());
    let mut slots: Vec<Option<FilePartial>> = Vec::with_capacity(chunks.len());
    slots.resize_with(chunks.len(), || None);
    std::thread::scope(|s| {
        let handles: Vec<_> = (0..threads)
            .map(|k| {
                let chunks = &chunks;
                s.spawn(move || {
                    let mut out = Vec::new();
                    let mut i = k;
                    while i < chunks.len() {
                        out.push((i, parse_log_text_partial(chunks[i], since_ms, until_ms)));
                        i += threads;
                    }
                    out
                })
            })
            .collect();
        for h in handles {
            // parse スレッドの panic は逐次実装の panic と同じ致命 (握りつぶさない)。
            for (i, part) in h.join().expect("parse スレッドが panic した") {
                slots[i] = Some(part);
            }
        }
    });
    slots
        .into_iter()
        .map(|p| p.expect("stride 割当は全 index を埋める"))
        .collect()
}

/// 採用レコードを viewer 用に正規化する。欠落・型不一致は既定値で補完し、補完が
/// 起きたら `true` を返す (`meta.coerced` 用)。`timestamp_ms` (数値) を埋め、viewer の時刻計算は
/// これを使う (browser parse 非依存)。表示用に元の `timestamp` 文字列も併せて渡す。
///
/// **設計判断 (ADR-0006)**: 出力は typed な struct を介さず untyped `serde_json::Value` で組み、
/// viewer (`templates/conn-report.html`) を JSON スキーマの権威とする。出力キー集合・各型・coerce
/// 既定値の回帰は `normalize_record_snapshot_*` テストで機械固定する (キー名 typo / 型変化を捕捉)。
fn normalize_record(
    v: &serde_json::Value,
    ver: u64,
    ts_ms: i64,
    conn_id: i64,
) -> (serde_json::Value, bool) {
    use serde_json::Value;
    let mut coerced = false;

    let str_or = |key: &str, default: &str, coerced: &mut bool| -> String {
        match v.get(key).and_then(|x| x.as_str()) {
            Some(s) => s.to_string(),
            None => {
                *coerced = true;
                default.to_string()
            }
        }
    };
    let u64_or0 = |key: &str, coerced: &mut bool| -> u64 {
        match v.get(key).and_then(|x| x.as_u64()) {
            Some(n) => n,
            None => {
                *coerced = true;
                0
            }
        }
    };

    let method = str_or("method", "UNKNOWN", &mut coerced);
    let client = str_or("client", "-", &mut coerced);
    let dest = str_or("dest", "-", &mut coerced);
    let ua = str_or("ua", "-", &mut coerced);
    let outcome = str_or("outcome", "unknown", &mut coerced);
    let bytes_up = u64_or0("bytes_up", &mut coerced);
    let bytes_down = u64_or0("bytes_down", &mut coerced);
    let duration_ms = u64_or0("duration_ms", &mut coerced);
    // status: number | null。欠落・型不一致は null (coerce)。
    let status = match v.get("status") {
        Some(Value::Number(n)) => Value::Number(n.clone()),
        Some(Value::Null) | None => Value::Null,
        Some(_) => {
            coerced = true;
            Value::Null
        }
    };
    // reason / error: string | null。
    let reason = match v.get("reason") {
        Some(Value::String(s)) => Value::String(s.clone()),
        Some(Value::Null) | None => Value::Null,
        Some(_) => {
            coerced = true;
            Value::Null
        }
    };
    let error = match v.get("error") {
        Some(Value::String(s)) => Value::String(s.clone()),
        Some(Value::Null) | None => Value::Null,
        Some(_) => {
            coerced = true;
            Value::Null
        }
    };
    // dns_error_kind: string | null。列自体が無い旧レコード (v=1 追加前) は null に
    // 揃えるだけで coerce 注記にはしない (追加的スキーマ進化。ADR-0009)。
    let dns_error_kind = match v.get("dns_error_kind") {
        Some(Value::String(s)) => Value::String(s.clone()),
        Some(Value::Null) | None => Value::Null,
        Some(_) => {
            coerced = true;
            Value::Null
        }
    };
    // src_process: string | null。列自体が無い旧レコードは dns_error_kind と同様に
    // null へ揃えるだけで coerce 注記にはしない (追加的スキーマ進化)。
    let src_process = match v.get("src_process") {
        Some(Value::String(s)) => Value::String(s.clone()),
        Some(Value::Null) | None => Value::Null,
        Some(_) => {
            coerced = true;
            Value::Null
        }
    };
    let timestamp_str = v
        .get("timestamp")
        .and_then(|t| t.as_str())
        .unwrap_or("")
        .to_string();

    let record = serde_json::json!({
        "v": ver,
        "timestamp": timestamp_str,
        "timestamp_ms": ts_ms,
        "type": "connection",
        "conn_id": conn_id,
        "client": client,
        "method": method,
        "dest": dest,
        "ua": ua,
        "outcome": outcome,
        "status": status,
        "reason": reason,
        "bytes_up": bytes_up,
        "bytes_down": bytes_down,
        "duration_ms": duration_ms,
        "error": error,
        "dns_error_kind": dns_error_kind,
        "src_process": src_process,
    });
    (record, coerced)
}

/// `read_to_string` を NotFound のときだけ短間隔でリトライする。ローテーションの rename は
/// パスが一瞬消える窓 (active→`.1` と新 active open の間、`.g`→`.g+1` 連鎖の谷間。logging::rotate)
/// を作るため、その窓に当たった読込を即失敗にせず数回リトライする。窓はサブミリ秒なのでほぼ確実に
/// 解消する。リトライ後もなお NotFound なら本物の欠番 (誤パス / 外部削除) として呼び出し元へ返す。
/// NotFound 以外 (権限 / sharing violation 等) はリトライせず即返す (注記対象なので待たない)。
fn read_to_string_retry_notfound(path: &Path) -> std::io::Result<String> {
    const RETRIES: usize = 3;
    const BACKOFF: Duration = Duration::from_millis(30);
    let mut attempt = 0;
    loop {
        match std::fs::read_to_string(path) {
            Ok(text) => return Ok(text),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound && attempt < RETRIES => {
                attempt += 1;
                std::thread::sleep(BACKOFF);
            }
            Err(e) => return Err(e),
        }
    }
}

/// 内蔵メタ JSON を組み立てる (`#meta`)。`source` は入力ファイル名 (ヘッダ表示用)、`source_path`
/// は active 入力ログの表示用フルパス (viewer が source セルの title = ホバーで出す。ローテーション
/// 世代は含めない)。`generated_at_ms` は生成時刻の epoch ms、`tool_version` はビルド版数。接続
/// レコードの `timestamp` と同様、viewer は `generated_at_ms` を
/// 閲覧端末のローカル時刻で表示する。`generated_at_ms` は生成時刻の epoch ms (UTC 基準で不変)。
/// version 群 (`report_schema_version` / `accepted_log_versions` / `seen_log_versions`) と
/// `skipped_by_reason` / `coerced` を載せ、版混在・読み飛ばし・既定補完を viewer の注記で surface
/// する。`sources_read` / `generations_unreadable` / `unreadable_notes` も載せる。
#[allow(clippy::too_many_arguments)]
fn build_meta(
    input: &Path,
    now_ms: i64,
    since_ms: Option<i64>,
    until_ms: Option<i64>,
    skips: &SkipCounts,
    coerced: usize,
    seen_versions: &std::collections::BTreeSet<u64>,
    sources_read: usize,
    generations_unreadable: usize,
    unreadable_notes: &[String],
) -> String {
    let source = input
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| input.display().to_string());
    serde_json::json!({
        // 生成時刻は epoch ms。viewer は new Date(generated_at_ms) + get* で閲覧端末ローカル表示する。
        "generated_at_ms": now_ms,
        // 適用した期間フィルタ。未指定は null。範囲を適用した生成物 (特にエクスポート)
        // を「全期間」と誤認させないための痕跡で、viewer は非 null のとき「期間」セルを出す。
        "since_ms": since_ms,
        "until_ms": until_ms,
        "tool_version": env!("CARGO_PKG_VERSION"),
        "source": source,
        // active 入力のフルパス (source セルの title 用)。ローテーション世代は含めない。
        "source_path": source_full_path(input),
        // レポート形式の版 / 解釈できるログ版 / 入力に現れたログ版。
        "report_schema_version": REPORT_SCHEMA_VERSION,
        "accepted_log_versions": ACCEPTED_LOG_VERSIONS,
        "seen_log_versions": seen_versions.iter().copied().collect::<Vec<u64>>(),
        // 読み飛ばし理由別件数と既定補完行数。viewer がサマリ注記する (record 単位の版
        // チェックはしない。Rust が正規化・版選別済み)。
        "skipped_by_reason": skips.to_json(),
        "coerced": coerced,
        // 読み込んだファイル数 (active + rotated 世代) と読込不能だった世代数 / 理由。
        "sources_read": sources_read,
        "generations_unreadable": generations_unreadable,
        "unreadable_notes": unreadable_notes,
    })
    .to_string()
}

/// active path から、同一ディレクトリに現存するローテーション命名規約の rotated sibling を全列挙する。
/// 返り値の先頭は常に active 自身で、以降は世代番号昇順 (`.1`, `.2`, …)。
/// 欠番があっても現存する世代は読む (上限なし。`log_max_files` を縮めた直後の
/// 残存世代も読む)。読込順は集計の timestamp_ms 降順に委ねるため、ここでは世代昇順で十分。
fn collect_input_files(active: &Path) -> (Vec<PathBuf>, Vec<String>) {
    // daemon のログ sink は regular file のみ (symlink/hardlink は logging::reject_alias_path が
    // 起動時に拒否)。だが report は sink の実効パスを受け取るだけで alias 拒否を自前では通さないため、
    // `log_dir` 側の構成次第では symlink を指し得る。この分岐は live。logging::FileSink::open の symlink 解決
    // 契約と対で実体へ解決してから sibling 世代を探索する。歴史的経緯: かつて conn_log_path=link.jsonl ->
    // real.jsonl では sink が real.1.jsonl を作るのに symlink の dir/stem を基準に sibling 探索すると
    // link.1.jsonl を探して rotated 世代を無音欠落させた。canonicalize 失敗 (dangling 等) は
    // 生パスへフォールバックし、最低限 active 自身は読む。
    let resolved = if active.is_symlink() {
        std::fs::canonicalize(active).unwrap_or_else(|_| active.to_path_buf())
    } else {
        active.to_path_buf()
    };
    let active = resolved.as_path();
    let mut files = vec![active.to_path_buf()];
    let dir = match active.parent() {
        Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
        _ => PathBuf::from("."),
    };
    // sibling 探索の失敗も無音にしない (他の読込失敗と同じ「無音にしない」方針)。read_dir 自体の失敗
    // (権限等) や個別 entry の取得失敗は注記へ載せ、active だけ読めた active-only 相当の不完全レポート
    // を無記録で成功させない。列挙不能では欠落世代数を確定できないため generations_unreadable には
    // 数えず、理由のみ unreadable_notes へ載せる。
    let mut notes: Vec<String> = Vec::new();
    let mut siblings: Vec<(usize, PathBuf)> = Vec::new();
    match std::fs::read_dir(&dir) {
        Ok(entries) => {
            for entry in entries {
                match entry {
                    Ok(entry) => {
                        let name = entry.file_name();
                        if let Some(generation) = sibling_generation(active, &name) {
                            siblings.push((generation, dir.join(&name)));
                        }
                    }
                    Err(e) => {
                        notes.push(format!("rotated 世代の列挙に失敗 ({}): {e}", dir.display()));
                    }
                }
            }
        }
        Err(e) => notes.push(format!("rotated 世代の探索に失敗 ({}): {e}", dir.display())),
    }
    siblings.sort_by_key(|(g, _)| *g);
    files.extend(siblings.into_iter().map(|(_, p)| p));
    (files, notes)
}

/// `candidate` が `active` の rotated sibling なら世代番号を返す。命名の正は
/// `logging::rotated_name` なので、候補から抽出した世代で rotated_name を再生成して一致する
/// ときだけ sibling と認める (命名規約の単一定義点を共有し、parser/generator の乖離を防ぐ)。
fn sibling_generation(active: &Path, candidate: &OsStr) -> Option<usize> {
    let cand = candidate.to_string_lossy();
    let stem = active.file_stem()?.to_string_lossy().into_owned();
    let rest = cand.strip_prefix(&format!("{stem}."))?;
    let num_str = match active.extension() {
        Some(ext) => rest.strip_suffix(&format!(".{}", ext.to_string_lossy()))?,
        None => rest,
    };
    let generation: usize = num_str.parse().ok()?;
    if generation < 1 {
        return None;
    }
    // helper で再生成して一致確認 (active 自身や別ファミリの誤検出を排除)。
    if rotated_name(active, generation).file_name() == Some(candidate) {
        Some(generation)
    } else {
        None
    }
}

/// パス表示用のファイル名 (取得できなければフルパス)。
fn display_name(p: &Path) -> String {
    p.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| p.display().to_string())
}

/// active 入力ログの表示用フルパス (`#meta.source_path`、source セルの title 用)。実体へ解決して
/// 絶対パス化し、Windows の verbatim 前置 (`\\?\` / `\\?\UNC\`) は読みづらいので剥がす。canonicalize
/// 失敗時 (未存在等) は current_dir 連結で絶対化、それも不能なら素のパス表示へフォールバックする。
fn source_full_path(input: &Path) -> String {
    let resolved = std::fs::canonicalize(input).unwrap_or_else(|_| {
        if input.is_absolute() {
            input.to_path_buf()
        } else {
            std::env::current_dir()
                .map(|c| c.join(input))
                .unwrap_or_else(|_| input.to_path_buf())
        }
    });
    let s = resolved.display().to_string();
    if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{rest}")
    } else if let Some(rest) = s.strip_prefix(r"\\?\") {
        rest.to_string()
    } else {
        s
    }
}

/// 既定のレポートファイル名 (`conn-report-YYYYMMDD.html`, UTC 日付)。`GET /report/export`
/// の `Content-Disposition` が使う唯一の定義点 (FR-R1 の名前規約)。
fn default_report_name(now_ms: i64) -> String {
    let (y, m, d) = civil_from_days(now_ms.div_euclid(MS_PER_DAY));
    format!("conn-report-{y:04}{m:02}{d:02}.html")
}

/// gzip 圧縮。レベルは経路で使い分ける: 可搬ファイル (エクスポートの内蔵データ) は既定圧縮、
/// `/report/data` 転送は fast — loopback ではサイズより CPU 時間が高価なため。
fn gzip(data: &[u8], level: flate2::Compression) -> Result<Vec<u8>, String> {
    gzip_parts(&[data], level)
}

/// 複数スライスを連結せずに順書きで gzip する。`build_wire` の「meta 行 + NDJSON」が
/// 数十 MB の連結 String を作らないための口 (単一スライスは [`gzip`] を使う)。
fn gzip_parts(parts: &[&[u8]], level: flate2::Compression) -> Result<Vec<u8>, String> {
    use flate2::write::GzEncoder;
    use std::io::Write as _;
    let mut e = GzEncoder::new(Vec::new(), level);
    for part in parts {
        e.write_all(part)
            .map_err(|e| format!("gzip 圧縮に失敗: {e}"))?;
    }
    e.finish().map_err(|e| format!("gzip 圧縮に失敗: {e}"))
}

/// 標準 Base64 エンコード (パディングあり)。依存を増やさないための薄い自前実装。
fn base64_encode(data: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = *chunk.get(1).unwrap_or(&0) as u32;
        let b2 = *chunk.get(2).unwrap_or(&0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(ALPHABET[((n >> 18) & 0x3f) as usize] as char);
        out.push(ALPHABET[((n >> 12) & 0x3f) as usize] as char);
        if chunk.len() > 1 {
            out.push(ALPHABET[((n >> 6) & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(ALPHABET[(n & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

/// 期間境界 (`since` / `until`。URL クエリ) を epoch ms へ解釈する。`is_until=true` は `YYYY-MM-DD`
/// 指定をその日の末 (23:59:59.999 UTC) まで含める。整数 N は `now - N 日` の epoch ms。
fn parse_bound(s: &str, now_ms: i64, is_until: bool) -> Result<i64, String> {
    let s = s.trim();
    // 整数 N: 相対 (now - N 日)。減算も飽和させる — 負の巨大 N で saturating_mul が i64::MIN に
    // 達すると `now_ms - i64::MIN` がオーバーフローし、debug ビルド (HTTP 経路では spawn_blocking
    // 内) の panic が理由なし 503 になる。
    if let Ok(days) = s.parse::<i64>() {
        return Ok(now_ms.saturating_sub(days.saturating_mul(MS_PER_DAY)));
    }
    // YYYY-MM-DD: UTC 日。until はその日の末まで含める。
    let parts: Vec<&str> = s.split('-').collect();
    if parts.len() == 3
        && let (Ok(y), Ok(m), Ok(d)) = (
            parts[0].parse::<i64>(),
            parts[1].parse::<i64>(),
            parts[2].parse::<i64>(),
        )
        && (1..=12).contains(&m)
        && (1..=days_in_month(y, m)).contains(&d)
    {
        // 整数 N 経路と同じく飽和させる。`days_in_month` は月・日しか検証せず、年は
        // `parse::<i64>()` が通れば何でも受けるため、9 桁超の年 (i64::MAX / MS_PER_DAY /
        // 365 ≒ 2.92 億年) で素の乗算が溢れる。debug では spawn_blocking 内 panic が
        // 「レポート生成タスクが異常終了しました」= 理由不明の 503 になり、release
        // (`overflow-checks` 既定 off) は黙って wrap してゴミの境界で期間フィルタが走る。
        let day_start = days_from_civil(y, m, d).saturating_mul(MS_PER_DAY);
        return Ok(if is_until {
            day_start.saturating_add(MS_PER_DAY - 1)
        } else {
            day_start
        });
    }
    Err(format!(
        "'{s}' は YYYY-MM-DD でも整数 (日数) でもありません"
    ))
}

fn now_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// 暦日 (y, m, d) → epoch (1970-01-01) からの通日 (Howard Hinnant のアルゴリズム)。
/// グレゴリオ暦の閏年判定。
fn is_leap_year(y: i64) -> bool {
    (y % 4 == 0 && y % 100 != 0) || y % 400 == 0
}

/// 指定年月の日数 (1..=12 前提)。`parse_bound` で `2026-02-31` 等の不正日を弾くのに使う
/// (`days_from_civil` は overflow を翌月へ正規化してしまうため、事前に検証する)。
fn days_in_month(y: i64, m: i64) -> i64 {
    match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if is_leap_year(y) => 29,
        2 => 28,
        _ => 0,
    }
}

fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400; // [0, 399]
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1; // [0, 365]
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy; // [0, 146096]
    era * 146097 + doe - 719468
}

/// epoch からの通日 → 暦日 (y, m, d) (Howard Hinnant のアルゴリズム)。
fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = z - era * 146097; // [0, 146096]
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365; // [0, 399]
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let d = doy - (153 * mp + 2) / 5 + 1; // [1, 31]
    let m = if mp < 10 { mp + 3 } else { mp - 9 }; // [1, 12]
    (if m <= 2 { y + 1 } else { y }, m, d)
}

#[cfg(test)]
mod tests {
    use super::*;

    // --- プレースホルダのテンプレート不変条件 ---
    //
    // 見た目そのものは自動テストの対象外 (`docs/development/testing.md`) だが、下の 3 つは
    // **崩れても画面上は普通に見えてしまう** 種類の欠陥 (明滅が止まらない / 待機中に触れてしまう /
    // 少量ログでだけ大きく跳ねる) なので、テンプレートの構造として固定する。

    /// 空白を落として比較する (セレクタが複数行に折られていても一致させるため)。
    fn squeeze(s: &str) -> String {
        s.chars().filter(|c| !c.is_whitespace()).collect()
    }

    /// `animation:skpulse` を持つルールのセレクタ列を返す (テンプレートは 1 ファイル自己完結で
    /// CSS のネストも無いため、素朴な逆走査で足りる)。
    fn selectors_with_pulse(css: &str) -> Vec<&str> {
        css.match_indices("animation:skpulse")
            .map(|(idx, _)| {
                let head = &css[..idx];
                let brace = head.rfind('{').expect("宣言はルールの中にある");
                let before = &head[..brace];
                // セレクタの開始は直前のルール終端 `}` かコメント終端 `*/` の後ろ。
                let start = before
                    .rfind('}')
                    .map(|i| i + 1)
                    .max(before.rfind("*/").map(|i| i + 2))
                    .unwrap_or(0);
                before[start..].trim()
            })
            .collect()
    }

    /// `@media (prefers-reduced-motion:reduce){ … }` の中身をすべて連結して返す。
    fn reduced_motion_blocks(css: &str) -> String {
        let mut out = String::new();
        for (idx, _) in css.match_indices("@media (prefers-reduced-motion:reduce)") {
            let open = css[idx..].find('{').expect("メディアクエリの本体がある") + idx;
            let mut depth = 0usize;
            for (i, c) in css[open..].char_indices() {
                match c {
                    '{' => depth += 1,
                    '}' => {
                        depth -= 1;
                        if depth == 0 {
                            out.push_str(&css[open..open + i]);
                            break;
                        }
                    }
                    _ => {}
                }
            }
        }
        out
    }

    /// 明滅 (`skpulse`) を使うセレクタは、**すべて** `prefers-reduced-motion` の打ち消しにも
    /// 現れること。1 つでも漏らすと、動きを減らす設定の利用者にだけ明滅が残る (レビューで
    /// ヘッダのメタと宛先行が実際に漏れていた)。
    #[test]
    fn reduced_motion_covers_every_skeleton_pulse() {
        let reduced = squeeze(&reduced_motion_blocks(TEMPLATE));
        let pulsing = selectors_with_pulse(TEMPLATE);
        assert!(
            pulsing.len() >= 4,
            "プレースホルダの明滅箇所を取り違えている: {pulsing:?}"
        );
        for group in pulsing {
            for sel in group.split(',') {
                let sel = squeeze(sel);
                assert!(
                    !sel.is_empty() && reduced.contains(&sel),
                    "reduced-motion の打ち消しに現れないセレクタ: {sel}"
                );
            }
        }
    }

    /// `showSkeleton()` の本文 (次の行頭 `}` まで)。
    fn show_skeleton_body(html: &str) -> &str {
        let start = html
            .find("function showSkeleton(){")
            .expect("showSkeleton がある");
        let end = html[start..].find("\n}").expect("関数が閉じている") + start;
        &html[start..end]
    }

    /// 行数がデータ次第のリスト (上位宛先・明細) のプレースホルダは **1 行だけ**にする。
    /// 有効レコードが 0 件ならレポート自体がエラーになるので実物は必ず 1 行以上あり、1 行なら
    /// 実物を超えない = データ到着で上へ収縮しない。20 行を置いていた版は、1 件のログで
    /// ページが 1,187px 縮み明細カードが 701px 上へ飛んだ (実測)。
    #[test]
    fn skeleton_never_overshoots_variable_length_lists() {
        let body = show_skeleton_body(TEMPLATE);
        assert_eq!(
            body.matches("class=\"drow\"").count(),
            1,
            "上位宛先のプレースホルダは 1 行"
        );
        assert_eq!(
            body.matches("<tr>").count(),
            1,
            "明細のプレースホルダは 1 行"
        );
        assert!(
            !body.contains("Array.from"),
            "行を並べて埋めると少量ログで上へ跳ねる"
        );
        // メタ帯 (ヘッダ右クラスタ) の伏せ字も「無条件に出るセル」だけに
        // 留める。実物は source と records しか無条件では出さない (世代は単一世代なら出ない /
        // generated・期間・skipped 等も条件付き)。帯は高さ固定でセル数が縦へ効くことは無いが、
        // 実物に無い項目を伏せ字が予告するのは誤誘導なので 2 セルを保つ。
        assert_eq!(
            body.matches("class=\"mi\"").count(),
            1,
            "メタのセルは 1 つの雛形から組む"
        );
        let cells = body
            .split_once("$(\"#hmeta\").innerHTML = [")
            .expect("メタのセル定義がある")
            .1;
        // 配列リテラルの終わりは `.map(` の手前 (要素自身が `]` を含むので最初の `]` では切れない)。
        let cells = &cells[..cells.find(".map(").expect("map で組み立てている")];
        assert_eq!(
            cells.matches("[\"").count(),
            2,
            "メタのセルは 2 つ: {cells}"
        );
        assert!(
            cells.contains("[\"source\"") && cells.contains("[\"records\""),
            "無条件に出るのは source と records: {cells}"
        );
    }

    /// 待機中は `inert` + `aria-busy` で操作とアクセシビリティツリーを止め、完了・失敗の
    /// どちらの経路でも解除する。解除を漏らすとページ全体が操作不能のまま残る。
    #[test]
    fn skeleton_blocks_interaction_until_data_arrives() {
        let body = show_skeleton_body(TEMPLATE);
        assert!(
            body.contains("setAttribute(\"inert\"") && body.contains("setAttribute(\"aria-busy\""),
            "待機中は inert + aria-busy を付ける"
        );
        // メタ帯はヘッダ右クラスタに置く (uptime 方式の領域予約)。`#app` の inert
        // 圏外になるため、待機中の露出は `#hmeta` への個別 aria-hidden が担う (伏せ字ダミー
        // source xxxxx… を実値として読ませない)。
        // 配置 (ヘッダ内) と「個別制御の存在 + 両経路での解除」を構造として固定する。
        let header_start = TEMPLATE.find("<header>").expect("header がある");
        let header_end = TEMPLATE.find("</header>").expect("header が閉じる");
        let hmeta_pos = TEMPLATE.find("id=\"hmeta\"").expect("hmeta がある");
        assert!(
            header_start < hmeta_pos && hmeta_pos < header_end,
            "メタ帯はヘッダの中 (右クラスタ) に置く"
        );
        assert!(
            body.contains("setAttribute(\"aria-hidden\""),
            "待機中はメタ帯へ aria-hidden を付ける (#app の inert 圏外のための個別制御)"
        );
        assert!(
            TEMPLATE.contains("removeAttribute(\"aria-hidden\")"),
            "endSkeleton で aria-hidden も外す (失敗経路を含む解除の choke point)"
        );
        // 待機スピナー: showSkeleton で表示・endSkeleton (成功/失敗の両経路) で畳む。
        // 回転の reduced-motion 停止もテンプレート構造として固定する (漏らすと動きを減らす設定の
        // 利用者に回転が残る)。
        assert!(
            body.contains("$(\"#spin\").hidden = false"),
            "待機中はスピナーを出す"
        );
        assert!(
            TEMPLATE.contains("$(\"#spin\").hidden = true"),
            "endSkeleton でスピナーを畳む"
        );
        assert!(
            TEMPLATE
                .contains("@media (prefers-reduced-motion:reduce){#spin .ring{animation:none}}"),
            "スピナー回転は reduced-motion で止める"
        );
        assert!(
            TEMPLATE.contains("removeAttribute(\"inert\")")
                && TEMPLATE.contains("removeAttribute(\"aria-busy\")"),
            "endSkeleton で両方外す"
        );
        // 成功経路・失敗経路の両方が解除を通ること (catch 側の解除漏れが一番危ない)。
        assert_eq!(
            TEMPLATE.matches("endSkeleton()").count(),
            3,
            "定義 1 + 成功経路 1 + 失敗経路 1"
        );
    }

    #[test]
    fn base64_matches_known_vectors() {
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        assert_eq!(base64_encode(b"foo"), "Zm9v");
        assert_eq!(base64_encode(b"foob"), "Zm9vYg==");
        assert_eq!(base64_encode(b"fooba"), "Zm9vYmE=");
        assert_eq!(base64_encode(b"foobar"), "Zm9vYmFy");
    }

    #[test]
    fn civil_roundtrip_and_known_dates() {
        // 1970-01-01 は通日 0。
        assert_eq!(days_from_civil(1970, 1, 1), 0);
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        // 2000-03-01 (うるう年境界) round-trip。
        let z = days_from_civil(2000, 3, 1);
        assert_eq!(civil_from_days(z), (2000, 3, 1));
        // 2026-06-19。
        let z = days_from_civil(2026, 6, 19);
        assert_eq!(civil_from_days(z), (2026, 6, 19));
    }

    #[test]
    fn parse_bound_ymd_and_relative() {
        let now = days_from_civil(2026, 6, 19) * MS_PER_DAY + 12 * 3_600_000;
        // since=YYYY-MM-DD はその日の 00:00:00 UTC。
        assert_eq!(
            parse_bound("2026-06-10", now, false).unwrap(),
            days_from_civil(2026, 6, 10) * MS_PER_DAY
        );
        // until=YYYY-MM-DD はその日の末。
        assert_eq!(
            parse_bound("2026-06-10", now, true).unwrap(),
            days_from_civil(2026, 6, 10) * MS_PER_DAY + MS_PER_DAY - 1
        );
        // 整数 N = now - N 日。
        assert_eq!(parse_bound("7", now, false).unwrap(), now - 7 * MS_PER_DAY);
        // 極端な N は飽和して panic しない (負の巨大 N は saturating_mul が i64::MIN に
        // 達し、`now - i64::MIN` の減算がオーバーフローしうる — HTTP 経路では debug ビルドの
        // spawn_blocking 内 panic = 理由なし 503 になる)。
        assert_eq!(
            parse_bound("-9223372036854775807", now, false).unwrap(),
            i64::MAX
        );
        assert!(parse_bound("9223372036854775807", now, true).is_ok());
        // 極端な**年**も飽和して panic しない (`YYYY-MM-DD` 経路の
        // `days_from_civil(..) * MS_PER_DAY` も飽和させる)。
        // 閾値は i64::MAX / MS_PER_DAY ≒ 1067.5 億日 ≒ 2.92 億年。
        assert_eq!(
            parse_bound("300000000-01-01", now, false).unwrap(),
            i64::MAX
        );
        assert_eq!(parse_bound("300000000-01-01", now, true).unwrap(), i64::MAX);
        assert!(parse_bound("-300000000-01-01", now, false).is_err()); // 先頭 '-' は 3 分割にならない
        // 閾値直下は飽和せず素通しする (飽和で全部潰していないことの確認)。
        assert!(parse_bound("200000000-01-01", now, false).unwrap() < i64::MAX);
        // 不正値はエラー。
        assert!(parse_bound("nope", now, false).is_err());
        assert!(parse_bound("2026-13-01", now, false).is_err());
        // 暦上ありえない日はエラー (overflow を翌月へ正規化させない)。
        assert!(parse_bound("2026-02-31", now, false).is_err());
        assert!(parse_bound("2026-04-31", now, false).is_err());
        assert!(parse_bound("2026-02-29", now, false).is_err()); // 2026 は非閏年
        assert!(parse_bound("2024-02-29", now, false).is_ok()); // 2024 は閏年
        assert!(parse_bound("2026-00-10", now, false).is_err());
        assert!(parse_bound("2026-06-00", now, false).is_err());
    }

    /// プロセス内で単調増加するテスト連番。thread id は終了スレッド分が再利用され得るため
    /// (かつ `collect_input_files` の列挙タイミング次第で衝突し得る)、pid + この連番で
    /// テストごとに衝突しない一意ディレクトリ名を作る。
    static TEST_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

    /// 各 report テスト専用の隔離ディレクトリを temp 直下へ作って返す。入力・出力・rotated
    /// sibling をすべてこの中に閉じ込め、`collect_input_files` の sibling 列挙も個別テストの
    /// 範囲に限定する。共有 temp 直下を列挙すると、並行テストのファイル生成/削除 (別テストの
    /// `remove_dir_all` cleanup 含む) と競合し、列挙・書込みが散発的に NotFound で失敗した。
    fn isolated_test_dir(tag: &str) -> PathBuf {
        let seq = TEST_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let d = std::env::temp_dir().join(format!(
            "wnp-report-test-{}-{seq}-{tag}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// 隔離ディレクトリへ JSONL を書き、その入力パスを返すヘルパ。
    fn write_input(name: &str, body: &str) -> PathBuf {
        let p = isolated_test_dir(name).join("connections.jsonl");
        std::fs::write(&p, body).unwrap();
        p
    }

    /// テスト末尾で、入力の隔離ディレクトリを中身 (入力・出力・rotated sibling) ごと片付ける。
    /// `write_input` 系テストが temp 直下に空ディレクトリを残さないよう、`rot_report_dir` 系の
    /// 末尾 `remove_dir_all` と揃える。パニック時は unwind でスキップされる (成功時のみ掃除) が、
    /// 隔離名は pid + 連番で一意なので取りこぼした残骸が他テストへ干渉することはない。
    fn cleanup_test_dir(input: &Path) {
        if let Some(dir) = input.parent() {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    /// 新スキーマの接続ログ 1 行。`ts` (epoch ms) を RFC 3339 `timestamp` へ整形する。
    /// dedup を avoid するため conn_id は ts から導出して一意にする。
    fn conn_line(ts: i64, dest: &str, outcome: &str) -> String {
        let timestamp = crate::logging::format_timestamp_ms(ts);
        format!(
            "{{\"v\":1,\"timestamp\":\"{timestamp}\",\"type\":\"connection\",\"conn_id\":{ts},\
             \"client\":\"127.0.0.1:1\",\"method\":\"CONNECT\",\"dest\":\"{dest}\",\"ua\":\"x\",\
             \"outcome\":\"{outcome}\",\"status\":200,\"reason\":null,\"bytes_up\":1,\
             \"bytes_down\":2,\"duration_ms\":3,\"error\":null}}"
        )
    }

    /// `build_wire` のフレーミングと層構造を直に固定する
    /// (live_traffic の HTTP テスト経由だけに頼らない): 1 行目 = 1 行 JSON の
    /// meta (未指定の期間は null)、以降 = NDJSON。`</` → `<\/` 退避は `<script>` へ埋める
    /// `build_html_at` だけの都合で、wire に持ち込まない。
    #[test]
    fn build_wire_frames_meta_plus_ndjson_without_html_escaping() {
        use std::io::Read as _;
        let input = write_input(
            "wire-frame",
            &format!(
                "{}\n{}\n",
                conn_line(1_000_000_000_000, "a.example:443", "ok"),
                conn_line(1_000_000_100_000, "b.example</x:443", "ok"),
            ),
        );
        let wire = build_wire(&ReportOptions {
            input: input.clone(),
            since: None,
            until: None,
        })
        .unwrap();
        assert_eq!(wire.records, 2);
        let mut text = String::new();
        flate2::read::GzDecoder::new(&wire.gz[..])
            .read_to_string(&mut text)
            .expect("本文は gzip として展開できる");
        let (meta_line, ndjson) = text.split_once('\n').expect("meta 行 + NDJSON");
        let meta: serde_json::Value =
            serde_json::from_str(meta_line).expect("1 行目は 1 行 JSON の meta");
        assert_eq!(meta["source"].as_str(), Some("connections.jsonl"));
        assert!(
            meta["since_ms"].is_null() && meta["until_ms"].is_null(),
            "期間未指定は null: {meta_line}"
        );
        assert_eq!(ndjson.lines().count(), 2, "{ndjson:.400}");
        assert!(
            ndjson.contains("</x") && !text.contains("<\\/"),
            "wire に `<\\/` 退避を持ち込まない: {ndjson:.400}"
        );
        let _ = std::fs::remove_dir_all(input.parent().unwrap());
    }

    /// 生成物のファイル名は期間解釈・meta の生成時刻と同一の `now_ms` から導かれる
    /// (別クロックでファイル名を再計算すると、UTC 日跨ぎで meta と別日付になり得る)。
    #[test]
    fn report_html_filename_shares_generation_instant() {
        let input = write_input(
            "fname",
            &format!("{}\n", conn_line(1_000_000_000_000, "h:443", "ok")),
        );
        // 1_600_000_000_000 = 2020-09-13 12:26:40 UTC。
        let html = build_html_at(
            &ReportOptions {
                input: input.clone(),
                since: None,
                until: None,
            },
            1_600_000_000_000,
        )
        .unwrap();
        assert_eq!(html.filename, "conn-report-20200913.html");
        assert!(
            html.html.contains("\"generated_at_ms\":1600000000000"),
            "meta の生成時刻と同一時点"
        );
        let _ = std::fs::remove_dir_all(input.parent().unwrap());
    }

    /// 「メタ行は外形固定・折り返さない」をテンプレート構造として固定する。
    /// height を auto へ戻す / nowrap を外す退行は「データ到着で縦レイアウトが動かない」(AC-D6)
    /// の破れそのものだが、見た目には普通に見えてしまい目視で気づけない。
    #[test]
    fn metastrip_keeps_fixed_height_and_nowrap() {
        let start = TEMPLATE
            .find(".metastrip{")
            .expect("metastrip ルールがある");
        let end = TEMPLATE[start..].find('}').expect("ルールが閉じる");
        let rule = &TEMPLATE[start..start + end];
        assert!(rule.contains("height:"), "外形高は固定値: {rule}");
        assert!(
            rule.contains("flex-wrap:nowrap"),
            "折り返さない (条件付きセルの増減は横方向のみ): {rule}"
        );
        assert!(
            rule.contains("overflow-x:auto"),
            "溢れは行内横スクロール: {rule}"
        );
    }

    /// 共有 CSS 部品 (ADR-0016) が展開されていて、外部リソース参照が 1 つも残っていない。
    ///
    /// 展開漏れは `build.rs` が止めるが、通り抜けた場合の壊れ方 (CSP FR-D8 ④ 違反 / オフライン
    /// では無スタイル) は**出荷物を開くまで気づけない**ので、取り込む側でも押さえる。
    #[test]
    fn shared_css_is_inlined_and_no_external_refs_remain() {
        for line in TEMPLATE.lines() {
            let tag = line.trim_start();
            assert!(
                !tag.starts_with("<link") || tag.contains("href=\"data:"),
                "自己完結を崩す外部リソース参照が残っている: {tag}"
            );
            // 共有 JS も同じ関門を通す。展開漏れは CSP (script-src) に弾かれて
            // **画面が無反応になる**。
            assert!(
                !tag.starts_with("<script src"),
                "展開されなかったスクリプト参照が残っている: {tag}"
            );
        }
        assert!(
            TEMPLATE.contains("function hlRanges("),
            "shared/highlight.js が展開されている"
        );
        // 展開されているだけでなく**呼ばれている**ことまで見る (live 側と同じ理由)。
        assert!(
            TEMPLATE.matches("hlRanges(").count() >= 2,
            "hlRanges が定義されるだけで呼ばれていない (走査の二重実装が復活している)"
        );
        assert!(
            TEMPLATE.contains("function splitBytes("),
            "shared/format.js が展開されている"
        );
        assert!(
            TEMPLATE.contains("--brand:#9255fb"),
            "shared/tokens.css が展開されている"
        );
        assert!(
            TEMPLATE.contains(".vtabs{display:inline-flex"),
            "shared/vtabs.css が展開されている"
        );
    }

    /// サンプル (`docs/samples/conn-report-sample.html`) は「**展開後**テンプレートの、データ
    /// 2 行だけを実データへ置き換えたもの」— この関係を固定する (ADR-0016)。
    ///
    /// テンプレートは共有 CSS を `<link>` で参照するため、リポジトリ上の
    /// `templates/conn-report.html` とサンプルを直接 `diff` しても比較にならない
    /// (`diff` すると共有 CSS の展開分がまるごと差分に出る)。代わりにここで機械確認する。
    /// デザイン / JS の変更をテンプレートにだけ入れてサンプルを置き去りにすると、サンプルを
    /// 開いての目視 (`docs/development/testing.md`) が出荷物と違うものを見ることになる。
    #[test]
    fn sample_matches_expanded_template() {
        const SAMPLE: &str = include_str!("../docs/samples/conn-report-sample.html");
        // 改行は checkout 設定 (core.autocrlf) で変わり、build.rs が差し込む <style> の包みは
        // 常に LF なので、比較前に揃える (見た目にも出荷物にも影響しない差)。
        let template = TEMPLATE.replace("\r\n", "\n");
        let sample = SAMPLE.replace("\r\n", "\n");
        let template: Vec<&str> = template.lines().collect();
        let sample: Vec<&str> = sample.lines().collect();
        assert_eq!(
            template.len(),
            sample.len(),
            "行数が違う。テンプレートの変更をサンプルへ追従させていない"
        );

        let mut data_lines = 0;
        for (i, (t, s)) in template.iter().zip(&sample).enumerate() {
            let placeholder = if t.contains(META_PLACEHOLDER) {
                META_PLACEHOLDER
            } else if t.contains(LOGDATA_PLACEHOLDER) {
                LOGDATA_PLACEHOLDER
            } else {
                assert_eq!(
                    t,
                    s,
                    "{} 行目が違う。テンプレートの変更をサンプルへ追従させていない",
                    i + 1
                );
                continue;
            };
            // データ部は中身が違ってよいが、それを載せる <script> の外形は一致していること。
            let (head, tail) = t.split_once(placeholder).expect("placeholder を含む行");
            assert!(
                s.starts_with(head) && s.ends_with(tail) && s.len() > head.len() + tail.len(),
                "{} 行目: データ部の外形が違うか、実データが入っていない",
                i + 1
            );
            data_lines += 1;
        }
        assert_eq!(
            data_lines, 2,
            "差し替わるデータ部は meta と logdata の 2 行"
        );
    }

    #[test]
    fn generate_embeds_records_and_is_self_contained() {
        let input = write_input(
            "basic",
            &format!(
                "{}\n{}\n",
                conn_line(1_000_000_000_000, "example.com:443", "ok"),
                conn_line(1_000_000_100_000, "example.net:443", "error"),
            ),
        );
        let res = build_html(&ReportOptions {
            input: input.clone(),
            since: None,
            until: None,
        })
        .unwrap();
        assert_eq!(res.records, 2);
        let html = res.html.clone();
        // placeholder は残らない。
        assert!(!html.contains(META_PLACEHOLDER));
        assert!(!html.contains(LOGDATA_PLACEHOLDER));
        // 外部参照 (http(s) の CDN) を持たない自己完結 HTML である (favicon の data URI は許容)。
        assert!(!html.contains("https://"));
        assert!(!html.contains("http://"));
        cleanup_test_dir(&input);
    }

    #[test]
    fn meta_includes_active_source_full_path() {
        // source セルの title 用に active 入力のフルパスが meta.source_path へ載る (ローテーション
        // 世代は含めない)。値は絶対パスで、入力ファイル名で終わる。
        let input = write_input(
            "srcpath",
            &format!("{}\n", conn_line(1_700_000_000_000, "h:443", "ok")),
        );
        let res = build_html(&ReportOptions {
            input: input.clone(),
            since: None,
            until: None,
        })
        .unwrap();
        let html = res.html.clone();
        let m = html.find("id=\"meta\"").unwrap();
        let gt = html[m..].find('>').unwrap() + m + 1;
        let end = html[gt..].find("</script>").unwrap() + gt;
        let meta = &html[gt..end];
        // build_meta と同じ解決結果が JSON へ載る (バックスラッシュは JSON で \\ にエスケープ)。
        let expected = source_full_path(&input);
        let needle = format!("\"source_path\":\"{}\"", expected.replace('\\', "\\\\"));
        assert!(meta.contains(&needle), "meta source_path: {meta}");
        let fname = input.file_name().unwrap().to_string_lossy().into_owned();
        assert!(
            expected.ends_with(&fname),
            "フルパスがファイル名で終わる: {expected}"
        );
        cleanup_test_dir(&input);
    }

    #[test]
    fn zero_records_is_error_and_writes_nothing() {
        // event 行のみ + 不正行 → 有効接続レコード 0 件。
        let input = write_input(
            "zero",
            "{\"ts\":1,\"type\":\"event\",\"event\":\"x\"}\nnot json\n",
        );
        let res = build_html(&ReportOptions {
            input: input.clone(),
            since: None,
            until: None,
        });
        assert!(res.is_err());
        // 0 件では HTML を書かない (開かない判断の根拠, AC-R8)。
        cleanup_test_dir(&input);
    }

    #[test]
    fn legacy_missing_version_is_skipped_and_event_excluded() {
        // 互換不要。旧 connection (v 無し) は legacy_missing_version として skip し採用しない。
        // 旧 event ({ts,event,message}) は event フィールドで除外。新 connection (v=1) のみ採用。
        let legacy_conn = "{\"ts\":1500,\"type\":\"connection\",\"client\":\"127.0.0.1:1\",\
             \"dest\":\"old.example:443\",\"outcome\":\"ok\",\"bytes_up\":1,\"bytes_down\":2,\
             \"duration_ms\":3}";
        let legacy_event = "{\"ts\":1000,\"event\":\"daemon.started\",\"message\":\"x\"}";
        let input = write_input(
            "legacy",
            &format!(
                "{}\n{}\n{}\n",
                legacy_event,
                legacy_conn,
                conn_line(2000, "new.example:443", "ok"),
            ),
        );
        let res = build_html(&ReportOptions {
            input: input.clone(),
            since: None,
            until: None,
        })
        .unwrap();
        // 旧 event 除外・旧 connection skip され、新 connection の 1 件のみ採用。
        assert_eq!(res.records, 1);
        let html = res.html.clone();
        // meta に legacy_missing_version=1 が載る (無音にしない)。
        let m = html.find("id=\"meta\"").unwrap();
        let gt = html[m..].find('>').unwrap() + m + 1;
        let end = html[gt..].find("</script>").unwrap() + gt;
        let meta = &html[gt..end];
        assert!(
            meta.contains("\"legacy_missing_version\":1"),
            "meta に legacy_missing_version=1: {meta}"
        );
        let text = embedded_ndjson(&html);
        assert!(!text.contains("daemon.started"), "旧 event は内蔵しない");
        assert!(
            !text.contains("old.example:443"),
            "旧 connection は採用しない"
        );
        assert!(text.contains("new.example:443"));
        cleanup_test_dir(&input);
    }

    #[test]
    fn record_with_unaccepted_version_is_skipped_as_unknown_version() {
        // v が ACCEPTED_LOG_VERSIONS 外 (前方互換のない新スキーマ) は unknown_version として skip し
        // 採用しない。無音にせず meta に件数を載せる。
        let future = conn_line(1500, "future.example:443", "ok").replace("\"v\":1,", "\"v\":999,");
        let input = write_input(
            "unknownver",
            &format!("{}\n{}\n", future, conn_line(2000, "new.example:443", "ok")),
        );
        let res = build_html(&ReportOptions {
            input: input.clone(),
            since: None,
            until: None,
        })
        .unwrap();
        assert_eq!(res.records, 1, "accepted な v=1 の 1 件のみ採用");
        let html = res.html.clone();
        let m = html.find("id=\"meta\"").unwrap();
        let gt = html[m..].find('>').unwrap() + m + 1;
        let end = html[gt..].find("</script>").unwrap() + gt;
        let meta = &html[gt..end];
        assert!(
            meta.contains("\"unknown_version\":1"),
            "meta に unknown_version=1: {meta}"
        );
        cleanup_test_dir(&input);
    }

    #[test]
    fn version_above_u32_is_not_truncated_into_acceptance() {
        // v が u32 の範囲を超える巨大値でも u64 のまま比較し、accepted へ切り詰めない (回帰ガード)。
        // 2^32+1 を u32 へ cast すると 1 になり v1 と誤受理されるが、本来は unknown_version。
        let huge =
            conn_line(1500, "huge.example:443", "ok").replace("\"v\":1,", "\"v\":4294967297,");
        let input = write_input(
            "hugever",
            &format!("{}\n{}\n", huge, conn_line(2000, "new.example:443", "ok")),
        );
        let res = build_html(&ReportOptions {
            input: input.clone(),
            since: None,
            until: None,
        })
        .unwrap();
        assert_eq!(
            res.records, 1,
            "v=1 の 1 件のみ採用 (巨大 v は誤受理しない)"
        );
        let html = res.html.clone();
        let m = html.find("id=\"meta\"").unwrap();
        let gt = html[m..].find('>').unwrap() + m + 1;
        let end = html[gt..].find("</script>").unwrap() + gt;
        let meta = &html[gt..end];
        assert!(
            meta.contains("\"unknown_version\":1"),
            "巨大 v は unknown_version へ計上: {meta}"
        );
        cleanup_test_dir(&input);
    }

    #[test]
    fn records_with_bad_timestamp_or_missing_conn_id_are_skipped() {
        // v=1 だが timestamp が RFC 3339 でない → bad_timestamp。timestamp は正しいが conn_id 欠落
        // → missing_conn_id。どちらも採用 0 件で 0 件エラー (壊れたレポートを配らない)。
        let bad_ts = "{\"v\":1,\"timestamp\":\"oops\",\"type\":\"connection\",\"conn_id\":1,\
             \"dest\":\"a:1\",\"outcome\":\"ok\"}";
        let no_cid = "{\"v\":1,\"timestamp\":\"2026-06-28T00:00:00.000Z\",\"type\":\"connection\",\
             \"dest\":\"b:1\",\"outcome\":\"ok\"}";
        let input = write_input("bad-ts", &format!("{bad_ts}\n{no_cid}\n"));
        let res = build_html(&ReportOptions {
            input: input.clone(),
            since: None,
            until: None,
        });
        assert!(res.is_err());
        // 0 件エラーメッセージに skip 内訳が載る。
        let msg = res.unwrap_err();
        assert!(msg.contains("bad_timestamp=1"), "{msg}");
        assert!(msg.contains("missing_conn_id=1"), "{msg}");
        cleanup_test_dir(&input);
    }

    #[test]
    fn coerced_fields_are_counted_in_meta() {
        // 取込必須 (v / timestamp / conn_id / type) を満たすが一部フィールド欠落 → coerce して採用。
        let coerce_line = "{\"v\":1,\"timestamp\":\"2026-06-28T00:00:00.000Z\",\
             \"type\":\"connection\",\"conn_id\":5}";
        let input = write_input("coerce", &format!("{coerce_line}\n"));
        let res = build_html(&ReportOptions {
            input: input.clone(),
            since: None,
            until: None,
        })
        .unwrap();
        assert_eq!(res.records, 1);
        let html = res.html.clone();
        let m = html.find("id=\"meta\"").unwrap();
        let gt = html[m..].find('>').unwrap() + m + 1;
        let end = html[gt..].find("</script>").unwrap() + gt;
        let meta = &html[gt..end];
        assert!(meta.contains("\"coerced\":1"), "meta に coerced=1: {meta}");
        // 欠落 outcome は "unknown" へ補完される。
        let text = embedded_ndjson(&html);
        assert!(text.contains("\"outcome\":\"unknown\""));
        assert!(
            text.contains("\"timestamp_ms\":"),
            "viewer 用 timestamp_ms を埋める"
        );
        cleanup_test_dir(&input);
    }

    #[test]
    fn normalize_record_snapshot_full_record() {
        // ADR-0006: untyped normalize の出力契約 (キー集合・型・値) を機械固定する。viewer 期待キーと
        // ズレたら検出する回帰ガード (typed struct の代替)。完全な有効レコードは素通しで coerce 無し。
        use serde_json::{Value, json};
        let input = json!({
            "v": 1,
            "timestamp": "2026-06-28T01:02:03.456Z",
            "type": "connection",
            "conn_id": 42,
            "client": "127.0.0.1:5000",
            "method": "CONNECT",
            "dest": "example.com:443",
            "ua": "curl/8.0",
            "outcome": "ok",
            "status": 200,
            "reason": Value::Null,
            "bytes_up": 10,
            "bytes_down": 20,
            "duration_ms": 30,
            "error": Value::Null,
        });
        let (rec, coerced) = normalize_record(&input, 1, 1_780_000_923_456, 42);
        assert!(!coerced, "完全レコードは coerce しない");
        let obj = rec.as_object().expect("object");
        // 出力キー集合は厳密に 18 (viewer 契約)。増減したら viewer 追従要否を確認すること。
        let mut keys: Vec<&str> = obj.keys().map(String::as_str).collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            [
                "bytes_down",
                "bytes_up",
                "client",
                "conn_id",
                "dest",
                "dns_error_kind",
                "duration_ms",
                "error",
                "method",
                "outcome",
                "reason",
                "src_process",
                "status",
                "timestamp",
                "timestamp_ms",
                "type",
                "ua",
                "v",
            ],
            "normalize_record の出力キー集合が viewer 契約と一致すること"
        );
        assert_eq!(obj["type"], json!("connection"));
        assert_eq!(obj["timestamp_ms"], json!(1_780_000_923_456_i64));
        assert_eq!(obj["conn_id"], json!(42));
        assert_eq!(obj["status"], json!(200));
        assert_eq!(obj["reason"], Value::Null);
        assert_eq!(obj["bytes_up"], json!(10));
    }

    #[test]
    fn normalize_record_snapshot_coerce_and_wrong_types() {
        // 欠落 + 型不一致 (status=string / reason=number) は coerce で既定/null へ落とし coerced=true。
        // キー集合は欠落があっても厳密 18 を保つ (矩形出力)。
        use serde_json::{Value, json};
        let input = json!({
            "v": 1,
            "timestamp": "2026-06-28T01:02:03.456Z",
            "type": "connection",
            "conn_id": 7,
            "status": "abc",  // 型不一致 → null + coerced
            "reason": 5,       // 型不一致 → null + coerced
            // method/client/dest/ua/outcome/bytes_*/duration_ms/error 欠落 → 既定 + coerced
        });
        let (rec, coerced) = normalize_record(&input, 1, 100, 7);
        assert!(coerced, "欠落/型不一致は coerce する");
        let obj = rec.as_object().expect("object");
        assert_eq!(obj.len(), 18, "欠落があっても矩形 18 キー");
        assert_eq!(obj["status"], Value::Null, "status の型不一致は null へ");
        assert_eq!(obj["reason"], Value::Null, "reason の型不一致は null へ");
        assert_eq!(
            obj["dns_error_kind"],
            Value::Null,
            "dns_error_kind 欠落 (旧レコード) は null へ (coerce 注記なし)"
        );
        assert_eq!(
            obj["src_process"],
            Value::Null,
            "src_process 欠落 (旧レコード) は null へ (coerce 注記なし)"
        );
        assert_eq!(obj["method"], json!("UNKNOWN"));
        assert_eq!(obj["outcome"], json!("unknown"));
        assert_eq!(obj["dest"], json!("-"));
        assert_eq!(obj["ua"], json!("-"));
        assert_eq!(obj["bytes_up"], json!(0));
        assert_eq!(obj["duration_ms"], json!(0));
        assert_eq!(obj["error"], Value::Null);
    }

    #[test]
    fn normalize_record_passes_closed_outcome_and_dns_error_kind() {
        // 新値 outcome="closed" と dns_error_kind は untyped 正規化 (ADR-0006) を
        // 素通りして viewer へ届く (coerce しない)。
        use serde_json::json;
        let input = json!({
            "v": 1,
            "timestamp": "2026-07-10T01:02:03.456Z",
            "type": "connection",
            "conn_id": 9,
            "client": "127.0.0.1:50000",
            "method": "CONNECT",
            "dest": "example.com:443",
            "ua": "-",
            "outcome": "closed",
            "status": 200,
            "reason": "client_reset",
            "bytes_up": 1,
            "bytes_down": 2,
            "duration_ms": 3,
            "error": "client 読み取り失敗: reset",
            "dns_error_kind": "timeout",
            "src_process": "svchost.exe",
        });
        let (rec, coerced) = normalize_record(&input, 1, 100, 9);
        assert!(!coerced, "新値は型が合っていれば coerce しない");
        assert_eq!(rec["outcome"], json!("closed"));
        assert_eq!(rec["reason"], json!("client_reset"));
        assert_eq!(rec["dns_error_kind"], json!("timeout"));
        assert_eq!(
            rec["src_process"],
            json!("svchost.exe"),
            "src_process は素通りで viewer へ届く"
        );
    }

    #[test]
    fn skipped_lines_are_surfaced_in_meta_by_reason() {
        // 範囲内の正常 1 件 + 壊れた JSON (bad_json) + v 無し connection (legacy_missing_version) を
        // meta.skipped_by_reason へ理由別に積む。期間フィルタ有無に関わらず skip は計上する。
        let input = write_input(
            "skipped",
            &format!(
                "{}\nnot json\n{}\n",
                conn_line(2_000_000_000_000, "ok.example:443", "ok"),
                "{\"type\":\"connection\",\"dest\":\"no-ver:1\",\"outcome\":\"ok\"}",
            ),
        );
        let res = build_html(&ReportOptions {
            input: input.clone(),
            since: Some("2020-01-01".into()),
            until: None,
        })
        .unwrap();
        assert_eq!(res.records, 1);
        let html = res.html.clone();
        let m = html.find("id=\"meta\"").unwrap();
        let gt = html[m..].find('>').unwrap() + m + 1;
        let end = html[gt..].find("</script>").unwrap() + gt;
        let meta = &html[gt..end];
        assert!(
            meta.contains("\"bad_json\":1"),
            "meta に bad_json=1 が載る: {meta}"
        );
        assert!(
            meta.contains("\"legacy_missing_version\":1"),
            "meta に legacy_missing_version=1 が載る: {meta}"
        );
        cleanup_test_dir(&input);
    }

    #[test]
    fn non_string_type_is_not_counted_as_connection() {
        // 非文字列 type (数値/オブジェクト) は viewer が skip する。Rust も旧 type 無し接続と誤認
        // せず除外し、これら “だけ” の入力は 0 件エラーにする (サーバ側 200・viewer 0 件の不一致回避)。
        let input = write_input(
            "nonstr-type",
            "{\"ts\":1000,\"type\":1,\"dest\":\"a:1\",\"outcome\":\"ok\"}\n\
             {\"ts\":2000,\"type\":{},\"dest\":\"b:1\",\"outcome\":\"ok\"}\n",
        );
        let res = build_html(&ReportOptions {
            input: input.clone(),
            since: None,
            until: None,
        });
        assert!(res.is_err());
        cleanup_test_dir(&input);
    }

    // 旧 `refuses_to_overwrite_input_log` / `refuses_to_overwrite_non_report_output` /
    // `overwrites_previous_report_output` は撤去した (ADR-0013)。アプリがファイルを
    // 書き出さなくなり (保存先の決定と書込はブラウザのダウンロード機構の領分)、出力先の
    // 安全判定 (同一ファイル拒否・別名ハードリンク経由の上書き防止) ごと無くなったため。

    // --- ローテーション世代横断 ---

    /// conn_id を明示できる接続行 (dedup 検証用)。
    fn conn_line_id(conn_id: i64, ts: i64, dest: &str, outcome: &str) -> String {
        let timestamp = crate::logging::format_timestamp_ms(ts);
        format!(
            "{{\"v\":1,\"timestamp\":\"{timestamp}\",\"type\":\"connection\",\"conn_id\":{conn_id},\
             \"client\":\"127.0.0.1:1\",\"method\":\"CONNECT\",\"dest\":\"{dest}\",\"ua\":\"x\",\
             \"outcome\":\"{outcome}\",\"status\":200,\"reason\":null,\"bytes_up\":1,\
             \"bytes_down\":2,\"duration_ms\":3,\"error\":null}}"
        )
    }

    /// 各テスト専用の空ディレクトリ (active + rotated sibling を同居させる)。
    fn rot_report_dir(tag: &str) -> PathBuf {
        isolated_test_dir(&format!("rot-{tag}"))
    }

    /// 生成 HTML の内蔵 NDJSON を取り出す (Base64 → gunzip)。
    ///
    /// 内蔵は常に gzip。**内蔵 NDJSON を読むテストは
    /// すべてここを通る**ので、内蔵形式が変わってもここ 1 箇所で吸収できる。
    fn embedded_ndjson(html: &str) -> String {
        use std::io::Read as _;
        let start = html.find("id=\"logdata\"").unwrap();
        let gt = html[start..].find('>').unwrap() + start + 1;
        let end = html[gt..].find("</script>").unwrap() + gt;
        let gz = base64_decode(html[gt..end].trim());
        let mut ndjson = String::new();
        flate2::read::GzDecoder::new(&gz[..])
            .read_to_string(&mut ndjson)
            .expect("内蔵は gzip");
        ndjson
    }

    fn embedded_meta(html: &str) -> String {
        let m = html.find("id=\"meta\"").unwrap();
        let gt = html[m..].find('>').unwrap() + m + 1;
        let end = html[gt..].find("</script>").unwrap() + gt;
        html[gt..end].to_string()
    }

    fn run_report(active: &Path) -> (ReportHtml, String) {
        let res = build_html(&ReportOptions {
            input: active.to_path_buf(),
            since: None,
            until: None,
        })
        .unwrap();
        let html = res.html.clone();
        (res, html)
    }

    #[test]
    fn sibling_generation_matches_75_naming() {
        // ローテーション命名規約の sibling のみ認識する (active 自身・別ファミリは除外)。
        let conn = Path::new("d").join("connections.jsonl");
        assert_eq!(
            sibling_generation(&conn, OsStr::new("connections.1.jsonl")),
            Some(1)
        );
        assert_eq!(
            sibling_generation(&conn, OsStr::new("connections.10.jsonl")),
            Some(10)
        );
        assert_eq!(
            sibling_generation(&conn, OsStr::new("connections.jsonl")),
            None,
            "active 自身は sibling でない"
        );
        // 拡張子なし / dotfile。
        let proxy = Path::new("d").join("proxy");
        assert_eq!(sibling_generation(&proxy, OsStr::new("proxy.1")), Some(1));
        assert_eq!(sibling_generation(&proxy, OsStr::new("proxy.log")), None);
        let dot = Path::new("d").join(".proxy");
        assert_eq!(sibling_generation(&dot, OsStr::new(".proxy.2")), Some(2));
        let dotlog = Path::new("d").join(".proxy.log");
        assert_eq!(
            sibling_generation(&dotlog, OsStr::new(".proxy.1.log")),
            Some(1)
        );
    }

    #[test]
    fn report_aggregates_active_and_rotated_generations() {
        let dir = rot_report_dir("multi");
        let active = dir.join("connections.jsonl");
        std::fs::write(
            &active,
            format!("{}\n", conn_line(3000, "active:443", "ok")),
        )
        .unwrap();
        std::fs::write(
            rotated_name(&active, 1),
            format!("{}\n", conn_line(2000, "gen1:443", "ok")),
        )
        .unwrap();
        std::fs::write(
            rotated_name(&active, 2),
            format!("{}\n", conn_line(1000, "gen2:443", "ok")),
        )
        .unwrap();
        let (res, html) = run_report(&active);
        assert_eq!(res.records, 3, "active + .1 + .2 の 3 世代を集計");
        let text = embedded_ndjson(&html);
        assert!(text.contains("active:443"));
        assert!(text.contains("gen1:443"));
        assert!(text.contains("gen2:443"));
        // meta に読込ファイル数が載る (無音にしない)。
        assert!(embedded_meta(&html).contains("\"sources_read\":3"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn report_reads_generations_with_gaps() {
        // 欠番 (.1 欠落, .2 あり) でも現存する世代は読む。
        let dir = rot_report_dir("gaps");
        let active = dir.join("connections.jsonl");
        std::fs::write(
            &active,
            format!("{}\n", conn_line(3000, "active:443", "ok")),
        )
        .unwrap();
        std::fs::write(
            rotated_name(&active, 2),
            format!("{}\n", conn_line(1000, "gen2:443", "ok")),
        )
        .unwrap();
        let (res, html) = run_report(&active);
        assert_eq!(res.records, 2);
        let text = embedded_ndjson(&html);
        assert!(text.contains("active:443"));
        assert!(text.contains("gen2:443"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn report_since_until_apply_to_rotated_generations() {
        // 過去日を指定したとき、その期間のデータが rotated 側にあっても拾う (痩せない)。active は
        // 期間外で除外され、rotated の 1 件のみが残る。
        let dir = rot_report_dir("since");
        let active = dir.join("connections.jsonl");
        let active_ts = days_from_civil(2026, 6, 20) * MS_PER_DAY;
        let gen_ts = days_from_civil(2026, 6, 10) * MS_PER_DAY + 3_600_000;
        std::fs::write(
            &active,
            format!("{}\n", conn_line(active_ts, "active:443", "ok")),
        )
        .unwrap();
        std::fs::write(
            rotated_name(&active, 1),
            format!("{}\n", conn_line(gen_ts, "gen1:443", "ok")),
        )
        .unwrap();
        let res = build_html(&ReportOptions {
            input: active.clone(),
            since: Some("2026-06-10".into()),
            until: Some("2026-06-10".into()),
        })
        .unwrap();
        assert_eq!(res.records, 1, "期間内 (rotated 側) の 1 件のみ");
        let text = embedded_ndjson(&res.html);
        assert!(text.contains("gen1:443"), "rotated の期間内レコードを拾う");
        assert!(!text.contains("active:443"), "期間外 active は除外");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn report_dedups_conn_id_ts_across_generations() {
        // 境界レース: 同一 (conn_id, ts) が active と .1 に重複しても 1 件として扱う。
        let dir = rot_report_dir("dedup");
        let active = dir.join("connections.jsonl");
        let dup = conn_line_id(7, 5000, "dup:443", "ok");
        std::fs::write(
            &active,
            format!("{}\n{}\n", dup, conn_line_id(8, 6000, "uniq:443", "ok")),
        )
        .unwrap();
        std::fs::write(rotated_name(&active, 1), format!("{}\n", dup)).unwrap();
        let (res, html) = run_report(&active);
        assert_eq!(res.records, 2, "重複は 1 件・ユニーク 1 件で計 2 件");
        let text = embedded_ndjson(&html);
        assert_eq!(
            text.matches("dup:443").count(),
            1,
            "重複レコードは 1 度だけ内蔵"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn report_unreadable_generation_surfaced_in_meta() {
        // 読めなかった世代は無音にせず meta に件数を載せる (AC-R5)。
        let dir = rot_report_dir("unreadable");
        let active = dir.join("connections.jsonl");
        std::fs::write(
            &active,
            format!("{}\n", conn_line(3000, "active:443", "ok")),
        )
        .unwrap();
        // .1 をディレクトリにして read_to_string を失敗させる (名前はローテーション命名規約に一致させる)。
        std::fs::create_dir_all(rotated_name(&active, 1)).unwrap();
        let (res, html) = run_report(&active);
        assert_eq!(res.records, 1, "active は読める");
        assert!(
            embedded_meta(&html).contains("\"generations_unreadable\":1"),
            "読込不能世代を meta に注記"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn retry_notfound_reads_existing_and_reports_absent() {
        // ローテーションの rename 窓で一瞬消えるパスを retry で吸収する。存在すれば即読め、
        // 永続不在は NotFound を返し本物の欠番を呼び出し元が判定できる (rename 窓を誤警報しない)。
        let dir = rot_report_dir("retry");
        let present = dir.join("present.jsonl");
        std::fs::write(&present, "hello\n").unwrap();
        assert_eq!(
            read_to_string_retry_notfound(&present).unwrap(),
            "hello\n",
            "存在するファイルはそのまま読める"
        );
        let absent = dir.join("absent.jsonl");
        let err = read_to_string_retry_notfound(&absent).unwrap_err();
        assert_eq!(
            err.kind(),
            std::io::ErrorKind::NotFound,
            "永続不在は retry 後 NotFound を返す"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn zero_records_surfaces_unreadable_generation() {
        // active が空 (0 件) でも rotated 世代が読込不能なら、0 件エラーに読込失敗理由を載せる
        // (0 件 HTML を書かない経路でも無音にしない。「データ無し」と「読込失敗で空」を区別させる)。
        let dir = rot_report_dir("zero-unreadable");
        let active = dir.join("connections.jsonl");
        std::fs::write(&active, "").unwrap(); // 空 = 0 件
        std::fs::create_dir_all(rotated_name(&active, 1)).unwrap(); // .1 を読込不能に
        let err = match build_html(&ReportOptions {
            input: active.clone(),
            since: None,
            until: None,
        }) {
            Ok(_) => panic!("0 件は HTML を書かずエラーのはず"),
            Err(e) => e,
        };
        assert!(err.contains("0 件"), "0 件であることを示す: {err}");
        assert!(
            err.contains("読み込めなかった世代"),
            "読込失敗理由を載せる: {err}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn active_and_rotated_both_unreadable_surfaces_all_reasons() {
        // active が読めず読める世代も無い致命経路でも、rotated 世代の読込失敗理由を
        // エラーへ載せる (無音にしない)。active と .1 を両方ディレクトリ化して read を失敗させる。
        let dir = rot_report_dir("both-unreadable");
        let active = dir.join("connections.jsonl");
        std::fs::create_dir_all(&active).unwrap(); // active 読込失敗
        std::fs::create_dir_all(rotated_name(&active, 1)).unwrap(); // .1 も読込失敗 (非 NotFound)
        let err = match build_html(&ReportOptions {
            input: active.clone(),
            since: None,
            until: None,
        }) {
            Ok(_) => panic!("両方読込不能なら致命エラーのはず"),
            Err(e) => e,
        };
        assert!(
            err.contains("接続ログを読み込めません"),
            "active 失敗を示す: {err}"
        );
        assert!(
            err.contains("他に読み込めなかった世代"),
            "rotated 世代の読込失敗理由も載せる: {err}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn report_active_failure_surfaced_when_rotated_readable() {
        // active が読めず rotated が読める場合、active 欠落を無音にせず meta 注記へ載せる (5)。
        // 世代数 (generations_unreadable) には数えず、理由 (unreadable_notes) に "(active)" 付きで残す。
        let dir = rot_report_dir("active-fail");
        let active = dir.join("connections.jsonl");
        // active を読めなくする: ディレクトリにして read_to_string を失敗させる (ローテーション命名規約は維持)。
        std::fs::create_dir_all(&active).unwrap();
        std::fs::write(
            rotated_name(&active, 1),
            format!("{}\n", conn_line(2000, "gen1:443", "ok")),
        )
        .unwrap();
        let (res, html) = run_report(&active);
        assert_eq!(res.records, 1, "rotated 側は読める");
        let meta = embedded_meta(&html);
        assert!(
            meta.contains("(active)"),
            "active 欠落を注記へ載せる: {meta}"
        );
        assert!(
            meta.contains("\"generations_unreadable\":0"),
            "active は世代数に数えない: {meta}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn fatal_error_excludes_active_note_from_others_join() {
        // 致命経路 (active 不能 + 読める世代 0)。返す Err に active 理由がちょうど 1 度現れ、
        // 「他に読み込めなかった世代があります: …」接尾辞に他世代 (.1) の注記のみが載り、active 注記
        // ("(active)" マーカー) は載らない (添字除外)。致命文字列の dedup を再ロックする。
        let dir = rot_report_dir("fatal-others");
        let active = dir.join("connections.jsonl");
        // active も .1 も読めない (ディレクトリにして非 NotFound 失敗にする) → sources_read==0 で致命。
        std::fs::create_dir_all(&active).unwrap();
        std::fs::create_dir_all(rotated_name(&active, 1)).unwrap();
        let err = build_html(&ReportOptions {
            input: active.clone(),
            since: None,
            until: None,
        })
        .unwrap_err();
        assert_eq!(
            err.matches("接続ログを読み込めません").count(),
            1,
            "active 理由はちょうど 1 度: {err}"
        );
        assert!(
            err.contains("他に読み込めなかった世代があります"),
            "他世代注記の接尾辞が付く: {err}"
        );
        assert!(
            err.contains("connections.1.jsonl"),
            "他世代 (.1) の注記が接尾辞に載る: {err}"
        );
        assert!(
            !err.contains("(active)"),
            "active 注記は others から除外され二重出力しない: {err}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn zero_records_join_includes_active_note_once() {
        // 0 件経路 (active 不能 + 読める世代はあるが有効レコード 0)。添字除外を通らず、active 注記も
        // ちょうど 1 度 join される。fatal 経路 (sources_read==0) には落ちない (.1 が読めるため)。
        let dir = rot_report_dir("zero-active");
        let active = dir.join("connections.jsonl");
        // active は読めない (ディレクトリ)。.1 は読めるが不正行のみ → 有効レコード 0 かつ sources_read>0。
        std::fs::create_dir_all(&active).unwrap();
        std::fs::write(rotated_name(&active, 1), "not json\n").unwrap();
        let err = build_html(&ReportOptions {
            input: active.clone(),
            since: None,
            until: None,
        })
        .unwrap_err();
        assert!(
            err.contains("有効な接続レコードがありません (0 件)"),
            "0 件経路のエラー: {err}"
        );
        assert_eq!(
            err.matches("(active)").count(),
            1,
            "0 件経路は添字除外を通らず active 注記をちょうど 1 度含める: {err}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn collect_input_files_surfaces_enumeration_failure() {
        // sibling 探索ディレクトリの read_dir 失敗 (ここでは不在ディレクトリ) を無音にせず注記する。
        // active は常に対象に残し、欠落世代数を確定できない探索失敗は理由のみ載せる。
        let active = Path::new("wnp-nonexistent-dir-xyz").join("connections.jsonl");
        let (files, notes) = collect_input_files(&active);
        assert_eq!(files, vec![active.clone()], "active 自身は常に対象");
        assert_eq!(notes.len(), 1, "read_dir 失敗を 1 件注記");
        assert!(
            notes[0].contains("探索に失敗"),
            "探索失敗の理由を載せる: {}",
            notes[0]
        );
    }

    #[cfg(unix)]
    fn try_symlink_file(target: &Path, link: &Path) -> bool {
        std::os::unix::fs::symlink(target, link).is_ok()
    }
    #[cfg(windows)]
    fn try_symlink_file(target: &Path, link: &Path) -> bool {
        std::os::windows::fs::symlink_file(target, link).is_ok()
    }
    #[cfg(not(any(unix, windows)))]
    fn try_symlink_file(_t: &Path, _l: &Path) -> bool {
        false
    }

    #[test]
    fn collect_input_files_resolves_symlink_active_to_real_siblings() {
        // conn_log_path=link.jsonl -> real.jsonl の構成では daemon が real.N.jsonl を
        // 回転で作る (logging::FileSink::open と同じ実体解決)。report も symlink を実体へ解決してから
        // sibling 探索しないと real.1.jsonl を link.1.jsonl と取り違えて rotated 世代を無音欠落させる。
        // symlink を作れない環境 (権限なし Windows 等) はスキップ。
        let dir = rot_report_dir("symlink");
        let real = dir.join("real.jsonl");
        let link = dir.join("link.jsonl");
        std::fs::write(&real, format!("{}\n", conn_line(2000, "active:443", "ok"))).unwrap();
        // daemon は実体パスを回転するため rotated 世代は real.1.jsonl として現れる。
        std::fs::write(
            rotated_name(&real, 1),
            format!("{}\n", conn_line(1000, "rotated:443", "ok")),
        )
        .unwrap();
        if !try_symlink_file(&real, &link) {
            let _ = std::fs::remove_dir_all(&dir);
            return; // 権限なし: スキップ
        }
        // active として symlink を渡しても rotated 世代 (real.1.jsonl) を読む。
        let (files, notes) = collect_input_files(&link);
        assert!(notes.is_empty(), "探索失敗の注記は出ない: {notes:?}");
        assert!(
            files.iter().any(|p| p.ends_with("real.1.jsonl")),
            "実体側 rotated 世代を sibling として拾う: {files:?}"
        );
        // 経路全体でも rotated レコードが欠落しない。
        let (res, _html) = run_report(&link);
        assert_eq!(res.records, 2, "active + rotated の両世代を読む");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn report_without_rotated_generations_reads_active_only() {
        // rotated 不在なら active のみで動く (世代横断 FR-R9 の退化ケース)。
        let dir = rot_report_dir("compat");
        let active = dir.join("connections.jsonl");
        std::fs::write(&active, format!("{}\n", conn_line(1000, "only:443", "ok"))).unwrap();
        let (res, html) = run_report(&active);
        assert_eq!(res.records, 1);
        assert!(embedded_ndjson(&html).contains("only:443"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ── 読込後再列挙の追補読込 (RESCAN) の決定論テスト。scan_generations に列挙子/読取子を注入し、ディスク・タイミング非依存で固定する。同期・
    // 同一ディレクトリの 2 回列挙では newcomers が常に空で RESCAN 分岐へ到達できないため、シームで
    // 「初回列挙後に世代が現れる」状況を決定論的に作る。──

    /// 期間フィルタ無しの ScanInputs。
    fn scan_inputs() -> ScanInputs {
        ScanInputs {
            since_ms: None,
            until_ms: None,
        }
    }

    fn paths(names: &[&str]) -> Vec<PathBuf> {
        names.iter().map(PathBuf::from).collect()
    }

    /// path 名→本文のマップから読取子を作る (未登録は NotFound を返す)。
    fn map_reader(
        pairs: Vec<(&'static str, String)>,
    ) -> impl FnMut(&Path) -> std::io::Result<String> {
        move |p: &Path| {
            let name = p.file_name().unwrap().to_string_lossy().into_owned();
            for (k, v) in &pairs {
                if *k == name {
                    return Ok(v.clone());
                }
            }
            Err(std::io::Error::from(std::io::ErrorKind::NotFound))
        }
    }

    #[test]
    fn rescan_reads_generation_that_appears_after_initial_scan() {
        // 初回列挙は active のみ。再走査 1 巡目で .1 が newcomer として現れ追補読込される。
        let round = std::cell::Cell::new(0usize);
        let enumerate = || {
            round.set(round.get() + 1);
            if round.get() == 1 {
                (paths(&["connections.jsonl"]), Vec::new())
            } else {
                (
                    paths(&["connections.jsonl", "connections.1.jsonl"]),
                    Vec::new(),
                )
            }
        };
        let read = map_reader(vec![
            (
                "connections.jsonl",
                conn_line_id(1, 3000, "active:443", "ok"),
            ),
            (
                "connections.1.jsonl",
                conn_line_id(2, 2000, "gen1:443", "ok"),
            ),
        ]);
        let out = scan_generations(&scan_inputs(), enumerate, read);
        assert_eq!(out.state.lines.len(), 2, "active + 追補読込した .1 の 2 件");
        assert_eq!(out.sources_read, 2);
        assert!(
            !out.unreadable_notes
                .iter()
                .any(|n| n.contains("収束しませんでした")),
            "1 巡で収束 = 未収束注記は出さない"
        );
    }

    #[test]
    fn rescan_dedups_record_arriving_only_in_later_round() {
        // 同一 (conn_id, ts) が初回 active と、再走査でしか現れない .1 の両方にある → dedup で 1 件。
        // 初回 for ループだけでは満たせない「RESCAN 経路で入る重複」を突く。
        let round = std::cell::Cell::new(0usize);
        let enumerate = || {
            round.set(round.get() + 1);
            if round.get() == 1 {
                (paths(&["connections.jsonl"]), Vec::new())
            } else {
                (
                    paths(&["connections.jsonl", "connections.1.jsonl"]),
                    Vec::new(),
                )
            }
        };
        let dup = conn_line_id(7, 5000, "dup:443", "ok");
        let read = map_reader(vec![
            ("connections.jsonl", dup.clone()),
            ("connections.1.jsonl", dup.clone()),
        ]);
        let out = scan_generations(&scan_inputs(), enumerate, read);
        assert_eq!(
            out.state.lines.len(),
            1,
            "再走査経路の重複も (conn_id, ts) で dedup"
        );
        assert_eq!(
            out.sources_read, 2,
            "読込自体は 2 ファイル (dedup は行レベル)"
        );
    }

    #[test]
    fn rescan_unconverged_when_new_generations_keep_appearing() {
        // 4 巡すべてで新世代が現れ続け、読込は成功 → rotation_unconverged 注記 + 全件読込。
        let round = std::cell::Cell::new(0usize);
        let enumerate = || {
            // call 1 = active のみ。call k(>=2, 再走査) = active + g1..g(k-1) (毎巡 1 世代増える)。
            round.set(round.get() + 1);
            let mut names = vec!["connections.jsonl".to_string()];
            for i in 1..round.get() {
                names.push(format!("connections.{i}.jsonl"));
            }
            (
                names.iter().map(PathBuf::from).collect::<Vec<_>>(),
                Vec::new(),
            )
        };
        let read = |p: &Path| -> std::io::Result<String> {
            let name = p.file_name().unwrap().to_string_lossy().into_owned();
            let (id, ts): (i64, i64) = if name == "connections.jsonl" {
                (100, 9000)
            } else {
                let i: i64 = name
                    .trim_start_matches("connections.")
                    .trim_end_matches(".jsonl")
                    .parse()
                    .unwrap();
                (100 + i, 9000 - i)
            };
            Ok(conn_line_id(id, ts, "x:443", "ok"))
        };
        let out = scan_generations(&scan_inputs(), enumerate, read);
        assert!(
            out.unreadable_notes
                .iter()
                .any(|n| n.contains("収束しませんでした")),
            "4 巡新世代が続いたら未収束注記 (無音にしない)"
        );
        assert_eq!(out.sources_read, 5, "active + g1..g4 の 5 世代を読む");
        assert_eq!(out.state.lines.len(), 5);
    }

    #[test]
    fn rescan_unconverged_with_notfound_newcomer_does_not_count_reads() {
        // 常に現れるが常に NotFound の newcomer → settled にならず毎巡 newcomer 扱い → 4 巡で未収束。
        // ただし読込計上 (sources_read) も generations_unreadable も増やさない (NotFound は無音スキップ)。
        let enumerate = || {
            (
                paths(&["connections.jsonl", "connections.1.jsonl"]),
                Vec::new(),
            )
        };
        // .1 は未登録 → 常に NotFound。
        let read = map_reader(vec![(
            "connections.jsonl",
            conn_line_id(1, 3000, "active:443", "ok"),
        )]);
        let out = scan_generations(&scan_inputs(), enumerate, read);
        assert!(
            out.unreadable_notes
                .iter()
                .any(|n| n.contains("収束しませんでした")),
            "NotFound newcomer が居座ると未収束"
        );
        assert_eq!(out.sources_read, 1, "読めたのは active のみ");
        assert_eq!(
            out.generations_unreadable, 0,
            "NotFound は読込不能世代に数えない"
        );
        assert_eq!(out.state.lines.len(), 1);
    }

    #[test]
    fn rescan_retries_transient_notfound_newcomer_until_readable() {
        // .1 が初回スキャンでは NotFound、次の再走査巡で読めるようになる → settled にせず再走査で
        // 再試行し取りこぼさない。ここで検証するのは「rename 窓が閉じた後を別巡で回収する」=
        // 再走査レベルの一過性回復。read_to_string_retry_notfound の呼び出し内 3 回リトライは別レイヤ
        // で、本テストは read を注入しているため対象外 (その層は本 seam では検証しない)。
        let enumerate = || {
            (
                paths(&["connections.jsonl", "connections.1.jsonl"]),
                Vec::new(),
            )
        };
        let gen1_attempts = std::cell::Cell::new(0usize);
        let read = |p: &Path| -> std::io::Result<String> {
            let name = p.file_name().unwrap().to_string_lossy().into_owned();
            if name == "connections.jsonl" {
                return Ok(conn_line_id(1, 3000, "active:443", "ok"));
            }
            // .1: 初回 NotFound、以降成功 (rename 窓が閉じた後を模す)。
            gen1_attempts.set(gen1_attempts.get() + 1);
            if gen1_attempts.get() <= 1 {
                Err(std::io::Error::from(std::io::ErrorKind::NotFound))
            } else {
                Ok(conn_line_id(2, 2000, "gen1:443", "ok"))
            }
        };
        let out = scan_generations(&scan_inputs(), enumerate, read);
        assert_eq!(
            out.state.lines.len(),
            2,
            "一過性 NotFound の .1 も再走査で回収する"
        );
        assert_eq!(out.sources_read, 2);
        assert!(
            !out.unreadable_notes
                .iter()
                .any(|n| n.contains("収束しませんでした")),
            "回収後に収束する"
        );
    }

    #[test]
    fn active_read_error_set_only_for_active_and_note_precedes_rescan_notes() {
        // active 読込失敗のみ active_read_error を立て、その "(active)" 注記は再走査由来の注記より
        // 前に来る (不変条件 3: seed → 読込失敗 append → rescan_notes 合流)。newcomer の失敗では
        // 立てないこと自体は rescan_non_notfound_newcomer_counted_unreadable_once が担保する。
        // active_read_error は `build_parts_at` の致命ゲート (「active 不能 + 読める世代なし ⇒ 致命」) の
        // 唯一の入力なので、RESCAN 経路越しに固定して将来の静かな格下げ (致命→無音の部分成功) を防ぐ。
        let round = std::cell::Cell::new(0usize);
        let enumerate = || {
            round.set(round.get() + 1);
            // 初回は active + .1。再走査 1 巡目で .2 が現れ、列挙失敗注記も出る。以降安定。
            if round.get() == 1 {
                (
                    paths(&["connections.jsonl", "connections.1.jsonl"]),
                    Vec::new(),
                )
            } else {
                (
                    paths(&[
                        "connections.jsonl",
                        "connections.1.jsonl",
                        "connections.2.jsonl",
                    ]),
                    vec!["rotated 世代の列挙に失敗 (X): boom".to_string()],
                )
            }
        };
        let read = |p: &Path| -> std::io::Result<String> {
            let name = p.file_name().unwrap().to_string_lossy().into_owned();
            match name.as_str() {
                // active は本物の読込失敗 (権限)。
                "connections.jsonl" => {
                    Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied))
                }
                "connections.1.jsonl" => Ok(conn_line_id(1, 3000, "gen1:443", "ok")),
                "connections.2.jsonl" => Ok(conn_line_id(2, 2000, "gen2:443", "ok")),
                _ => Err(std::io::Error::from(std::io::ErrorKind::NotFound)),
            }
        };
        let out = scan_generations(&scan_inputs(), enumerate, read);
        assert!(
            out.active_read_error.is_some(),
            "active 読込失敗は active_read_error を立てる (致命ゲート用)"
        );
        // 読める世代 (.1/.2) があるので sources_read は 2、active 自身は数えない。
        assert_eq!(out.sources_read, 2);
        let active_idx = out
            .unreadable_notes
            .iter()
            .position(|n| n.contains("(active)"))
            .expect("active 注記がある");
        let rescan_idx = out
            .unreadable_notes
            .iter()
            .position(|n| n.contains("列挙に失敗"))
            .expect("再走査列挙失敗注記がある");
        assert!(
            active_idx < rescan_idx,
            "unreadable_notes は read 失敗 (active) → rescan_notes の順で確定する"
        );
    }

    #[test]
    fn active_note_idx_points_to_active_note_even_when_not_first() {
        // seed 列挙失敗注記があると active 注記は idx 0 ではなく後ろに載る。active_note_idx がその
        // 実位置 (ここでは 1) を指すことを固定する。致命ゲートの添字除外は idx==0 決め打ちでなく実位置で
        // 効くため、「active が先頭でない」ケースこそ添字方式の要 (部分文字列方式では不要だった区別)。idx==0 を仮定するリグレッションを捕える。
        let enumerate = || {
            (
                paths(&["connections.jsonl", "connections.1.jsonl"]),
                // 初回列挙で seed 注記が付く (read_dir 部分失敗等)。これが idx 0 に載り active を押し下げる。
                vec!["rotated 世代の列挙に失敗 (X): boom".to_string()],
            )
        };
        let read = |p: &Path| -> std::io::Result<String> {
            let name = p.file_name().unwrap().to_string_lossy().into_owned();
            match name.as_str() {
                "connections.jsonl" => {
                    Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied))
                }
                "connections.1.jsonl" => Ok(conn_line_id(1, 3000, "gen1:443", "ok")),
                _ => Err(std::io::Error::from(std::io::ErrorKind::NotFound)),
            }
        };
        let out = scan_generations(&scan_inputs(), enumerate, read);
        assert_eq!(
            out.active_note_idx,
            Some(1),
            "active 注記は seed 注記 (idx 0) の後 = 非ゼロ添字"
        );
        assert!(
            out.unreadable_notes[out.active_note_idx.unwrap()].contains("(active)"),
            "active_note_idx はまさに active 注記を指す"
        );
        assert!(
            out.unreadable_notes[0].contains("列挙に失敗")
                && !out.unreadable_notes[0].contains("(active)"),
            "idx 0 は seed 列挙失敗注記 (active でない)"
        );
    }

    #[test]
    fn rescan_non_notfound_newcomer_counted_unreadable_once() {
        // 再走査で読む newcomer が NotFound 以外 (権限等) で失敗 → settled 扱いで
        // generations_unreadable にちょうど 1 回だけ計上し、再走査で二重計上しない。
        let enumerate = || {
            (
                paths(&["connections.jsonl", "connections.1.jsonl"]),
                Vec::new(),
            )
        };
        let read = |p: &Path| -> std::io::Result<String> {
            let name = p.file_name().unwrap().to_string_lossy().into_owned();
            if name == "connections.jsonl" {
                Ok(conn_line_id(1, 3000, "active:443", "ok"))
            } else {
                Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied))
            }
        };
        let out = scan_generations(&scan_inputs(), enumerate, read);
        assert_eq!(
            out.generations_unreadable, 1,
            "本物の読込失敗は 1 回だけ計上 (再走査で二重計上しない)"
        );
        assert_eq!(out.sources_read, 1, "読めたのは active のみ");
        assert!(
            out.active_read_error.is_none(),
            "newcomer (非 active) の失敗は active_read_error を立てない"
        );
        assert!(
            out.unreadable_notes
                .iter()
                .any(|n| n.contains("connections.1.jsonl")),
            "読込不能世代の理由を注記する (無音にしない)"
        );
    }

    #[test]
    fn rescan_enumeration_failure_note_merged_once() {
        // 再走査中の列挙失敗注記 (read_dir 失敗等) を本注記へ合流し、複数巡で重複させない。
        let round = std::cell::Cell::new(0usize);
        let enumerate = || {
            round.set(round.get() + 1);
            let note = vec!["rotated 世代の列挙に失敗 (X): boom".to_string()];
            match round.get() {
                1 => (paths(&["connections.jsonl"]), Vec::new()),
                // 再走査 1 巡目: newcomer .1 + 列挙失敗注記。
                2 => (paths(&["connections.jsonl", "connections.1.jsonl"]), note),
                // 再走査 2 巡目以降: 同じ注記が再び出る (dedup されるべき)。newcomer は無し → break。
                _ => (paths(&["connections.jsonl", "connections.1.jsonl"]), note),
            }
        };
        let read = map_reader(vec![
            (
                "connections.jsonl",
                conn_line_id(1, 3000, "active:443", "ok"),
            ),
            (
                "connections.1.jsonl",
                conn_line_id(2, 2000, "gen1:443", "ok"),
            ),
        ]);
        let out = scan_generations(&scan_inputs(), enumerate, read);
        let count = out
            .unreadable_notes
            .iter()
            .filter(|n| n.contains("列挙に失敗"))
            .count();
        assert_eq!(count, 1, "同一の再走査列挙失敗注記は 1 度だけ合流する");
        assert_eq!(out.state.lines.len(), 2, "注記が出ても newcomer は読む");
    }

    /// テスト専用 Base64 デコーダ (生成物の検証用)。
    fn base64_decode(s: &str) -> Vec<u8> {
        fn val(c: u8) -> i32 {
            match c {
                b'A'..=b'Z' => (c - b'A') as i32,
                b'a'..=b'z' => (c - b'a' + 26) as i32,
                b'0'..=b'9' => (c - b'0' + 52) as i32,
                b'+' => 62,
                b'/' => 63,
                _ => -1,
            }
        }
        let mut out = Vec::new();
        let mut buf = 0i32;
        let mut bits = 0;
        for &c in s.as_bytes() {
            let v = val(c);
            if v < 0 {
                continue; // '=' や空白は無視
            }
            buf = (buf << 6) | v;
            bits += 6;
            if bits >= 8 {
                bits -= 8;
                out.push((buf >> bits) as u8);
            }
        }
        out
    }
}
