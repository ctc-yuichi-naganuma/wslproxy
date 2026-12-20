# ログパイプライン

`logging/` の設計。モジュール一覧は [modules.md](modules.md#logging)、要件は [logging.md (仕様)](../spec/logging.md)。

## 2 つのログ

- 接続ログ (`type="connection"`) と動作ログ (`type="event"`) を別 sink へ分離し、`LogManager` が両方を持つ。
- 接続ログは安定スキーマのため手書き JSON、動作ログの `fields` は `serde_json`。
- `timestamp` は `time` crate のカスタム format description で RFC 3339 UTC・ミリ秒 3 桁固定に整形する。
- 動作ログの粒度 `event_log_level` (off / info / debug。`debug` は opt-in) は `AtomicU8` で持ち、reconfigure 中も即時反映する。
- 致命診断 (設定エラー・bind 失敗など) は always-on で、`off` でも残す。

## 出力先

- `log_dir` 1 キーの配下に固定名 `connections.jsonl` / `events.jsonl` を出す ([ADR-0002](../adr/0002-log-dir-single-key-fixed-filenames.md))。2 つは別の `FileSink` で個別に回転する。
- 導出は `effective_log_paths(log_dir, RunMode) -> LogSinks` に集約し、未指定時の既定 (フォアグラウンド = stdout、常駐 = `%APPDATA%\wslproxy`) もここで適用する。
- `LogSinks` は layout を隠した newtype (`stdout()` / `files(dir)`、`conn()` / `event()` / `dir()` / `is_stdout()`)。stdout か固定名 2 ファイルかだけを表し、親不一致や conn == event のような中間状態を型で排除する。
- 出力先が symlink / hard link (リンク数 > 1) なら `build()` で起動失敗にする。行の混在と回転世代の破壊を避けるため (regular file のみ)。
- 常駐で実効出力先が stdout に縮退する (`log_dir` 未指定かつ `%APPDATA%` 未解決) なら `build_and_spawn` で起動失敗にする。監査ログの無音消失を避ける fail-closed。
- フォアグラウンドは親ディレクトリを作らず存在だけ検証する。

## 非ブロッキング writer

ログ書込をプロキシのデータ経路から切り離す ([ADR-0004](../adr/0004-non-blocking-logging-pipeline.md))。

```
hot path: 整形済み 1 行 --try_send--> sync_channel<WriterMsg> (sink ごと、QUEUE_CAPACITY=8192)
writer_loop (sink ごとの OS スレッド): WriterTarget (Stdout / File) を単独所有
                                        受信 → FileSink::write_line (書込 + 回転 + flush)
```

- `FileSink` を `Mutex` で共有しないので、回転中も hot path はブロックしない。
- 満杯・writer 停止・shutdown 開始後 (Closing) の行は drop して `SinkStats.dropped` を上げる。可用性を優先しつつ無音では消さない (FR-L7)。
- `drop_enqueued` がキューゲージの rollback と drop 計上を対にする。ゲージ (`*_queue_len`) は front が `try_send` 前に +1・失敗で -1、writer が書込後に -1。

### 回転

- `RotationPolicy` は `enum {Off, Size{max_bytes: NonZeroU64, max_files: NonZeroUsize}}`。「有効だが閾値 0」を型で排除する。
- `log_rotation = "size"` のとき writer が書込前に閾値を判定し、rename chain で回す。std だけの自前実装で `tracing-appender` は使わない (FR-L4。既定で有効: [ADR-0003](../adr/0003-enable-size-log-rotation-by-default.md))。
- 世代名は `rotated_name` が単一定義点 (レポートも共有)。1 行で閾値を超える場合の無限回転を防ぎ、回転を続けられなければ恒久停止に切り替える。

### reconfigure と shutdown

writer の stop → start で行い、稼働中の writer の sink は差し替えない。`state {Running / Reconfiguring / Closing}` (`AtomicU8`) と単一の control lock で相互排他する。

- reconfigure: state = Reconfiguring (この間の行は `dropped`) → sender を publish slot (`RwLock<Option<SyncSender>>`) から外して drop → 現 writer を channel disconnect まで bounded に待つ (`recv_timeout`) → 新設定で start。
- stop タイムアウトや open 失敗の sink は、二重 writer を避けるため新 writer を起動せず degraded にする (`mark_stopped` + `last_error`、残量は `record_lost_line` で `dropped`)。all-or-none や無欠落は保証しない (FR-L8)。
- shutdown は conn → event の順に sender drop + drain + bounded join。クリーン停止なら `clear_stopped` し、トレイに誤った「ログ異常」を出さない。
- app は `needs_log_reconfigure` で貼り替え要否を判定する (path / level / `RotationPolicy` の変更)。graceful shutdown では `logs.shutdown()` で drain + flush する。
- publish slot の `RwLock` と `last_error` の `Mutex` は `into_inner()` で poison から回復する。単発の panic でロガーを使用不能にしない。

## 劣化の可観測化

件数 2 本 + 停止状態 + 直近エラーに集約し、受動的に観測させる ([ADR-0007](../adr/0007-simplify-logging-diagnostics-surface.md))。

- `degraded_write`: 物理 write 失敗。writer の `record_error` → `SinkStats.write_failures`。
- `degraded_drop`: 永続化されなかった行。`drop_enqueued` (ゲージ対) と `record_lost_line` (救済失敗 / stop timeout 残量 / Closing / Reconfiguring) → `SinkStats.dropped`。
- `stopped_sinks`: 現在停止中の sink (current state)。
- `*_last_error`: sink ごとの直近の `io::Error`。
- `stdout_fallback`: 実効ターゲットが stdout に縮退しているか (writer 起動時に `SinkStats.is_stdout` へ記録)。

- 件数は sink ごとに持ち、`stats()` の中だけで 2 sink を合算する (合算アクセサは private、集約 atomic は置かない)。
- `stopped_sinks` は `AtomicU8` (bit0 = conn / bit1 = event) で、`restart_sink` / `stop_sink` の制御経路から `mark_stopped` / `clear_stopped` する。起動成功・reconfigure 成功・clean drain で消え、永続点灯しない。外へは `StoppedSinks` newtype (`conn()` / `event()` / `any()` / `bits()` / `from_bits`) で出し、生の bit を漏らさず、decode 時に未定義 bit を mask する。
- `stdout_fallback` (`is_stdout_fallback`) は、常駐がファイルに書けず stdout (GUI では不可視) に縮退した恒久的な劣化を、一過性の `last_error` に頼らず見せる。別軸なので `degraded_*` にも `stopped_sinks` にも混ぜず、トレイに「監査ログ未保存 (stdout 縮退)」と別に出す。
- `LogStats` は `stats()` から `StatusResponse` とトレイのシグナル (`publish_status`) へ出る。トレイの 3 値への射影は純関数 `LogStats::tray_signals` で単体検証する。

書込劣化は動作ログへ能動通知しない。例外は回転の恒久停止 `logging.rotation_disabled` の always-on 通知だけ:

- conn 経路は `conn()` の末尾で `event(always_on)` を出す。
- event 経路は自己再投入を避け、`drain_event_rotation_notice` が `write_emergency_or_drop` 経由で出す。off / always-on のみの窓でも取り残されないよう、`event()` の全 return 経路より前で drain する。

## always-on と emergency

- always-on は event channel へ有界の retry で送る (`send_always_on`、`ALWAYS_ON_DEADLINE`)。送れなければ `Emergency::write -> bool` に縮退する: ファイルモードは `<event_dir>/events.emergency.jsonl` (1 MiB + 1 世代、symlink / hard link 拒否、専用 mutex)、stdout モードは stderr。
- emergency への書込は `write_emergency_or_drop` に集約し、永続化できなかったとき (拒否を含む) だけ event sink の `dropped` を +1 する。救済できた行は emergency に残るので計上しない。

## 接続ログの不変条件

- `ConnLog::new` が唯一の構築点で、`outcome=Ok ⟺ reason=None` と `outcome=Closed ⟺ reason ∈ {client_reset, client_aborted, upstream_reset}` を `assert_eq!` (release を含む全ビルド) で固定する ([ADR-0009](../adr/0009-closed-outcome-for-peer-reset.md))。
- `Outcome` は ok / closed / rejected / error の 4 値。
- `Reason::DnsError(DnsErrorKind)` は詳細分類を運び、`format_conn_line` が `dns_error_kind` 列に出す (DNS 以外の失敗は null で列を揃える)。
- 構築側の型は [proxy.md](proxy.md#接続ログの発行-conncontext)。

## 記録しない情報

接続ログ・動作ログとも、ヘッダ全体、`Authorization` / `Proxy-Authorization` / `Cookie` / `Set-Cookie`、URL query、request / response body、CONNECT 後の TLS payload、証明書・鍵を記録しない。平文 HTTP の path も記録せず host までに留める (SEC)。
