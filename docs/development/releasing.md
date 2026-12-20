# リリース・配布手順

このリポジトリのリリース (バージョン bump → `CHANGELOG.md` 生成 → `v<version>` タグ) と配布 zip パッケージングの手順書。補助スクリプトは `scripts/` 配下 (`changelog.ps1` / `package-release.ps1` / `check-release-archive.ps1` / `test-release-archive.ps1` / `extract-release-notes.ps1` / `test-extract-release-notes.ps1`)。

## スクリプト実行の注意

`scripts/` 配下の `.ps1` は **ターミナルから実行する**。`.ps1` をダブルクリックすると「実行」ではなく「編集」になる (Windows の仕様)。`-ExecutionPolicy Bypass` は実行ポリシーが `Restricted` の環境でも弾かれないようにするためで、**このプロセス限定** (システム設定は変えない)。

- リリース系スクリプト (`package-release.ps1` / `changelog.ps1`) は **`pwsh`** (PowerShell 7) で実行する (開発環境構築後は `pwsh` が入っている前提)。Release notes 抽出系 (`extract-release-notes.ps1` / `test-extract-release-notes.ps1`) も `pwsh` 推奨だが PowerShell 5.1 でも動く (`#requires -Version 5.1`)。
- ブートストラップ用の `setup-env.ps1` だけは、新規マシンにまだ `pwsh` が無いため **Windows 標準の `powershell`** (5.1) で実行する。これに合わせて `setup-env.ps1` は PowerShell 5.1 でも動くよう UTF-8 BOM 付きで保存している (詳細は [`setup.md`](setup.md))。

## バージョンを上げる (`cargo release` + git-cliff)

バージョンの実体は `Cargo.toml` の `[package] version` 1 箇所だけで、そこから
zip 名 (`package-release.ps1`) と CLI `--version` (clap が `CARGO_PKG_VERSION` を
表示) が連動する。手で複数ファイルを書き換える必要はない。

### いつ上げるか

**配布用 zip を切る単位**で上げる (コミットごとには上げない)。タグを push すると
CI (`release.yml`) がそのタグの commit から zip を作るため、zip 名・`--version`・
配った実物が必ず一致する。

> 「誰が・どのタイミングで 1 リリースと判断するか」と bump 種別の選び方は
> [`CONTRIBUTING.md` 6 章「リリースのタイミングと CHANGELOG」](../../CONTRIBUTING.md) を正とする。
> ブランチ戦略は GitHub Flow (`develop` を設けず `v*` タグがリリース境界) で、
> `cargo release` は `main` 上で実行する。

0.x の間 (`0.MINOR.PATCH`):

| コマンド | 例 | いつ |
| -------- | --- | --- |
| `cargo release patch` | 0.1.0 → 0.1.1 | バグ修正・診断改善など挙動を変えない範囲 |
| `cargo release minor` | 0.1.0 → 0.2.0 | 新機能 or 既存配備を壊す変更 (0.x では破壊的変更もここ) |
| `cargo release major` | 0.1.0 → 1.0.0 | 「外部へ正式に配って大丈夫」の初回宣言 |

### 何が起きるか

`cargo release <patch|minor|major>` 一発で以下を順に実行する (設定は `release.toml`):

1. `Cargo.toml` の version を bump、`Cargo.lock` を同期
2. `git-cliff` で `CHANGELOG.md` を生成 (`scripts/changelog.ps1` 経由。Conventional
   Commits の `feat:` / `fix:` … から自動分類)
3. `release: v<version>` で commit (CHANGELOG.md も同梱)
4. `v<version>` の git tag を作成

**push と crates.io publish はしない** (配布は GitHub Releases の zip で行うため)。

### 実行コマンド

```powershell
# 既定は dry-run (何も変更しない。差分プレビューだけ)
cargo release minor

# 実際に bump+commit+tag する
cargo release minor --execute

# リリース後 (手動): tag を push する。release.yml (GitHub Actions) が起動し、
# CI 上で配布 zip の作成と GitHub Release の作成・zip 添付まで行う
git push --follow-tags
```

`package-release.ps1` の手元実行は正式リリース手順ではなく、事前確認・手動復旧用
(詳細は後述の「リリースパッケージの作り方」)。

### 初回だけ: 必要なツール

```powershell
cargo install cargo-release git-cliff --locked
cargo install cargo-about --locked --features cli
```

### CHANGELOG を手で確認する

```powershell
git cliff --unreleased        # 未リリース分のプレビュー
git cliff -o CHANGELOG.md     # 全履歴から再生成
```

## GitHub Release と Release notes (`release.yml`)

`v<version>` タグを push すると GitHub Actions の `release.yml` が起動し、CI 上で
配布 zip の作成 (`package-release.ps1`) と GitHub Release の作成・zip 添付
(検査を通過した 1 ファイルのみ) まで自動で行う。

Release 本文は **CI で git-cliff を再実行せず**、タグが指す release commit の
`CHANGELOG.md` から当該バージョンの `## [x.y.z] - YYYY-MM-DD` セクションを
`scripts/extract-release-notes.ps1` で抽出した内容になる (`body_path:` 経由)。
`CHANGELOG.md` が唯一の正であり、git-cliff のバージョン差・設定差で配布ページの
本文がズレることはない。`CHANGELOG.md` の生成責務は従来どおり `cargo release` の
pre-release-hook (`scripts/changelog.ps1`) に集約する。

`CHANGELOG.md` に対象タグのセクションが無い場合、Release 作成前に workflow が
失敗する (壊れた Release を作らないための意図的な fail-fast)。

Release 本文の手元プレビュー:

```powershell
# 出力先は誤 commit を避けるため .gitignore 済みの dist/ 配下を推奨
./scripts/extract-release-notes.ps1 -Tag v0.2.2 -Changelog CHANGELOG.md -OutFile dist/RELEASE_NOTES.md
Get-Content dist/RELEASE_NOTES.md
```

抽出スクリプトの回帰チェックは `./scripts/test-extract-release-notes.ps1` で
一括実行できる (CI の `ci.yml` でも PR ごとに実行される)。

## リリースパッケージの作り方 (`package-release.ps1`)

配布用の zip を 1 コマンドで作る。`cargo build --release` を実行し、成果物の
実行ファイル (`wslproxy.exe`) と `config.example.toml`、利用者向け
`README.txt` (`docs/user-guide/README.txt` を `README.txt` として同梱) を 1 つの zip に
まとめて `dist/` へ出力する。リポジトリ開発者向けの `README.md` は配布物に含めない。

同梱時にスクリプトが施す加工:

- **README.txt へのリリースヘッダ注入** — `docs/user-guide/README.txt` 内のマーカー
  `@@RELEASE_HEADER@@` を、`Cargo.toml` の version と**このパッケージを実行した日
  (リリースビルド日, ローカル日付)** だけのヘッダに置換する。変更履歴 (「直近の更新
  内容」) は README.txt には載せない (全履歴は GitHub Release / `CHANGELOG.md` を参照)。
  マーカーはリポジトリの `README.txt` には残し、配布物だけが置換後になる。マーカー
  欠落・重複や未記入の問い合わせ先プレースホルダは配布物の品質ゲートとして失敗させる。
  なお「リリース日」は本スクリプトを実行した時点のローカル日付 (CI 上は UTC) であり、
  CHANGELOG/タグの日付とは独立する。過去タグを後日再ビルドした場合は再ビルド日が入る。
  正式な履歴・日付は GitHub Release / `CHANGELOG.md` を正とする。
- **CRLF 強制** — `README.txt` / `config.example.toml` は改行を CRLF に統一し、BOM
  なし UTF-8 で書き出す (Windows のメモ帳等で開いても改行が崩れないようにするため)。
  `wslproxy.exe` はそのままコピーする。

正式リリースでは `v*` タグ push 時に `release.yml` が CI 上で本スクリプトを実行
するため、手元実行は**事前確認・手動復旧用**。

### 配布物の検査

配布ビルドでは Rust の `--remap-path-prefix` でリポジトリ、Cargo、rustup、ユーザープロファイルの
パスを置き換える。通常の `cargo build --release` はこの処理を行わない。

`package-release.ps1` は一時 zip を開き、下記の 6 ファイルが過不足なく入っていることと、
ユーザーディレクトリなどのビルド環境のパスが残っていないことを確認する。失敗した場合は
配布用 zip を更新せず、GitHub Release の作成も止める。`-SkipBuild` で失敗した場合は
オプションを外して再ビルドする。パス検査は認証情報やログ本文の確認を代替しない。

### 実行方法

**リポジトリ直下** からターミナル (PowerShell) で実行する。

```powershell
# 通常: ビルドして zip を作る
pwsh -NoProfile -ExecutionPolicy Bypass -File scripts\package-release.ps1

# 既存の target/release を使って再パッケージだけ (ビルドを飛ばす)
pwsh -NoProfile -ExecutionPolicy Bypass -File scripts\package-release.ps1 -SkipBuild

# 出力先を変える (既定は <repo>\dist)
pwsh -NoProfile -ExecutionPolicy Bypass -File scripts\package-release.ps1 -OutDir D:\release
```

### 出力

```text
dist\wslproxy-v<version>-<target-triple>.zip
```

- `<version>` は `Cargo.toml` の `[package] version`、`<target-triple>` は
  `rustc -vV` のホスト (例 `x86_64-pc-windows-msvc`) から取得する。
- zip のルートには `wslproxy-<version>\` フォルダを 1 つだけ置く。展開しても
  ファイルが散らばらず、展開した中身がそのまま運用フォルダ
  (例 `C:\Tools\wslproxy\`) の中身になる (README.txt の配置前提と一致)。

```text
wslproxy-<version>\
  wslproxy.exe           # 実行ファイルはこれ 1 つ (トレイ + プロキシ + ライブ/レポート配信)
  README.txt             # 利用者向けドキュメント (docs/user-guide/README.txt)
  LICENSE-MIT
  LICENSE-APACHE
  THIRD-PARTY-LICENSES.txt  # cargo-about で生成
  config.example.toml    # 設定の雛形 (コピーして config.toml にして使う)
```

- `dist/` は `.gitignore` 済み (リポジトリには含めない)。

### オプション

| オプション | 既定 | 説明 |
|------------|------|------|
| `-SkipBuild` | なし | `cargo build --release` を飛ばし、既存の `target\release` を使う |
| `-OutDir <path>` | `<repo>\dist` | zip の出力先ディレクトリ |

### 補足

- 証明書の失効確認に失敗した場合のみ [setup.md の手順 3](setup.md) を参照する。
- 同梱対象ファイルが見つからない場合 (ビルド未実行で `-SkipBuild` を付けた等) は
  どのファイルが無いかを表示して停止する。
