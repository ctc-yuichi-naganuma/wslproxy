# 0007 — ログ診断 surface / drop カウンタ系の構造的簡素化

- ステータス: 受理 (Accepted)
- 日付: 2026-06-29
- 決定者: wslproxy 開発チーム
- 関連: [ADR-0004](0004-non-blocking-logging-pipeline.md) (非ブロッキングロギング) / [ログ仕様](../spec/logging.md) FR-L7/FR-L8 /
  [常駐アプリ仕様](../spec/resident-app.md) FR-A13 / [モジュール責務](../architecture/modules.md) `logging.rs`

## コンテキストと課題

ADR-0004 (非ブロッキングロギング) で導入した劣化計上が、ユーザの観測面に対して過剰に精緻だった。
ユーザが見るのはトレイ「ログ異常 N 件」の単一値 (および `status` の数行) なのに、内部は:

- drop を **5 系統** (`conn/event_enqueue_dropped` / `*_enqueue_dropped_reconfiguring` /
  `event_dropped_always_on`) に分けて計上し、さらに `reconfigure_stop_timeout` / `reconfigure_failures` /
  `emergency_writes` / `emergency_write_failures` / `*_writer_stopped` を持っていた。
- `surface_diag` が劣化を **event ログへ能動通知**するため、再入ガード (`surfacing`) + RAII /
  間引き (`DIAG_THROTTLE`) / retry marker (`*_failures_surfaced`) / conn→event・event→emergency の
  ルーティング、という小さな状態機械を抱えていた。これは本番ではほぼ到達不能でありながら、それを pin する
  テスト群 (`conn_write_failed_diag_is_throttled` (flaky) / `..._retried_after_transient_drop` /
  `surface_diag_reentrancy_terminates_and_counts` 等) を必要としていた。

ADR-0004 の実装に対するマルチエージェントレビューは「重大バグ無し・過剰精緻」と結論し、複数巡の追加レビューも
同方向 (件数は「事象」だけ・件数と状態を混ぜない・wire に二重の正を持たない・surface は撤去) を示した。
本 ADR は**挙動互換でない構造的簡素化**を確定する (ADR-0004 の実装から切り出し)。

## 検討した選択肢

1. **件数 2 本 + 停止状態 + last_error へ集約 + surface_diag 完全削除** (採用)。
2. **surface_diag を one-shot 化** (案A: `AtomicBool` + reset 規則で 1 回だけ通知)。
3. **drop を種別ビットマスクで 1 フィールドに畳む**。
4. **wire は reserved=0 を温存して幅を変えない** (案III': 死にフィールドを残す)。
5. **合算 `degraded_total` を wire に持つ** / **`affected` (sink 内訳) を wire/status に持つ**。
6. **`LogHealthSnapshot` 新型で投影** / **`DegradeCounters` を LogManager 直下に集約**。

## 決定

**選択肢 1** を採用する。

- **件数は 2 本に集約**: `degraded_write` (通常 sink の物理 write 失敗) / `degraded_drop`
  (どこにも永続化されなかった行)。**保持は per-sink (`SinkStats`) のまま** (writer/enqueue hot path から
  到達できる所有権)、wire/status へは `stats()` 単一読取点で **2 sink 合算した 2 本だけ**出す。
  合算 `degraded_total` は **wire に載せず受信側で計算**する (二重の正を避ける)。
- **停止は状態**: `stopped_sinks: AtomicU8` (bit0=conn, bit1=event) を current state として set/**clear**
  する。件数に混ぜない。既存 `writer_stopped(bool)` の set/clear を sink-bit へ 1:1 写像し、復旧
  (起動成功 / 成功 reconfigure / clean drain) で clear する。
- **sink 手掛かりは last_error + stopped_sinks**: 過去の sink 内訳累積 `affected` は**不採用**。
  write 失敗の sink は `*_last_error`、現在停止の sink は `stopped_sinks` が担う。過去に復旧した drop の
  sink 内訳は **descope** (`queue_len` gauge は現在値で過去 drop には使えない)。
- **emergency**: `emergency.writes`/`failures` atomic を**削除**し `Emergency::write -> bool` のみ残す。
  全 emergency 書込を `write_emergency_or_drop` helper に集約し、救済**失敗** (file 失敗 / stdout 不可視 /
  symlink・hardlink 拒否) 時のみ event sink の `drop` +1。救済**成功**はノーカウント (行は emergency に残る)。
- **surface_diag 完全削除**: event ログへの劣化能動通知をゼロにする。劣化の正は status counter +
  tray + `*_last_error`。`logging.rotation_disabled` の always-on 通知だけは `conn()`/`event()` の
  呼び出し位置へ**直書き 2 行で退避** (関数化しない: conn→event always-on / event→emergency の非対称を
  保つが共有ロジックがゼロのため)。
- **status と tray signal は新型を作らず既存 `stats()` を単一読取点**として両方が読む
  (`LogHealthSnapshot` 新型は不採用)。これで `status()` の二重 load・`publish_status` の別呼びを解消。
- **wire 詰め替え (破壊変更 `feat!:`)**: 全フィールドを確定し幅 **35→24**。`STATUS_WIRE_FIELDS=24` 定数で
  **完全一致拒否** (`parts.len() != 24`)。前方互換 (余剰末尾許容) を意図的に捨て、旧35↔新24 を両方向で弾く。
- marker / throttle / retry / 再入ガード / `set_state_for_test` (裸 store) / `event()` の `bool` 戻り値を撤去。
- 引き渡しは **2 PR** (docs 先行 → 実装)。実装は**縦スライス** (`LogStats→StatusResponse→IPC→表示→tests`) を
  直列に順送りする (契約が密なファイル群を並列編集しない)。

> **更新 (実装レビュー反映)**: 上記 2 点の「実装方針」は後続レビューで覆した (決定の骨子=能動通知ゼロ /
> `stats()` 単一読取点は不変)。① `logging.rotation_disabled` の event 経路は「関数化しない」を撤回し
> `drain_event_rotation_notice` へ切り出して `event()` の全 return 経路より前で drain する
> (level=off ＋ always-on のみの窓で通知が stranded する退行を塞ぐため)。② 「新型を作らず」は撤回し、生 bit
> の magic literal を消費側へ漏らさない `StoppedSinks` newtype と、`&Daemon` 非依存で単体検証可能にする
> 純関数 `LogStats::tray_signals` を導入した (`stats()` は引き続き単一読取点)。現状の正は [モジュール責務](../architecture/modules.md)。

> **更新 (status の JSON 化)**: 「wire 詰め替え (幅 35→24・`STATUS_WIRE_FIELDS=24` の完全一致拒否)」のタブ区切り
> wire 機構は後に撤去し、versioned 1 行 JSON (`StatusEnvelope` の `schema` フィールド +
> serde derive) へ置換した。決定の骨子 (新旧混在をサイレント誤読させず明示的に弾く / 前方互換の余剰末尾
> 許容を持たない、は「未知フィールドの許容」とは別で、フィールド数 index 結合をやめたことで論点自体が消滅)
> は不変で、混在検出はフィールド数の完全一致拒否から decode 失敗 / `schema` 不一致の
> `ClientError::SchemaMismatch` (stop → start の復旧手順を明示) へ引き継がれた。件数 2 本 + 停止状態 +
> last_error への集約 (本 ADR の主決定) は不変。なお制御 IPC 自体も後に [ADR-0015](0015-remove-control-ipc.md) で撤去した。

## 各代替案を却下した理由

- **案A (one-shot 維持)**: `AtomicBool` + reset 規則 + `event_log_level=off` 判定 + 到達非保証の明文化が
  残り、「畳む」が中途半端。新規状態 0・新規テスト 0 にならない。
- **種別ビットマスク**: 件数が見えず非直感的。ユーザ向けは累積「事象」件数で十分。
- **wire reserved=0 温存 (案III')**: 死にフィールドが残り簡素化が中途半端。幅不変の素朴案は新旧混在で
  サイレント誤読 (新 CLI が旧 daemon の余剰応答を下限チェックで受理) を招くため不可。
- **`degraded_total` を wire に持つ**: 合算と内訳の二重の正。受信側計算で代替できる。
- **`affected` を wire/status に持つ**: 現在状態でなく価値限定。tray にも出さない。last_error +
  stopped_sinks で write 失敗 sink / 現在停止 sink は分かる。
- **`LogHealthSnapshot` 新型で投影**: 独立 atomic を読むだけの型新設は「畳む」対象に逆行。既存 `stats()`
  単一読取点で代替。
- **`DegradeCounters` を LogManager 直下集約**: writer/hot path は `LogManager` 非参照のため到達不能。
  per-sink 保持 + 読み取り時合算で配線新設ゼロにできる。
- **単一 PR 一括 / 実装の 3 並列**: 仕様先行規約に反し、契約が密なファイル群の並列編集は壊れやすい。

## 結果

- per-kind 件数内訳 (conn/event 別・reconfiguring 別) を喪失。
- **過去に発生し復旧した drop の sink 内訳が事後特定不能** (last_error は write 失敗のみ・stopped/queue
  gauge は現在のみ・`affected` を持たない)。件数 `degraded_drop` は累積し無音化はしない。
- event ログ内の劣化時系列証跡を喪失 (last_error は直近のみ・件数は累積)。emergency 救済成功件数を喪失
  (emergency ファイル存在が証跡)。
- wire 破壊のため**両 bin 同時リリース必須**。運用者は `stop → 両 bin 差し替え → start → status` の順で更新する。
- 可観測性は `degraded_write`/`degraded_drop` (件数) + `*_last_error` (write 失敗 sink) + `stopped_sinks`
  (現在停止) + tray で担保する (`queue_len` gauge は現在の詰まり具合の補助で過去 drop には使えない)。
  「可観測性後退なし」とは**言わない**: 上記 descope を仕様に明記する。
- flaky test `conn_write_failed_diag_is_throttled` は対応する本番複雑度ごと消える。
- KEEP (撤去しない安全機構): FileSink `file.is_some()` ガード / `RotationPolicy` NonZero 不変 / queue gauge
  Release-Acquire 対 / `drop_enqueued` の gauge rollback 対 / stop timeout 残量→drop 計上 / `Reason`
  taxonomy / emergency の symlink・hardlink 拒否 / `from_u8(99)` fail-safe / `logging.rotation_disabled` と
  致命診断の always-on 通知。
