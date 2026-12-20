# モジュール構成

`src/` の各モジュールの責務・主要な型・依存関係。全体構成は [README.md](README.md)。

`src/lib.rs` が全モジュールを `pub mod` で集約する。`instance` / `startup` / `endsession` / `tray` は `#[cfg(windows)]`。他はプラットフォーム非依存で、Windows API を使う部分 (`srcproc` / `dnsdiag` など) は非 Windows ではスタブになる。

`app/` / `config/` / `proxy/` / `logging/` はディレクトリ分割している。公開 API は `mod.rs` の再エクスポートで `crate::<mod>::X` として解決できる。テストは各サブモジュールの `#[cfg(test)]`、共有の補助は `test_support.rs` に置く。

## 依存関係

```
bin/gui.rs            -> app, tray, instance, endsession, logging, cli
examples/smoke-run.rs -> app::foreground -> config, logging, proxy
app          -> config, proxy, logging, tap, live_traffic, dnsdiag, startup
proxy        -> config, cidr, netfilter, http, logging, tap, srcproc
http         -> proxy (ConnContext), logging
live_traffic -> tap, report, logging
report       -> logging (rotated_name)
tray         -> app (制御チャネル・StatusResponse), live_traffic, startup, logging
config       -> autodetect, cidr
```

- app が proxy を epoch 単位で起動・停止する。proxy → app は `ProxyEvent` の通知だけ。
- `LogManager` と `ConnTap` は app が生成して `Arc` で proxy へ配る。epoch を跨いで同じインスタンスなので、sink と購読が restart で切れない。
- トレイは app と `ControlRequest` (mpsc) と共有シグナルでのみ話す。

## app/

常駐状態機械と proxy の監督。

- `mod.rs`: `AppState` (トレイ共有用に `u8` 化できる)、`Command` (Start / Pause / Restart / Stop / Status)、`Reply`、`StatusResponse` (FR-A13)、`ControlRequest` (コマンド + oneshot 応答)。
- `daemon.rs`: `Daemon`。epoch の起動・停止 (`build_and_spawn` / `spawn_epoch`)、設定再読込、トレイ共有シグナルの更新 (`publish_status`)、ハートビート、ライブトラフィック listener の管理 (`ensure_live_traffic` / `stop_live_traffic`)、DNS スナップショット (`log_dns_snapshot`)。
- `handlers.rs`: 制御コマンド処理 (`handle_control`)、本体ループ `run`、`control_channel`、初期ロガー (`initial_log_manager`)、起動コンテキストの記録、スタートアップ登録の起動時検査。
- `status_format.rs`: `状態` ダイアログ向けの整形 (`StatusLayout`)。
- `foreground.rs`: `resolve_run_config` (起動オプション + TOML の統合解決) と `run_foreground` (設定解決 → JSONL ロガー → tokio runtime → Ctrl+C 停止トリガ → `proxy::run_server`)。検証専用 runner が使う。

起動時のイベント:

- `daemon.started` と、スタートアップ登録の読み取り専用検査 `startup.registration` (異常時は `startup.registration_dangling` / `startup.registration_mismatch` / `startup.disabled_by_windows`)。
- どちらも初回 `build_and_spawn` (設定解決・sink reconfigure) の後に出す。前に出すと暫定の既定 sink へ書かれ、TOML の `log_dir` が指す実効ログに残らない。

ハートビート `daemon.heartbeat` (info) は本体ループの `sleep_until` 分岐で出す。間隔は `heartbeat_interval_min` (既定 30 分、0 で無効)。再アームは制御コマンド処理後に実効間隔が変わったときだけ行い、status のポーリングで次回時刻を先送りしない。

## config/

優先順位は CLI > TOML > 既定、auto では CLI > TOML > 自動検出 > 既定 (FR-C3)。検証は fail-closed で、不整合は起動失敗。

- `file.rs`: `FileConfig` (TOML 読込)、設定ファイルの探索 (FR-C4)、`LoadedFileConfig` (設定 + 出典パス)。
- `resolved.rs`: `Config` (検証済みの最終形) の resolve、`CliOverrides`、`ResolvedParam` (採用値と由来。`状態` のパラメータ表)。相対 `log_dir` は設定ファイルのディレクトリ基準で絶対化する。
- `auto.rs`: `network_mode=auto` の解決。`NetParams` (listen_addr / allow_cidr) を nat / mirrored では起動時に確定 (`NetSource::Fixed`)、auto では起動時と再判定時に算出する (`NetSource::Auto`)。
- `validation.rs`: CIDR・タイムアウト等の純関数バリデーション。

- `.wslconfig` の参照先は FR-C10 の順 (`--wslconfig-path` > TOML `wslconfig_path` > 実行プロセスの `%USERPROFILE%`) で解決し、監視対象もこのパスにする。
- `live_traffic_port` が proxy の `port` と同じなら resolve が拒否する。ライブトラフィックが先に bind して proxy を `BindError` に落とす競合を構成段階で塞ぐ。

## autodetect.rs

`network_mode=auto` のモード判定とパラメータ算出 (FR-W)。

`network_mode` の既定は `auto` で、CLI・TOML のどちらにも無い (設定ファイル不在を含む) 場合も auto で起動する。`nat` / `mirrored` を明示するとそのモードに固定する。

- 判定源は `.wslconfig` の `networkingMode`。vEthernet(WSL) は NAT・Mirrored のどちらでも存在しうるので、アダプタの有無でモードを判定しない。アダプタは NAT と判明した後に listen_addr / allow_cidr を算出する材料としてだけ使う。
- fail-closed: `.wslconfig` を読めない、未対応の値、NAT で候補が複数なら、明示設定を促して起動失敗。
- NAT で候補 0 件なら起動失敗せず、`auto_poll_interval_ms` 間隔で出現を待つ (`Waiting`)。
- Mirrored は既定で `127.0.0.1` に bind し、アダプタに依存しない。
- `network_mode=nat` を明示した場合は `listen_addr` / `allow_cidr` の明示を求める (SEC-4/5)。

## cidr.rs / netfilter.rs

- `cidr.rs`: `Cidr`。prefix からマスクを作り整数比較で判定する。listener 側の WSL ネットワーク計算は IPv4、宛先の allowlist は両 family。
- `netfilter.rs`: 内部宛先判定 `InternalDestPolicy` (SEC-7/8)。内容は [proxy.md](proxy.md#内部宛先判定-sec-78)。

## proxy/

listener epoch・接続処理・DNS・中継・shutdown・状態イベント・接続ログ発行の集約。詳細は [proxy.md](proxy.md)。

- `server.rs`: `serve` / `run_server`、bind と rebind、auto 再評価、`.wslconfig` watcher、`ProxyEvent` (`Listening` / `EffectiveNetParams` / `Waiting` / `BindError` / `RebindError` / `RebindPending`)。
- `connection.rs`: `handle_connection` (接続元フィルタ・受け口判定 `sniff_protocol`・`read_request_head`)、`ConnContext`、`ConnFault`。
- `tunnel.rs`: `handle_connect`、`establish_upstream`、`relay`、`relay_and_finish`、候補処理の seam (`filter_candidates` / `interleave_by_family` / `connect_candidates`)。
- `socks.rs`: `handle_socks5` (FR-P9)。
- `errors.rs`: `ProxyError` (`FailureKind`) と応答ステータス定数。
- `mod.rs`: `Shared` (設定・`LogManager`・`ConnTap`・`SrcProcResolver` など接続間の共有物)。

## http.rs

平文 HTTP 転送 (FR-P4 / FR-P7 / NFR-7)。

- 1 接続 1 リクエストで、処理後に close する。
- `Proxy-Connection` は転送しない。`Connection` は hop-by-hop とし、そこに列挙された拡張ヘッダも転送しない。
- 宛先は absolute-form URI を優先し、origin-form では `Host` から決める。ボディは `Content-Length` 明示時だけストリーム転送する。
- `Transfer-Encoding`、`Expect: 100-continue`、複数 / 不正な `Content-Length`、HTTP/1.1 の `Host` 欠落、Upgrade / HTTP/2 以降は定義済みの応答で拒否する。
- ヘッダは `httparse`、absolute-form URI は `url` で解析し、文字列分割だけで host/port/path を扱わない。absolute-form は request-target 全体への `^[A-Za-z][A-Za-z0-9+.-]*://` 相当の先頭一致で判定し、`/r?url=http://example.com` を誤判定しない。
- 接続ログは自前で発行しない。`&mut ConnContext` の `pub(crate)` API (`set_dest` / `reject` / `finish_ok` / `finish_fault`、`ConnFault::error`) で確定する。`ConnFault::rejected` と `new` / `set_ua` / `set_method` は proxy 内部専用。

## logging/

詳細は [logging.md](logging.md)。

- `schema.rs`: `ConnLog` (唯一の構築点 `ConnLog::new`)、`Reason`、`Outcome`、`ClosedReason`、`DnsErrorKind`、`EventFields`、`EventLogLevel`、手書き JSON の `format_conn_line`、`format_timestamp_ms` / `now_timestamp`。
- `sink.rs`: `FileSink`、`writer_loop`、`RotationPolicy`、`rotated_name`、`SinkStats`。
- `manager.rs`: `LogManager` (`conn` / `event` / reconfigure / shutdown / `stats`)、`LogStats`、`StoppedSinks`、`Emergency`。
- `paths.rs`: `LogSinks`、`effective_log_paths`、`default_background_log_dir`、早期診断の `append_event_line`。

## tap.rs

接続イベントのリアルタイム tap `ConnTap`。`broadcast::Sender<TapEvent>` (容量 `TAP_CHANNEL_CAPACITY`) とアクティブ接続数 (`AtomicUsize`) を持つ。

- `Opened { conn_id, ts_ms, client, src_process }`: 接続元フィルタ通過直後。ログには出ない。
- `Dest { conn_id, dest, method, ua }`: 宛先確定時 (`ConnContext::set_dest`)。`Opened` の時点ではヘッダ未読なので別イベントにする。
- `Finished(Arc<str>)`: 整形済みの接続ログ行をそのまま運ぶ。発行点は `ConnContext` の finish (`emit`) で、`format_conn_line` で 1 度だけ整形した行を tap と conn sink の両方へ渡す。tap の行はファイルの行と byte 単位で一致し、スキーマを二重定義しない。sink で drop された行も tap には届く。`Opened` を伴わない `Finished` (overload / 接続元フィルタ拒否) もある (全接続ログ行 = 1 Finished)。

現在集合と転送量:

- アクティブ接続の現在集合 `Mutex<HashMap<u64, ActiveConn>>` を持つ (`Opened` で insert、`Dest` で update、ガード drop で remove)。途中参加の購読者は `active_conns()` で処理中の一覧を得る。
- `ActiveConn` のライブ転送量 `Arc<ConnBytes>` (上り/下りの `AtomicU64`) は `ActiveGuard::bytes()` 経由で `ConnContext` へ渡り、CONNECT relay と平文 HTTP のボディ転送が chunk ごとに `fetch_add(Relaxed)` するだけ (FR-D3)。
- lock 内は O(1) 操作だけで I/O を跨がず、要素数は `max_connections` で有界 (FR-L3 と両立)。poison は `into_inner` で回復する。
- アクティブ数は `Opened` で +1、RAII ガード `ActiveGuard` で -1 (panic でも漏れない)。`StatusResponse::active_connections` に出る。

発行は常に非ブロッキング。受信者 0 なら `send` の `Err` を無視し、`Finished` は `Arc<str>` の確保ごと省く。遅い購読者は `RecvError::Lagged` で自分だけ取りこぼし、proxy に波及しない (Lagged の扱いは消費者の責務)。

## live_traffic.rs / report.rs

- `live_traffic.rs`: daemon 内のミニ HTTP/SSE サーバ (`/live/*` と `/report/*`)。`LiveTrafficCtx`、`open_url` / `report_url` / `is_own_live_traffic_url`。
- `report.rs`: 接続ログ分析レポートの生成 (FR-R)。`shell_html` / `build_wire` / `build_html`。ファイル書き出しとブラウザ起動は持たない。

詳細は [web-ui.md](web-ui.md)。

## srcproc.rs

接続元プロセスの best-effort 特定 (FR-L1 `src_process`)。`SrcProcResolver` を `proxy::Shared` が持ち、`handle_connection` が接続元フィルタ通過直後 (ヘッダ読取・tap `Opened` の前) に `resolve(peer)` を呼ぶ。結果は `ConnContext` と tap の `Opened` / `ActiveConn` へ配る。

- ホスト発 (peer が loopback か自ホストのアダプタ IPv4。アダプタ一覧は TTL 10s キャッシュ) のときだけ `GetExtendedTcpTable` (TCP_TABLE_OWNER_PID_ALL) を引き、送信元ポート → PID → `QueryFullProcessImageNameW` の basename を返す。WSL ゲスト発はテーブルに載らないので peer IP で先に判別して省く。
- pid=0 の行 (TIME_WAIT が System Idle に付け替わったもの) は除外する。非 Windows は常に `None`。

負荷設計 (テーブル取得は 1 回 1ms オーダー):

- テーブルは TTL 300ms のスナップショットを接続間で共有する。取得は `spawn_blocking` + refresh mutex で直列化し、重複取得を併合する。
- lookup がミスしたら、スナップショットが 100ms (floor) の年齢に達するまで待ってから 1 回取り直す。スナップショット後に確立した接続を拾うため。持続バーストでも取得レートは 1/floor に束ねられる。resolve 開始後に取ったスナップショットでのミスは確定 (`None`)。
- この待ちはホスト発でミスした接続だけで最大約 100ms、その分 `duration_ms` が伸びる。WSL ゲスト発は影響しない。
- PID → 名前は TTL 10s でキャッシュする (失敗もキャッシュして `OpenProcess` の連打を避ける)。
- 取得系は closure 注入の seam で、ポリシーを hermetic に決定論テストする。

## dnsdiag.rs

DNS 環境スナップショット (FR-L8)。

- `snapshot_fields()` が `GetAdaptersAddresses` で up のアダプタ (loopback 除く) の名前・IPv4 metric・DNS サーバ・suffix と、NRPT の有無 (GPO / ローカルのレジストリを best-effort 判定) を `dns.context.snapshot` の `fields` に組み立てる。
- `context_id` は内容の決定的ハッシュ (固定鍵の `DefaultHasher`、アダプタは名前順に整列)。同一環境の重複を判別できる。
- 列挙失敗は `adapters_error` に残して常駐へ波及させない。発行は設定解決後 (起動時と restart ごとに info で 1 回)。

## cli.rs

`RunArgs` (clap)。サブコマンドは持たない。`has_non_config_overrides` はスタートアップ登録で `--config` 以外を焼き込まない判定に、`help_body` はヘルプダイアログに使う。

## instance.rs (Windows 限定)

単一インスタンス (FR-A7)。名前にユーザー SID を含む named mutex を取り、既にあれば `AlreadyRunning`。SID 解決 `current_user_sid` もここ。mutex を作れなければ degraded として既定ログへ残し、常駐は続ける。

## startup.rs (Windows 限定)

スタートアップ登録 (HKCU Run) の `enable` / `disable` / `status` と、読み取り専用の診断 `check_registration(expected_exe)`。診断はレジストリを書き換えない。

`check_registration` は次を `RegistrationCheck` (`dangling` / `mismatch` / `disabled_by_windows`) に集約する:

1. Run 値の逆パース (`parse_registered_exe`。自前の `build_command_line` 形式の先頭 quoted トークン)
2. 登録先 exe の実在確認
3. 正規化パスの比較 (`canonicalize` は best-effort、大小文字無視)
4. `StartupApproved\Run` の判定 (`approved_state`。先頭バイト 0x02 = 有効、0x03 = 無効、未知は `Unknown` で断定しない)

## endsession.rs (Windows 限定)

- 専用スレッドの非表示トップレベルウィンドウで WM_QUERYENDSESSION (TRUE を返し終了をブロックしない) と WM_ENDSESSION (wParam=TRUE) を受ける。message-only ウィンドウはブロードキャストを受けないので使えない。
- `daemon.stopped` (`reason=logoff|shutdown`) を always-on で書き、`LogManager::shutdown()` で同期 flush する (猶予が短いので best-effort)。
- ロガーは `OnceLock<Arc<LogManager>>` で共有し、reconfigure 後も実効 sink へ書ける。初期化失敗は `endsession.watch_failed` を残して常駐継続。

## tray.rs (Windows 限定)

タスクトレイ UI。プロセス唯一の制御面。専用スレッドで tao のイベントループを回す。

### UI ループを死なせない

- 反復 1 回ぶんを `catch_unwind` で包み、パニックしてもその回を捨てて続ける。`tray.iteration_panicked` は初回と以後 150 回ごとに残す。
- UI スレッドの受け渡し口の `Mutex` は poison 耐性で読む (`lock_slot`)。
- パニックが抜けるとトレイが無音で消え、daemon は走り続けたまま停止手段がタスクマネージャーだけになる。tao のループは Windows のメッセージループ (FFI) を跨ぐので、unwind させると abort にもなり得る。

### メニュー

- 制御 `開始` / `一時停止` / `再起動` / `終了`、読み取り専用 `状態` / `バージョン情報` / `接続ログレポート` (FR-R。`状態` の近くに常に有効)。
- `ライブトラフィック` (FR-D7): `live_traffic` 有効時だけ `状態` の直下に出す。
- `ログオン時に自動起動` (`CheckMenuItem`。FR-A9 / FR-A11 / AC-45): 制御グループの直下、`バージョン情報` の手前。
- `ライブトラフィック` と `接続ログレポート` は同じ短命 worker の経路: `Command::Status` で `live_traffic_url` を取得 → `live_traffic::open_url`。レポートは `report_url` で path を `/report` に差し替える (トレイで文字列連結しない。子プロセスは起動しない)。status 失敗・URL 不在 (opt-out や bind 失敗)・ブラウザ起動失敗は notice + 既定ログ (`tray.report_failed` など)。
- `状態` / `バージョン情報` のダイアログ (`show_text_dialog`。`TaskDialog`、comctl32 v6 不在なら `MessageBox`) はモーダルで UI を塞ぐので短命 worker で出す。

### スタートアップ登録

- チェックは起動時の `check_registration()` を反映する。トグルで短命 worker が `startup::enable` / `disable` を呼ぶ。焼き込む `--config` は起動時の値 (`tray::spawn` の引数)。
- `CheckMenuItem` は `!Send` なので、反映とトグル方向の判定は UI スレッドだけで行う (worker とは `AtomicU8` のワンショット往復)。処理中は `AtomicBool` で再入を弾く。
- HKCU の書込・状態取得の失敗はダイアログを出さず notice + 既定ログへ縮退する ([ADR-0008](../adr/0008-descope-explicit-operation-error-dialog.md))。
- 診断要約 `StartupDiag` (registered / dangling / mismatch / disabled) を起動時と worker 完了時に評価する。`ログオン時に自動起動` の表示名は固定。
- `dangling` (登録先 exe 不在) か `mismatch` (現行 exe と相違) のときだけ、理由をかっこ書きした `自動起動のパスを更新` を出す。明示クリック時だけ `startup::enable()` の冪等上書きで修復する。Windows による無効化だけでは出さない。
- 診断が変わったら `Menu` を作り直して `TrayIcon::set_menu` で差し替える (項目削除後もメニュー幅を合わせるため)。
- `dangling` / `disabled` の注意はツールチップへ常設で併記する (一時的な notice とは別軸)。
- 登録・解除・修復の成功は `startup.enabled` / `startup.disabled` (`source=tray|repair`、焼き込んだ `command`、修復時は修復前の値 `previous`) として、daemon と共有する `Arc<LogManager>` 経由で実効の動作ログへ書く (custom `log_dir` でも daemon のイベントと同じファイル)。

### イベントループの応答性

- ループは `ControlFlow::WaitUntil(now + 400ms)` で起き、状態シグナルの反映とツールチップ更新を行う。状態反映は粗いポーリングでよい (シグナルは daemon が随時更新し、UI は追従するだけ) ので、起床頻度は上げない。
- メニュークリックはこの周期に載せない。`muda::MenuEvent::set_event_handler` から `EventLoopProxy::send_event` でループを起こし、`Event::UserEvent` で即時処理する。`MenuEvent::receiver()` の周期ドレインでは最大 400ms 遅れる。ハンドラを設定すると `receiver()` へは配送されないので、経路はハンドラに一本化する。

## bin/gui.rs

`wslproxy.exe` のエントリ。引数パース (`--help` / `--version` はダイアログ)、早期診断、`instance::acquire` と二重起動の提示、tokio runtime、`endsession::spawn`、`tray::spawn`、`app::run` を順に行う。

## build.rs とテンプレート

- `build.rs`: 共有 CSS/JS のインライン展開 (プラットフォーム非依存) と、Windows リソース (アイコン + manifest) の埋め込み (`#[cfg(windows)]`)。展開は [web-ui.md](web-ui.md#テンプレートのビルド時展開)。
- `templates/conn-report.html` (レポート)、`templates/live_traffic.html` (ライブ)、`templates/shared/` (`tokens.css` / `vtabs.css` / `filter-chips.css` / `format.js` / `highlight.js`)。
