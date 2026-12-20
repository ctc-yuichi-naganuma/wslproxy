# 0009 — CONNECT トンネル確立後の peer reset/abort を `outcome="closed"` で分類する

- ステータス: 受理 (Accepted)
- 日付: 2026-07-10
- 決定者: wslproxy 開発チーム
- 関連: [ログ仕様](../spec/logging.md) FR-L1・FR-L8 / [レポート仕様](../spec/report.md) FR-R3 /
  [ライブトラフィック仕様](../spec/live-traffic.md) FR-D4 / [ADR-0006](0006-report-record-untyped-normalization.md) (viewer untyped 正規化)

## コンテキストと課題

接続ログの `outcome` は `ok / error / rejected` の 3 値で、人間がログをざっと読む用途では
分かりやすい。一方で `error` の粒度が粗く、運用上の重要度が異なる事象が同じ分類に入る。

- 本当に利用者影響がありそうな失敗: DNS 失敗・upstream 接続失敗・request/header 失敗
- CONNECT トンネル確立 (200 送信) 後の lifecycle event 寄りの終了: client reset / upstream
  reset / client abort

特に `status=200` まで到達し一定量を中継した後の peer reset が `outcome=error` /
`reason=relay_error` として強く見え、ダッシュボード・レポートの error 集計が「騒ぐべき失敗」
以外で膨らむ。ブラウザや HTTP/2 クライアントは idle 接続を RST で切ることが常態で、この
ノイズは構造的に発生する。

## 検討した選択肢

1. **`outcome="closed"` を追加** (分類再設計の議論で出た拡張案): トンネル確立後の peer
   reset/abort を `closed` + `reason=client_reset / upstream_reset / client_aborted` で表し、
   正常系として集計する。
2. **既存 outcome を維持し補助軸を追加** (`end_reason` / `detail` + `severity`): 互換性は
   最大だが、`outcome=error` のまま「実は騒がなくてよい」を消費側全員が `severity` で
   フィルタする規約になる。
3. **`outcome=ok` のまま `end_reason` を付ける**: 現行スキーマの不変条件
   「`outcome=ok ⟺ reason=null`」に反する情報 (reset で終わった) を ok に混ぜ、`ok` の
   意味が弱まる。

## 決定

**選択肢 1** を採用する (発案者による最終判断)。意味は次のとおり明確になる。

```text
ok       正常に完了 (両側 EOF / idle timeout / graceful shutdown を含む)
closed   CONNECT/relay は成立したが、peer の reset/abort で終了 (正常系として扱う)
error    CONNECT 確立前または proxy 処理としての失敗
rejected 意図して拒否
```

- `closed` は必ず `reason` に `client_reset` / `client_aborted` / `upstream_reset` の
  いずれかを持つ (型 `ClosedReason` で構造的に強制する)。
- 分類は中継 I/O の `io::ErrorKind` (`ConnectionReset` / `ConnectionAborted`) を発生源で
  直接判定する。reset/abort 以外の中継失敗 (write timeout 等) は従来どおり
  `error` / `relay_error`。
- **適用は CONNECT トンネル (200 送信後) のみ**。平文 HTTP (FR-P4) の応答中 reset は当面
  `relay_error` に残す (本プロキシの主トラフィックは CONNECT で、HTTP 側へ広げるのは
  実測でノイズが確認されてからで遅くない)。
- レポート / ダッシュボードでは `closed` を**正常系**として色分け・集計する
  (ダッシュボードのカウンタタイルは ok へ合算、レポートは ok と同系色の独立バケット)。
- `relay.closed` (debug event) には `end_reason` (`both_eof` / `idle_timeout` /
  `graceful_shutdown` / `client_reset` / `client_aborted` / `upstream_reset` / `error`)
  を併記し、接続ログより細かい終了理由の観測を event 側に持つ。

### スキーマ版は `v=1` を維持する

`closed` の追加 (と DNS エラー診断用の `dns_error_kind` 列の追加) は追加的変更として扱い、
`LOG_SCHEMA_VERSION` を上げない。viewer は untyped 正規化 (ADR-0006) で未知 outcome を
`unknown` バケットへ縮退表示し、行を破棄しない。版を上げると旧 viewer / 旧 report が
新スキーマ行を丸ごと `unknown_version` で読み飛ばし、縮退表示より実害が大きい。

## 各代替案を却下した理由

- **選択肢 2 (`severity` 補助軸)**: 既存 3 値の集計互換は保てるが、「error だが severity=info
  なので騒がない」という二段解釈を report / dashboard / トレイ / 将来の集計すべてに要求する。
  消費側が 1 箇所でも `severity` を見落とすとノイズが復活する。本プロジェクトは producer と
  viewer を同一リポジトリで同時に出荷しており (ADR-0006)、outcome の意味を正しく直す
  コストが低い今、意味の歪んだ互換レイヤーを恒久化する理由が弱い。
- **選択肢 3 (`ok` + `end_reason`)**: 「`ok` は reason を持たない」という現行の強い不変条件
  (`ConnLog::new` の assert) を壊すか、`end_reason` という第 2 の reason 軸を足すことになる。
  reset 終了を `ok` と数えるか迷う消費者が出る点も選択肢 2 と同根の曖昧さを残す。

## 結果

- `Outcome` に `Closed` が加わり 4 値になる。`ConnLog::new` の不変条件は
  「`ok ⟺ reason=null`」のまま、`closed` は専用コンストラクタ (`ConnFault::closed` /
  `ClosedReason`) で reset/abort 系 reason を必ず伴う。
- 既存ログ (v=1・3 値) と新ログは同一ファイルに混在してよい。旧 viewer では `closed` が
  `unknown` として表示される (行は失われない)。
- `relay_error` の件数は「本当に異常な中継失敗」に痩せ、ダッシュボード / レポートの error
  集計のノイズが減る。
- 平文 HTTP 側の reset 分類・`severity` 軸・per-connection の `dns_context_id` は
  導入しない。必要が実測で確認されたら本 ADR を改訂する。
