# ライブトラフィックと接続ログレポート

`live_traffic.rs` / `report.rs` / `templates/` / `build.rs` の設計。要件は [live-traffic.md](../spec/live-traffic.md) と [report.md](../spec/report.md)。

## サーバ

daemon 内の tokio task として動く手書きのミニ HTTP/SSE サーバ (依存追加なし)。ルートは `/live/*` と `/report/*` の対称な 5 本 ([ADR-0017](../adr/0017-symmetric-live-endpoint.md))。`GET /` は 404。画面は同梱テンプレート (vanilla JS + インライン CSS の自己完結 HTML、`include_str!`) で、集計と描画はクライアント JS が担う。

- `GET /live?token=`: `templates/live_traffic.html` を返して close。
- `GET /live/events?token=`: SSE。
- `GET /report?token=`: テンプレートだけ (`report::shell_html`) を返して close。
- `GET /report/data?token=`: データ部をアクセス時点で生成し、gzip で返して close。
- `GET /report/export?token=`: データ内蔵の自己完結 HTML (`report::build_html`) を `Content-Disposition: attachment` で返す。

### ライフサイクル (FR-D5/D6)

- `Daemon` が `LiveTrafficCtx` (起動時生成の 128bit hex token・記憶ポート・現 URL・実効接続ログパス・snapshot の共有値) をプロセス寿命で持つ。
- listener もプロセス寿命 ([ADR-0012](../adr/0012-live-traffic-process-lifetime.md))。`spawn_epoch` 内の `ensure_live_traffic` が望ましい状態 (`live_traffic` 有効・`live_traffic_port`) と現状を突き合わせ、初回に起動する。以後は設定が変わったときと、bind 失敗で task が終わっていたとき (restart が再試行になる) だけ停止・再起動し、状態のリセットもそこで行う。
- 変更が無ければ pause / restart / proxy の `BindError` を跨いで動き続け、URL も変わらない。調子が悪くてログを見たいときにこそ `/report` が生きている必要があるため。
- stop 信号は専用の `watch` channel (sender の drop も stop と同義)。畳むのは daemon 終了時の `stop_live_traffic` だけ。
- 再起動時は記憶ポートへ再 bind する。`live_traffic_port=0` は初回の実ポートを記憶し、塞がっていれば ephemeral へフォールバックする (FR-D6)。
- SSE は drain せず即 close する (クライアントが再接続して snapshot から復元)。pause 中も SSE は切らない。
- URL は `StatusResponse::live_traffic_url` (稼働中のみ `Some`) に載せ、トレイが取得してブラウザで開く。token を含むので人間向けの status テキストとログには出さない。
- 有効なのに listener が無い理由 (bind 失敗など) は `live_traffic_error` に出す。トレイが「無効 (未設定)」と誤案内しないため。起動成功でクリア。
- 既定 ON (`live_traffic = false` で無効)。loopback + token 必須なので露出はローカル閉域に限られる (FR-D1)。

### セキュリティ (FR-D8)

- bind は `127.0.0.1` のハードコード。
- 全ルート token 必須。不一致は本文なしの 403、比較は短絡しない。
- `Host` ヘッダを検査する (DNS rebinding 対策)。
- `Cache-Control: no-store` と最小の CSP (`connect-src 'self'` は SSE 用)。
- 認証前を含む同時接続数を `Semaphore` (`MAX_CONNECTIONS`) で制限する。accept 直後に permit を取り、上限なら即 close。Host / token 検査前の slow connection による枯渇を防ぐ。proxy とは別 listener なので `max_connections` は効かない。

### URL を開く経路の防御

[ADR-0010](../adr/0010-harden-live-traffic-url-open-path.md)。URL の出どころはプロセス内に閉じているが、防御は多層で残す。

- `open_url` は自前形式 `http://127.0.0.1:<port><path>?token=<hex32>` への厳格一致を要求する (`is_own_live_traffic_url`。prefix 一致は不可)。`<path>` は `/live` と `/report` の固定 allowlist。
- シェル (`cmd /c start`) を通さず、単一の非再解釈引数として `ShellExecuteW` (非 Windows は `xdg-open`) へ渡す。cmd メタ文字経由のコマンドインジェクションを二重に塞ぐ。
- レポート URL は `report_url` が live URL を厳格判定してから path だけ差し替えて作る。

### SSE

`ConnTap` ([modules.md](modules.md#taprs)) を購読して流す。

- `snapshot`: アクティブ接続一覧 `conns` (conn_id / ts_ms / client / dest / method / ua / src_process / bytes_up / bytes_down)。
- `Opened` / `Dest`: 小さな JSON。一覧の「接続中…」を host:port に更新する。
- `Finished`: 整形済みの接続ログ行を無加工で転送する。
- `Lagged`: 現在の `active` / `conns` を相乗りし、取りこぼした `Finished` で残った終了済み接続をクライアントが掃除できるようにする。
- `stats`: アクティブ接続があるときだけ 1 秒間隔で conn_id ごとの転送量の増分 (FR-D3)。
- 15 秒ごとの `: ping`。

クライアントは自前のバックオフ (上限 30s) で恒久的に再接続し、pause の長さに関わらず無操作で復帰する。連続 5 回失敗したらバナーだけ開き直しの案内に切り替える。

## レポートの生成 (report.rs)

- 入力は daemon の実効接続ログパス (status の FR-R7 と同じ)。`LiveTrafficCtx` の共有セル (sink の reconfigure ごとに更新) から要求ごとに解決する。listener がプロセス寿命なので spawn 時に固定しない。
- 生成は `spawn_blocking` に隔離して tokio ワーカーを塞がない (FR-R6 の例外条項)。同時生成は admission control で抑える。
- パス未確定 (stdout 縮退)・読込失敗・0 件は、理由を本文に載せた 503。要求単位の動作ログは出さない。
- ファイル書き出しとブラウザ起動は持たない。保存はブラウザのダウンロード機構の領分 ([ADR-0013](../adr/0013-drop-static-report-generation.md))。

関数の層:

- `build_parts_at`: 読込 → 集計 → meta の共通部。
- `build_wire`: `/report/data` の本文。1 行目 = meta JSON、以降 = 正規化 NDJSON を fast gzip。Base64 を挟まず `Content-Encoding: gzip` で返し、展開はブラウザ fetch に任せる。
- `build_data_at`: 内蔵用データ (default gzip + 自前 Base64)。`build_html_at` / `build_html` がテンプレートへ埋めて自己完結 HTML にする (エクスポート)。
- `shell_html`: テンプレートのみ。接続ログを読まない。

- `now_ms` を注入可能にし、期間解釈・meta の生成時刻・出力ファイル名が同じ時刻を共有する (UTC の日跨ぎでファイル名だけ別日付にならない)。ファイル名規約は `default_report_name` が単一定義で、`ReportHtml::filename` が attachment 名を運ぶ。
- `</` → `<\/` の退避 (`</script>` ブレイクアウト回避) は `<script>` へ埋める `build_html_at` 側だけに置き、`build_wire` には持ち込まない。
- `since` / `until` はデータ部とエクスポートの両方に適用できる。適用値は meta (`since_ms` / `until_ms`) に記録し、「期間」セルに出す (全期間と誤認させない)。

テンプレートとデータを分ける理由: 1 応答だとデータ生成 (大きなログでは数秒) の間 1 byte も返せず、ブラウザが遷移前の画面のまま固まって見える。分ければテンプレートがすぐ届き、最終レイアウトのままのプレースホルダで待てる。テンプレートは「データ枠が空ならサーバから取得」の分岐 1 つでエクスポート (データ内蔵) と両立する。

### ローテーション世代の横断 (FR-R9)

- active と同じディレクトリに現存する回転済み世代を、`logging::rotated_name` を共有して全列挙し (`collect_input_files` / `sibling_generation`)、まとめて集計する。active だけに絞る手段は持たない。
- 読めない世代は meta (`generations_unreadable` / `sources_read`) に載せる。
- 読込と回転の境界レースは 3 経路で扱う: (1) (conn_id, ts) で重複排除、(2) rename の窓の `NotFound` を `read_to_string_retry_notfound` でリトライし、なお欠ければ黙ってスキップ (誤警報回避)、(3) 読込後に再列挙し、シフトした上位世代を追加で読む (収束しなければ注記)。
- `scan_generations` は読込を逐次 (上の retry / 再走査 / 注入 seam を保つ)、parse + 正規化を `std::thread::scope` で世代並列にする。生成時間の大半が parse + 正規化のため。dedup と coerced の計上はファイル順の逐次 merge 段に置き、逐次実装と同じ結果を保つ。

## テンプレートのビルド時展開

[ADR-0016](../adr/0016-share-template-css-via-build-time-inline.md)。

- 共有 CSS (デザイントークン / `.vtabs` 画面切り替えタブ / フィルタチップ) と JS (`fmtBytes` / 検索ハイライトの走査 `hlRanges`) は `templates/shared/` に 1 箇所だけ置き、テンプレートは `<link rel="stylesheet" href="shared/*.css">` / `<script src="shared/*.js">` で参照する。
- `build.rs` がこれをインラインの `<style>` / `<script>` へ展開して `OUT_DIR` へ書き、`include_str!` は展開後を取り込む。配信・エクスポートする HTML は外部参照ゼロ (CSP、オフライン動作) で、リポジトリ上のテンプレートは `file://` で直接開いて目視できる。
- `templates/shared/` 外の参照や展開できない `<link>` / `<script src>` が残れば `build.rs` が panic する。共有 JS への `</script` 混入もチェックする (インライン化でブロックが途中で閉じる壊れ方は目視でしか気づけない)。
- 取り込む側でも `shared_css_is_inlined_and_no_external_refs_remain` で押さえる。

## 両画面に共通する設計

- デザイントークン (bg / panel / line / ink 階層 / brand / 信号色 / 転送方向 / method 色 / 検索ヒット `--hit`) は `tokens.css` の 1 箇所だけ。外観はライブトラフィックが基準。
- JS は色を持たず、SVG・凡例・ドメイン棒・ヒートマップの塗りは `getComputedStyle(document.documentElement)` でトークンを読む。JS にパレットを二重定義するとテーマ変更の漏れ点になるため。
- 画面切り替えタブ LIVE | REPORT は両画面のヘッダで表題の右の同じ位置に置く。現在画面のセグメントが点灯 (span + `aria-current`)、もう片方は token を引き継ぐ同一オリジンのリンク。
- タブは token があるとき (レポートは加えて `location.protocol` が http(s) のとき) だけ JS が href を組んで表示する。token 不在やエクスポート成果物 (`file://`) では 403 や不在になる死にリンクを出さないようタブごと隠す (AC-D6)。

## ライブトラフィック画面

### 操作

- 稼働ビーコン (LIVE / OFFLINE / PAUSED / SYNCING) のクリックで一時停止をトグルする (EventSource の close)。PAUSED を再クリックすると即 SYNCING を出して再接続 + snapshot 再同期し、成否で LIVE / OFFLINE。専用ボタンは持たない。
- CLEAR はフィード・累計・lagged バナー・ピークを初期化する。アクティブ一覧と接続数は現在状態なので保持する。

### 表示フィルター (FR-D4)

- Live Feed の見出し行の右端に、outcome トグルと dest / ua / reason / error のテキスト部分一致を置く。作用は Live Feed の表示だけ (累計・リング・転送量・アクティブ一覧は不変)。
- 見出し行に畳むのは、下の帯にすると左パネルが高さ合わせだけの空の帯を抱えるため。見出し行なら左右とも「見出し行 → 列見出し → リスト」の同じ構造になり、列見出しの罫が揃う。見出し行は折り返さず (罫がずれる)、幅不足はテキスト欄が縮んで吸収する。保持行数は見出しに出さず、リング上限は title に置く。
- リセットボタンは既定から外れたときだけテキスト欄の右に出る。塊の総幅を固定し伸縮担当をテキスト欄だけにして、トグル・欄の左端・塊の右端を動かさない。明け渡す量はレイアウトに計算させる (数値で持つと和文フォントのフォールバック差で環境依存になる)。
- 下段が 1 カラムになる幅では見出し行の折り返しを解禁し、フィルターを 2 行目へ全幅で出す。さらに狭く、テキスト欄が placeholder 全文を出せない幅では、テキスト欄 + リセットの箱ごと 2 行目へ送り、トグルの最小幅も外す。
  - 箱にまとめるのは、伸縮担当のテキスト欄が折り返し判定で幅 0 と見なされ、リセットだけが折り返して表が縦に跳ねるため。
  - これが無いとトグル帯 + 入力欄の下限だけでパネル幅を超え、リセット出現でページに横スクロールバーが出る (どこもクリップしない)。

一致箇所のハイライト:

- 絞り込むと表示行はすべて一致行なので、示すのは「行のどのフィールドのどこか」。一致箇所を `<mark>` で塗る。
- 塗るのは判定対象の 4 フィールドの値だけ (`buildFeedBody` が付ける `.hlt` が目印)。ラベル、meta 行の `src` (判定対象外)、欠落時の `-` (判定キー `dataset.search` に入らない) は塗らない。
- テキストノード + `<mark>` 要素で組み、`innerHTML` を使わない (dest / ua / error は外部由来)。原文は `textContent` から取り直す (二重保持が要らない)。
- 塗り直しは `applyRowFilter` に相乗りして表示行だけに行い、同じテキストで塗り済みの行は `dataset.hl` で飛ばす。
- `<mark>` の地を不透明にするのは流入フラッシュ (半透明) の上で見え方を動かさないため。左右 padding を同値の負 margin で相殺するのは dest の省略位置を動かさないため。

### レイアウト

- Live Feed とアクティブ一覧は 2 段行 (meta 行に ua / reason / error、一覧の 2 段目に受付時刻・method・ua・転送中バイト) で水平スクロールの肥大を避ける。
- 上段のアクティブ接続タイルは水位バーを持たず、接続数 / 送信速度 / 受信速度の 3 セルを他タイルと同じ「数字 + 補助ラベル『最大 …』」で揃える。
- 下段 2 パネルは中身なりに縦へ伸び、パネル内に縦スクロールを持たない (縦スクロールバーはドキュメントの 1 本だけ)。グリッドは stretch ではなく start (stretch だと一覧がフィードに合わせて伸び大きな空白が残る)。表が下限幅を割ったときの横スクロールだけパネル内に残す。

### 速度の算出

- 累計 (確定済み + 転送中) の増分を実測経過で割り、直近 3 秒の移動窓で均す。転送中バイトの合計は接続終了で減るので元にできない。転送が止まれば 3 秒でちょうど 0。
- 初回と受信の途切れ目 (snapshot 受信 = 再接続 / RESUME、および PAUSE) では基準を置き直すだけでスパイクを出さない。
- snapshot は空白を跨いでサーバの真値へ組み直すので累計が増える向きにも飛ぶ。「減ったら捨てる」では検出できないため、snapshot ハンドラの冒頭で無条件に基準を捨てる。PAUSE 時のリセットは RESUME の代わりにならない (snapshot を待つ間もサンプリングは回り、停止前の累計で基準が張り直される)。

### 描画コスト (FR-D4)

- イベント処理 (状態更新) と DOM 描画を分け、描画は最短 100ms 間隔のフラッシュにまとめる。可視タブでイベントごとの描画がフレーム予算を超え、SSE のバックログが積み上がる livelock を防ぐ (非表示タブ向けの rAF 回避・同期削除と対)。
- 高レート時はアニメーションを自動減衰させる。流入装飾と enter / leave フェードは件数ではなくバーストの持続で判定し、ページロード 1 回分程度の単発バーストでは省かない。持続はトラック (feed / enter / leave) ごとに判定し、開き波が対の閉じ波を抑制しない。無装飾挿入の回は掃き途中の流入フラッシュも畳み、最新でない行に強調を残さない。
- 定常状態の装飾コストも有界にする (非合成プロパティの連続補間はアイドル CPU を毎フレーム占有する)。バイトの明滅は表示文字列の変化時だけ再発火、流入フラッシュと明滅の減衰は `steps()` の段階補間、常時明滅のビーコンは点灯層への opacity クロスフェード (compositor 完結)。

### 行の区切り線

- `td` の `box-shadow: inset 0 -1px 0 var(--sep)` で描き、色は継承カスタムプロパティ `--sep` (`@property` で `<color>` 登録) で受ける。行のフラッシュのキーフレームが `--sep` を transparent → `--line2` へ動かす。
- 区切り線は地より明るい細線なので、フラッシュが載ると極性が反転して暗い線として浮き上がる。地の色と同じ歩調で戻せば、コントラストは静止時と同程度に収まる。
- `border` では不可: collapse された境界線の 1px は行の箱の外にあり、tbody の不透明な地色が覗くので、透明にしても暗い線が残る。`tr` の border は次レコードの tbody 地色に塗り潰されて静止時にも消える。`td` ごとのアニメーションは 1 レコード 7 本増える。継承プロパティ経由だけがアニメーションを増やさない。

## レポート画面

- 明細の検索ハイライトは `hl()` が原文を `<mark>` で分割したエスケープ済み HTML を返す。塗るのは `applyFilters` の判定対象の値と厳密に同じ範囲。プレースホルダ `—` と併記の括弧は塗らず、`dest` / `ua` の欠落値 `-` は正規化値として判定対象なので塗る (ライブとの唯一の差)。
- `button` 以外の押せる要素 (ソート可能な `th` / 宛先行 / 段階展開) は tabindex を持ち、`onActivate` が click と Enter / Space を束ねる。フィルタトグルは `aria-pressed` を `.on` と常に同期する (ライブの `.foc` と同じ)。
- innerHTML ごと作り直される要素 (`th` / 宛先行 / 段階展開) は、ハンドラ末尾で同じ要素へフォーカスを戻す。フォーカスが body に落ちて Tab をやり直す羽目にならないため。

### プレースホルダ

`/report/data` を待つ間、最終レイアウトのままのプレースホルダ (`#app.skel` + `.sk`) を描き、データ到着でレイアウトを跳ねさせない。動かすのは opacity だけ (合成で完結)。

- (a) KPI / 上位宛先 / メタは実物と同じ markup を並べ、CSS で文字だけ伏せる (独自のダミー markup では行の高さがずれる)。KPI の帯は要素の地ではなく絶対配置の `::after` で描く。地だと帯がカード幅いっぱいに伸び、カード幅が不揃いな `.kpis` の grid で帯の長さが揃わない。`::after` はレイアウトに関与しないので、高さは実物のまま、幅は行の種類ごとに固定できる。
- (b) チャート枠は件数に依らない固定高。
- (c) 量がデータ次第の上位宛先と明細は、プレースホルダを 1 行だけにして「上へ跳ねさせない」側に倒す。有効レコード 0 件はエラーなので実物は必ず 1 行以上ある。超える (overshoot) と下の内容が上へ吸い込まれ、見ている要素が動く。足りない分は下へ伸びるだけで、フォールドの下なので視界に入らない。
- メタはヘッダ右の固定高のメタ帯 `#hmeta` (ライブの Listen / State / Uptime と同じ位置・組版、EXPORT の左)。帯をヘッダ行で唯一の伸縮担当 (`flex:1` + `min-width:0`) にし、条件付きセル (世代 / generated / 期間 / skipped など) の増減を帯の中の横方向 (溢れは横スクロール) だけに閉じ込め、ヘッダの折り返しと縦寸法を動かさない。待機中は必ず出る source / records の 2 セルを伏せ字で置いて場所を予約する。
- 待機中は `#app` に `inert` + `aria-busy`、`#app` の外にある `#hmeta` には個別に `aria-hidden` を付け、伏せ字を実値として読ませない。ブランド・LIVE ナビ・EXPORT は待機中も操作できる。`pointer-events:none` ではマウスしか止まらず、Tab で触れた入力が (`wireFilters()` 前なので) `STATE` に反映されず表示と内部状態がずれる。解除は成功・失敗の両経路が通る `endSkeleton()` に集約する。
- 見た目が普通でも壊れていることに気づけない性質なので、構造 (reduced-motion の網羅 / プレースホルダ行数 / `inert` と `aria-hidden` の付け外し) を `report.rs` の単体テストで固定している。

`docs/samples/conn-report-sample.html` は展開後テンプレートとデータ 2 行だけが違うファイルで、`sample_matches_expanded_template` が確認する。目視確認とサンプルの追従は [testing.md](../development/testing.md#テンプレートの目視確認)。
