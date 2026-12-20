# 開発環境の構築（Windows ネイティブ）

ゼロから wslproxy をビルド・検証できる **Windows ネイティブ**の開発環境を構築する手順です。
**推奨は `scripts/setup-env.ps1` 1 本での自動構築**（winget で冪等に導入）。下の「手動手順」はスクリプトが自動化している中身であり、手動で構築したい場合の参照です。

> **WSL ではビルドしません。** wslproxy は Windows の GUI / CLI バイナリ（`#![windows_subsystem = "windows"]`、
> `windows-sys` / `tray-icon` / `tao` / `embed-resource` などの Windows 専用依存）で、
> `x86_64-pc-windows-msvc` ツールチェーンでビルドします。開発・ビルドは **Windows 本体**で行ってください。
> （wslproxy が橋渡しする WSL2 はあくまで「実行時に通信を出す側」であり、ビルド環境ではありません。）

参考: [MS Learn「Windows で Rust 用の開発環境を設定する」](https://learn.microsoft.com/ja-jp/windows/dev-environment/rust/setup?tabs=winget)

---

## 前提

- Windows 10 / 11（本リポジトリは Windows 11 で開発）
- `winget`（App Installer）が使えること。確認: `winget --version`
  - 無ければ Microsoft Store の [App Installer](https://apps.microsoft.com/detail/9nblggh4nns1) を導入。
- Visual Studio / Build Tools を使うには有効な Visual Studio ライセンス（Community / Pro / Enterprise）が必要です。Community は学生・OSS・個人なら無料。

---

## 推奨: `setup-env.ps1` で一括構築

ツール導入（下の手順 1〜2）を winget で**冪等に自動化**するスクリプトを用意しています。初回はこれ 1 本でセットアップできます（複数回実行しても安全。2 回目以降はほぼ全スキップ。非対話で完結）。

```powershell
# ツールを冪等に導入（MSVC C++ ビルドツール → rustup/toolchain + update）
powershell -NoProfile -ExecutionPolicy Bypass -File scripts\setup-env.ps1
```

> winget で rustup を**新規**導入した直後は、その PATH が現在のターミナルに反映されません。スクリプトは可能な範囲で PATH を再読込しますが、最後に `WARN`（rustup/cargo がセッションに見えない）が出たら、**新しいターミナルを開いて再実行**してください（2 回目はスキップ中心で即終わります）。

必要に応じてフラグで手順 3〜6 まで一括実行できます。

| フラグ | 何をするか | 対応する手動手順 |
|--------|-----------|------------------|
| （なし） | ツール導入のみ（MSVC + rustup） | 手順 1〜2 |
| `-Build` | `cargo build` / `cargo build --release` まで確認 | 手順 4 |
| `-RunVerify` | `cargo fmt --check` / `cargo test` / `cargo clippy -D warnings` | 手順 5 |
| `-IncludeEditor` | VS Code + rust-analyzer 拡張を導入 | 手順 6 |
| `-PersistEnv` | `CARGO_HTTP_CHECK_REVOKE=false` をユーザー環境変数に恒久化 | 手順 3 |

```powershell
# 例: ツール導入 + ビルド確認まで
powershell -NoProfile -ExecutionPolicy Bypass -File scripts\setup-env.ps1 -Build

# 例: VS Code も導入
powershell -NoProfile -ExecutionPolicy Bypass -File scripts\setup-env.ps1 -IncludeEditor
```

スクリプトは最後に各ステップの結果サマリ（Installed / Skipped / Updated / Warned）を表示します。`Warned` が残る場合は新しいターミナルで `rustc --version` / `cargo --version` / `rustup show` を確認してください。

導入後のビルド・検証は下の **手順 4 以降** を参照（`-Build` / `-RunVerify` を付けなかった場合）。

---

## 手動手順（`setup-env.ps1` が自動化している内容）

スクリプトを使わず手動で構築する場合、またはスクリプトが何をしているか確認したい場合の手順です。`setup-env.ps1` はこの手順 1〜6 を winget で冪等に実行します。

### 手順 1: MSVC C++ ビルドツール

Windows の Rust（MSVC ツールチェーン）はリンカに Microsoft の C++ ビルドツールを必要とします。
**既に Visual Studio を「C++ によるデスクトップ開発」ワークロード込みで入れている場合はスキップ可**です。

入っていない場合は VS Build Tools を winget で導入し、C++ ワークロードを選択します。

```powershell
winget install --id Microsoft.VisualStudio.2022.BuildTools `
  --override "--quiet --wait --norestart --add Microsoft.VisualStudio.Workload.VCTools --includeRecommended"
```

導入確認（VS Build Tools と VC Tools コンポーネントの有無）:

```powershell
$vswhere = "${env:ProgramFiles(x86)}\Microsoft Visual Studio\Installer\vswhere.exe"
& $vswhere -products * -latest -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath
```

> **`cl.exe` / `link.exe` を PATH に通す必要はありません。** cargo は MSVC リンカを vswhere 経由で自動検出するため、
> 通常の PowerShell（Developer Command Prompt でなくても）でビルドできます。`where link` が Git 付属の
> `link.exe` を指していても無関係です。

### 手順 2: Rust ツールチェーン（rustup）

公式インストーラ `rustup` がコンパイラ・Cargo・更新をまとめて管理します。MSVC ツールチェーンが既定で、Windows 開発に推奨です。

```powershell
winget install Rustlang.Rustup
```

**新しいターミナルを開いて**確認します（PATH 反映のため）。

```powershell
rustc --version
cargo --version
rustup show          # active が stable-x86_64-pc-windows-msvc であること
```

更新は随時:

```powershell
rustup update
```

### 手順 3: 証明書の失効確認に失敗する場合のみ

通常は Cargo の既定設定を使います。TLS 検査環境で失効確認が失敗する場合は、まず CA の信頼設定と
失効情報への接続を確認してください。環境のポリシーで許可されている場合のみ、専用の PowerShell
セッションで次の設定を使えます。作業後はそのセッションを閉じます。

```powershell
$env:CARGO_HTTP_CHECK_REVOKE = "false"
```

`setup-env.ps1 -PersistEnv` は明示的に指定した場合だけ、この設定をユーザー環境変数にも保存します。
他のプロジェクトにも影響するため、通常のセットアップでは指定しません。

### 手順 4: ビルド確認

リポジトリ直下で全依存込みのビルドが通ることを確認します。

```powershell
cargo build              # デバッグビルド（検証用）
cargo build --release    # リリース構成の動作確認
```

配布にはパス置換と検査を行う [リリース手順](releasing.md) を使います。通常の release ビルドでは次の実行ファイルを生成します。

```text
target\release\wslproxy.exe      # 常駐本体（トレイ + プロキシ + ライブ/レポート配信）
```

> フォアグラウンド検証は**検証専用 runner** で行います（配布 exe は GUI サブシステムで stdout を持たず、`run` サブコマンドも持ちません。ADR-0014）。
> スモークドライバ（`smoke.ps1`）の器は検証専用 runner `examples/smoke-run.rs` です:
> `cargo build --release --example smoke-run` で `target\release\examples\smoke-run.exe` を
> 生成します（`--bins` にも配布 zip にも含まれない）。

### 手順 5: 検証（コード変更の引き渡し前に必須）

`AGENTS.md` の規定どおり、実質的なコード変更を渡す前に必ず実行します。

```powershell
cargo fmt --check
cargo test
cargo clippy --all-targets -- -D warnings
```

- CI（[`.github/workflows/ci.yml`](../../.github/workflows/ci.yml)）と同一コマンド。ここを CI からずらさない。
- **手順 4 の `cargo build`（配布バイナリ `wslproxy.exe` 生成の確認）も引き渡し前の必須項目**（[testing.md](testing.md)）。`-Build` と `-RunVerify` を両方通すか、手順 4 → 5 を順に実行する。
- 単一テスト: `cargo test <test_name>` ／ 単一モジュール: `cargo test <module>::`
- スモークテスト（CONNECT / 平文 HTTP / フィルタ / ログ / graceful shutdown）は `/run-wslproxy` スキルの
  `smoke.ps1` を参照。バックグラウンド常駐・トレイ・スタートアップ登録・ファイアウォール・WSL ネットワーク・
  Netskope ステアリングに依存する挙動は自動テスト外（手動検証。[testing.md](testing.md)）。

### 手順 6（任意）: エディタ

VS Code + rust-analyzer 拡張を推奨します。

```powershell
winget install Microsoft.VisualStudioCode
code --install-extension rust-lang.rust-analyzer
```

---

## リリース手順

バージョン上げ・CHANGELOG 生成・配布 zip 作成は [`releasing.md`](releasing.md) を参照してください
（`cargo release <patch|minor|major> --execute` → `git push --follow-tags`。タグ push を受けて CI の `release.yml` が配布 zip の作成と GitHub Release の作成まで行います）。crates.io publish はしません。

---

## 参考リンク

- [README.md](../../README.md) — リポジトリ概要と各文書への入口
- [docs/README.md](../README.md) — ドキュメントの地図
- [利用者ガイド](../user-guide/README.txt) — 配布物に同梱する利用者向けドキュメント
- [仕様](../spec/README.md) — 要件・受け入れ基準
- [設計](../architecture/README.md) — 構成・モジュール責務・設計制約
- [testing.md](testing.md) — ビルド・検証方針
- [releasing.md](releasing.md) — リリース手順
- [CONTRIBUTING.md](../../CONTRIBUTING.md) — ブランチ / コミット / PR 規約
