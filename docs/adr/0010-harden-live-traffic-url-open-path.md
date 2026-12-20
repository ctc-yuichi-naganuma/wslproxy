# 0010 — ライブトラフィック URL のブラウザ起動経路を厳格検証 + 非シェル化で堅牢化する

- ステータス: 受理 (Accepted)
- 日付: 2026-07-17
- 決定者: wslproxy 開発チーム
- 関連: [ライブトラフィック仕様](../spec/live-traffic.md) FR-D7・FR-D8 / `src/live_traffic.rs` `open_url` /
  `src/ipc.rs` `send_request` (制御 IPC は後に [ADR-0015](0015-remove-control-ipc.md) で撤去)

## コンテキストと課題

制御 IPC クライアント (`ipc::send_request`) は名前付きパイプ `\\.\pipe\wslproxy-{SID}` を
開くだけで、接続先パイプサーバの正体 (プロセス SID / integrity level) を検証しない。SID は
秘密でなく、名前付きパイプ名前空間はマシン全体・`FILE_FLAG_FIRST_PIPE_INSTANCE` は先取り側が
勝つため、正規 daemon が未稼働の窓 (初回起動前・クラッシュ後・OS 起動直後の自動起動前) では
攻撃プロセスがパイプを先に squat できる。

このとき STATUS 応答の `live_traffic_url` (任意文字列) が攻撃者制御になる。旧 `open_url`
(`src/live_traffic.rs`) は `http://127.0.0.1:` の **prefix 一致のみ**を検証して URL を
`cmd /c start "" <url>` へ渡していた。Rust の Windows 引数クオートは `&` `|` `^` をクオート
せず、`cmd.exe /c` がこれらをコマンド区切りとして再解釈するため、
`http://127.0.0.1:1/x&calc.exe&` のような URL で被害者権限・integrity level での
コマンド実行 (同一ユーザー Low→Medium の昇格、または別ローカルユーザーのセッションでの
コード実行) が成立していた。

サーバ**側**の認可 (パイプ名の SID スコープ + 保護 DACL) は正しく実装されており、別ユーザーが
直接 STOP/RESTART を発行することはできない。根本原因はあくまで**クライアントが未認証の
パイプサーバを信頼**し、その応答由来文字列をシェルへ渡す点にある。

## 検討した選択肢

1. **`open_url` を厳格検証 + 非シェル化する (クライアント側の出力経路を塞ぐ)**: URL を自前
   生成形式 `http://127.0.0.1:<port>/?token=<hex32>` へ末尾まで厳格一致させ、かつ起動を
   `ShellExecuteW` (URL を単一の非再解釈引数として渡す) に変える。具体的な RCE 経路
   (URL→シェル) を二重に閉じる。
2. **IPC クライアントでパイプサーバを認証する (入力経路の根本を塞ぐ)**: 接続後に
   `GetNamedPipeServerProcessId` でサーバ PID を取得し、そのトークン SID が同一ユーザー
   (かつ integrity level が client 以上) であることを確認してから応答を信頼する。`live-traffic`
   以外も含む制御プレーン全体の squatting を塞げる。
3. **現状維持 (prefix チェックのみ)**: 却下。RCE が成立する。

## 決定

**選択肢 1 を実装し、選択肢 2 は多層防御の残タスクとして記録する** (発案者の推奨は「いずれか、
両方が望ましい」)。`open_url` を次のとおり変更する:

- **①厳格検証** (`is_own_live_traffic_url`): `http://127.0.0.1:<port>/?token=<hex32>` へ
  末尾まで一致するときだけ受理する。port は 1〜5 桁 10 進で u16 に収まる値、token は
  `generate_token` と同形の小文字 hex ちょうど 32 桁。prefix 一致では不可。これだけで
  cmd メタ文字は受理形式の文字集合 (`[0-9]` / `[0-9a-f]` / 固定リテラル) に存在せず通らない。
- **②非シェル化**: Windows は `cmd /c start` をやめ `ShellExecuteW(NULL, "open", url, …)` で
  URL を単一の非再解釈引数として渡す。非 Windows は従来どおり `xdg-open`。②により、
  仮に①の検証にバグが入っても `cmd.exe` のメタ文字再解釈経路自体が存在しない。

## 各代替案を却下した理由

- **選択肢 2 のみ (認証だけ・出力経路は据え置き)**: 制御プレーン全体を守れる正攻法だが、
  `send_request` はすべての CLI コマンドが通るコア経路で、Windows 固有の PID→トークン→SID /
  integrity 照合を足すのは変更面積・回帰リスクが大きい。今回識別された唯一の悪用可能な帰結
  (URL→シェルでのコード実行) は選択肢 1 が確実かつ低リスクに閉じるため、まず 1 を出荷する。
- **現状維持**: RCE が残るため論外。

## 結果

- `open_url` は自前生成 URL 以外を拒否し、Windows でもシェルを経由しなくなった。named-pipe squatting +
  `cmd /c start` による具体的な RCE 経路は閉塞。`report::open_in_browser` の `cmd /c start` は URL 源が信頼できる
  `--output` (canonicalize 済み) で untrusted IPC 入力から到達しないため本 ADR の対象外
  (据え置き)。
- `is_own_live_traffic_url` にコマンドインジェクション・別ホスト・port/token 形式不正を弾く
  単体テストを追加 (プラットフォーム非依存)。
- **残タスク (多層防御)**: 選択肢 2 (IPC クライアントによるパイプサーバ認証) は未実装。
  squatting サーバは STATUS 以外でも偽応答を返せる (STOP/RESTART の偽成功表示など) が、
  コード実行に至る帰結は本 ADR で閉じた。制御プレーン全体の squatting 耐性が必要になった
  時点で選択肢 2 を別 issue で扱う。
