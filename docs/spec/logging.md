# ロギング (FR-L)

ログは 2 種類に分ける。

- **接続ログ** (`type="connection"`): 監査・集計向け。1 接続 1 レコード、低粒度、安定スキーマ。
- **動作ログ** (`type="event"`): 診断向け。状態遷移・処理段階・判定根拠のイベントストリーム。

両者は `conn_id` で突合できる。

出力先の指定は「出力先フォルダ」`log_dir` 1 つに統一し、その配下に固定ファイル名で 2 ファイルを出す。ファイル名は利用者が変更できない。

| ファイル | 内容 |
|----------|------|
| `connections.jsonl` | 接続ログ |
| `events.jsonl` | 動作ログ |
| `events.emergency.jsonl` | 動作ログへ書けなかった致命診断の救済先 (FR-L7) |

- `log_dir` の解決順は CLI `--log-dir` → TOML `log_dir` → 層既定。層既定は、常駐 = `%APPDATA%\wslproxy`、検証専用 runner = stdout。相対指定は設定ファイルのディレクトリ基準で絶対化する ([設定](configuration.md))。
- 利用者はフォルダだけ決めればよく、2 ファイルのパス・名前・ローテーション世代名の衝突を判断する必要が無い。
- 常駐で実効出力先を解決できない (`log_dir` 未指定かつ `%APPDATA%` を解決できず stdout へ縮退する) 場合は、監査ログが永続化されず無音で消えるので、起動失敗にして `log_dir` の明示を促す (fail-closed)。検証専用 runner の stdout は観測できる前提なので許容する。

## 要件

| ID | 要件 |
|----|------|
| FR-L1 | **接続ログ** (`type="connection"`) を接続ごとに 1 レコード記録する (スキーマ `v=1`)。フィールドは下記「接続ログのスキーマ」のとおりで、**全フィールドを常に出力する** (未確定の値は `null` を明示し、省略しない)。`reason` は失敗 / 終了理由の安定 enum で、発生源が直接持つ (`error` 文字列から推測しない)。CONNECT / SOCKS5 トンネルの確立後に peer の reset / abort で終わった接続は `outcome="closed"` とし、正常系として扱う。 |
| FR-L2 | 成功・失敗の両方を接続ログに記録する。失敗ログは Netskope によるブロック宛先の可視化に用いる。`max_connections` 上限到達による拒否も**接続ログを `outcome="rejected"` で残す** (1 接続 1 レコードを守る。動作ログに `conn.rejected_overload` を併記)。 |
| FR-L3 | 出力は JSONL。`timestamp` は RFC 3339 (UTC・`Z`・ミリ秒 3 桁固定 `YYYY-MM-DDTHH:MM:SS.mmmZ`) とする (epoch ms の数値ではない)。接続ログ・動作ログとも封筒キーは固定順で出力し、`timestamp` を先頭側に保つ。動作ログの任意型の `fields` だけは配列・null・ネストを安全に扱える汎用の JSON 直列化で出す。動作ログの `conn_id` (接続単位イベントのみ) は固定封筒 (`v` / `timestamp` / `type` / `level`) の後、可変な内容 (`event` / `message` / `fields`) の前に置く。**書込はプロキシのデータ経路から切り離した非ブロッキングのパイプラインで行う**: 接続処理は整形済みの 1 行を出力先ごとの有界キューへ投入するだけで、書込・ローテーション・flush は出力先ごとの専用 writer が行う。ローテーション中も接続処理をブロックしない。キューが満杯なら行を捨てて件数で可観測にする (プロキシの可用性を優先。FR-L7)。 |
| FR-L4 | **サイズローテーション**: `log_rotation = "size"` のとき、active ファイルの推定書込済みサイズ + 次に書く 1 行の byte 長で**書込前に**回転要否を判定し、閾値 (`log_max_size_mb` MiB) を超えるなら close → rename chain → 新 active を open してから書く。回転後名は拡張子の前に世代番号を挿入する (`connections.jsonl` → `connections.1.jsonl`。`.1` が最新で、数字が大きいほど古い)。`log_max_files` 世代を active とは別に保持する。**既定でサイズローテーション有効** (`log_rotation` / `log_max_*` を省略すると `size` / 5 MiB / 2 世代)。24/7 常駐でログが無制限に増えてプロファイルのディスクを埋めるのを防ぐためで、設定ファイルが無くても回転する。明示的に止めるときだけ `log_rotation = "off"` を書く。stdout には適用しない。日次 (`daily` / `size+daily`) ローテーションと SQLite でのクエリ用途保存は**未実装** (任意)。詳細は下記「ローテーション」。 |
| FR-L5 | ファイルログを使う場合は、起動時に親ディレクトリの存在・作成可否・書き込み権限を検証する。検証できない場合は fail-closed で起動失敗し、ログとトレイへ理由を残す (検証専用 runner では stderr にも出る)。 |
| FR-L6 | **未実装 (任意)**: ログ出力の一般化。接続レコード (FR-L1) と動作ログを `tracing` の facade で抽象化し、出力先を差し替え可能にする。JSONL ファイル出力に加え、外部可観測性基盤 (OpenTelemetry/OTLP、Prometheus/OpenMetrics 等) での処理を **opt-in (feature flag, 既定 OFF)** で後付けできるようにする。デフォルトビルドは JSONL を維持し、記録粒度は host:port + 要求 `User-Agent` まで・接続メタデータのみ、という方針は崩さない。FR-L4 のサイズローテーションとは独立する。 |
| FR-L7 | 起動後のディスクフル・権限変更などでログ書込が失敗した場合に無言で欠落させず、**件数 2 本 + 現在停止状態 + 直近エラー (出力先別)** で可観測にする。劣化を動作ログへ能動通知することはしない。軽量カウンタに留め、常駐をエラー状態へは昇格しない (監査ログの欠落で常駐をエラー化する副作用を避ける)。詳細は下記「書込劣化の可観測性」。 |
| FR-L8 | **動作ログ** (`type="event"`) は、状態遷移・処理段階・判定根拠を安定した dot notation のイベント名で記録する (`daemon.started` / `config.error` / `listener.bound` / `conn.accepted` / `dns.resolved` / `upstream.connected` / `relay.closed` 等)。粒度は `event_log_level` で制御する: `off` = 通常イベントを止める / `info` (既定) = 起動・停止・設定・listener・auto 判定・致命 / 警告のみ / `debug` = 接続ごとの段階イベント (接続受付・request 解析種別・DNS 判定・upstream・relay・HTTP 転送段階) も出す。`debug` は明示 opt-in とし、既定では機密露出とログ量を抑える。各イベントは `level` と `conn_id` (接続単位イベントのみ) を持つ。**致命診断 (`config.error` / `listener.bind_error`) は always-on とし、`event_log_level=off` でも書く**。イベントの詳細は下記「動作ログのイベント」。 |

## 接続ログのスキーマ

| フィールド | 内容 |
|------------|------|
| `v` | スキーマ版。`1`。 |
| `timestamp` | RFC 3339・UTC・ミリ秒 3 桁固定。 |
| `type` | `"connection"`。 |
| `conn_id` | 突合用の単調増加 ID (プロセス内。再起動でリセットされる)。 |
| `client` | 接続元 (`ip:port`)。 |
| `method` | `CONNECT` / `HTTP` / `SOCKS5` / `UNKNOWN`。 |
| `dest` | 宛先 `host:port`。IPv6 リテラルは曖昧さを避けるため `[addr]:port`。 |
| `ua` | 要求の `User-Agent` (CONNECT 要求の UA も含む)。欠落時 `"-"`、256 文字上限。SOCKS5 は常に `"-"`。 |
| `outcome` | `ok` / `closed` / `rejected` / `error`。 |
| `status` | client へ送った最終 HTTP ステータス (number \| null)。 |
| `reason` | 失敗 / 終了理由の安定 enum (string \| null)。`ok` では `null`。 |
| `bytes_up` / `bytes_down` | 上り / 下りのバイト数。 |
| `duration_ms` | 所要時間。 |
| `error` | 人間可読のエラー文言 (string \| null)。 |
| `dns_error_kind` | DNS 失敗の詳細分類。`reason=dns_error` 以外は `null`。 |
| `src_process` | 接続元プロセス名。ホスト発の接続だけ・best-effort。 |

- `status` は「status line の終端 (最初の CRLF) まで write できたか」で判定する。応答の残りの書込が timeout / shutdown / I/O で打ち切られても、status line が送信済みならそのコードを記録する。送信前の切断や status line 未達は `null`。SOCKS5 は HTTP ステータスを持たないので常に `null`。
- `dest="-"` は宛先を確定できない経路 (接続元フィルタ拒否・`max_connections` 上限拒否・header timeout・request line の未到達 / 解析失敗) に限る。request line を受信し宛先 host が判明した上での拒否 (例: absolute-form の非対応スキーム `https`) は `dest` に `host:port` を記録する。path / query は残さない。
- request line 未到達の経路 (接続元フィルタ拒否・`max_connections` 上限拒否・header timeout) は `method="UNKNOWN"` / `dest="-"` / `ua="-"` とする。

### `outcome="closed"`

CONNECT トンネル確立 (200 送信) 後、または SOCKS5 CONNECT トンネル確立 (成功 REP 送信) 後に、peer の TCP reset / abort で終わった接続を `closed` とする。プロキシの処理の失敗ではないので `error` と区別し、レポート / ライブトラフィック等の集計・色分けでは正常系として扱う。

- 両側 EOF / idle timeout / graceful shutdown による終了は `ok`。
- `reason` は必ず `client_reset` (client 側の `ConnectionReset`)・`client_aborted` (client 側の `ConnectionAborted`)・`upstream_reset` (upstream 側の `ConnectionReset` / `ConnectionAborted`) のいずれかを持つ。人間可読の詳細は `error` に残し、`status` は送信済みの 200 とする。
- 分類は中継 I/O のエラー種別を発生源で直接判定する。
- reset / abort 以外の中継失敗 (write timeout・その他の I/O 失敗) は `outcome="error"` / `reason=relay_error`。
- 平文 HTTP の応答中の reset は `relay_error` のままとする ([ADR-0009](../adr/0009-closed-outcome-for-peer-reset.md))。

### `reason` の値

| 値 | 意味 |
|----|------|
| `client_filtered` | 接続元フィルタで拒否 |
| `ipv6_rejected` | IPv6 の接続元を拒否 |
| `overload` | `max_connections` 上限で拒否 |
| `header_timeout` | ヘッダ読取のタイムアウト系 (status 408) |
| `header_too_large` | ヘッダ上限超過 (status 400) |
| `header_read_error` | ヘッダ読取の I/O 失敗 (status 400) |
| `request_parse_error` | リクエストの解析失敗 (SOCKS5 のプロトコル不正を含む) |
| `scheme_unsupported` | absolute-form の非 HTTP スキーム |
| `socks_unsupported` | SOCKS5 の方針拒否 (認証必須クライアント / BIND / UDP ASSOCIATE)。HTTP 側の `scheme_unsupported` と分けて集計できるよう独立させる |
| `internal_dest_denied` | 内部宛先 / 許可外ポートで拒否 |
| `dns_error` | 名前解決の失敗 (`dns_error_kind` で詳細) |
| `upstream_unreachable` | upstream への接続 / 送信の失敗。リクエスト head / ボディの upstream 書込失敗 (timeout / I/O。graceful shutdown による中断は除く) と、応答 head 受信後に status 行が解析できない等の応答開始前の upstream 起因の失敗を含む |
| `connect_response_failed` | CONNECT の 200 応答の送信に失敗 |
| `body_too_large` | リクエストボディが `max_body_bytes` を超過 |
| `relay_error` | 中継経路の失敗。応答開始後の中継失敗、graceful shutdown による中断 (応答待ち中・リクエスト head / ボディの upstream 書込中)、応答 head の client 書込失敗を含む (運用停止 / 中継書込失敗であり upstream 到達性の信号ではないため)。status は status line の到達で判定する |
| `client_read_error` | 応答開始前のリクエストボディ読取が client 側で失敗 (idle timeout / 受信中の close / I/O)。status は `null` |
| `client_reset` / `client_aborted` / `upstream_reset` | `outcome="closed"` 専用 |

`upstream_unreachable` と `client_read_error` を分けることで、レポートで「client の切断」と「upstream に到達できない」を区別できる。

### `dns_error_kind` の値

`reason=dns_error` の詳細分類で、発生源が直接分類する。

| 値 | 意味 |
|----|------|
| `host_not_found` | 否定応答 (Windows `WSAHOST_NOT_FOUND`) |
| `timeout` | `dns_timeout_ms` 超過 |
| `no_address` | 解決は成功したが接続候補のアドレスが無い |
| `resolver_error` | その他のリゾルバの失敗 |

### `src_process`

接続元プロセス名 (実行イメージの basename。例 `svchost.exe`) を、ホスト発の接続 (peer が loopback または自ホストのアダプタ IPv4) のときだけ記録する。
ヘッダ由来の情報が残らない `header_read_error` (投機的な先行接続の abortive close。Windows Update Delivery Optimization や Chromium 系の proxy preconnect 等) の発信元の特定に役立つ。

- 接続受付の直後 (ヘッダ読取の前) に、OS の TCP テーブル (`GetExtendedTcpTable`) から送信元ポートの所有 PID を引き、プロセス名を解決する。
- 値は 3 通り: ①ホスト発でテーブルに行がある → プロセス名、②ホスト発だが行が消えていた (即 RST 等) / 名前を取得できない → `null` (best-effort)、③非ホスト発 (WSL ゲスト等) → 調べずに `null`。WSL ゲスト発のソケットは VM 内の Linux カーネルが所有し、Windows の TCP テーブルに載らないためである。
- TIME_WAIT の行は所有 PID が 0 に付け替わるので、PID 0 は「取れなかった」として扱う。
- テーブル取得のコストはシステム全体の接続数に比例するが、受付ループでは呼ばず、有効期限付きのスナップショット共有 + PID 名キャッシュで実質ゼロに抑える。
- ペイロード由来ではなく OS の TCP テーブル由来で、コマンドラインやパスは含めない。

### スキーマ版の扱い

`closed` の追加や列の追加のような追加的な変更では `v=1` を維持する。読む側は未知の `outcome` を `unknown` へ縮退して表示し、行を捨てない。版を上げると、古い読み手が新しい行を丸ごと読み飛ばす方が実害が大きいためである ([ADR-0006](../adr/0006-report-record-untyped-normalization.md))。
epoch ms 数値の `ts` を持つスキーマとの互換は持たない。

## 記録しない情報

HTTPS は CONNECT トンネルなので、記録できるのは **host:port + 要求 `User-Agent` の粒度まで**である。URL パスや内容のロギングには TLS の中間者復号が必要で、スコープ外である。

- 接続元のメタデータとしては、これに加えてホスト発接続の接続元プロセス名 (`src_process`) を記録する。
- 次は接続ログ・動作ログとも記録しない: `User-Agent` 以外の HTTP ヘッダ全体、`Authorization`、`Proxy-Authorization`、`Cookie`、`Set-Cookie`、URL query、request / response body、CONNECT 後の TLS payload、証明書・鍵。
- 平文 HTTP の path も記録しない。host は接続ログの要件と内部宛先の例外判定に使うので、`debug` でも host までに留める。

Netskope のポリシーブロックは、プロキシからは TCP 接続成功、または TLS / HTTP レベルの失敗として見える場合がある。したがって本プロキシの `ok` / `error` だけで Netskope のブロック有無を確定しない。最終確認は Netskope 側のログ / ポリシーで行う。

## ローテーション

- 接続ログと動作ログは、独立した出力先として個別に回転する (回転状態・世代 chain は出力先ごと。ディスク上限はファイル単位で効く)。
- 回転の閾値 (`log_rotation` / `log_max_*`) は両方に共通の 1 つを適用する。出力先ごとに別の閾値を持つ設定は表現しない。
- 世代数が `log_max_files` を超えたら、active は消さず最古の世代だけを削除する。初回の回転 (`.1` 以降が未存在) や 1 行が閾値を超える場合も、回転ループに陥らない。
- 拡張子なし / dotfile の名前も同じ規則で世代番号を挿入する。
- 回転の失敗 (Windows の AV / インデクサによる sharing violation 等) はログ欠落より軽い問題として扱い、可能な限り現在の active へ追記を続ける。実際の I/O エラーを出力先別の直近エラーに載せて書込失敗件数を増やすが、常駐をエラー状態にしない (FR-L7)。
- 設定は TOML 専用で、反映は再起動 / 開始時。

安全性の規則:

1. ログは regular file に限る。2 つのファイル名は別 stem なので、通常ファイルであれば互いの衝突や世代名の衝突は起こらない。いずれかが symlink / hard link (リンク数 > 1) で同じ実体や別ディレクトリの実体を指すと、行の混在・世代の破壊・レポートの世代取りこぼしが起きるため、起動時の検証で起動失敗にする。存在しないパスは対象外 (これから作る通常ファイル)。
2. 回転の途中で active を rename した後、新 active の open に失敗して未 open のままになったときは、再 open するまで再回転しない。そうしないと以後の write が行を書かずに世代を繰り上げ続け、保持世代を削ってしまう。再 open で書込済みサイズを実ファイルへ合わせ、元の active の内容は rename 済みの `.1` に残る。
3. 回転チェーンが `active → .1` の前に途中で失敗したら (例: Windows で `.1` がロックされていて `.2 → .3` だけ済んだ)、以後の回転を止めて active への追記を続ける。毎回の write で再試行して世代を削らないためである。設定の再構成で新しい出力先になると解除される。回転が恒久停止に転じた時点で、always-on イベント `logging.rotation_disabled` を一度だけ出す (以後 active が無制限に増える縮退を運用で検知できるよう、書込失敗とは別に明示する)。
4. active が symlink のときは回転対象を実体へ解決する。生の symlink を rename すると entry 自体が動き、読み手が新しいログを受け取れなくなるためである。規則 1 により active が symlink になることは無くなったが、ログ出力側とレポートの世代探索側の両方でこの規則を対として保つ。

## 書込劣化の可観測性

書込の劣化は、実行中の `状態` ダイアログ / トレイ / 直近エラーで確認する。動作ログへは出さない。動作ログ自体の失敗時に再帰的な書込や氾濫が起きる余地を無くし、`event_log_level` の値によらず劣化の計上を同じにするためである ([ADR-0007](../adr/0007-simplify-logging-diagnostics-surface.md))。

| 指標 | 意味 |
|------|------|
| `degraded_write` | 通常の出力先 (接続ログ / 動作ログ) での物理 write 失敗の累積件数 |
| `degraded_drop` | どこにも永続化されなかった行の累積件数 (キュー満杯 / writer 停止 / シャットダウン開始後に届いた遅延行 / 設定の再構成中の drop / always-on 診断の救済失敗 / 停止タイムアウトで書き出されなかった残量) |
| `stopped_sinks` | 現在停止している出力先 (bit0=接続ログ / bit1=動作ログ)。件数とは混ぜない。起動成功 / 再構成成功 / 正常な drain で解除される |
| `conn_log_last_error` / `event_log_last_error` | 出力先別の直近の書込失敗エラー文言 |
| キューの長さ / 容量 | 現在の詰まり具合を見る補助。過去の取りこぼしの特定には使えない |
| `stdout_fallback` | ファイルへ書けず stdout へ縮退した恒久的な劣化。常駐は stdout が見えないので監査ログがディスクに残らない。件数とも停止とも別の軸 |

- 件数は出力先ごとに保持し、表示では 2 つの出力先を合算した 2 本だけを出す。2 本の合計は表示側で計算する。
- 表示は [常駐アプリ](resident-app.md#状態ダイアログ) のとおり。トレイは「ログ劣化 累積N件」「ログ停止あり」「監査ログ未保存 (stdout 縮退)」で示す。`stdout_fallback` は初期ロガー構築の失敗で stdout へ縮退した常駐にとって唯一の常時可視のシグナルである。
- 劣化の時系列履歴、過去に発生して復旧した drop の出力先内訳、緊急救済の成功件数はファイルにもカウンタにも残さない (descope。ADR-0007)。

**緊急救済**: always-on の致命診断は、動作ログのキューへ有界の再試行で送り、送れなければ `events.emergency.jsonl` へ best-effort で残す。

- `events.emergency.jsonl` は 1 MiB + 1 世代の有界・追記専用で、symlink / hard link は拒否する。通常の `log_max_*` とは別枠でディスクを見積もる。
- 救済に成功した行は件数に数えない (行は emergency に残る)。救済に失敗した場合 (ファイル失敗 / stdout 不可視 / link 拒否) だけ動作ログ側の `degraded_drop` を 1 増やす。
- 検証専用 runner (stdout モード) では緊急ファイルの代わりに stderr へ出す。

## 動作ログのイベント

主なイベントと出力条件:

| イベント | レベル | 内容 |
|----------|--------|------|
| `config.error` / `listener.bind_error` | always-on | serve 不能の致命診断。`event_log_level=off` でも出す。 |
| `logging.rotation_disabled` | always-on (info) | サイズローテーションが恒久停止に転じた (停止転換 1 回につき 1 件)。 |
| `net.host_addrs_collect_failed` / `net.host_addrs_refresh_failed` | always-on | ホスト自身のアドレス列挙の失敗 ([セキュリティ](security.md#宛先の制限))。 |
| `daemon.started` / `daemon.stopped` | info | 起動 / 停止。 |
| `dns.context.snapshot` | info | DNS 環境のスナップショット。 |
| `startup.registration` ほか | info | スタートアップ登録の観測。 |
| `daemon.heartbeat` | info | 低頻度ハートビート。 |
| `conn.rejected_overload` | — | `max_connections` 上限で拒否した (接続ログと併記)。 |
| `net.auto_decided` / `net.reevaluate_error` / `listener.rebinding` / `listener.rebind_error` | info | auto の判定・再判定・貼り替え ([ネットワークモード](network.md#動的な再判定))。 |
| `live_traffic.started` / `live_traffic.stopped` / `live_traffic.bind_error` | info | ライブトラフィックの listener ([ライブトラフィック](live-traffic.md))。 |
| `tray.report_failed` | — | トレイからのレポートを開く操作の失敗 ([レポート](report.md))。 |
| `conn.accepted` 〜 `relay.closed` | debug | 接続ごとの段階イベント。 |

always-on の info 診断のうち永続的に失敗し得るものは、ログの氾濫を避けて「初回 + 一定回数ごと」に間引く。

トレイ操作の受信時には `ipc.command` (debug) を出す。名前は撤去済みの制御 IPC に由来し、廃止予定である。

**relay の終了理由**: `relay.closed` (debug) の `fields` には `bytes_up` / `bytes_down` / `outcome` に加えて `end_reason` を記録する。値は `both_eof` (両側 EOF) / `idle_timeout` / `graceful_shutdown` / `client_reset`・`client_aborted`・`upstream_reset` (`outcome="closed"` と同じ分類) / `error` (その他の中継失敗)。

**DNS 環境スナップショット**: `dns.context.snapshot` (info) を常駐の起動時と設定の再読込 (`再起動`) 時に 1 回記録する。

- `fields` は `adapters` (アダプタごとの `name` / `state` / `ipv4_metric` / `dns_servers` / `suffix`)、`nrpt_present` (NRPT ポリシー有無の best-effort なレジストリ判定)、`resolver` (`"windows_os"` 固定)、`context_id` (内容ハッシュ。同じ環境の重複判別用)。
- wslproxy は OS のリゾルバを使うため、問い合わせごとの DNS サーバは取得できない。`dns_error` が急増したときに環境要因 (VPN と通常網の DNS 併存等) を事後推定するためのスナップショットである。接続ログとは timestamp で突合する。
- DNS サーバ・suffix・アダプタ名は組織内ネットワーク情報を含み得るが、接続ログが既に全宛先 host を記録するのと同じ粒度で、出力先はローカルのログファイルに限られるため info で記録する (`event_log_level=off` で止められる)。
- 取得に失敗した場合は snapshot を欠いたまま常駐を続け、`fields` の `adapters_error` に理由を残す。

**起動コンテキスト**: `daemon.started` の `fields` に次を常に記録する。秘匿情報は含めない。

- `version`: バイナリの版数。申告対象リリースの特定用。
- `exe`: 実行中バイナリの絶対パス。更新後に以前の展開先に残ったバイナリが起動しているケースの検出用。
- `args`: 受け取った CLI 引数の要約。値は含めずフラグ名だけを列挙し、例外として `--config` は参照設定の特定に必要なのでパス込みとする。
- `parent`: 親プロセス名。取得できたときだけ載せる (best-effort)。ダブルクリックと Run キー由来は確実に区別できないため、判断材料として親プロセスの実行ファイル名を併記する。

**自動起動登録の観測**: 常駐起動のたびに `startup.registration` (info) を 1 回記録する。

- `fields` は `registered` (bool) を常に、登録があるときだけ `command` (登録コマンドライン)・`exe_match` (登録先 = 現行 exe)・`target_exists` (登録先 exe の実在)・`approved` (`StartupApproved\Run` の best-effort 判定: `enabled` / `disabled` / `unknown`)。
- 異常時は加えて `startup.registration_dangling` (登録先 exe 不在) / `startup.registration_mismatch` (登録先が現行 exe と異なり実在) / `startup.disabled_by_windows` (Windows により無効化) を起動時に 1 回だけ分けて記録する。イベント名の grep で異常だけを拾えるようにするためである。
- 検知してもレジストリは書き換えない。
- 登録 / 解除の成功を `startup.enabled` (焼き込んだ `command` 付き) / `startup.disabled` として記録し、`fields` に操作元 `source` (`tray`=トレイのトグル / `repair`=トレイの修復メニュー) を含める。いずれも実効の動作ログ (custom `log_dir` を含む) へ書く。

**非 graceful 終了の観測**:

- ログオフ / シャットダウン時は `daemon.stopped` (`fields` の `reason=logoff|shutdown`) を best-effort で 1 行書いて flush する。graceful stop の `daemon.stopped` とは `reason` の有無で区別できる。書き込み猶予が短いため取れないケースは許容する。セッション終了が通知後に中止された場合は、終了イベントだけが残り得る。
- 監視の初期化に失敗した場合は `endsession.watch_failed` (info) を残して常駐を続ける。
- 低頻度ハートビート `daemon.heartbeat` (info) を `heartbeat_interval_min` (既定 30 分、`0` で無効) の間隔で記録し、`fields` に稼働状況 (`state` / `listen`) を載せる。起動イベントの間が空いていても「最後に生きていた時刻」の下限を推定できる。

## 非保証

非ブロッキングのパイプラインを採るため、次は保証しない ([ADR-0004](../adr/0004-non-blocking-logging-pipeline.md))。

1. **クラッシュ / 強制終了時の欠落**: キューや未 flush のバッファに滞留した行は、クラッシュ・強制終了・電源断で失われる。graceful shutdown は drain + flush する。
2. **接続ログと動作ログの間の厳密な時系列**: 出力先・writer・キューが別なので、2 ファイルを時刻でマージしても厳密な発生順にはならない。突合キーは `conn_id`。1 ファイル内の行順は保つ。
3. **回転の恒久停止後のディスク上限**: 回転が恒久停止に転じると、以後その出力先は無制限に増え得る (`logging.rotation_disabled` で通知)。
4. **`events.emergency.jsonl` は別枠**: 1 MiB + 1 世代で、`log_max_*` とは独立に見積もる。
5. **設定の再構成は best-effort**: 停止 → 開始で行い、all-or-none・無欠落は保証しない。再構成中の行は drop し、停止がタイムアウトした出力先は劣化のまま残り、片方だけ新設定になる部分適用もあり得る (`状態` で可観測。再度の再構成 / 再起動で復旧)。停止タイムアウト時にキューに残っていた行は失われ、`degraded_drop` に悲観的に計上する。
6. **`event_log_level` の部分適用**: レベルは即時に反映されるので、出力先の切り替えが劣化していてもレベルだけ新しい値になり得る。
7. **満杯時 / 停止後の drop**: キュー満杯時と、graceful shutdown 開始後に届いた遅延行は、接続ログの行を drop する。`degraded_drop` で可観測だが、「全接続を必ず 1 行残す」ことは保証しない。
8. **劣化は受動的に観測するだけ**: 劣化は `状態` / トレイ / 直近エラー / 停止状態で実行中に確認する。動作ログには出さない。

## 受け入れ基準

| ID | 基準 |
|----|------|
| AC-4 | 各接続が `dest` / `outcome` / バイト数付きで JSONL (またはファイル) に記録される。 |
| AC-18 | `log_dir` (またはその配下の `connections.jsonl` / `events.jsonl`) の親ディレクトリが存在しない、または実行ユーザーが書き込めない場合、理由を stderr または常駐アプリのログに残してプロキシ開始に失敗する。バックグラウンド常駐時はタスクトレイでエラー状態を表示する。 |
| AC-41 | 接続ログ (`type="connection"`) の各レコードに `v` / `timestamp` (RFC 3339 UTC・ミリ秒 3 桁固定) / `type` / `conn_id` / `method` (`CONNECT` / `HTTP` / `SOCKS5` / `UNKNOWN`) / `ua` (要求 `User-Agent`。常時出力・欠落時 `"-"`・256 文字上限) / `status` (number \| null) / `reason` (安定 enum \| null) が含まれ、`status` / `reason` / `error` / `dns_error_kind` は未確定時に `null` を明示出力する (省略しない。`outcome=ok` は `reason=null`・`error=null`。`outcome="closed"` は `reason` に `client_reset` / `client_aborted` / `upstream_reset` のいずれかを必ず持つ)。接続元フィルタ拒否・header timeout・`max_connections` 上限拒否は `method="UNKNOWN"` / `dest="-"` / `ua="-"` (head 未受信)。request line を受信し宛先 host が判明した上での拒否 (absolute-form の非対応スキーム `https` 等) は `dest` に `host:port` を記録する (`-` は宛先を確定できない経路に限る)。`max_connections` 上限到達による拒否も接続ログを `outcome="rejected"` で 1 件残し (drop しない)、動作ログに `conn.rejected_overload` を併記する (FR-L1 / FR-L2)。 |
| AC-42 | 動作ログ (`type="event"`) は `event_log_level` で粒度が変わる: `info` では接続ごとの `debug` イベント (`conn.accepted` / `dns.resolved` / `relay.closed` 等) が出ず、`debug` では段階イベントが出る。**致命診断 (`config.error` / `listener.bind_error`) は always-on で `event_log_level=off` でも動作ログへ出る** (FR-L8 / FR-A12)。接続単位イベントは `conn_id` を持ち、同じ接続の接続ログと突合できる。記録粒度は host:port + 要求 `User-Agent` まで (`ua` は接続ログのみ)・その他の機密値は記録しない (SEC)。 |
| AC-43 | `log_dir` (CLI `--log-dir` を含む) でログ出力先フォルダを 1 つ指定すると、その配下に固定名 `connections.jsonl` (接続ログ) / `events.jsonl` (動作ログ) で分離出力される。`log_dir` 未指定は層既定 (検証専用 runner = stdout / 常駐 = `%APPDATA%\wslproxy`)。出力先が symlink / hardlink なら起動失敗する。`状態` の設定パラメータ表に `log_dir` 行が出て、サマリに接続ログ / 動作ログの実効フルパス・`event_log_level` が表示され、劣化があるときだけ件数 (`degraded_write` / `degraded_drop`)・現在停止している出力先 (`stopped_sinks`)・直近エラー (`*_last_error`) の劣化行が出る。トレイは件数を「ログ劣化 累積N件」・停止を「ログ停止あり」で注意表示する (FR-L7 / FR-C5)。書込劣化は動作ログへ通知しない (正は `状態` のカウンタ + トレイ + 直近エラー)。 |
| AC-46 | `daemon.started` の `fields` に `version` / `exe` / `args` (フラグ名の要約。`--config` のみパス込み) が常時記録される。親プロセス名 `parent` は取得できたときだけ載る (best-effort)。起動経路を表す `launch` フィールドは持たない (FR-L8)。 |
| AC-48 | **非 graceful 終了の観測**: ログオフ / シャットダウンで終了した常駐が `daemon.stopped` (`reason=logoff\|shutdown`) を events.jsonl に残す (WM_ENDSESSION の書き込み猶予内の best-effort であり、取れないケースは許容する)。既定設定で `daemon.heartbeat` (state / listen 付き) が 30 分間隔で記録され、異常終了時に最終生存時刻を推定できる。間隔は `heartbeat_interval_min` で変更でき、`0` で無効化できる。 |
| AC-L9 | `log_rotation = "size"` で、active file の閾値超過時に `active -> .1`・`.1 -> .2` の rename chain が走り、`.1` が最新・数字が大きいほど古い世代になる。`log_max_files` 超過時は active を消さず最古 rotated のみ削除する。初回回転 (`.1` 以降が未存在) や 1 行が閾値超のケースでも回転ループせず動作する。回転後名は拡張子前に世代番号を挿入する (`connections.jsonl -> connections.1.jsonl`、拡張子なし / dotfile も同じ規則)。明示 `log_rotation = "off"` と stdout では回転しない。回転の rename / open 失敗時は可能な限り active へ append 継続し、実 `io::Error` が出力先別の直近エラーに出て常駐はエラー状態へ昇格しない。内部のロックが poison しても接続ログ / 動作ログの write と `状態` が継続し、回復して書込成功した場合は write failure に数えない (FR-L4 / FR-L7)。回転途中の open 失敗で出力先が未 open になった後の write は、再回転せず再 open のみ行い世代を繰り上げない。 |

手動検証:

- **ログ分離**: `log_dir` を設定し、配下に `connections.jsonl` (`type="connection"`) と `events.jsonl` (`type="event"`) が分かれて出ること。`event_log_level=debug` で接続ごとの段階イベント (`conn.accepted` 〜 `relay.closed`) が出て、`info` では出ないこと。`event_log_level=off` でも致命診断が動作ログに残ること (AC-42)。
- **書込劣化の表示**: 常駐の起動後にログの親ディレクトリの権限を落とす / ディスクを埋めるなどで書込を失敗させ、`状態` ダイアログに劣化行が出ること、トレイが「ログ劣化 累積N件」/「ログ停止あり」で点灯すること、常駐がエラー状態へ昇格せず動き続けること、動作ログには劣化が出ないことを確かめる。
