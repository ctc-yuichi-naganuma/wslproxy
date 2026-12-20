# 0005 — レポート viewer の時刻表示・集計を閲覧端末のローカル時刻へ変更

- ステータス: 受理 (Accepted)
- 日付: 2026-06-28
- 決定者: wslproxy 開発チーム
- 関連: [ADR-0004](0004-non-blocking-logging-pipeline.md) (結果でレポートの日付境界を UTC 統一) / [レポート仕様](../spec/report.md) FR-R / `templates/conn-report.html`

## コンテキストと課題

ADR-0004 で接続ログを RFC 3339 (UTC) 化したのに合わせ、レポート (FR-R) は viewer 集計
(日次/時間帯/曜日/ヒートマップ) と表示 (明細の時刻・generated) を **すべて UTC** に統一した
(viewer は `getUTC*`、Rust `--since`/`--until` と既定出力ファイル名は UTC 日)。狙いは DST・
端末 TZ 差を構造的に避けることで、ローカル TZ 集計は「要件化したら `--local` を後送りで追加」
とした。

運用で日本時間の利用者がレポートを開くと、明細の時刻も日次/時間帯の山も UTC 基準 (JST から
-9h) でずれて表示され、実際の利用時間帯と読み取れない。ローカル時刻表示が要件化した。

## 検討した選択肢

1. **viewer の表示・集計を一括でローカル化** (`getUTC*` → `get*`、`dayStartLocal`)。Rust 側
   (`--since`/`--until` の UTC 日境界・既定出力ファイル名) は据え置き。
2. **viewer の表示文字列だけローカル化し、集計バケットは UTC のまま**。
3. **viewer + Rust CLI 境界もローカル化** (`time` crate に `local-offset` を追加し、`--since`/
   `--until`・ファイル名もローカル日に)。
4. **UTC / ローカルのトグルを viewer に追加** (両対応)。

## 決定

**選択肢 1** を採用する。`templates/conn-report.html` (および同期する
`docs/samples/conn-report-sample.html`) の時刻計算を `getUTC*` から `get*` へ置換し、`dateKey`
/ `fmtTs` / 日付軸生成 (`dayStartLocal`) / `parse` の `hour`/`wd` / generated 表示をすべて
閲覧端末のローカル時刻にする。ログの保存値 (`timestamp` = RFC 3339 UTC、`timestamp_ms` =
UTC epoch ms) と Rust 側は変更しない。

## 各代替案を却下した理由

- **選択肢 2**: 明細が 09:00 と表示される行が 00:00 (UTC) の時間帯バケットに入るなど、表示と
  集計が食い違い読み手を誤らせる。一貫性が崩れる。
- **選択肢 3**: UTC 統一時に後送りした複雑性 (`local-offset` 取得・DST・テスト) を Rust に持ち込む。
  viewer のローカル化だけで利用者の主目的 (レポートをローカル時刻で読む) は満たせるため、今回の
  範囲外とした。`--since`/`--until` は CLI のフィルタ入力であり「レポート出力」ではないと整理する。
- **選択肢 4**: UTC 監査の用途を残せるが、トグル状態・テスト・UI を増やす。現要件は単純な
  ローカル表示で、両対応の必要が確認されていない。要件化すれば後続で追加できる。

## 結果

- viewer の集計軸・明細時刻・generated が閲覧端末のローカル時刻になる。ブラウザの `Date` が OS
  の tzdata で DST・端末 TZ を吸収するため、ローカル offset 計算を自前で持たない (UTC
  統一で避けようとした DST リスクは、ブラウザ実行では当てはまらない)。
- **ログ出力は UTC のまま不変**: `connections.jsonl` / `events.jsonl` の `timestamp` は RFC 3339
  (`Z`)、`report.rs` が埋める `timestamp_ms` も UTC epoch ms。監査・突合の基準値は UTC で一貫する。
- **viewer と Rust 側で TZ 基準が混在する**: `--since`/`--until` の日境界と既定出力ファイル名
  (`conn-report-YYYYMMDD.html`) は引き続き UTC 日。利用者の TZ が UTC から離れている場合、CLI で
  指定した日範囲と viewer 上の日表示が最大 1 日ずれうる。ローカル境界が要件化したら選択肢 3 を
  ADR で再検討する。
- ADR-0004 結果の「日付境界を UTC へ統一」は viewer 表示・集計について本 ADR で見直す (Rust 側の
  日境界は据え置き)。
