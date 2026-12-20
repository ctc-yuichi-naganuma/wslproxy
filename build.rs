//! ビルドスクリプト。責務は 2 つある。
//!
//! 1. **同梱 HTML テンプレートの展開** (プラットフォーム非依存 / ADR-0016)。
//!    2 画面 (ライブトラフィック / 接続ログレポート) が共有する CSS は `templates/shared/*.css`
//!    に 1 箇所だけ置き、各テンプレートは `<link rel="stylesheet" href="shared/*.css">` で参照する。
//!    ここでその `<link>` をインライン `<style>` へ展開し `OUT_DIR` へ書く。`include_str!` は
//!    展開後を取り込むので、**配信・エクスポートされる HTML は外部参照ゼロ** (CSP FR-D8 ④ /
//!    オフライン動作) を保ちつつ、リポジトリ上のテンプレートは `file://` で直接開いて外観を
//!    目視できる (相対パスの `<link>` はブラウザがそのまま読む)。
//! 2. **Windows リソースの埋め込み** (下記)。
//!
//! ---
//!
//! GUI 常駐バイナリ `wslproxy.exe` にだけ Windows リソース
//! (ファイルアイコン + application manifest) を埋め込む。
//!
//! `embed-resource` の `compile_for` で bin `wslproxy` のみを対象 (`cargo:rustc-link-arg-bin`)
//! にする (console CLI `wslproxyctl.exe` は ADR-0014 で撤去済み)。かつての CLI ツールに
//! ブランドアイコンは不要で、コンソールアプリは既定で asInvoker、comctl32 v6 を使う TaskDialog
//! も GUI 側だけのため。リソース定義は `assets/wslproxy.rc` (アイコン `assets/wslproxy.ico` を
//! エクスプローラ・タスクバー・Alt+Tab 用に付与)。トレイアイコン (FR-A10) はこれとは別に実行時に
//! RGBA 合成する (src/tray.rs)。
//!
//! manifest (`assets/wslproxy.exe.manifest`) は Common-Controls 6.0 (comctl32 v6) を要求する
//! (AC-40)。トレイの「状態」ダイアログが使う `TaskDialogIndirect` は comctl32 v6 を必要とし、v6 は
//! Windows に同梱されるが **プロセスが manifest で要求しない限り既定では v5 がロードされ API を
//! 使えない** (OS バージョン非依存)。manifest により GUI exe でビジュアルスタイルが有効化される
//! (実質コスメティックで無害)。`requestedExecutionLevel=asInvoker` も含める。

use std::path::Path;

/// 展開対象の同梱テンプレート。`templates/<name>` を読み、展開結果を `OUT_DIR/<name>` へ書く。
const TEMPLATES: [&str; 2] = ["live_traffic.html", "conn-report.html"];

fn main() {
    expand_templates();

    // .rc / .ico / manifest のいずれかを差し替えたら再コンパイルする。
    println!("cargo:rerun-if-changed=assets/wslproxy.rc");
    println!("cargo:rerun-if-changed=assets/wslproxy.ico");
    println!("cargo:rerun-if-changed=assets/wslproxy.exe.manifest");

    // リソース埋め込みは Windows 限定。非 Windows (CI のクロスチェック等) では下のブロックが
    // そもそもコンパイルされないため compile_for は呼ばれない (NotWindows arm は網羅性のための
    // 防御で、この呼び出し元では実質到達しない)。
    #[cfg(windows)]
    {
        // GUI 常駐バイナリ wslproxy.exe にだけリンクする。
        let result =
            embed_resource::compile_for("assets/wslproxy.rc", ["wslproxy"], embed_resource::NONE);
        // 結果は環境要因と実不具合で扱いを分ける:
        //   - NotAttempted: リソースコンパイラ (rc.exe / llvm-rc / windres) が無い環境要因。
        //     アイコン/manifest が付かないだけで機能には影響しない (manifest 不在時は TaskDialog
        //     不可で MessageBox フォールバック / AC-40) ため警告に留めてビルドは通す。
        //   - Failed: rc.exe は在るがコンパイルに失敗した = 入力 (.rc/.ico/manifest) かツール
        //     チェーンの実不具合。manifest 欠落は TaskDialog→MessageBox 縮退を招くため、
        //     劣化版 exe を黙って出荷しないよう panic でビルドを止める。
        match result {
            embed_resource::CompilationResult::NotWindows
            | embed_resource::CompilationResult::Ok => {}
            embed_resource::CompilationResult::NotAttempted(e) => {
                println!(
                    "cargo:warning=exe リソース (アイコン/manifest) の埋め込みをスキップしました: {e}"
                );
            }
            embed_resource::CompilationResult::Failed(e) => {
                panic!("exe リソース (アイコン/manifest) の埋め込みに失敗しました: {e}");
            }
        }
    }
}

/// 同梱テンプレート (`templates/*.html`) の共有 CSS 参照を展開し、`OUT_DIR` へ書く。
/// `src/live_traffic.rs` / `src/report.rs` の `include_str!` はこの出力を取り込む。
fn expand_templates() {
    let out_dir = std::env::var("OUT_DIR").expect("OUT_DIR は cargo が渡す");
    // テンプレート本体・共有 CSS のどれを触っても展開をやり直す (ディレクトリごと監視するので、
    // shared/ にファイルを増やしても指定を足さなくてよい)。
    println!("cargo:rerun-if-changed=templates");

    for name in TEMPLATES {
        let src = Path::new("templates").join(name);
        let raw = std::fs::read_to_string(&src)
            .unwrap_or_else(|e| panic!("テンプレート {} を読めません: {e}", src.display()));
        let expanded = expand_shared_links(&raw, name);
        let dst = Path::new(&out_dir).join(name);
        std::fs::write(&dst, expanded)
            .unwrap_or_else(|e| panic!("展開結果 {} を書けません: {e}", dst.display()));
    }
}

/// 共有 CSS / JS を指す参照行を、中身を包んだ `<style>` / `<script>` ブロックへ置換する。
/// それ以外の行は 1 バイトも変えない。
///
/// **`<link>` と `<script src=…>` の行はすべてここを通す**。`rel="stylesheet"` なら
/// `templates/shared/` 配下の `.css`、`<script src>` なら同 `.js` であることを確かめて展開し、
/// それ以外の `<link>` は `data:` URI (ブランドロゴの favicon) だけを通す。
/// 展開漏れも、増えた外部リソース参照も、ここでビルドごと止まる — **外部参照を持った HTML を
/// 黙って出荷しない**ための関門で、通り抜けると CSP (FR-D8 ④) 違反とオフライン動作の破れが
/// 目視でしか気づけない形で出る。
fn expand_shared_links(html: &str, name: &str) -> String {
    let mut out = String::with_capacity(html.len() * 2);
    for line in html.split_inclusive('\n') {
        let trimmed = line.trim();
        // 説明コメント (`<!-- … <link …> … -->`) に反応しないよう、行頭がタグのものだけを見る。
        // 外部 JS の取り込み (`<script src=…>`) も CSS と同じ関門と同じ展開を通す。
        if let Some(src) = trimmed
            .strip_prefix("<script")
            .and_then(|_| attr_of(trimmed, "src"))
        {
            assert!(
                src.starts_with("shared/") && src.ends_with(".js") && !src.contains(".."),
                "{name}: 展開できるスクリプトは shared/*.js だけです: {src}"
            );
            let js_path = Path::new("templates").join(src);
            let js = std::fs::read_to_string(&js_path).unwrap_or_else(|e| {
                panic!("{name} が参照する {} を読めません: {e}", js_path.display())
            });
            // 共有 JS は自前コンテンツだが、`</script>` が紛れるとインライン化した瞬間に
            // ブロックが途中で閉じて**残りが本文として描画される**。目視でしか気づけない
            // 壊れ方なのでビルドで止める。
            assert!(
                !js.contains("</script"),
                "{}: 共有スクリプトに </script> を含められません",
                js_path.display()
            );
            out.push_str("<script>\n");
            out.push_str(js.trim_end_matches('\n'));
            out.push_str("\n</script>\n");
            continue;
        }
        if !trimmed.starts_with("<link") {
            out.push_str(line);
            continue;
        }
        let href = attr_of(trimmed, "href")
            .unwrap_or_else(|| panic!("{name}: link の href を読めません: {trimmed}"));
        if attr_of(trimmed, "rel") != Some("stylesheet") {
            assert!(
                href.starts_with("data:"),
                "{name}: 自己完結を崩す外部リソース参照です: {trimmed}"
            );
            out.push_str(line);
            continue;
        }
        assert!(
            href.starts_with("shared/") && href.ends_with(".css") && !href.contains(".."),
            "{name}: 展開できる stylesheet は shared/*.css だけです: {href}"
        );
        let css_path = Path::new("templates").join(href);
        let css = std::fs::read_to_string(&css_path).unwrap_or_else(|e| {
            panic!("{name} が参照する {} を読めません: {e}", css_path.display())
        });
        out.push_str("<style>\n");
        out.push_str(css.trim_end_matches('\n'));
        out.push_str("\n</style>\n");
    }
    out
}

/// タグから `name="…"` の値を取り出す。
fn attr_of<'a>(tag: &'a str, name: &str) -> Option<&'a str> {
    let rest = tag.split_once(&format!(" {name}=\""))?.1;
    rest.split_once('"').map(|(v, _)| v)
}
