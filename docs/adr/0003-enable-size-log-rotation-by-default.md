# 3. サイズログローテーションを既定で有効にする

- ステータス: 受理 (Accepted)。ただし既定値は後日改訂 (下記注記)。
- 日付: 2026-06-27
- 決定者: wslproxy 開発チーム
- 関連: [ADR-0002](0002-log-dir-single-key-fixed-filenames.md) (ログ出力先の固定ファイル化) / [ログ仕様](../spec/logging.md) / [設定仕様](../spec/configuration.md)

> **注記 (2026-06-29):** 本 ADR の「`size` を既定で有効化する」決定は維持する。一方、既定の閾値・世代数は
> その後 **5MiB / 2 世代** へ縮小した (2 ファイル合計の上限を ~120MiB から ~30MiB へ下げる)。本文中の
> `10MiB / 5 世代` は決定当時の値であり、現行の正は [ログ仕様](../spec/logging.md) / `config.example.toml` / `src/config.rs`。

## コンテキストと課題

接続ログ (`connections.jsonl`) と動作ログ (`events.jsonl`) のサイズローテーションを実装した。
当初の既定は `log_rotation = "off"` で、設定を省略した場合は従来どおり active file へ append し続ける
挙動だった。

一方、このアプリはバックグラウンドで 24/7 常駐する前提があり、設定を省略した利用者ほどログが
無制限に伸びる。ログ出力先の既定は `%APPDATA%\wslproxy` で、放置するとユーザープロファイルの
disk を埋める。先行の変更でローテーション失敗時の append 継続・回転停止診断・未 open 時の再回転抑止を
固めたため、ローテーション自体を既定有効にしてもログ欠落や世代破壊のリスクは許容できる水準になった。

## 検討した選択肢

1. **`log_rotation = "size"` を既定にし、10MiB / 5 世代で回転する** (採用)。
2. **既定 `off` のまま、`config.example.toml` だけ `size` を推奨する**。
3. **既定 `size` だが閾値を 50MiB にする**。

## 決定

**選択肢 1 を採用する。** `log_rotation` / `log_max_size_mb` / `log_max_files` をすべて省略した場合でも、
`size` / `10` MiB / `5` 世代として扱う。明示的に従来の append-only に戻したい場合だけ
`log_rotation = "off"` を書く。

`log_max_size_mb` と `log_max_files` は `off` 時にも validation する。`0`、byte 換算 overflow、
過大な世代数 (`MAX_LOG_MAX_FILES` 超過) は引き続き起動失敗にする。

## 却下した理由

- **選択肢 2 (既定 off 維持)**: 設定ファイルを触らない利用者が最も危険な unbounded append になる。
  24/7 常駐アプリとしては、ログを保持しつつ disk 使用量を bounded にするほうを安全側の既定とする。
- **選択肢 3 (50MiB 既定)**: 接続ログと動作ログがそれぞれ active + 5 世代を持つため、2 ファイル合計では
  最大でおおむね 600MiB になる。個人端末の `%APPDATA%` 配下に置く既定としては大きすぎる。
  10MiB / 5 世代なら 2 ファイル合計でおおむね 120MiB に収まり、通常の診断に十分な履歴を残せる。

## 結果

- 設定ファイルなし、または `log_rotation` 省略時でもサイズローテーションが有効になる。
- 既存利用者が従来の append-only を期待する場合は `log_rotation = "off"` を明示する必要がある。
- 既存 daemon は rotation キーを起動条件署名に含めないため、本変更を含むバイナリへ更新しても即時再起動は要求されず、次回 restart / start 時に新既定を反映する。
- `config.example.toml`、仕様、`src/config.rs` の既定値は `size` / `10` MiB / `5` 世代で揃える。
- `CHANGELOG.md` は git-cliff 生成物なので手では編集しない。リリースノートへは、この変更を取り込む
  squash commit / PR title を `feat!:` にするか、本文へ `BREAKING CHANGE: log_rotation の既定が off から
  size (10MiB / 5 世代) に変わる。従来挙動は log_rotation = "off" を明示。` を入れて反映する。
