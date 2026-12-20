# 0012 — live_traffic listener をプロセス寿命化し orphan 回収機構を撤去する

- ステータス: 受理 (Accepted)
- 日付: 2026-08-04 (実装マージ) / 2026-08-05 (ADR 起票。事後レビューで ADR の欠落を検出)
- 決定者: wslproxy 開発チーム
- 関連: [ADR-0013](0013-drop-static-report-generation.md) (レポートの `/report` 一本化) / [ADR-0014](0014-remove-console-cli-binary.md) (CLI 撤去) /
  [ライブトラフィック仕様](../spec/live-traffic.md)

## コンテキストと課題

CLI 撤去の計画 ([ADR-0014](0014-remove-console-cli-binary.md)) はレポート配信を live_traffic の `/report` へ一本化する。ところが
listener は proxy の **epoch 寿命** (pause / bind 失敗で proxy と一緒に畳まれる) だったため、
一本化すると「Paused / Error のとき = 調子が悪くてログを見たいときにこそレポートが開けない」
という逆転が起きる。従来のトレイ report (status からパスを取り子プロセス生成) は Paused でも
Error でも動いていたので、一本化はこの性質を落とせない。

また epoch 寿命であることが原因で、orphan 回収機構 (`orphan_live_traffic` /
`drain_orphan_live_traffic` / epoch 開始時の `reset_for_epoch` によるポート競合対策) が必要に
なっていた。

## 検討した選択肢

1. **listener をプロセス寿命へ移し、orphan 機構を撤去する** (採用)
2. epoch 寿命を維持し、Paused / Error 用に別の閲覧経路 (トレイ report の status 経路) を残す
   — 一本化しない
3. epoch 寿命を維持したまま、Paused / Error でも臨時に listener を立てる特例を足す

## 決定

案 1。`Daemon` が `live_traffic_task` をプロセス寿命で保持し、`ensure_live_traffic` が
spawn_epoch のたびに「望ましい状態」(有効・ポート) と現状を突き合わせて、**設定変更と
bind 失敗後の再試行のときだけ**停止・再起動する。停止は daemon 終了時の
`stop_live_traffic` のみ。stop 信号は listener 専用の watch channel (send / sender drop の
両方を stop と同義に扱う)。実効接続ログパスは spawn 時固定をやめ、共有セルから
**要求ごとに現在値を解決**する (config 再読込での `log_dir` 変更に追従)。

`ConnTap` / `LiveTrafficCtx` (token・記憶ポート) は元からプロセス寿命であり、epoch に
紐付いていたのは serve task だけだったため、この変更は**追加の複雑さではなく引き算**になる
— orphan 回収機構は「listener が epoch 寿命であること」が存在理由だったので、原因ごと撤去
した。

## 却下した理由

- **案 2 (一本化しない)**: 配信経路が二本立てのまま残り、CLI 撤去の目的である
  「トレイ report の CLI 子プロセス依存の解消」が達成できない。保守面も二重のまま。
- **案 3 (臨時 listener の特例)**: Paused / Error 専用の起動・停止経路が増え、URL 不変性
  (FR-D6) も壊れる。orphan 機構も残る。状態機械の面を広げるだけで引き算にならない。

## 結果

- Paused / proxy `BindError` の間も `/report` が開ける (AC-D4)。URL は pause / restart を
  跨いで不変。
- SSE の意味論が変わった: pause 中も切断されず、フィードが静かになるだけ (従来は切断 →
  OFFLINE → 再接続)。beacon は SSE 接続性を示すため pause 中も LIVE のまま。UI 表示の
  改善が要るなら別途扱う。
- `orphan_live_traffic` / `drain_orphan_live_traffic` / `reset_for_epoch` は削除済み
  (src 内の参照 0 件)。
- 残課題: config 再読込**失敗**時 (`config = None`) のトレイ導線シグナルと listener 実態の
  乖離 — 事後レビューで検出し、listener 実態へのフォールバックで修正 (この ADR の決定自体は
  不変)。
