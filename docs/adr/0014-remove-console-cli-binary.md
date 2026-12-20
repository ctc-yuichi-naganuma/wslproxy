# 0014 — console CLI バイナリ `wslproxyctl.exe` を撤去し 1 バイナリ構成にする

- ステータス: 受理 (Accepted)
- 日付: 2026-08-06
- 決定者: wslproxy 開発チーム
- 関連: [ADR-0013](0013-drop-static-report-generation.md) (レポート静的生成の撤去) / [ADR-0015](0015-remove-control-ipc.md) (制御 IPC の撤去) /
  [常駐アプリ仕様](../spec/resident-app.md)

## コンテキストと課題

実行ファイルは GUI 常駐バイナリ `wslproxy.exe` と console CLI バイナリ `wslproxyctl.exe` の
2 つに分かれていた (FR-A14)。この分割は **Windows サービス化を検討していた時期の名残**で、
サービス関連のコマンドを撤去した後も CLI を別の実行ファイルとして配布していた。

- 日常操作はトレイで完結し、GUI 本体はログオン時の自動起動とダブルクリックに対応する。
- 実行ファイルを分けると、ビルド後の配置、配布、CI、ドキュメントの保守が複雑になる。

撤去のブロッカーは 2 つあったが、いずれも解消済み:

| ブロッカー | 解消 |
|---|---|
| トレイ「接続ログレポート」が `wslproxyctl.exe report` を子プロセス起動していた | [ADR-0013](0013-drop-static-report-generation.md) で `/report` へ一本化。GUI は実行時に CLI を必要としない |
| スモークの全 assert が `wslproxyctl run` (フォアグラウンド + stdout JSONL) に載っていた | 検証専用 runner `examples/smoke-run.rs` へ付け替え済み (配布物外) |

## 検討した選択肢

1. **CLI バイナリを撤去し 1 バイナリ (`wslproxy.exe`) にする** (採用)
2. **CLI を維持する** — 2 bin 構成のまま、ドキュメントと配布物も現状維持
3. **検証専用 bin を配布物へ残す** — `run` 相当だけを持つ最小 CLI を同梱し続ける
4. **CLI を `status --json` 専用へ縮退させる** — 機械可読 status の出口だけ残す

## 決定

案 1。

- `src/bin/ctl.rs` を削除し、`Cargo.toml` の `[[bin]] wslproxyctl` を外す。
  **`src/cli.rs` は `RunArgs` だけを残す** — GUI バイナリが `RunArgs::try_parse()` で
  `--config` / `--port` 等の起動時上書きを受けるため (FR-C3)。`clap` 依存もこのため残る。
- サブコマンド `run` / `start` / `pause` / `restart` / `stop` / `status` /
  `enable-startup` / `disable-startup` / `startup-status` / `live-traffic` を撤去する。
  状態遷移そのもの (`app` の制御経路) は不変で、**入口がトレイだけになる**。
- **IPC (`src/ipc.rs`) は現状維持**。外部クライアントは消えるが、二重起動通知
  (`NOTIFY-DUPLICATE`) が残るため、`NOTIFY-DUPLICATE` 専用への縮退と SID 入り pipe 名 +
  protected DACL (FR-A8) の扱いは別途判断する (本 ADR のスコープ外。結論は [ADR-0015](0015-remove-control-ipc.md))。
- 検証は `examples/smoke-run.rs` (`cargo build --release --example smoke-run`) が担う。
  **配布物には含めない** — 開発 / CI 専用。

### 副次: `daemon.started` の `launch` フィールドを落とす

`launch` は「`wslproxyctl start` 経由の spawn (`launch="start"`) か、それ以外
(`launch="direct"`) か」を環境変数マーカー `WSLPROXY_LAUNCH` で区別するものだった
(FR-L8 / AC-46)。マーカーを設定する唯一の場所が `wslproxyctl start` だったため、
**撤去後は常に `direct` になり情報量がゼロ**になる。定数と分岐ごと落とし、起動方法の
判断材料は `parent` (親プロセス名・best-effort) に一本化する。

`launch` はもともと「ダブルクリック」と「HKCU Run」を区別していない (どちらも `direct`)
ので、区別能力の損失はない。

## 却下した理由

- **案 2 (CLI 維持)** — 配布と開発の両方で 2 つの実行ファイルの版を揃える必要がある。
- **案 3 (検証専用 bin を配布)**: 実質「CLI の一部を名前を変えて残す」ことになり、配布物に
  「利用者が使ってはいけない実行ファイル」が並ぶ。検証は開発 / CI でしか要らないので、
  `examples/` に置けば配布物を汚さずに同じ価値が得られる (スモーク導線の付け替えで実証済み)。
- **案 4 (`status --json` 専用へ縮退)**: 状態取得だけのためにバイナリ・IPC 外部クライアント・配布物・ドキュメントの
  一式を残すことになる。将来必要になったら **GUI 本体の API**
  (例: live_traffic の同一オリジン endpoint) として足すほうが、既にある token ゲートと
  admission control に載る。

## 撤去で失われるもの (受容する)

| 失われるもの | 代替 |
|---|---|
| `run` — フォアグラウンド実行 + stdout への JSONL | **代替なし**。GUI は `windows_subsystem = "windows"` で stdout を構造的に持たない。事前検証は「常駐起動 → トレイの状態 → `events.jsonl` / `connections.jsonl` を読む」に変わる ([利用者ガイド](../user-guide/README.txt))。開発 / CI は `examples/smoke-run.rs` |
| `status --json` — 機械可読 status | **代替なし** |
| `enable-startup --config <path>` — 無人での自動起動登録 | **代替なし**。トレイのトグルは対話操作で、焼き込む `--config` は常駐プロセスの起動時引数になる |
| `start` / `pause` / `restart` / `stop` / `status` / `live-traffic` | トレイの同名項目 (状態遷移・graceful shutdown は同一経路) |
| `disable-startup` / `startup-status` | トレイの `ログオン時に自動起動` トグル + `自動起動のパスを更新` + ツールチップ診断 |

**復旧方針**: 撤去後に機能不足が出た場合は、**CLI を戻すのではなく GUI 本体 (トレイ /
ライブトラフィック画面) へ機能を足す** (ADR-0013 と同じ方針)。検討中の `doctor` /
`setup-wsl` も GUI 前提へ再設計する。

## 配布への影響

現行 zip を展開済みのフォルダへ新 zip を**上書き展開すると、古い `wslproxyctl.exe` が
フォルダに残る**。ADR-0013 で GUI の実行時依存が切れているため**残っていても無害** (トレイは
もう子プロセスを起動しない) だが、古い exe から `stop` / `start` を打つと IPC 経由で
現行 daemon を操作できてしまい、混乱の元になる。

→ **リリースノートに「旧 `wslproxyctl.exe` を削除する」を明記する**、または展開先フォルダ
ごと入れ替える手順を案内する ([リリース手順](../development/releasing.md))。

## 結果

- `cargo build --release` が生成する実行ファイルは `wslproxy.exe` の 1 つだけ。
  配布 zip も 1 exe + `config.example.toml` + README 構成になる。
- 「ビルド後に 2 つの exe をコピーしないと動かない」開発時の手順が消える。
- [常駐アプリ仕様](../spec/resident-app.md) の FR-A2〜A6 / A8 / A11 / A13 は「CLI サブコマンド」ではなく**操作**として書き直し、
  入口をトレイに一本化した。FR-A6 (`run`) と FR-A14/A15 の 2 bin 規定は撤去。
- IPC の外部クライアントは 0 になった。`NOTIFY-DUPLICATE` 専用への縮退は別途判断する ([ADR-0015](0015-remove-control-ipc.md) で IPC ごと撤去)。
