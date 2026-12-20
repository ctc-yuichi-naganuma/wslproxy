use super::StatusResponse;

// --- status 整形 ---
//
// トレイの「状態」ダイアログ用に、整形を lib のここ (`StatusResponse` と同じ場所・
// プラットフォーム非依存) へ集約する。標準表示部 (summary) と設定パラメータ表部 (params) を
// 分離し、TaskDialog の content / 展開部へ割り当てられるようにする。いずれも各行 `\n` 終端。
//
// **`StatusLayout` の 2 値は出力先が 2 つあった頃の名残**: 等幅端末 (console CLI status) は
// 空白パディングで列が揃って読みやすく、プロポーショナルフォントのダイアログは揃わず末尾空白が
// 不揃いの隙間になる、という差から出し分けていた。**CLI 撤去 (ADR-0014) で `Aligned` の
// production 消費者は無くなり、呼び出しは全て `Plain`**。撤去の可否は
// 別途判断する (ここでは事実だけ記録する)。

/// 整形レイアウト。端末は桁揃え (`Aligned`)、ダイアログ (プロポーショナル) はパディング無し
/// (`Plain`)。値渡しで呼び回すため `Copy`。
#[derive(Clone, Copy, Debug)]
pub enum StatusLayout {
    /// 等幅端末向け。ラベルを空白パディングして colon を揃える。**production 消費者なし** (上記)。
    Aligned,
    /// プロポーショナルフォント向け。桁揃え用の空白を入れず `name : value [由来]` の単一
    /// スペース区切り。パディングしても揃わないダイアログでガタつきを避ける。
    Plain,
}

/// 標準表示: 状態サマリ + 実効ネットワーク値 (B)。TaskDialog の content / 標準ダイアログ本文・
/// 標準ダイアログ本文に使う。設定パラメータ表 (A) は含めない。
pub fn format_status_summary(s: &StatusResponse, layout: StatusLayout) -> String {
    use std::fmt::Write as _;
    let mut out = String::new();
    // "label: value" 行を整形する。`Aligned` は等幅端末書式 (パディング済みラベルで colon を
    // 揃え、2 スペースインデント)、`Plain` はパディング無しの単一スペース区切り。`aligned` には
    // 桁揃え用にパディング済みのラベル、`plain` には素のラベルを渡す。
    let kv = |out: &mut String, aligned: &str, plain: &str, value: &str| match layout {
        StatusLayout::Aligned => {
            let _ = writeln!(out, "  {aligned}: {value}");
        }
        StatusLayout::Plain => {
            let _ = writeln!(out, "{plain} : {value}");
        }
    };
    let _ = writeln!(out, "常駐プロセス: 起動中");
    kv(&mut out, "状態        ", "状態", &s.state);
    // 切替保留 (auto 稼働中 pending): Running 維持のまま貼り替えを保留している
    // 間だけ理由を表示する (FR-A13)。
    if let Some(p) = &s.pending_rebind {
        kv(&mut out, "切替保留    ", "切替保留", p);
    }
    let listen = format!("{}:{}", s.listen_addr.as_deref().unwrap_or("-"), s.port);
    kv(&mut out, "listen      ", "listen", &listen);
    // 処理中のアクティブ接続数。フィルタ通過済みで処理中の接続の現在値。
    kv(
        &mut out,
        "接続数      ",
        "接続数",
        &s.active_connections.to_string(),
    );
    kv(
        &mut out,
        "設定ファイル",
        "設定ファイル",
        s.config_path.as_deref().unwrap_or("(既定値のみ)"),
    );
    kv(
        &mut out,
        "起動時上書き",
        "起動時上書き",
        if s.has_overrides { "あり" } else { "なし" },
    );
    kv(
        &mut out,
        "直近エラー  ",
        "直近エラー",
        s.last_error.as_deref().unwrap_or("-"),
    );
    // ログ分離 (FR-L): 接続ログ / 動作ログのパスと粒度、per-sink 書込失敗を表示する。
    kv(
        &mut out,
        "接続ログ    ",
        "接続ログ",
        s.conn_log_path.as_deref().unwrap_or("-"),
    );
    let event_log = format!(
        "{} ({})",
        s.event_log_path.as_deref().unwrap_or("-"),
        s.event_log_level
    );
    kv(&mut out, "動作ログ    ", "動作ログ", &event_log);
    // ログ劣化 (FR-L7 / ADR-0007): **劣化があるときだけ**出す (正常時は劣化行を出さず常時「0 件」を
    // やめる)。件数 (累積・monotonic) と現在停止状態を別語彙で示し、直近 err と queue を補助に出す。
    // 合算 (write+drop) は受信側であるここで計算する (wire には載せない)。
    let degraded_total = s.degraded_write + s.degraded_drop;
    if degraded_total > 0 {
        let v = format!(
            "{degraded_total} 件 (write={} drop={})",
            s.degraded_write, s.degraded_drop
        );
        kv(&mut out, "ログ劣化(累積)", "ログ劣化(累積)", &v);
    }
    if s.stopped_sinks.any() {
        let mut sinks = Vec::new();
        if s.stopped_sinks.conn() {
            sinks.push("conn");
        }
        if s.stopped_sinks.event() {
            sinks.push("event");
        }
        let v = format!("{} 停止 (恒久 degraded)", sinks.join("+"));
        kv(&mut out, "ログ停止    ", "ログ停止", &v);
    }
    // 直近の書込失敗エラー (write 失敗の sink 手掛かり)。Some のものだけ列挙する。
    let mut errs = Vec::new();
    if let Some(e) = &s.conn_log_last_error {
        errs.push(format!("conn: {e}"));
    }
    if let Some(e) = &s.event_log_last_error {
        errs.push(format!("event: {e}"));
    }
    if !errs.is_empty() {
        kv(&mut out, "ログ直近err ", "ログ直近err", &errs.join(" / "));
    }
    // queue は現在の詰まり具合の低レベル補助 (過去 drop には使えない)。劣化検知時のみ出す。
    if degraded_total > 0 || s.stopped_sinks.any() || s.stdout_fallback {
        let q = format!(
            "conn={}/{} event={}/{}",
            s.conn_queue_len, s.conn_queue_capacity, s.event_queue_len, s.event_queue_capacity
        );
        kv(&mut out, "queue       ", "queue", &q);
    }
    // I2: stdout フォールバック (ファイル書込不可で stdout 縮退) は恒久 degraded のため明示行で出す。
    // 常駐 (GUI subsystem) では stdout が不可視なため監査ログがディスクに残っていない警告。
    if s.stdout_fallback {
        kv(
            &mut out,
            "ログ出力先  ",
            "ログ出力先",
            "stdout (ファイル書込不可のフォールバック / 監査ログ未保存)",
        );
    }
    // 実効ネットワーク値 (B): 実行時に bind されている実値 (auto 検出が想定どおりか)。
    let _ = writeln!(out, "実効ネットワーク (実行時):");
    kv(
        &mut out,
        "network_mode ",
        "network_mode",
        s.effective_network_mode.as_deref().unwrap_or("(未確定)"),
    );
    kv(
        &mut out,
        "listen_addr  ",
        "listen_addr",
        s.listen_addr.as_deref().unwrap_or("(未確定)"),
    );
    kv(
        &mut out,
        "allow_cidr   ",
        "allow_cidr",
        s.effective_allow_cidr.as_deref().unwrap_or("(未確定)"),
    );
    out
}

/// 設定パラメータ表 (A): 採用値 + 由来。TaskDialog の展開部に使う。
/// `config` 未解決 (params 空) なら「設定未解決」を表示する。
pub fn format_status_params(s: &StatusResponse, layout: StatusLayout) -> String {
    use std::fmt::Write as _;
    let mut out = String::new();
    let _ = writeln!(
        out,
        "設定パラメータ (由来: 設定=config / 既定=ビルトイン / CLI=コマンドライン /"
    );
    let _ = writeln!(
        out,
        "                自動検出=auto実行時 / 補正=不正値を有効値へ):"
    );
    if s.params.is_empty() {
        let _ = writeln!(out, "  (設定未解決のため表示できません)");
    } else {
        for p in &s.params {
            match layout {
                // `Aligned`: 値が列幅を超える場合 (長いパス等) もラベルが値に密着しないよう
                // 必ず空白で区切る。全角文字を含む値は等幅でも揃わないが許容。
                StatusLayout::Aligned => {
                    let _ = writeln!(
                        out,
                        "  {:<28}: {:<22} {}",
                        p.name,
                        p.value,
                        p.source.label()
                    );
                }
                // `Plain`: 桁揃え用の空白を入れず `name : value [由来]`。プロポーショナル
                // フォントでもガタつかない。
                StatusLayout::Plain => {
                    let _ = writeln!(out, "{} : {} {}", p.name, p.value, p.source.label());
                }
            }
        }
    }
    out
}

/// 結合版: summary に、`full=true` のとき設定パラメータ表 (A) を続ける。MessageBox
/// フォールバック (展開できないため全文一括) で使う。
pub fn format_status_report(s: &StatusResponse, full: bool, layout: StatusLayout) -> String {
    let mut out = format_status_summary(s, layout);
    if full {
        out.push_str(&format_status_params(s, layout));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ResolvedParam;
    use crate::logging::StoppedSinks;

    #[test]
    fn summary_shows_pending_rebind_only_when_present() {
        // 切替保留行は保留中だけ出す (FR-A13)。Aligned / Plain の両レイアウトで。
        let mut s = sample_status(true, true);
        let summary = format_status_summary(&s, StatusLayout::Aligned);
        assert!(!summary.contains("切替保留"));
        s.pending_rebind = Some("NAT (172.28.64.1) へ貼り替え待ち".into());
        let aligned = format_status_summary(&s, StatusLayout::Aligned);
        assert!(aligned.contains("切替保留"));
        assert!(aligned.contains("NAT (172.28.64.1) へ貼り替え待ち"));
        let plain = format_status_summary(&s, StatusLayout::Plain);
        assert!(plain.contains("切替保留 : NAT (172.28.64.1) へ貼り替え待ち"));
    }

    // --- status 整形 ---

    fn sample_status(with_params: bool, eff: bool) -> StatusResponse {
        StatusResponse {
            running: true,
            state: "実行中".into(),
            listen_addr: Some("127.0.0.1".into()),
            port: 8080,
            active_connections: 2,
            config_path: Some("C:/Tools/wslproxy/config.toml".into()),
            last_error: None,
            has_overrides: false,
            conn_log_path: Some("C:/Tools/wslproxy/connections.jsonl".into()),
            event_log_path: Some("C:/Tools/wslproxy/events.jsonl".into()),
            event_log_level: "info".into(),
            conn_log_last_error: None,
            event_log_last_error: None,
            degraded_write: 0,
            degraded_drop: 0,
            stopped_sinks: StoppedSinks::default(),
            stdout_fallback: false,
            conn_queue_len: 0,
            event_queue_len: 0,
            conn_queue_capacity: 8192,
            event_queue_capacity: 8192,
            params: if with_params {
                vec![
                    ResolvedParam {
                        name: "network_mode".into(),
                        value: "auto".into(),
                        source: crate::config::ValueSource::Default,
                    },
                    ResolvedParam {
                        name: "header_timeout_ms".into(),
                        value: "3000".into(),
                        source: crate::config::ValueSource::File,
                    },
                ]
            } else {
                Vec::new()
            },
            effective_network_mode: if eff { Some("Mirrored".into()) } else { None },
            effective_allow_cidr: if eff {
                Some("127.0.0.0/8".into())
            } else {
                None
            },
            pending_rebind: None,
            live_traffic_url: None,
            live_traffic_error: None,
        }
    }

    #[test]
    fn summary_has_effective_network_but_not_params() {
        let s = sample_status(true, true);
        let summary = format_status_summary(&s, StatusLayout::Aligned);
        // 実効ネットワークブロックを含む。
        assert!(summary.contains("実効ネットワーク (実行時):"));
        assert!(summary.contains("network_mode : Mirrored"));
        assert!(summary.contains("allow_cidr   : 127.0.0.0/8"));
        // 設定パラメータ表のヘッダ・行は含まない。
        assert!(!summary.contains("設定パラメータ"));
        assert!(!summary.contains("[既定]"));
    }

    #[test]
    fn summary_shows_unresolved_effective_network() {
        // 実効ネット未確定 (待機中 / 未 bind 等) は (未確定) 表示。
        let s = sample_status(true, false);
        let summary = format_status_summary(&s, StatusLayout::Aligned);
        assert!(summary.contains("network_mode : (未確定)"));
        assert!(summary.contains("allow_cidr   : (未確定)"));
    }

    #[test]
    fn summary_shows_log_separation_paths() {
        // ログ分離 (FR-L): 接続ログ / 動作ログ (粒度付き) のパスを表示する。
        let s = sample_status(true, true);
        let summary = format_status_summary(&s, StatusLayout::Aligned);
        assert!(summary.contains("接続ログ"));
        assert!(summary.contains("connections.jsonl"));
        assert!(summary.contains("events.jsonl (info)"));
    }

    #[test]
    fn summary_shows_degradation_only_when_degraded() {
        // ADR-0007: 正常時は劣化行を出さない。劣化があるときだけ件数 (累積) / 停止 (現在状態) /
        // 直近err / queue を別語彙で出す。合算 (write+drop) は受信側 (ここ) で計算する。
        let clean = sample_status(true, true);
        let cs = format_status_summary(&clean, StatusLayout::Aligned);
        assert!(!cs.contains("ログ劣化"), "正常時は劣化行を出さない: {cs}");
        assert!(!cs.contains("ログ停止"), "{cs}");

        let mut s = sample_status(true, true);
        s.degraded_write = 2;
        s.degraded_drop = 1;
        s.stopped_sinks = StoppedSinks::from_bits(0b01); // conn 停止
        s.conn_log_last_error = Some("Access is denied. (os error 5)".into());
        let summary = format_status_summary(&s, StatusLayout::Aligned);
        assert!(summary.contains("ログ劣化(累積)"), "{summary}");
        assert!(
            summary.contains("3 件 (write=2 drop=1)"),
            "件数 (累積) を合算 + 内訳で示す: {summary}"
        );
        assert!(summary.contains("ログ停止"), "{summary}");
        assert!(summary.contains("conn 停止"), "停止 sink を示す: {summary}");
        assert!(summary.contains("ログ直近err"), "{summary}");
        assert!(summary.contains("Access is denied"), "{summary}");
        assert!(
            summary.contains("queue"),
            "劣化時は queue 補助を出す: {summary}"
        );
    }

    #[test]
    fn summary_joins_both_stopped_sinks() {
        // conn+event 両停止 (0b11) は "conn+event 停止" と + 連結で示す (event 単独 / 連結ブランチの
        // 消費側カバレッジ。tray は any() で sink 名を出さないが status は内訳を出す)。
        let mut s = sample_status(true, true);
        s.stopped_sinks = StoppedSinks::from_bits(0b11);
        let summary = format_status_summary(&s, StatusLayout::Aligned);
        assert!(
            summary.contains("conn+event 停止"),
            "両停止は conn+event を + 連結で示す: {summary}"
        );
    }

    #[test]
    fn params_have_source_labels() {
        let s = sample_status(true, true);
        let params = format_status_params(&s, StatusLayout::Aligned);
        assert!(params.contains("設定パラメータ"));
        // 由来ラベル付きの行が含まれる。
        assert!(params.contains("network_mode"));
        assert!(params.contains("[既定]"));
        assert!(params.contains("header_timeout_ms"));
        assert!(params.contains("[設定]"));
    }

    #[test]
    fn params_show_unresolved_config() {
        // config 未解決 (params 空) は「設定未解決」を表示する。
        let s = sample_status(false, true);
        let params = format_status_params(&s, StatusLayout::Aligned);
        assert!(params.contains("(設定未解決のため表示できません)"));
    }

    #[test]
    fn report_full_combines_summary_and_params() {
        let s = sample_status(true, true);
        let summary = format_status_summary(&s, StatusLayout::Aligned);
        let params = format_status_params(&s, StatusLayout::Aligned);
        // full=false は summary と完全一致 (params を含まない)。
        assert_eq!(
            format_status_report(&s, false, StatusLayout::Aligned),
            summary
        );
        // full=true は summary + params の連結。
        let report = format_status_report(&s, true, StatusLayout::Aligned);
        assert!(report.starts_with(&summary));
        assert!(report.ends_with(&params));
        assert!(report.contains("実効ネットワーク (実行時):"));
        assert!(report.contains("設定パラメータ"));
    }

    #[test]
    fn aligned_reproduces_current_cli_format() {
        // `Aligned` は等幅端末書式 (`{:<28}: {:<22} {}`) を再現する。期待行は同じ
        // 書式で組み立てて空白数の数え間違いを避ける。
        let s = sample_status(true, true);
        let params = format_status_params(&s, StatusLayout::Aligned);
        let expected = format!("  {:<28}: {:<22} {}", "network_mode", "auto", "[既定]");
        assert!(params.contains(&expected), "params=\n{params}");
        // summary 側も現行どおりラベルをパディングして colon を揃える (3 スペース)。
        let summary = format_status_summary(&s, StatusLayout::Aligned);
        assert!(summary.contains("  allow_cidr   : 127.0.0.0/8"));
        // アクティブ接続数もパディング済みラベルで揃う。
        assert!(summary.contains("  接続数      : 2"));
    }

    #[test]
    fn plain_has_no_alignment_padding() {
        // `Plain` は桁揃え用の連続空白を入れず `name : value [由来]` の単一スペース区切り
        // にする。
        let s = sample_status(true, true);
        let params = format_status_params(&s, StatusLayout::Plain);
        assert!(params.contains("network_mode : auto [既定]"));
        assert!(params.contains("header_timeout_ms : 3000 [設定]"));
        // 桁揃え用のパディング (Aligned 書式) は現れない。
        assert!(!params.contains("network_mode  "));
        // summary も単一スペース区切り (パディング無し)。
        let summary = format_status_summary(&s, StatusLayout::Plain);
        assert!(summary.contains("状態 : 実行中"));
        assert!(summary.contains("接続数 : 2"));
        assert!(summary.contains("allow_cidr : 127.0.0.0/8"));
        assert!(summary.contains("network_mode : Mirrored"));
        // Aligned のラベルパディング (例: "allow_cidr   :") は現れない。
        assert!(!summary.contains("allow_cidr  "));
    }
}
