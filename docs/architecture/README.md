# アーキテクチャ

wslproxy を「どう作っているか」をまとめる。振る舞いと要件は [仕様](../spec/README.md)、設計判断の経緯と却下案は [ADR](../adr/README.md) を正とする。

- [modules.md](modules.md): `src/` の各モジュールの責務・主要な型・依存関係
- [proxy.md](proxy.md): 接続処理 (受け口判定・SOCKS5・upstream 確立・中継・内部宛先判定)
- [logging.md](logging.md): ログパイプライン
- [web-ui.md](web-ui.md): ライブトラフィック / 接続ログレポートの配信とテンプレート
- [../development/testing.md](../development/testing.md): ビルド・検証方針

## 概要

Rust (`edition = "2024"`) + tokio の HTTP フォワードプロキシ。Windows のログインユーザーのバックグラウンド常駐アプリとして動き、Windows サービスには登録しない。受け口は HTTP `CONNECT` / 平文 HTTP / SOCKS5 (同じポート)。機能の一覧は [仕様](../spec/README.md) を参照。

## 解く問題

WSL2 を NAT / Mirrored モードで運用しつつ、WSL の egress だけを Windows プロセス経由にして Windows 側の通信ポリシーを適用できるようにする。「ステアリング経路」と「ループバック挙動」の分離が設計の核心。VirtioProxy は対象外。

```
WSL アプリ -> http(s)_proxy=<モード別の入口>:3128 -> wslproxy (ログインユーザー常駐)
           -> connect() (Windows 側の経路) -> Internet
```

- NAT: WSL から `http://<Windows GW IP>:<port>`。Windows 側は vEthernet(WSL) の IP に bind。
- Mirrored: WSL から `http://127.0.0.1:<port>`。Windows 側は既定で `127.0.0.1` に bind。
- outbound `connect()` が Windows プロセスのソケットであることが捕捉の前提。これを崩す実装をしない。
- TLS は終端しない。HTTPS は `CONNECT` の双方向中継で、ログは host:port と要求 User-Agent の粒度まで。

## 実行ファイル構成

lib クレート + 1 バイナリ (FR-A14/A15)。console CLI は持たない ([ADR-0014](../adr/0014-remove-console-cli-binary.md))。

- `src/lib.rs`: lib クレート `wslproxy`。bin と example が依存する。
- `src/bin/gui.rs` → `wslproxy.exe`: GUI 常駐本体。配布物はこれ 1 つ。
- `examples/smoke-run.rs`: 検証専用のフォアグラウンド runner。配布物外。

### wslproxy.exe

- `#![windows_subsystem = "windows"]` でコンソールを構造的に持たない。`FreeConsole` / `CREATE_NO_WINDOW` のような実行時のヒューリスティクスには頼らない。
- サブコマンドは無く、無引数エントリがそのまま daemon 本体。ダブルクリックとスタートアップ登録の対象。
- 無引数なら FR-C4 の探索順に委ねる。`--config` / `--wslconfig-path` / `--port` / `--listen-addr` / `--network-mode` / `--allow-cidr` / `--log-dir` / `--event-log-level` で上書きできる (FR-C3)。パースは `RunArgs::try_parse()` で無音失敗を避ける。
- stdout/stderr は見えない (FR-A15)。診断は必ずログとトレイへ出し、`println!` / `eprintln!` を診断に使わない。
- `--help` / `--version` は `tray::show_text_dialog` で `TaskDialog` に出す (comctl32 v6 が無ければ `MessageBox`。AC-54)。ヘルプ本文は `RunArgs::command()` から組み立て、オプション定義との乖離を防ぐ。
- 非 Windows ではエラー終了するだけのスタブ。

### examples/smoke-run.rs

- console サブシステムでプロキシをプロセス内実行し、JSONL を stdout へ出す。Ctrl+C で graceful shutdown。経路は `app::foreground::run_foreground`。
- 単一インスタンス mutex を取らないので、常駐と別ポートで並走できる。スモークテストの器。
- `cargo build --release --bins` にも配布 zip にも入らない。ビルドは `cargo build --release --example smoke-run`。

GUI 本体を器にしないのは、単一インスタンス保証 (FR-A7) とトレイ常駐のせいで本番常駐が動く開発機で並走できないため。mutex 名にテスト用の分離を足すことは、検証のためにセキュリティ仕様 (FR-A7/A8) の面を広げるので採らない。

### スタートアップ登録と単一インスタンス

- スタートアップ登録は `current_exe()` を HKCU Run へ書く。
- 単一インスタンスは名前にユーザー SID を含む named mutex だけで保証する。
- 二重起動した側は既存インスタンスへ通知せず、自分でダイアログを出し、既定の動作ログへ理由を 1 行残して終了する (FR-A7)。

## プロセス内の構成

```
main スレッド: 引数パース → instance::acquire → tokio runtime → endsession::spawn → block_on
  tokio task: app::run (Daemon の状態機械と本体ループ)
    tokio task: proxy::serve (listener epoch・accept loop)
      tokio task: 接続ごとの handle_connection
    tokio task: .wslconfig watcher / auto 再評価
    tokio task: live_traffic listener (プロセス寿命)
トレイ UI スレッド (tray::spawn): tao イベントループ + 短命 worker スレッド
セッション終了観測スレッド (endsession)
ログ writer スレッド: 接続ログ / 動作ログに 1 本ずつ
spawn_blocking: レポート生成、接続元プロセス表の取得
```

- 制御要求はすべてプロセス内の mpsc (`app::control_channel`) を通り、app の状態機械へ収束する。プロセス外の制御 IPC は持たない ([ADR-0015](../adr/0015-remove-control-ipc.md))。
- app からトレイへの状態共有は `Atomic*` / `Mutex<Option<String>>` のシグナル群 (状態・エラー・切替保留・ログ劣化件数・停止中 sink・stdout 縮退・ライブトラフィック有効)。トレイは周期的に読むだけ。
- プロキシ処理は tokio 上で動き、UI スレッドをブロックしない。

### app 層と proxy 層

- app 層がプロセス寿命と状態機械 (Starting / Running / Waiting / Paused / Restarting / Error / Stopping) を持つ。`Waiting` は auto 判定が NAT で vEthernet(WSL) の出現を待つ状態。
- proxy 層は listener epoch と接続処理を担う。`pause` は listener 停止 (プロセス継続)、`restart` は設定再読込 + 起動時上書きの再適用、`stop` はプロセス終了。
- この分離で pause / restart が auto 監視や状態管理を壊さない。崩さないこと。

### auto 稼働中の再判定

- `.wslconfig` の mtime 変化で再判定する。未解決の pending (NAT だがアダプタ不在・曖昧、または bind 未確定) の間は毎ポーリングでアダプタ列挙を続ける。間隔は `auto_poll_interval_ms` (OS のファイル変更通知は使わない。理由は [network.md](../spec/network.md))。
- 解決したら現行 listener を維持したまま bind-before-drop で貼り替える。
- 稼働中の pending (切替保留) は watcher が `ProxyEvent::RebindPending { reason }` を理由が変わったときだけ通知する。app は `Running` のまま `pending_rebind` に保持し、トレイのツールチップ「実行中 (切替待ち: 理由)」+ 緑/水色ツートーンのバッジと、`状態` の `切替保留` 行に出す。
- `Listening` (貼り替え確定) / `EffectiveNetParams` (定常復帰の settle 再送) / `Waiting` / `BindError` / epoch 停止で `pending_rebind` をクリアする (FR-A10/FR-A13)。

### 起動とエラー

- トレイ起動前の早期失敗 (引数パース・tokio runtime 初期化・二重起動経路の `instance::acquire`・既定ログの親ディレクトリ作成) は既定の動作ログ `%APPDATA%\wslproxy\events.jsonl` へ best-effort で追記する (AC-36)。これが無いとダブルクリック起動で無音になる。
- 設定ファイルの解決・検証失敗は早期失敗に含めず、トレイ起動後に `Error` 状態 + `last_error` + `config_error` ログで扱う (AC-18)。
- `daemon.started` に起動コンテキスト (`version` / `exe` / `args` 要約 / 親プロセス名 `parent`) を記録する (FR-L8)。
- 起動時の上書きは daemon 起動時に 1 度だけ適用する。トレイの `開始` は上書きを運ばないので、起動条件の差分検出 (FR-A2) は持たない ([ADR-0015](../adr/0015-remove-control-ipc.md))。

## 依存クレート

仕様の実装を直接支えるものに限る。

- `tokio`、`clap`、`serde` + `toml`、`if-addrs`、`httparse` + `url` (平文 HTTP)、`flate2` (レポートの gzip)。
- `serde_json`: 動作ログの `fields` とレポートの meta。接続ログは安定スキーマ維持のため手書き JSON。
- `time`: ログ `timestamp` の整形 / parse。pure-Rust で `+crt-static` と両立する。
- Windows 限定: `windows-sys`、`tray-icon`、`tao`、`ico` (ブランドアイコンの復号)。
- build: `embed-resource` (`wslproxy.exe` へアイコン + manifest を埋め込む。`assets/wslproxy.rc`)。

依存はすべて pure-Rust で、CRT の静的リンクと競合する C リンクを持たない ([testing.md](../development/testing.md#配布バイナリの実行時依存))。

## 実装方針

- listener と接続処理は tokio の非同期 I/O。
- 小さく責務が明確なモジュールを優先する。
- 不正状態は型で閉じ (`RotationPolicy` の `NonZero*`、`ProxyError` の `FailureKind`、`LogSinks` の newtype など)、実行時 assert は最終防壁として残す。

## 死守すべき制約

- open forward proxy にしない。接続元フィルタを多層で強制する (SEC-1〜8)。NAT はアプリ層 CIDR フィルタ + Windows ファイアウォール、Mirrored は loopback bind + loopback 接続元の許可を既定にする。許可外は即切断 + `rejected` ログ。
- プロキシ認証は実装せず、接続元フィルタで代替する。
- Mirrored の loopback bind では同じホストのローカルプロセスも到達できる。宛先ポート制限・内部宛先拒否・ログを弱めない。
- 各クライアント接続を spawn 単位で隔離し、1 接続の失敗を他へ波及させない (NFR-2)。
- accept / 接続確立 / ヘッダ読取 / アイドル / graceful shutdown のすべてにタイムアウトを設ける (NFR-5)。アイドルは平文 HTTP 用 `http_idle_timeout_ms` (既定 300000) と CONNECT 用 `connect_idle_timeout_ms` (既定 1800000) に分ける。
- graceful shutdown (トレイの `一時停止` / `再起動` / `終了`、runner の Ctrl+C) は tokio の shutdown シグナルで listener と全接続へ伝える。既存接続は一定時間 drain し、期限を超えたら close する。
- outbound はログインユーザーのプロセスで動かす。Windows サービス / LocalSystem では動かさない。
- 設定不備・logger 初期化失敗・bind 失敗で即終了しない。トレイを先に起動し、理由を `Error` と `last_error` に保持して `状態` / トレイで見せる (AC-18 / FR-A12)。ただしトレイなしに detached で `Error` 常駐させない (操作も観測もできないプロセスを残さない)。
- プロセス外から制御・観測を受け付ける口を持たない ([ADR-0015](../adr/0015-remove-control-ipc.md))。FR-A8 の「他ユーザー / リモートから操作できない」は、口が存在しないことで満たす。プロセス外の名前付きカーネルオブジェクトは単一インスタンス mutex だけ。状態をプロセス外へ運ぶ wire が無いので、バージョン混在によるスキーマ不一致も起こらない。例外のライブトラフィック listener は `127.0.0.1` 固定 + token 必須 ([web-ui.md](web-ui.md#セキュリティ-fr-d8))。
- ログは JSONL 行単位で、並行接続でも行を混ぜない。hot path をブロックしない。出力先は `log_dir` 1 キー + 固定名、symlink / hard link と常駐の stdout 縮退は起動失敗 ([logging.md](logging.md#出力先))。
- 記録するのは接続メタデータ (host:port、要求 User-Agent、ホスト発接続の接続元プロセス名 `src_process` = 実行イメージの basename) だけ ([logging.md](logging.md#記録しない情報))。
- listener と接続元フィルタは IPv4 のみ (IPv6 接続元は拒否)。WSL の NAT / Mirrored の入口設計に合わせるため。outbound は dual-stack ([proxy.md](proxy.md))。
- ホスト自身のアドレス集合は SEC-7 に欠かせない入力。初回列挙に失敗したら listener を開始せず `BindError` へ遷移する。auto 再評価中の失敗は `InternalDestPolicy` の直前値を保持し、`net.host_addrs_refresh_failed` を always-on で理由変化時だけ出す。
- トレイはプロセス唯一の制御面なので、UI ループは自分が死なないことを最優先にする ([modules.md](modules.md#trayrs-windows-限定))。

## セキュリティ上の注意

- 既定 listen ポートは `3128` (フォワードプロキシの慣習値)。8080 は開発サーバと衝突しやすいので避ける。
- NAT で許可する接続元 CIDR は設定可能にする。Mirrored は loopback 接続元の許可を既定にし、LAN へ開かない。
- 宛先ポート制限は保守的にする。既定は `80` / `443` のみ。
- スタートアップ登録の値は quote を誤らない。config-file-first で、`--config` 以外の上書きは焼き込まない。
- URL を既定ブラウザで開く経路は、自前形式への厳格一致とシェル非経由の多層防御を保つ ([web-ui.md](web-ui.md#url-を開く経路の防御))。
- 自動更新機構は持たない。認証ブローカ DLL のロードが、ユーザー書込可能フォルダへの配置では `.local` (DotLocal) リダイレクト経由の `DllMain` 任意コード実行を成立させるため ([ADR-0001](../adr/0001-remove-self-update.md))。

## 主要な設計判断 (ADR)

- 実行ファイル・制御: [0014](../adr/0014-remove-console-cli-binary.md) console CLI を持たない / [0015](../adr/0015-remove-control-ipc.md) プロセス外の制御 IPC を持たない / [0008](../adr/0008-descope-explicit-operation-error-dialog.md) 明示操作のエラーダイアログを出さない / [0001](../adr/0001-remove-self-update.md) 自動更新を持たない
- proxy: [0011](../adr/0011-ipv4-first-candidate-order.md) IPv4 先頭の family インターリーブ / [0009](../adr/0009-closed-outcome-for-peer-reset.md) peer reset を `closed` に分類
- logging: [0002](../adr/0002-log-dir-single-key-fixed-filenames.md) `log_dir` 1 キー + 固定名 / [0003](../adr/0003-enable-size-log-rotation-by-default.md) サイズ回転を既定で有効 / [0004](../adr/0004-non-blocking-logging-pipeline.md) 非ブロッキングのパイプライン / [0007](../adr/0007-simplify-logging-diagnostics-surface.md) 劣化の診断面の集約
- Web UI: [0012](../adr/0012-live-traffic-process-lifetime.md) listener をプロセス寿命に / [0010](../adr/0010-harden-live-traffic-url-open-path.md) URL を開く経路の堅牢化 / [0017](../adr/0017-symmetric-live-endpoint.md) `/live` と `/report` の対称ルート / [0013](../adr/0013-drop-static-report-generation.md) レポートを `/report` に一本化 / [0016](../adr/0016-share-template-css-via-build-time-inline.md) 共有 CSS/JS のビルド時インライン化 / [0005](../adr/0005-report-viewer-local-time.md) 閲覧端末のローカル時刻 / [0006](../adr/0006-report-record-untyped-normalization.md) untyped な正規化
