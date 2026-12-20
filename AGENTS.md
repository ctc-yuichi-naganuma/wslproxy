# AGENTS.md

Codex がこのリポジトリで作業するときの**運用契約**。プロジェクトの事実 (仕様・構成・手順) は
ここに書かず、正となる文書を読む。変更もそちらへ入れる。

`CLAUDE.md` は Claude Code 向けに同じ運用契約を持つ。**共通部分を片方だけ直さない。**

## 正となる文書

| 文書 | 何の正か |
| --- | --- |
| `docs/spec/` | 製品仕様。要件 (FR/SEC/NFR)、スコープ、受け入れ基準 (AC)。実装判断の根拠はここに置く。要件 ID とファイルの対応は `docs/spec/README.md` |
| `docs/architecture/` | 実装済み構成 (1 bin + lib)、モジュール責務、状態機械、ログ、設計制約 |
| `docs/development/testing.md` | ビルド・検証方針、手動検証、スモーク |
| `CONTRIBUTING.md` | ブランチ / コミット / PR 規約。接頭辞 `feat:` / `fix:` … は `cliff.toml` の `commit_parsers` と一致させる |
| `docs/development/setup.md` | Windows ネイティブ開発環境の構築 (MSVC / rustup / TLS 検査環境での設定) と `setup-env.ps1` |
| `docs/development/releasing.md` | version bump、CHANGELOG 生成、`v<version>` tag、配布 zip |
| `docs/user-guide/README.txt` | 利用者ガイド (配布 zip に `README.txt` として同梱)。セットアップ・運用手順 |
| `docs/adr/` | 設計判断の経緯 (採用案・却下した代替案・却下理由)。特に**機構を撤去 (descope) した背景**。経緯は ADR にだけ書き、spec / architecture には現状だけを書く。書式 (MADR) と採番は `docs/adr/README.md` |

docs と実装が食い違っていたら、どちらが古いかを確かめてから直す。

## docs-first のトリガ

次に該当する変更は、**実装より先に**対応文書を更新する。

| 変更の性質 | 先に更新する文書 |
| --- | --- |
| 仕様・要件・AC・スコープ | `docs/spec/` |
| 構成・モジュール責務・セキュリティ制約 | `docs/architecture/` |
| 検証方針 | `docs/development/testing.md` |
| 利用者の手順・運用 | `docs/user-guide/README.txt` |
| ブランチ / コミット / PR 規約 | `CONTRIBUTING.md` |
| リリース手順・配布物 | `docs/development/releasing.md` |
| 機構の撤去、後から「なぜそうしたか」を問われる判断 | `docs/adr/` |

挙動不変のリファクタは該当しない。依存クレートは spec / architecture の実装内容を直接支える
ものだけ追加する (pure-Rust と `+crt-static` の両立を壊さない)。

## 引き渡し前の検証

実質的なコード変更は、以下を**省略せず原文どおり**実行してから引き渡す
(`docs/development/testing.md`)。

```powershell
cargo fmt --check
cargo test
cargo clippy --all-targets -- -D warnings
cargo build
```

- 証明書の失効確認に失敗した場合のみ、[開発環境の構築](docs/development/setup.md) の手順 3 を参照する。
- `cargo build` は配布バイナリ (`wslproxy.exe` = 常駐本体。実行ファイルはこれ 1 つ) が
  生成されることまで確認する。リンク・リソース埋め込み (`build.rs`) の失敗はここでしか出ない。
  先頭 3 つは CI と同一コマンドだが、CI のビルド確認は release (`cargo build --release --bins`)。
  release 固有の失敗は手元の debug ビルドでは出ないので、そこは CI に委ねる。
- 4 つとも通してから報告する。`fmt --check` を飛ばして CI を落とした前例がある。
- 実行できなかった検証は、**何をなぜ飛ばしたかを報告に明記する**。失敗はコマンド出力ごと出す。

## 検証時の注意

- **検証で daemon を上げ直すときは、古いプロセスを `終了` させてから起動する**。
- **開発機で常用している wslproxy (例 `C:\Tools\wslproxy`) を壊さない**。検証で `stop` / `Stop-Process` の対象にしない。ローカル検証は
  `target\` のバイナリを別ポートで起動する。
- **worktree セッションではリポジトリ内を相対パスで扱う**。メインリポの絶対パスへ書くとブランチ外に
  落ち、diff にも現れない。
- **ブランチ / worktree の分岐元は `origin/main` の最新へ同期してから切る** (`CONTRIBUTING.md` 2.3)。
- **`templates/` の HTML は外観が自動テスト対象外**。変更したらブラウザで目視し (ファイルをそのまま
  開けばよい。2 画面共有の CSS/JS を指す `<link>` / `<script src>` は相対パスで読まれる)、
  `docs/samples/conn-report-sample.html` を同じ変更へ追従させる。追従の確認は `report.rs` の
  `sample_matches_expanded_template` が行う — **テンプレートとサンプルを直接 `diff` しても
  共有 CSS/JS (`templates/shared/*`) の展開分が出て比較にならない** (ADR-0016)。
  配置の 1px 級のズレは目視では判定できないので、疑うときは headless ブラウザのスクリーンショットで測る。

## 起動・スモーク (Codex)

スモークドライバは `.claude/skills/run-wslproxy/smoke.ps1`。PowerShell 7 (`pwsh`) から直接実行する
(スキル機構は不要。手順・期待出力・トラブルシュートは同ディレクトリの `SKILL.md` を通常の手順書として読む)。

```powershell
cargo build --release --example smoke-run
pwsh -NoProfile -File ".\.claude\skills\run-wslproxy\smoke.ps1"
```

検証専用 runner (`target\release\examples\smoke-run.exe`。配布物外) を mirrored で起動し、
CONNECT / 平文 HTTP / SOCKS5 / 宛先ポート・内部宛先フィルタ / JSONL ログ分離 /
Ctrl+C graceful shutdown を一括検証する。長寿命 CONNECT は `smoke-ssm-tunnel.ps1`。

`network_mode=auto`、バックグラウンド常駐、トレイ、スタートアップ登録は実機 / GUI
セッション依存のためスモーク外。手動検証が要るときは `docs/development/testing.md` と利用者ガイド
(`docs/user-guide/README.txt`) に従い、**実施内容と環境前提を記録する**。
