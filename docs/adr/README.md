# Architecture Decision Records (ADR)

このディレクトリは、本プロジェクトの**重要な設計判断とその経緯**を記録する。仕様の正
([`../spec/README.md`](../spec/README.md)) や実装構成の正 ([`../architecture/README.md`](../architecture/README.md)) からは要件・現状を読めるが、
「なぜその判断に至ったか」「どの代替案をどんな理由で却下したか」は ADR で追えるようにする。
特に、要件や機構を**撤去 (descope) した場合**、仕様から該当記述は消えるため、背景を残す
受け皿として ADR を使う。

## 書式 (MADR ベース)

各 ADR は 1 ファイル 1 決定。先頭に番号付きタイトル、続けてメタ情報 (ステータス / 日付 /
決定者 / 関連 (ADR・仕様へのリンク)) を置き、以下のセクションで構成する:

- **コンテキストと課題** — 何を解決しようとしたか。
- **検討した選択肢** — 比較した案。
- **決定** — 採用した案。
- **(各代替案を) 却下した理由** — なぜ他案を採らなかったか。
- **結果** — 採用による影響・残課題。

ステータスは `提案中 (Proposed)` / `受理 (Accepted)` / `非推奨 (Deprecated)` /
`置換 (Superseded by NNNN)` のいずれか。

## 採番

`NNNN-kebab-case-title.md` (4 桁ゼロ詰め連番、`0001` から)。一度採番した ADR は削除せず、
撤回時はステータスを更新して履歴を残す。

## 一覧

- [0001 — 自動更新機構 (self-update) の撤去](0001-remove-self-update.md)
- [0002 — ログ出力先を `log_dir` 1 キーに統一し、ファイル名を固定](0002-log-dir-single-key-fixed-filenames.md)
- [0003 — サイズログローテーションを既定で有効化](0003-enable-size-log-rotation-by-default.md)
- [0004 — 非ブロッキングロギングパイプライン (writer スレッド分離) の採用](0004-non-blocking-logging-pipeline.md)
- [0005 — レポート viewer の時刻表示・集計を閲覧端末のローカル時刻へ変更](0005-report-viewer-local-time.md)
- [0006 — レポート正規化を untyped に留め viewer を JSON スキーマの権威とする](0006-report-record-untyped-normalization.md)
- [0007 — ログ診断 surface / drop カウンタ系の構造的簡素化](0007-simplify-logging-diagnostics-surface.md)
- [0008 — 明示操作エラーダイアログ (②) を不採用とし AC-40 無音方針を維持](0008-descope-explicit-operation-error-dialog.md)
- [0009 — CONNECT トンネル確立後の peer reset/abort を `outcome="closed"` で分類する](0009-closed-outcome-for-peer-reset.md)
- [0010 — ライブトラフィック URL のブラウザ起動経路を厳格検証 + 非シェル化で堅牢化する](0010-harden-live-traffic-url-open-path.md)
- [0011 — 宛先候補の試行順序を IPv4 固定先頭の family インターリーブにする](0011-ipv4-first-candidate-order.md)
- [0012 — live_traffic listener をプロセス寿命化し orphan 回収機構を撤去する](0012-live-traffic-process-lifetime.md)
- [0013 — レポートの静的生成を撤去し `/report` へ一本化する (ライブ / レポートの境目定義を含む)](0013-drop-static-report-generation.md)
- [0014 — console CLI バイナリ `wslproxyctl.exe` を撤去し 1 バイナリ構成にする](0014-remove-console-cli-binary.md)
- [0015 — 制御 IPC (named pipe) を撤去し、二重起動の提示を 2nd プロセス自身へ移す](0015-remove-control-ipc.md)
- [0016 — 2 画面共有の CSS を部品ファイル化し、ビルド時インライン展開で 1 箇所に持つ](0016-share-template-css-via-build-time-inline.md)
- [0017 — ライブトラフィックを `/live` へ移し、ルート `/` を別名も残さず廃止する](0017-symmetric-live-endpoint.md)
