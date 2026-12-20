# 設定 (FR-C)

設定は TOML の設定ファイルとコマンドライン引数で与える。設定ファイルは任意で、無くても既定値 (`network_mode=auto`) で動く。

設定ファイルの例と各キーのコメントは、リポジトリ直下の [config.example.toml](../../config.example.toml) が正である。本書はキーの一覧・優先順位・検証規則を定める。

## 要件

| ID | 要件 |
|----|------|
| FR-C1 | listen ポートの既定値は **3128** とする (Squid 等フォワードプロキシの慣習値。`8080` は Tomcat 等の開発サーバと衝突しやすいため避ける)。 |
| FR-C2 | ポートおよび各種設定は、**設定ファイルまたは起動パラメータ (CLI 引数) で変更できる**。 |
| FR-C3 | 設定の優先順位は **CLI 引数 > 設定ファイル > 既定値** とする。**例外**: `network_mode=auto` の NAT 判定時は `listen_addr` を vEthernet(WSL) の検出値で決め、CLI / TOML の明示 `listen_addr` は採用しない (到達性の正は実在する vEthernet ホスト IP であり、固定値は失効すると到達不能になるため)。固定したい場合は `network_mode=nat` を明示する。`allow_cidr` は検出ネットワーク内への絞り込みに限り明示を尊重する ([ネットワークモード](network.md#パラメータの解決と上書き))。 |
| FR-C4 | 設定ファイルは TOML 形式とし、`--config <path>` で明示できる。未指定時の探索順は exe と同階層の `config.toml`、次に `%APPDATA%\wslproxy\config.toml`、次に `%ProgramData%\wslproxy\config.toml` とする。バックグラウンド常駐時も同じ探索順を使う。 |
| FR-C5 | 設定項目は下記「キー一覧」のとおりとする: WSL ネットワークモード、listen アドレス / ポート、許可 CIDR、loopback 接続許可、宛先ポート許可リスト、内部宛先拒否と例外、`.wslconfig` のパス、auto のポーリング間隔、各種タイムアウト、DNS 接続試行上限、最大ヘッダ / ボディサイズ、最大同時接続数、ログ出力先フォルダと動作ログの粒度、ログのサイズローテーション、ハートビート間隔、ライブトラフィック。各キーの既定値・丸め・起動失敗の条件はキー一覧に従う。 |
| FR-C6 | `network_mode` の既定値は **`auto`** とする。CLI `--network-mode` も TOML `network_mode` も指定が無い場合 (設定ファイル自体が見つからない場合を含む) は `auto` で起動する。`nat` / `mirrored` を明示した場合はそのモードに固定する (escape hatch)。 |
| FR-C7 | 設定ファイルには証明書秘密鍵などの秘密情報を保存しない。必要な秘密情報は OS の資格情報ストアに委ねる。 |
| FR-C8 | `network_mode=nat` を明示した場合は `listen_addr` / `allow_cidr` を明示必須とし、`network_mode=mirrored` を明示した場合は `listen_addr=127.0.0.1` / `allow_loopback_clients=true` を既定にする。既定の `network_mode=auto` では、未指定値を `.wslconfig` の判定結果 (NAT は vEthernet(WSL) アダプタから算出、Mirrored は loopback) に応じて自動決定する。 |
| FR-C9 | `network_mode=auto` のモード判定は `.wslconfig` の `networkingMode` を判定源とする。`.wslconfig` の変更を監視し、変化時にモードを再判定して listener を貼り替える。参照する `.wslconfig` は CLI または設定ファイルで明示でき、省略時は常駐アプリを実行しているログインユーザーの `%USERPROFILE%\.wslconfig` を使う (FR-C10)。 |
| FR-C10 | auto のモード判定に使う `.wslconfig` の参照先は次の順で解決する: ① CLI `--wslconfig-path <path>` ② TOML `wslconfig_path` ③ 実行プロセスの `%USERPROFILE%\.wslconfig`。いずれも解決できない、または解決したファイルが**存在するのに**実行ユーザーが読めない場合は fail-closed で起動失敗する。参照先はパス情報だけで秘密情報を含まない (FR-C7 の保存禁止対象ではない)。 |
| FR-C11 | **設定値の検証は fail-closed とし、無効値・未知キーを黙殺しない。** ① listen ポート (`port`) は 1–65535 の固定値とし、`0` は起動失敗にする。`port=0` は bind 時に OS 割当のエフェメラルポートになり、WSL が固定エンドポイント (`:3128` 等) を指す前提を無音で壊すため。② `allow_dest_ports` に `0` を含む指定も起動失敗にする (SEC-6)。③ 設定ファイルの**未知 TOML キーは黙殺せず構文エラーで起動失敗**にする。`allow_cidr` の typo (`allow_cidrs`) や `reject_private_destinations` の typo のように、絞めたつもりのセキュリティキーが typo で既定値へ戻る事故を防ぐため。同梱の `config.example.toml` は常にこの検証を通ること。 |

## 優先順位と反映

- 優先順位は CLI > TOML > 既定 (FR-C3)。auto NAT の `listen_addr` / `allow_cidr` は例外で、検出値が優先する。
- バックグラウンド常駐時の主たる設定手段は設定ファイルである。コマンドライン引数はプロセス起動時の上書き専用で、トレイの `開始` / `一時停止` / `再起動` / `終了` は既存インスタンスの設定を使う。
- 既に常駐している状態で別の `--config` / `--port` / `--network-mode` を付けて起動し直しても、その上書きは既存インスタンスへ反映されない (新しいプロセスは二重起動を提示して終了する。FR-A2 / FR-A7)。反映するには設定ファイルを更新してトレイ `再起動`、または `終了` してから起動し直す。
- ダブルクリック起動は起動時上書きの無い起動になり、設定は FR-C4 の探索順で解決する。スタートアップ登録に焼き込めるのは `--config` だけなので、設定は `config.toml` に集約する。
- 相対パスの `log_dir` は設定ファイルのあるディレクトリを基準に絶対化する。設定ファイルが無い状態で相対指定された場合は基準が無いため起動失敗する。

### コマンドライン引数

`wslproxy.exe` は次のオプションを受け付ける。いずれも起動時の上書きで、対応する TOML キーより優先する。

| オプション | 対応するキー |
|------------|--------------|
| `--config <path>` | (設定ファイルのパス) |
| `--network-mode <mode>` | `network_mode` |
| `--listen-addr <ip>` | `listen_addr` |
| `--port <n>` | `port` |
| `--allow-cidr <cidr>` | `allow_cidr` |
| `--log-dir <path>` | `log_dir` |
| `--event-log-level <level>` | `event_log_level` |
| `--wslconfig-path <path>` | `wslconfig_path` |

`--help` / `--version` はダイアログで表示する (FR-A15)。ログのローテーション・ハートビート・ライブトラフィックのキーは TOML 専用で、CLI で上書きできず、スタートアップ登録にも焼き込まない。

## キー一覧

「丸め」は不正値を有効値へ補正して警告すること、「起動失敗」は fail-closed で起動しないことを表す。

### ネットワーク

| キー | 既定 | 説明・検証 |
|------|------|------------|
| `network_mode` | `auto` | `auto` / `nat` / `mirrored`。 |
| `listen_addr` | モード依存 | `nat` 明示時は必須。`mirrored` は `127.0.0.1`。auto NAT では検出値が優先し明示は採用しない。`0.0.0.0` / IPv6 は起動失敗。 |
| `port` | `3128` | 1–65535。`0` は起動失敗。 |
| `allow_cidr` | モード依存 | `nat` 明示時は必須で `listen_addr` を含むこと。auto NAT では検出ネットワーク内への絞り込みだけを尊重する。 |
| `allow_loopback_clients` | Mirrored で `true`、NAT で `false` | loopback からの接続を許可する。 |
| `wslconfig_path` | 実行ユーザーの `%USERPROFILE%\.wslconfig` | auto の判定に使う `.wslconfig` (FR-C10)。 |
| `auto_poll_interval_ms` | `5000` | auto の再判定と vEthernet 出現待ちのポーリング間隔。1000 未満は 5000 へ丸め。 |

### 宛先の制限

| キー | 既定 | 説明・検証 |
|------|------|------------|
| `allow_dest_ports` | `[80, 443]` | 許可する宛先ポート。空不可。`0` を含むと起動失敗。 |
| `reject_private_destinations` | `true` | 内部・特殊用途レンジ宛てを拒否する (SEC-7)。 |
| `allow_private_dest_cidrs` | `[]` | 例外的に許可する内部宛先 CIDR (SEC-8)。 |
| `allow_private_dest_hosts` | `[]` | 例外的に許可する内部宛先ホスト名 (SEC-8)。 |

### タイムアウト・上限

タイムアウト値は 1ms 未満 (0) を既定へ丸める。

| キー | 既定 | 説明・検証 |
|------|------|------------|
| `connect_timeout_ms` | `10000` | 1 接続試行の上限。 |
| `connect_attempt_total_timeout_ms` | `15000` | 全候補の接続試行の合計上限 (NFR-8)。 |
| `connect_probe_timeout_ms` | `1000` | 候補 2 つ以上のときの probe ラウンド 1 試行の上限 (NFR-8)。`connect_timeout_ms` を超える値は `connect_timeout_ms` へ引き下げ。 |
| `dns_timeout_ms` | `5000` | 名前解決の上限。超過で `504`。 |
| `max_resolved_ips_to_try` | `4` | 接続を試す候補 IP の上限。`0` は `1` へ丸め。 |
| `header_timeout_ms` | `5000` | ヘッダ読取の per-read 沈黙検知。 |
| `header_total_timeout_ms` | `10000` | ヘッダ全体の総 deadline (slowloris 対策)。`header_timeout_ms` 未満は `header_timeout_ms` へ引き上げ。 |
| `connect_idle_timeout_ms` | `1800000` (30 分) | CONNECT / SOCKS5 トンネルのアイドル上限。 |
| `http_idle_timeout_ms` | `300000` (5 分) | 平文 HTTP のアイドル上限。 |
| `write_timeout_ms` | `30000` | 中継 / 応答の各 write の上限。 |
| `shutdown_timeout_ms` | `15000` | graceful shutdown で処理中の接続を drain する猶予。 |
| `max_header_bytes` | `32768` | ヘッダ合計の上限。 |
| `max_body_bytes` | `104857600` (100 MiB) | 平文 HTTP のリクエストボディ上限 (NFR-7)。 |
| `max_connections` | `256` | 同時接続数の上限 (NFR-6)。`0` は `1` へ丸め。 |

件数系の上限 (`max_resolved_ips_to_try` / `max_connections`) の `0` は「上限なし」ではなく、最も厳しい `1` に着地する。`max_resolved_ips_to_try=1` では候補が 1 つしか残らないため、FR-P8 の family フォールバックと NFR-8 の probe ラウンドがともに無効になる。
上限なしを表す値は設けない。接続試行予算と同時接続数の制御は、無制限を許すと NFR-8 / SEC の前提が崩れるためである。

### ログ

| キー | 既定 | 説明・検証 |
|------|------|------------|
| `log_dir` | 常駐: `%APPDATA%\wslproxy`、検証専用 runner: stdout | ログ出力先フォルダ。配下に固定名 `connections.jsonl` / `events.jsonl` を出す (ファイル名は変更不可)。解決順は CLI `--log-dir` → TOML → 層既定。 |
| `event_log_level` | `info` | 動作ログの粒度 `off` / `info` / `debug`。未知値は `info` へ丸め。 |
| `log_rotation` | `size` | `off` / `size`。未知値は起動失敗。TOML 専用。 |
| `log_max_size_mb` | `5` | 回転トリガの MiB 閾値。`0` / byte 換算の overflow は起動失敗。TOML 専用。 |
| `log_max_files` | `2` | active を含まない保持世代数。`0` と 1000 超は起動失敗 (回転の rename 連鎖が暴走しないよう fail-closed)。TOML 専用。 |
| `heartbeat_interval_min` | `30` | `daemon.heartbeat` の間隔 (分)。`0` は既定へ丸めず無効化として採用する。TOML 専用。 |

`log_rotation = "off"` でも `log_max_*` が明示されていれば同じ検証を通す (fail-closed)。
ログ関連のキーの意味は [ロギング](logging.md) を参照。

### ライブトラフィック

| キー | 既定 | 説明・検証 |
|------|------|------------|
| `live_traffic` | `true` | ライブトラフィック / 接続ログレポートの listener を有効にする。無効化は `live_traffic = false` (opt-out)。TOML 専用。 |
| `live_traffic_port` | `0` (OS 割当) | listener のポート。proxy の `port` と異なり `0` を許す。proxy の `port` と同値なら起動失敗。TOML 専用。 |

詳細は [ライブトラフィック](live-traffic.md) を参照。

TOML 専用のキー (ローテーション・ハートビート・ライブトラフィック) は、`再起動` / 起動時に反映する。

## 状態表示での採用値と由来

トレイの `状態` ダイアログ (FR-A13) は、各キーの採用値と由来を設定パラメータ表として表示する。

| 由来 | 意味 |
|------|------|
| `[設定]` | 設定ファイルで指定した値 |
| `[既定]` | 未指定でビルトイン既定値を使った |
| `[CLI]` | コマンドライン引数で上書きした |
| `[自動検出]` | auto で実行時に決まる値。値は `(auto: 実行時に決定)` と表示する (`listen_addr` / `allow_cidr` / `allow_loopback_clients`) |
| `[補正]` | 不正値を有効値へ丸めた |

由来は設定の解決時に確定する静的な情報である。auto の実際の値は、同じダイアログの「実効ネットワーク値」で確認する。
`log_rotation = "off"` で `log_max_*` が未指定なら、未使用の既定値ではなく `-` と表示する。設定が未解決 (エラー) のときはパラメータ表の代わりにその旨を表示する。

## 受け入れ基準

| ID | 基準 |
|----|------|
| AC-8 | ポートを設定ファイルまたは CLI で 3128 以外に変更でき、その値で listen する (優先順位 CLI > toml > 既定)。起動済み常駐アプリのポート変更は、設定ファイル更新後のトレイ `再起動`、または `終了` 後の再起動で反映する。 |
| AC-15 | `--config <path>` で指定した TOML が既定探索場所より優先される。未指定時は exe 同階層、次に `%APPDATA%` 配下、次に `%ProgramData%` 配下の順で探索される。 |
| AC-39 | `状態` で**設定パラメータ表**を確認でき、各キーの採用値とともに由来 (`[設定]` / `[既定]` / `[CLI]` / `[自動検出]` / `[補正]`) が判別できる。CLI 上書きしたキーは `[CLI]`、TOML 設定したキーは `[設定]`、未指定キーは `[既定]`、auto の `listen_addr` / `allow_cidr` / `allow_loopback_clients` は値 `(auto: 実行時に決定)` + `[自動検出]`、不正値が有効値へ補正されたキー (例: `header_timeout_ms<1` → 既定、`header_total_timeout_ms<header_timeout_ms` → `header_timeout_ms`、`max_connections=0` → `1`) は `[補正]` で表示される。さらに**実効ネットワーク値** (network_mode / listen_addr / allow_cidr) が、auto の検出結果・`.wslconfig` 変更後の再判定結果を反映して表示される (待機中 / エラー / 未 bind では `(未確定)`)。 |
