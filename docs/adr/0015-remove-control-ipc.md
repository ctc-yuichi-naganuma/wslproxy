# 0015 — 制御 IPC (named pipe) を撤去し、二重起動の提示を 2nd プロセス自身へ移す

- ステータス: 受理 (Accepted)
- 日付: 2026-08-06
- 決定者: wslproxy 開発チーム
- 関連: [ADR-0014](0014-remove-console-cli-binary.md) (console CLI 撤去, 前提) / [ADR-0010](0010-harden-live-traffic-url-open-path.md) (パイプ squatting 対策) /
  [常駐アプリ仕様](../spec/resident-app.md) FR-A7・FR-A8・AC-36

## コンテキストと課題

制御 IPC (`src/ipc.rs`, 906 行) は **CLI 制御フロントのためのサーバ**だった。CLI 撤去
(ADR-0014) で**外部クライアントが 0 になり**、残った実用途は「二重起動した自プロセスが
既存インスタンスへ送る `NOTIFY-DUPLICATE`」の 1 つだけになった。

到達経路が無くなったものを棚卸しすると、次のとおり:

| 対象 | 状態 |
|---|---|
| IPC 要求 `START` / `PAUSE` / `RESTART` / `STOP` / `STATUS` | ハンドラは健在だが送る側が存在しない |
| `StatusEnvelope` / `STATUS_SCHEMA_VERSION` / `ClientReply::Status` | 読む外部プロセスが無い |
| `ClientError::SchemaMismatch` の復旧案内 | 新旧 bin 混在が構造的に起きなくなり到達しない |
| **`Config::signature()` と `src/config/signature.rs` (484 行)** | 唯一の消費者が `handle_start` の起動条件差分判定。トレイは常に `Start { signature: "", bare: true }` を送るため**分岐に入らない** |

一方、`NOTIFY-DUPLICATE` 1 本を残すために **1st 側にも機構が広がっていた**:
`Command::NotifyDuplicate` → `handle_notify_duplicate` (ログ + カウンタ加算) →
`Daemon.dup_signal` (`Arc<AtomicU32>` を `gui.rs` から `tray::spawn` まで配線) →
トレイが `dup_seen` / `dup_notice_until` / `DUP_NOTICE_HOLD` をポーリングしてツールチップへ
縮退表示、と **7 ファイル**にまたがる。

AC-36 を読み直すと、二重起動の要件は 2 段になっている。

- **必須**: 「終了する側が終了理由を既定ログパスへ**必ず** 1 行残す」— これは `early_log` が
  担っており **IPC とは無関係**
- **best-effort**: 「加えて既存インスタンスがトレイ通知で提示する」

つまり **IPC が担っていたのは best-effort の側だけ**だった。

## 検討した選択肢

1. **IPC ごと撤去し、二重起動の提示を 2nd プロセス自身のダイアログへ移す** (採用)
2. **`NOTIFY-DUPLICATE` 専用へ縮退する** — named pipe サーバは残し、制御 verb・
   `StatusEnvelope`・起動条件差分判定を削る
3. **現状維持** — 将来 GUI 側に機械可読 endpoint を足すときの土台として温存する

## 決定

案 1。

- `src/ipc.rs` を削除する。`src/config/signature.rs` と `Command::Start` の
  `signature` / `bare`、`handle_start` の差分エラー分岐、`Daemon::signature()` も併せて削除する。
- `Command::NotifyDuplicate` / `handle_notify_duplicate` / `dup_signal` の配線 /
  トレイ側の dup notice 機構を削除する。
- **二重起動は 2nd プロセスが自分で提示する**: `instance::acquire()` が `AlreadyRunning` を
  返したら、既定ログへ 1 行残したうえで (AC-36 の必須要件・従来どおり)、
  `tray::show_text_dialog` (直前の変更で追加。ブランドアイコン付き `TaskDialog`、comctl32 v6
  不在は `MessageBox` へ縮退) で「既に起動している」ことを提示してから終了する。
- `ipc::current_user_sid()` は **IPC 固有ではない** (`instance.rs` が単一インスタンス mutex の
  名前に使う) ため、`instance.rs` へ移す。

### なぜ提示を 2nd 側へ移すのが素直か

現状は「ダブルクリックしたのに何も起きない → トレイのツールチップを見に行けば書いてある」で、
**気づかれない可能性が高い**。操作した本人のフォアグラウンドに出すほうが届く。直前の変更で
`--help` / `--version` / 引数エラーを「無音で終わらせない」方向へ舵を切った直後でもあり、
一貫する。

## 却下した理由

- **案 2 (縮退)**: 通知 1 本のために **named pipe サーバ + SID 入り名 + protected DACL +
  accept の無限リトライ + 1st 側の 7 ファイル分の配線**を維持し続ける構図で、引き算になり
  きらない。ADR-0012 で orphan 回収機構を「存在理由 (listener の epoch 寿命) ごと撤去」した
  判断と同じ形が使える — ここでの存在理由は「外部クライアントがいること」で、それは既に無い。
- **案 3 (現状維持)**: 将来の機械可読 endpoint は、ADR-0013 / ADR-0014 の復旧方針
  (「CLI を戻さず GUI 側へ足す」) に従えば **live_traffic の同一オリジン endpoint** として
  作るのが自然で、そちらには既に token ゲートと admission control がある。named pipe を
  土台として温存する理由にならない。

## セキュリティ上の位置づけ (FR-A8)

FR-A8 は「制御要求を同一ユーザーのローカル IPC に限定し、他ユーザーやリモートホストから
操作できないようにする」だった。**IPC ごと無くなることで、この要件は「制御要求を受け付ける
プロセス外の口が存在しない」という、より強い形で満たされる。**

副次的に、セキュリティ監査とレビューで挙がっていた次の 3 点が**機構ごと消える**:

- **パイプの事前 squatting**: daemon 起動前に攻撃者が
  `\\.\pipe\wslproxy-<victimSID>` を先取りする経路。クライアント側の server 同一性検証
  (`GetNamedPipeServerProcessId` → SID 比較) を足す対策が未着手だったが、**口ごと消える**。
- **DACL が SYSTEM に `GENERIC_ALL` を付与**: サービス連携時の管理を想定した ACE。
  サービス概念は撤去済みで根拠を失っていた。
- **accept の無限リトライに上限が無い**: リトライ対象そのものが無くなる。

**残る**のは既知の不具合 (`build_and_spawn` が pending oneshot を take せず上書きする) — 呼び出し側が
CLI からトレイへ変わっただけで経路は生きている。本 ADR の対象外。

## 撤去で失われるもの (受容する)

- **1st 側インスタンスは二重起動を知らなくなる** — `daemon.duplicate` の event ログと
  トレイのツールチップ提示が無くなる。終了した側のログ 1 行 (AC-36 の必須要件) は残るため、
  「いつ二重起動が起きたか」は追跡できる。
- **プロセス外から状態を観測する手段が完全に無くなる** — `status --json` は ADR-0014 で
  既に撤去済み。状態はトレイの「状態」から確認する。
- **起動条件の差分検出 (FR-A2)** — `--config` を変えて起動し直しても既存インスタンスへは
  反映されない、という**挙動自体は不変**。差分を検出して「違う」と伝える機構が無くなる
  (もともと到達していなかった)。

## 結果

- `src/ipc.rs` (906 行) と `src/config/signature.rs` (484 行) が消え、二重起動通知の 1st 側
  配線 (7 ファイル) も消える。プロセス外の制御・観測の口はゼロになる。
- 二重起動時、操作した本人のフォアグラウンドにダイアログが出る (UX 変更)。
  AC-36 / FR-A7 と利用者向けのダブルクリック起動手順 ([利用者ガイド](../user-guide/README.txt)) を改訂した。
- `current_user_sid()` は `instance.rs` へ移動 (単一インスタンス mutex 名の用途は不変)。
- 動作ログから `ipc.server_started` / `ipc.server_failed` / `ipc.command` / `daemon.duplicate`
  が消える。always-on 致命診断の一覧 (FR-A12) からも `ipc.server_failed` を外した。
