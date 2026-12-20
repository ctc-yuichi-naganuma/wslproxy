# 0004 — 非ブロッキングロギングパイプライン (writer スレッド分離) の採用

- ステータス: 受理 (Accepted)
- 日付: 2026-06-28
- 決定者: wslproxy 開発チーム
- 関連: [ログ仕様](../spec/logging.md) FR-L1/L3/L7/L8 /
  [モジュール責務](../architecture/modules.md) `logging.rs` / [ADR-0002](0002-log-dir-single-key-fixed-filenames.md) (log_dir 統一) /
  [ADR-0003](0003-enable-size-log-rotation-by-default.md) (size 回転既定)

## コンテキストと課題

従来のロギングは接続 tokio task (hot path) が `Target::File(Arc<Mutex<FileSink>>)` の `Mutex`
を保持したまま 1 行 `write_all` + `flush` し、サイズ回転 (close → rename chain → open) も同じ
`Mutex` 保持区間で実行していた。これにより:

- ディスク I/O 遅延・回転が CONNECT / 平文 HTTP 中継の hot path を直接ブロックする (`max_files`
  が大きいほど回転中の競合接続が長く待つ)。
- 接続ログ (`type="connection"`) の `timestamp` が epoch ms 数値で、監査・突合に不便。

「ログ書込・回転が遅延・失敗してもプロキシのデータ経路をブロックしない」ことを最優先にしつつ、
既存の size 回転 (ADR-0003)・2 sink 分離 (ADR-0002)・alias 拒否 (ADR-0002)・書込失敗 surface
(FR-L7) を温存する必要があった。

## 検討した選択肢

1. **自前 writer スレッド + `std::sync::mpsc` (bounded `sync_channel`)** — sink ごとに専用 OS
   スレッドが `FileSink` を単独所有し、hot path は整形済み 1 行を `try_send` するだけ。
2. **`tracing` 一式** (tracing + subscriber[json] + appender) — size 回転をネイティブ非対応
   (daily/hourly のみ)。既存スキーマ / FR-L7 surface / always-on fallback / alias 拒否を作り直し。
3. **`flexi_logger`** — async + 回転 + 圧縮を既製で得るが `log` facade 前提で 2 sink 完全分離・
   既存スキーマ・FR-L7 surface の作り込みが窮屈。回転は既に自前実装済み。
4. **Tokio mpsc + `spawn_blocking`** — blocking I/O を別 pool へ逃がすだけで writer 所有権と
   flush 終了処理が複雑化。
5. **reconfigure を in-band 2PC (Prepare/Commit/Abort) + front gating で all-or-none** にする案。

`timestamp` の format/parse には `time` crate (最小 feature) を追加し、epoch→UTC 暦変換と
RFC 3339 解析を自前で持たない (閏年・月境界・parse の自前バグ面を排除)。`chrono` は用途
(UTC の format/parse のみ) に重く不採用。

## 決定

**選択肢 1 (自前 writer スレッド + std `sync_channel`)** を採用する。sink ごとに 1 本の
`sync_channel<WriterMsg>` (`Line` / `FlushAndStop`) を持ち、hot path は `Line` を `try_send`
するだけ。reconfigure / shutdown は **writer の stop→start** (選択肢 5 の 2PC は不採用) で行い、
`state {Running/Reconfiguring/Closing}` (`AtomicU8`) と単一 control lock で相互排他する。満杯時は
drop + per-sink counter で proxy 可用性を優先する。`timestamp` は `time` crate で RFC 3339
(UTC・`Z`・ミリ秒 3 桁固定) へ整形する。旧 `ts`(epoch ms) スキーマとの互換は持たない。

## 各代替案を却下した理由

- **`tracing` / `flexi_logger`**: size 回転 (ADR-0003) を満たせない or 作り直しになり、依存も
  大幅増。既存の FR-L7 surface・always-on fallback・alias 拒否・2 sink 分離をほぼ書き換える。
  将来の span 診断 / OTel 互換が要件化したときの選択肢として温存 (FR-L6 v3 任意)。
- **Tokio mpsc + spawn_blocking**: writer 所有権と flush 終了処理が複雑化し、回転を 1 スレッドに
  閉じる利点が薄れる。
- **reconfigure 2PC (選択肢 5)**: 設計全体は queue full / crash / emergency で既にログ欠落を
  許容済み。reconfigure だけを conn/event 跨ぎの transaction にするのは保証レベルが不自然で、
  gate 閉塞・ack timeout・部分 enqueue の状態機械という実装リスクに見合わない。stop→start なら
  「稼働中 writer へ sink を差し替える」問題自体が発生せず、swap / generation / late-send /
  front gating がすべて不要になる。

## 結果

- hot path から `write_all` / `flush` / `remove` / `rename` / `open` が消え、回転中も中継が
  ブロックしない。`Arc<Mutex<FileSink>>` を撤去。
- 新スキーマ: 接続ログに `v` / `status` / `reason` を追加し `ts`→`timestamp` (RFC 3339) へ。
  report (FR-R) を新スキーマへ追従させ、日付境界を UTC へ統一した (互換は捨てる)。
- status IPC wire に非ブロッキング指標 (drop / writer 停止 / queue / emergency / reconfigure)
  を追加 (index 18..32。params_blob は最終のまま)。両 bin 再ビルドが必要。
- **非保証 ([ログ仕様](../spec/logging.md) の注記)**: crash 時の in-flight 欠落 / sink 間の厳密時系列
  非保証 / 回転恒久停止後の通常 sink 上限喪失 / `events.emergency.jsonl` は通常ログと別枠
  bounded / reconfigure は best-effort な stop→start で all-or-none・無欠落を保証せず stop
  timeout sink は degraded / `event_log_level` の部分適用 / 満杯時 drop。これらは status /
  counter で可観測にする。
- `time` 追加の release exe サイズ増は数十 KB オーダー (pure-Rust・C 依存なし・新規 DLL 依存
  なし)。依存ツリーは `num-conv` / `time-core` / `powerfmt` / `deranged` のみで、いずれも
  pure-Rust。`+crt-static` と両立する。
