---
name: run-wslproxy
description: Build, run, drive, and screenshot the wslproxy (Windows forward proxy for WSL). Use when asked to run, start, launch, build, test, smoke-test, or verify the proxy, or to check that a CONNECT/filter/logging change works against the real binary.
---

# run-wslproxy

Windows のログインユーザー常駐 HTTP `CONNECT` + 平文 HTTP フォワードプロキシ
(Rust + tokio)。WSL の外向き通信を Windows プロセスで中継する。
**v1 + v2 実装済み**: CONNECT / 平文 HTTP / SOCKS5 の受け口、`network_mode=auto`
(`.wslconfig` 判定 + vEthernet(WSL) 検出 + 動的貼り替え)、ライブトラフィックと接続ログ
レポートの Web 配信 (`/live` / `/report`)、スタートアップ登録を備える。制御・観測の
入口はタスクトレイのみ (ADR-0014 / ADR-0015)。Windows サービス登録は行わない。仕様は
[docs/spec/README.md](../../../docs/spec/README.md)。

**実行ファイルは 1 バイナリ + lib (FR-A14/A15 / ADR-0014)**: 配布されるのは GUI 常駐本体
`wslproxy.exe` (GUI サブシステム; ダブルクリック / スタートアップ対象。
コンソール無し・サブコマンド無し・無引数で常駐) だけ。制御の入口はトレイのみで、
console CLI は持たない (ADR-0014)。**スモーク検証の器は検証専用 runner
`target\release\examples\smoke-run.exe`** (`cargo build --release --example smoke-run`
で生成。lib 経路 `app::foreground::run_foreground` を console
サブシステムで回す。配布物外)。GUI バイナリは FR-A7 単一インスタンス mutex + トレイ常駐を
持ち本番常駐が動く開発機で並走できないため、スモークの器にしない (stdout も持たない)。
制御系 (開始 / 一時停止 / 再起動 / 終了 / 状態 / 自動起動) の手動確認は**トレイのメニュー**で
行う — コマンドラインの制御サブコマンドは存在しない (ADR-0014)。

**駆動方法**: サーバなので「起動して curl で叩く」。それを 1 本にまとめた
スモークドライバ [smoke.ps1](smoke.ps1) が
**primary agent path**。実バイナリを mirrored モードで起動し、CONNECT 成功 / ポート拒否 /
内部宛先拒否 / 平文 HTTP 転送 (200) / 平文 HTTP ポート拒否 / SOCKS5 CONNECT 成功・
REP 拒否 (FR-P9。同一ポートの先頭バイト sniff) / 接続元拒否 / JSONL ログの
分離 (接続ログ type=connection + 新フィールド type/conn_id/method、動作ログ type=event の
段階イベント。FR-L) / Ctrl+C graceful shutdown をすべて検証する (`--log-dir <tmp>` で駆動し、
配下の固定名 `connections.jsonl` / `events.jsonl` を `--event-log-level debug` で検証)。
`network_mode=auto` は実機の
`.wslconfig` と vEthernet(WSL) アダプタに依存するため、`run --network-mode auto` を直接
起動して `net.auto_decided` / `listener.bound` ログで判定結果を確認する。

> パスはすべて **プロジェクトルート** (`<unit>/`) 基準。PowerShell 7 (`pwsh`) を使う。

## Prerequisites

- Rust toolchain (edition 2024)。
- `curl.exe` (Windows 同梱の Schannel 版で可)。
- 証明書の失効確認に失敗する場合は [setup.md の手順 3](../../../docs/development/setup.md) を参照する。

## Build

```powershell
cargo build --release
cargo build --release --example smoke-run
# 生成物:
#   target\release\wslproxy.exe             (GUI 常駐本体。ダブルクリック / スタートアップ)
#   target\release\examples\smoke-run.exe   (検証専用 runner。スモークの器。配布物外)
```

検証スイート (`CLAUDE.md` / `AGENTS.md` / 実質変更の引き渡し前に必須):

```powershell
cargo fmt --check
cargo test
cargo clippy --all-targets -- -D warnings
cargo build
```

先頭 3 つは CI (`.github/workflows/ci.yml`) と同一コマンド。`cargo build` は配布バイナリ (`wslproxy.exe`) 生成の確認で、
上の Build 節で `cargo build --release` を済ませていればそれで足りる (CI の確認も release)。

`cargo test` は 500 件超のユニット/結合テスト (CIDR / 設定検証 / 探索順 / 内部宛先 / JSON
エスケープ / CONNECT パース / 平文 HTTP パース / SOCKS5 ハンドシェイク / auto 判定 /
CLI パース (存在しないサブコマンドの拒否含む) / 状態機械の pause→resume→restart→stop 結合 /
start 冪等性 / 単一インスタンス mutex / スタートアップ登録値の quote / ライブトラフィックの
ルーティングと token / レポートの世代横断とテンプレート構造) が通る。件数は増え続けるので
**実行結果の `test result:` 行を正とする**。

## Run (agent path) — スモークドライバ

ビルド済みの release exe を使い、全フローを自動検証する:

```powershell
pwsh -NoProfile -File ".\.claude\skills\run-wslproxy\smoke.ps1"
```

期待出力の例:

```
== Launch proxy (mirrored, port 18080) ==
  [PASS] binds 127.0.0.1:18080 (SEC-5/AC-12)
  [PASS] listen address is loopback, not 0.0.0.0
== Drive flows ==
  [PASS] HTTPS CONNECT success -> 200 (AC-1)
  [PASS] disallowed port :22 -> 403 (SEC-6/AC-13)
  [PASS] internal dest 127.0.0.1 -> 403 (SEC-7/AC-14)
  [PASS] plain HTTP forwarded -> 200 (FR-P4/AC-9 v2)
  [PASS] plain HTTP disallowed port :22 -> 403 (AC-13 v2)
  [PASS] SOCKS5 CONNECT success -> 200 (FR-P9/AC-49)
  [PASS] SOCKS5 disallowed port :22 -> REP(2) (AC-50)
  [PASS] SOCKS5 internal dest -> REP(2) (AC-50)
== Verify connection log (FR-L1/AC-4/AC-5/AC-41) ==
  [PASS] connection log holds only type=connection (AC-43)
  [PASS] ok line with byte counts
  [PASS] conn line has type/conn_id/method (AC-41)
  [PASS] ok line omits error (AC-41)
  [PASS] plain HTTP ok line (example.com:80, method=HTTP)
  [PASS] rejected line for :22
  [PASS] rejected line for internal dest
  [PASS] SOCKS5 ok line (method=SOCKS5, ua=-, status=null) (AC-49)
  [PASS] SOCKS5 rejected lines (internal_dest_denied x2) (AC-50)
== Verify event log separation (FR-L8/AC-42/AC-43) ==
  [PASS] event log holds only type=event (AC-43)
  [PASS] event log has listener.bound (FR-L8)
  [PASS] debug stage events conn.accepted (AC-42)
  [PASS] debug stage events relay.closed (AC-42)
  [PASS] conn.accepted carries conn_id (FR-L8)
== Graceful shutdown via Ctrl+C (FR-S3/AC-7) ==
  [PASS] logged 'listener.stopped' after Ctrl+C

SMOKE OK (conn: ...\wnp-smoke-18080-logs\connections.jsonl / event: ...\wnp-smoke-18080-logs\events.jsonl)
```

- 別ポートで: `smoke.ps1 -Port 28080`
- テスト後もプロキシを残す: `smoke.ps1 -Keep`
- ログ分離 (FR-L): `--log-dir $env:TEMP\wnp-smoke-<port>-logs` 配下の固定名で
  接続ログ `connections.jsonl` (type=connection)、動作ログ `events.jsonl`
  (type=event。`--event-log-level debug` で駆動)。
- 内部で [send-ctrlc.ps1](send-ctrlc.ps1) を
  使い捨て子プロセスとして起動し、実バイナリに本物の Ctrl+C を送って graceful
  shutdown を検証する。

### 1 フローだけ手で叩く

```powershell
$exe = ".\target\release\examples\smoke-run.exe"   # 検証専用 runner
# --log-dir 配下に connections.jsonl / events.jsonl が出る。foreground は親 dir を作らないので事前に用意する。
$logDir = "$env:TEMP\wnp-m-logs"; New-Item -ItemType Directory -Path $logDir -Force | Out-Null
Start-Process $exe -WindowStyle Hidden -ArgumentList @("--network-mode","mirrored","--port","18080","--log-dir","$logDir")
curl.exe -sS -x http://127.0.0.1:18080 -o NUL -w "HTTP %{http_code}`n" https://example.com   # -> HTTP 200
curl.exe -sS -x http://127.0.0.1:18080 -o NUL https://example.com:22                          # -> 403 (CONNECT tunnel failed)
curl.exe -sS -x http://127.0.0.1:18080 -o NUL https://127.0.0.1:443                           # -> 403 (internal)
Stop-Process -Name smoke-run -Force   # 検証 runner のプロセス名
```

### 長寿命 CONNECT のスモーク

[smoke-ssm-tunnel.ps1](smoke-ssm-tunnel.ps1) はローカルの TCP エコーサーバを使って次の項目を検証する。

- バイナリデータを双方向に中継できる。
- keepalive が続く間は接続を維持する。
- 無通信が `connect_idle_timeout_ms` を超えると切断する。
- 接続ログに上下のバイト数と `ok` が残る。

```powershell
pwsh -NoProfile -File ".\.claude\skills\run-wslproxy\smoke-ssm-tunnel.ps1"
# 速く回す: -IdleMs 600    別ポート: -Port 28081 -EchoPort 29443
```

- 内部宛先フィルタ (127.0.0.1 既定拒否) と宛先ポート制限を越えるため、一時
  `config.toml` に `allow_private_dest_cidrs=["127.0.0.0/8"]` と
  `allow_dest_ports=[443,<echo>]` を書いて起動する。外部サービスへの接続は行わない。
- **注意**: エコーサーバは独立 pwsh プロセスで起動する (`Start-Job` は子プロセスが
  背景タスクの stdout パイプを保持し続け、ハーネスの完了検知を妨げる)。

## Run (human path)

フォアグラウンドで起動し、Ctrl+C で止める (常駐運用はダブルクリック + スタートアップ登録。docs/user-guide/README.txt)。

```powershell
.\target\release\examples\smoke-run.exe --network-mode mirrored --port 8080
# 別ターミナルの WSL から:  export https_proxy=http://127.0.0.1:8080 ; curl -v https://example.com
# 停止: Ctrl+C  (listener 停止 → 既存接続を shutdown_timeout_ms まで drain)
```

設定ファイル経由 (CLI > TOML > 既定; config.toml の例はリポジトリ直下の config.example.toml):

```powershell
.\target\release\examples\smoke-run.exe --config C:\path\to\config.toml
```

> ダブルクリック常駐 (GUI 本体) を試すには `.\target\release\wslproxy.exe` を
> 起動する (コンソール無し・無引数で常駐)。状態確認・制御はトレイの `状態` /
> `開始` / `一時停止` / `終了` で行う。早期失敗・二重起動の診断は既定の動作ログ
> `%APPDATA%\wslproxy\events.jsonl` に残る (AC-36)。

## Gotchas

- Cargo の `CRYPT_E_NO_REVOCATION_CHECK` は [setup.md の手順 3](../../../docs/development/setup.md) を参照する。
- **`curl -x ... https://...` は CONNECT、`http://...` は absolute-form GET。**
  v2 は平文 HTTP を転送するため `http://` 宛ては `200` を返す (proxy → origin の
  実通信)。CONNECT 以外でも宛先ポート制限・内部宛先拒否・ログは同じく適用される。
  TLS 検査がある場合、Schannel 版 curl には検査用 CA の信頼設定が必要。
- **バックグラウンド常駐 / タスクトレイ / スタートアップ登録はスモークで検証しない。**
  GUI セッションと実際の常駐プロセス・HKCU レジストリに依存するため (手動検証, docs/development/testing.md)。
  制御・観測の口はトレイだけで、プロセス外から状態を問い合わせる手段は持たない
  (ADR-0014 / ADR-0015)。
- **NAT モードはWSL のネットワーク構成に依存する。** `--network-mode nat` は
  `listen_addr` が vEthernet(WSL) アダプタ IP で、かつ `allow_cidr` 内であることを
  要求する (未指定/不整合は起動失敗 = 仕様の fail-closed)。ローカル検証は mirrored
  (loopback bind) を使う。
- **Ctrl+C をスクリプトから送るとき、`AttachConsole`/`FreeConsole`/
  `GenerateConsoleCtrlEvent` は呼び出し元プロセスのコンソールを壊す。** 直接呼ぶと
  以降の `Write-Host` が「ハンドルが無効」で落ちる。必ず別プロセス
  (`send-ctrlc.ps1` を `Start-Process -Wait`) に隔離して送る。
- **親プロセス連鎖が `CREATE_NEW_PROCESS_GROUP` だと CTRL+C 無視フラグが子へ継承される。**
  エージェントハーネス等の非対話起動では、`GenerateConsoleCtrlEvent` が成功しても対象
  (当時は `ping -t` すら) に届かず、smoke の Ctrl+C leg だけが FAIL していた。
  `run_foreground` が起動時に `SetConsoleCtrlHandler(NULL, FALSE)` で自プロセスの無視
  フラグを解除するため現在は全環境で 25/25 になる。**古い (解除前の) バイナリで
  Ctrl+C leg だけ落ちたら、まず `cargo build --release --example smoke-run` で作り直す。**
- **PowerShell の自動変数衝突。** ドライバ関数の引数に `$args` や `$Pid` を使うと
  自動変数と衝突して `curl: try 'curl --help'` 等の不可解な失敗になる。
  `$cargs` / `$TargetPid` のように別名にする。
- **`Stop-Process` は graceful ではない。** スモークの teardown / ポート解放には使うが、
  graceful shutdown (drain) を検証したいときは Ctrl+C 経路を使うこと。

## Troubleshooting

- `bind に失敗しました (...): ...` → そのポートが使用中。`smoke.ps1 -Port <other>` か
  `Get-NetTCPConnection -LocalPort <port> -State Listen` で確認。
- `[fatal] 設定エラー: network_mode=nat では listen_addr ...` → NAT で必須項目未指定
  (仕様どおりの起動失敗)。ローカルでは mirrored を使う。
- `[fatal] ... ログ親ディレクトリが存在しません` → `--log-dir` のフォルダを作るか
  別パスを指定 (foreground `run` は親を作らない。FR-L5 の fail-closed)。
- スモークの `[FAIL] HTTPS CONNECT success` → ネットワーク接続と CA の信頼設定を確認。
  まず素の `curl https://example.com` (プロキシなし) が通るか確認。
- `[SKIP] Ctrl+C 送信不可` → コンソールの無い環境。リクエストフロー検証は有効、
  teardown は force kill にフォールバックする。
