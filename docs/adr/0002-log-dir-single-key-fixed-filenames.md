# 2. ログ出力先を `log_dir` 1 キーに統一し、ファイル名を固定する

- ステータス: 受理 (Accepted)
- 日付: 2026-06-27
- 決定者: wslproxy 開発チーム
- 関連: [ADR-0003](0003-enable-size-log-rotation-by-default.md) (サイズローテーション) / [ログ仕様](../spec/logging.md) / [設定仕様](../spec/configuration.md)

## コンテキストと課題

ログ出力先の指定が 3 キーに分散していた。後方互換キー `log_path` (単一・接続/動作ログ混在)
が `conn_log_path` / `event_log_path` 未指定時の既定 sink を兼ね、解決順は「各 path 指定 →
`log_path` → 層既定」(`src/config.rs` resolve / `src/logging.rs`)。

このプロダクトは**未リリース**で守るべき互換が無い。にもかかわらず、ログ出力先を**フルパスで
2 つ (conn / event) 指定させる**設計は過剰で、利用者に不要な判断を強いていた:

- 2 つのファイルをどこに置くか・名前をどうするか。
- 互いの回転世代名 (サイズローテーション) と衝突しないか。

実際、後方互換 `log_path` は serde フィールド・フォールバック解決・provenance 行・status 補完・
docs・署名除外ロジックといった負債を抱え、回転世代名衝突を検出するための専用検査
(`check_rotation_path_collision`) と、別名綴り (`x.jsonl` と `./x.jsonl`・symlink) を同一実体と
判定して 1 sink を共有する `canonicalize` ベースの最適化まで必要としていた。この共有最適化は
hard link alias を取り逃す穴も残していた (コードレビューで判明)。

## 検討した選択肢

1. **`log_dir` (出力先フォルダ) 1 キーに統一し、ファイル名を固定する** (採用)。
   - 利用者はフォルダだけ指定。配下に `connections.jsonl` / `events.jsonl` を分離出力。
2. **conn/event のフルパスを 2 つ指定する設計を維持** (現状維持)。
3. **`log_path` を deprecated として残置**しつつ `log_dir` を追加する。

## 決定

**選択肢 1 を採用する。** ログ出力先の指定を「出力先フォルダ」`log_dir` 1 つに統一し、ファイル名は
**固定** (接続ログ `connections.jsonl` / 動作ログ `events.jsonl`) とする。利用者は変更できない。

- `log_path` / `conn_log_path` / `event_log_path` の 3 キーを**完全削除**する (deprecated 残置でない)。
- 層既定: foreground `run` 未指定=stdout (観測性・スモーク前提を維持) / background `start`
  未指定=`%APPDATA%\wslproxy`。
- 相対 `log_dir` は**設定ファイルのあるディレクトリ基準**で絶対化する (config-file-first)。
  設定ファイル不在の相対指定は基準が無いため起動失敗 (fail-closed)。
- フォルダ→(conn, event) フルパス導出は `logging::effective_log_paths(log_dir, RunMode)` に集約し、
  foreground `make_logger` と background daemon 初期化の両方から呼ぶ (別実装に分岐させない)。
- 固定 2 名は別 stem の独立 FileSink で個別に回転する。same-file 共有最適化と
  `check_rotation_path_collision` は撤去し、代わりに**ログ出力先が symlink / hard link
  (リンク数 > 1) の場合は起動失敗**にする (「ログは regular file のみ」契約)。これにより
  conn==event 同一実体・回転世代名衝突・別名 alias を構造的に排除する。
- 起動条件 signature は `log_dir` を実体ベースで正規化 (未指定→background 実効値、canonicalize、
  失敗時は末尾 separator 除去 + Windows case 正規化) してから畳む。未指定 `start` と
  `--log-dir %APPDATA%\wslproxy` 明示、末尾 `\` 差・大小文字差・相対/絶対差を同一視し、同一実体を
  競合と誤判定しない。

## 却下した理由

- **選択肢 2 (フルパス 2 指定維持)**: 利用者に不要な判断 (配置・命名・回転世代名衝突回避) を強い、
  衝突検査・実体一致共有といった実装負債を温存する。未リリースで互換を守る理由が無い。
- **選択肢 3 (`log_path` deprecated 残置)**: serde フィールド・フォールバック解決・provenance・
  status 補完・署名除外の負債をそのまま残す。未リリースのため deprecated 期間を設ける必要が無く、
  完全削除のほうが解決順とコードが単純になる。

## 結果

- 設定キーは `log_dir` 1 本。旧 3 キーを含む config.toml は `deny_unknown_fields` で未知キーとして
  **起動失敗**する (未リリースのため許容・意図どおり)。
- `status` の設定パラメータ表には `log_dir` 行のみが出る。conn/event の実効フルパスは summary 欄
  (`StatusResponse.conn_log_path` / `event_log_path`) で表示する (IPC の conn=10 / event=11 wire
  フィールドは実効欄供給のため維持)。
- 実効 disk 上限は 2 ファイルがそれぞれ独立に (`log_max_files`+1) 世代を持つ (ファイル単位)。
- `FileSink::open` の symlink 解決分岐と `report` の世代探索 symlink 解決分岐は、alias 拒否により
  active が symlink になり得なくなったため実質 dead だが、対の契約として残置する (片方だけ簡略化
  しない)。
- 旧 `proxy.log` 既定を前提にしていた早期診断 (GUI `early_log` / tray notice / `spawn_and_wait`
  案内) と `report` の既定入力は、それぞれ `events.jsonl` / `connections.jsonl` を指すように更新した。
