================================================================================
 wslproxy - WSL の通信を、Windows 経由に
================================================================================
@@RELEASE_HEADER@@
WSL2 のインターネット向け通信を Windows プロセス経由にして、Netskope に通すための
Windows 常駐フォワードプロキシです。接続元 IP を Netskope の IP に制限している宛先へ、
WSL からアクセスできるようにするのが主目的です。

WSL 内のプログラムは http_proxy / https_proxy をこのプロキシに向けるだけで、外向き
通信が Windows のユーザープロセスのソケットとして出ていき、Netskope のステアリング
対象に載ります。

    WSL 内のプログラム
      │  http(s)_proxy = <モード別の入口>:3128
      ▼
    wslproxy (Windows 常駐プロセス)
      │  connect()
      ▼
    Netskope (捕捉・ステアリング)
      │
      ▼
    インターネット

  - 設定は基本不要。多くの環境では何も設定せず、wslproxy.exe をダブルクリックして
    WSL 側で http_proxy を向けるだけで動きます (既定 network_mode=auto)。
  - TLS は終端しません。HTTPS は HTTP CONNECT トンネルとして双方向中継するだけで、
    ログに残るのは宛先 host:port と要求 User-Agent (ua) の粒度までです。
  - 誰でも使える公開プロキシにはしません。接続元 CIDR / loopback フィルタ・宛先
    ポート制限・内部宛先拒否を多層で強制します。

  ※ このプロキシが扱うのは proxy 対応のプログラム (curl, git, apt, 各言語の HTTP
     クライアント等) の HTTP/HTTPS と、SOCKS5 の CONNECT です。生 TCP/UDP や
     QUIC/HTTP/3 を直接張る通信は対象外です (詳細は「13. 制限事項」)。


はじめての方へ (まずここだけ)
--------------------------------------------------------------------------------
細かい設定は読み飛ばして構いません。次の 3 ステップだけで使い始められます。

    1.  zip を展開し、出てきたフォルダを好きな場所に置く (例: C:\Tools\wslproxy)
    2.  wslproxy.exe をダブルクリックする (初回は SmartScreen が出ます → 下記参照)
    3.  WSL 側で http_proxy をこのプロキシに向ける

手順の詳細は「3. 最短セットアップ」にあります。自動起動の設定や設定ファイルの変更も
そこで説明します。


目次
--------------------------------------------------------------------------------
  1. 動作要件
  2. zip に入っているもの
  3. 最短セットアップ (推奨・GUI 操作だけ)
  4. 設定を変えたいとき (config.toml)
  5. 動作モード (auto / mirrored / nat)
  6. タスクトレイの操作
  7. コマンドラインで指定できること
  8. WSL 側の設定
  9. Netskope CA を WSL に登録
 10. ファイアウォール (NAT のみ)
 11. 動作確認
 12. トラブルシューティング
 13. 制限事項 / 既知の制約
 14. アンインストール
 15. もっと詳しく / 問い合わせ先


1. 動作要件
================================================================================
  - OS         : Windows 10 / 11 (64bit)。ログイン GUI セッションで使います
  - WSL        : WSL2 (NAT / Mirrored いずれも可)。Mirrored は Windows 11 22H2 以降
                 かつ WSL 側の対応が必要です。
  - ランタイム : 追加不要。配布バイナリは単体で動作します (.NET / VC++ 再頒布可能
                 パッケージ等のインストールは不要)。
  - 権限       : 通常はユーザー権限のみ。NAT モードでファイアウォール規則を足すとき
                 (「10」) だけ管理者権限が必要です。


2. zip に入っているもの
================================================================================
zip を展開すると wslproxy-<version> フォルダが 1 つ出てきます。中身は次のとおりです。
このフォルダをそのまま運用フォルダ (例 C:\Tools\wslproxy\) として使えます。

    wslproxy-<version>\
      wslproxy.exe          ← 本体。これをダブルクリックして使う (常駐 + トレイ)
      config.example.toml     設定の見本。変えたいときだけ config.toml にして使う
      README.txt              このファイル
      LICENSE-MIT             ライセンス (MIT)
      LICENSE-APACHE          ライセンス (Apache-2.0)
      THIRD-PARTY-LICENSES.txt  wslproxy.exe に組み込んだ依存ライブラリのライセンス表記

実行ファイルは wslproxy.exe の 1 つだけです。開始 / 一時停止 / 再起動 / 終了 / 状態確認 /
自動起動の登録は、すべてタスクトレイのメニューから行います (6 章)。


3. 最短セットアップ (推奨・GUI 操作だけ)
================================================================================
ターミナルを使わず、ダブルクリックだけで使い始める手順です。

ステップ 1 — 置く
--------------------------------------------------------------------------------
zip を展開し、出てきた wslproxy-<version> フォルダを好きな場所に置きます
(例: C:\Tools\wslproxy)。wslproxy.exe と config.example.toml は同じフォルダに
揃えておいてください。

ステップ 2 — 起動する (初回は SmartScreen が出ます)
--------------------------------------------------------------------------------
wslproxy.exe をダブルクリックします。タスクトレイにアイコンが出れば起動成功です。
設定ファイルが無くても既定 (network_mode = "auto") で動きます。コンソール
ウィンドウは出ません。

  ▼ 初回起動で「Windows によって PC が保護されました」(SmartScreen) が出たら
    コード署名していないアプリのため、初回だけこの警告が出ます。マルウェアではありません。
    次のいずれかで起動できます。

      ・その場で起動する: ダイアログの「詳細情報」をクリック → 「実行」ボタン。
      ・警告を出さずに展開する (おすすめ): 展開する前に zip ファイルを右クリック →
        「プロパティ」→ 全般タブ下部の「許可する」(ブロックの解除) にチェック → OK →
        それから展開する。中の wslproxy.exe に「他コンピューター由来」マークが付かず、
        ダブルクリックでも警告が出ません (zip 1 回の操作で中身すべてに効きます)。
      ・展開後に解除する: すでに展開してしまった場合は wslproxy.exe を右クリック →
        「プロパティ」→ 全般タブ下部の「許可する」にチェック → OK。

    ※ これは各ファイルの「他コンピューター由来」マーク (Mark of the Web) を外す操作です。
       新しい版の zip を展開し直すと再びマークが付くので、その都度解除してください。
    ※「許可する」の項目が無ければ、そのファイルは既にブロック解除済みです。

  ※ 既に起動しているときにもう一度ダブルクリックすると、「既に起動済み」の
     ダイアログが出て、新しい方は終了します (二重には起動しません)。

ステップ 3 — ログオン時に自動で起動させたい場合
--------------------------------------------------------------------------------
PC にログオンするたびに自動で立ち上げたいときは、タスクトレイのアイコンを右クリックし、
メニューの「ログオン時に自動起動」にチェックを入れます。これだけで登録完了です。
やめたいときは同じ項目のチェックを外します。

  ※ 現在の設定 (config.toml を使っている場合はそれ) のまま次回ログオン時に起動する
     登録です。ログインユーザー単位の登録で、管理者権限は不要です。

ステップ 4 — WSL 側でプロキシを向ける
--------------------------------------------------------------------------------
WSL 内のシェルで、外向き通信をこのプロキシに向けます (Mirrored の例。NAT の場合や
~/.bashrc への恒久設定は「8」を参照)。

    export http_proxy=http://127.0.0.1:3128
    export https_proxy=$http_proxy
    export HTTP_PROXY=$http_proxy
    export HTTPS_PROXY=$https_proxy
    export no_proxy=localhost,127.0.0.1,::1
    export NO_PROXY=$no_proxy
    curl -v https://example.com   # 成功し、Netskope のログ/ポリシーに現れること

以上で完了です。HTTPS で証明書エラーが出る場合は「9. Netskope CA を WSL に登録」を、
NAT モードの場合は「10. ファイアウォール」も確認してください。常用する前に
「11. 動作確認」で Netskope に載っていることを確かめておくと安心です。


4. 設定を変えたいとき (config.toml)
================================================================================
多くの環境では設定不要です。ポートを変える、NAT を固定する、ログの出力先を指定する、
といった調整が必要なときだけ設定ファイルを用意します。

手順はかんたんです。

    1.  同梱の config.example.toml をコピーし、ファイル名を config.toml に変える
        (wslproxy.exe と同じフォルダに置く)
    2.  config.toml をテキストエディタで開き、必要な項目だけ書き換える
    3.  トレイの「再起動」で設定を反映する

全項目の説明と既定値は config.example.toml のコメントにあります。よく調整するのは次の
あたりです (実際の値・詳細は config.example.toml を参照):

    network_mode                 auto (既定) / mirrored / nat
    port                         待受ポート (既定 3128)
    listen_addr / allow_cidr     network_mode = "nat" 明示時のみ必須 (WSL サブネットに合わせる)
    allow_dest_ports             許可する宛先ポート (既定 [80, 443]、空不可)
    reject_private_destinations  内部/特殊用途レンジ宛てを拒否 (既定 true)
    allow_private_dest_cidrs / _hosts  例外的に許可する内部宛先
    log_dir                      ログ出力先フォルダ (未指定なら %APPDATA%\wslproxy)
    wslconfig_path               auto 判定に使う .wslconfig (WSL を使うユーザーが別のとき)

設定ファイルの探索順 (CLI 引数 > config.toml > 既定値):

  1. wslproxy.exe と同じフォルダの config.toml  ← ふつうはここ
  2. %APPDATA%\wslproxy\config.toml
  3. %ProgramData%\wslproxy\config.toml

  ※ 設定を変えたら必ず再起動:
     起動中のプロキシに後から設定を渡しても自動では反映されません。config.toml を
     編集したらトレイの「再起動」で読み直してください。

  ※ 書き間違いに注意:
     config.toml に知らない項目名 (例: allow_cidr を allow_cidrs と書いた) があると、
     黙って無視せずエラーになります。トレイが「エラー」になったら「状態」で理由を
     確認してください。

  ※ ログに残る情報の粒度:
     HTTPS は CONNECT トンネルのため、記録するのは宛先 host:port と要求 User-Agent
     (ua) のみです。URL クエリ・その他のヘッダ・Authorization / Cookie・ボディ・
     TLS payload は記録しません。

  ※ ログの場所:
     log_dir の下に connections.jsonl (接続ログ。1 接続 1 行) と events.jsonl
     (動作ログ) の 2 つが出ます。既定では 5 MiB ごとに回転し、古い 2 世代
     (connections.1.jsonl, connections.2.jsonl) まで残します。


5. 動作モード (auto / mirrored / nat)
================================================================================
通常は既定の auto のままで構いません。auto は .wslconfig を見て NAT / Mirrored を
自動判定します。固定したいときだけ network_mode を明示します。

  [auto] (既定・おすすめ)
    WSL からの入口 : モードにより自動
    判定           : .wslconfig の networkingMode で NAT / Mirrored を判定
    迷ったらこれ。何も書かなければ auto。

  [mirrored]
    WSL からの入口 : http://127.0.0.1:3128
    Windows 側 bind: 127.0.0.1 (loopback のみ許可)
    設定が最小で済む。WSL と同一ホストの loopback で完結。

  [nat]
    WSL からの入口 : http://<WSL NAT GW IP>:3128
    Windows 側 bind: vEthernet(WSL) の IP (WSL サブネットを許可)
    listen_addr / allow_cidr の明示が必須。ファイアウォール許可も必要 (「10」)。

auto の判定ルール:
  - networkingMode = mirrored → Mirrored (127.0.0.1 に bind)
  - networkingMode = nat / 記述なし / ファイル不在 → NAT (vEthernet(WSL) アダプタ
    から listen_addr / allow_cidr を算出)
  - NAT 判定だが vEthernet(WSL) がまだ無い (ログオン直後で WSL 未起動など)
    → 失敗せずアダプタ出現まで待機 (トレイ / 状態に「vEthernet 出現待ち」)。
      WSL を起動してアダプタができると自動で待ち受けを始めます。
  - .wslconfig が読めない、networkingMode の値が不明、vEthernet(WSL) が複数ある
    → エラーになります (理由はトレイの「状態」とログに出ます)。

  ※ 参照する .wslconfig は、wslproxy を動かしているユーザーの
     %USERPROFILE%\.wslconfig です。WSL を使うユーザーが別の場合は、config.toml の
     wslconfig_path (または --wslconfig-path) で場所を指定してください。
  ※ auto は検出した vEthernet(WSL) の実 IP を優先し、固定 listen_addr は採用しません。
     アドレスを固定したいとき、または Mirrored 確定運用 (まれに NAT と誤読して待機に
     入るのを避けたい) では network_mode を明示してください。
  ※ auto は .wslconfig の書き換えにも追従します。ただし WSL 側のネットワークは
     wsl --shutdown で WSL を再起動するまで変わりません。「.wslconfig を書き換える →
     wsl --shutdown → WSL を起動」をセットで行ってください。Mirrored から NAT へ
     変えた直後は、vEthernet(WSL) ができるまで 127.0.0.1 のまま動き続け、トレイに
     「実行中 (切替待ち: …)」と出ます。アダプタができた時点で自動で切り替わります。
  ※ Mirrored は .wslconfig に書いてあっても環境によっては有効にならないことが
     あります。WSL から 127.0.0.1:3128 に届くことを「11」で確かめてください。


6. タスクトレイの操作
================================================================================
常駐中はタスクトレイにアイコンが出ます。右クリックメニューから状態確認や開始/停止が
でき、ふだんの操作はここだけで完結します。

  項目                操作内容                                  有効になる条件
  ------------------  ----------------------------------------  ----------------------
  状態                現在の状態と設定の採用値を表示           常時
  ライブトラフィック  今の通信相手をブラウザでリアルタイム表示  既定で有効 (無効化可)
  接続ログレポート    接続ログの HTML 分析レポートをブラウザ表示  既定で有効 (無効化可)
  開始                一時停止 / エラーからプロキシを再開       一時停止中・エラー時
  一時停止            待ち受けを一時停止                        実行中・待機中
  再起動              設定を再読み込みして待ち受けを作り直す    実行中・一時停止中ほか
  ログオン時に自動起動 ログオン時の自動起動を登録 / 解除         常時 (チェックで切替)
  バージョン情報      ビルド版数などを表示                      常時
  終了                常駐プロセスを終了                        常時

アイコン / ツールチップで 実行中 / 待機中 / 一時停止中 / 再起動中 / エラー /
終了処理中 を判別できます。

  - 待機中        : auto で vEthernet(WSL) の出現を待っている状態 (エラーではない)。
  - 実行中 (切替待ち: …) : 動き続けたまま、.wslconfig の変更による切り替えを
                    待っている状態。アイコンのバッジが緑と水色の 2 色になります。
  - 「一時停止」は待ち受けを止めるだけで常駐は残ります。再開は「開始」です。
  - 「ライブトラフィック」「接続ログレポート」は既定ブラウザで開きます。
    config.toml に live_traffic = false を書くと「ライブトラフィック」はメニューから
    消え、「接続ログレポート」も開けなくなります (クリックすると理由が出ます)。
    レポートのページにある EXPORT ボタンで、ネットワークが無い別の PC でも開ける
    1 ファイルの HTML として保存できます。
    保存した HTML には接続先、接続元、プロセス名、ログのフルパスなどが含まれます。
    不具合報告の際は、実ログ、レポート、トークン付き URL をそのまま公開せず、
    再現に必要な部分だけを取り出し、個人名や内部の接続先を架空の値に置き換えてください。

状態ダイアログ
--------------------------------------------------------------------------------
「状態」をクリックすると、まず状態の要約と実際に使っているネットワーク設定が
表示されます。ダイアログ内の「全パラメータを表示」で、各設定の採用値と由来まで
広げられます。

    常駐プロセス: 起動中
      状態        : 実行中
      listen      : 127.0.0.1:3128
      接続数      : 2
      設定ファイル: C:\Tools\wslproxy\config.toml
      起動時上書き: なし
      直近エラー  : -
    実効ネットワーク (実行時):
      network_mode : Mirrored
      listen_addr  : 127.0.0.1
      allow_cidr   : 127.0.0.0/8
    設定パラメータ (由来: 設定=config / 既定=ビルトイン / CLI=コマンドライン /
                    自動検出=auto実行時 / 補正=不正値を有効値へ):
      network_mode                : auto                  [既定]
      listen_addr                 : (auto: 実行時に決定)  [自動検出]
      port                        : 3128                  [既定]
      ...

  - auto のとき listen_addr などは「(auto: 実行時に決定)」と表示されます。実際の値は
    「実効ネットワーク」の欄で確認してください。
  - [補正] は、不正な値が書かれていたので有効な値に直して使った項目です。
  - ログの書き込みに失敗したときだけ、要約に次のような行が加わります。トレイにも
    「ログ劣化 累積N件」「ログ停止あり」と出ます (プロキシ自体は動き続けます)。
    ディスクの空きや log_dir の書き込み権限を確認してください。

        ログ劣化(累積): 3 件 (write=2 drop=1)
        ログ停止      : conn 停止 (恒久 degraded)
        ログ直近err  : conn: Access is denied. (os error 5)

  - 「監査ログ未保存 (stdout 縮退)」と出た場合は、ログをファイルに書けていません。
    log_dir を書き込めるフォルダに設定して「再起動」してください。


7. コマンドラインで指定できること
================================================================================
制御用のサブコマンドはありません。開始 / 一時停止 / 再起動 / 終了 / 状態確認 /
自動起動の登録 / ライブトラフィック / 接続ログレポートは、すべてタスクトレイの
メニューから行います (6 章)。

コマンドラインで受け付けるのは「起動するときの設定の上書き」だけです
(優先順位: コマンドライン > config.toml > 既定値)。

    # 設定ファイルを指定して常駐起動する
    C:\Tools\wslproxy\wslproxy.exe --config C:\Tools\wslproxy\config.toml

    # ポートやモードだけをその場で変えて起動する
    C:\Tools\wslproxy\wslproxy.exe --port 8080 --network-mode mirrored

指定できるもの:

  --config <path>            設定ファイル (config.toml) のパス
  --port <n>                 listen ポート (既定 3128)
  --listen-addr <ip>         listen アドレス (auto/NAT では検出値が優先)
  --network-mode <mode>      auto | mirrored | nat
  --allow-cidr <cidr>        接続を許可する送信元 CIDR
  --log-dir <path>           ログ出力先フォルダ
  --event-log-level <level>  動作ログの粒度 (off | info | debug)
  --wslconfig-path <path>    auto 判定に使う .wslconfig のパス

  ※ --help を付けて起動すると、この一覧をダイアログで表示します (常駐はしません)。
     --version はバージョンをダイアログで表示します。

  ※ 既に常駐しているときに別の設定で起動し直しても、その指定は動いている方へは
     反映されません (二重起動しないよう新しい方が終了します)。設定を変えるときは
     config.toml を編集してトレイの「再起動」、またはトレイの「終了」後に起動し直して
     ください。

  ※ 自動起動の登録に引き継がれるのは --config だけです。その他の設定は
     config.toml に書いてください。


8. WSL 側の設定
================================================================================
毎回 export するのが面倒なら ~/.bashrc などに追加します。大文字・小文字の両方を同じ値で
設定するのがポイントです (理由は下記)。

    # NAT モード (WSL から見た NAT ゲートウェイ IP を動的取得):
    export http_proxy=http://$(ip -4 route show default | awk '/^default via / {print $3; exit}'):3128
    # Mirrored モード (上の代わりにこちら):
    # export http_proxy=http://127.0.0.1:3128

    export https_proxy=$http_proxy
    export no_proxy=localhost,127.0.0.1,::1

    # 大文字しか読まないツールにも効くよう、大文字版にも同じ値を入れる
    export HTTP_PROXY=$http_proxy
    export HTTPS_PROXY=$https_proxy
    export NO_PROXY=$no_proxy

    # 任意: 一部のツール (Python requests/pip・axios 等) はこれもフォールバックに使う
    # export all_proxy=$http_proxy
    # export ALL_PROXY=$http_proxy

  - 大文字・小文字を両方入れる理由: curl / git / wget / apt は小文字を、Go 製や一部の
    Node / Python 製ツールは大文字を読みます。両方に同じ値を入れれば取りこぼしません。
  - NAT のゲートウェイ IP は WSL から見た Windows 側 vEthernet IP で、再起動で変わる
    ため固定せず ip -4 route show default から取得します。
  - no_proxy / NO_PROXY には「プロキシを通さず直接つなぎたい宛先」を入れます。基本は
    localhost / 127.0.0.1 / ::1 と、WSL 内で動かしているローカルサービス・開発用ホスト
    です。組織内ドメインなど、プロキシ経由にしたくない直接接続先も加えます。ツールが
    CIDR 表記に対応していれば WSL 内のサブネットを書いてもよいですが、対応しない
    ツールでは個別のホスト名や IP を並べます。
  - private IP の内部サーバなどの宛先は、本プロキシが既定で拒否します
    (reject_private_destinations)。直接つなぐなら no_proxy に入れ、プロキシ経由で通したい
    なら allow_private_dest_cidrs / allow_private_dest_hosts で明示的に許可します (「4」)。
  - SOCKS5 しか話さないツール (ALL_PROXY だけを見る一部の Go 製 CLI、ssh の
    ProxyCommand 等) も同じポートで使えます。ALL_PROXY=socks5h://<入口>:3128 のように
    socks5h (名前解決をプロキシ側で行う) を指定します。
  - Java (JVM) は環境変数を読みません: 標準の HttpURLConnection / HttpClient は
    http_proxy 等を見ないため、JVM アプリには -Dhttp.proxyHost / -Dhttp.proxyPort /
    -Dhttps.proxyHost / -Dhttps.proxyPort / -Dhttp.nonProxyHosts をシステムプロパティ
    として渡してください。
  - apt は sudo で環境変数が引き継がれないことがあります。sudo -E apt ... とするか、
    /etc/apt/apt.conf.d/ に Acquire::http::Proxy / Acquire::https::Proxy を設定して
    ください。


9. Netskope CA を WSL に登録
================================================================================
Netskope が TLS 復号・証明書差し替えを行う環境では、WSL 側に Netskope の CA を信頼
させる必要があります (Windows に Netskope Client が入っていても WSL の trust store
には自動反映されません)。HTTPS で証明書エラーが出る場合はここを実施してください。

CA の取り出し方は 2 通りあります。まず (1) の方法 A を試し、使えない場合や検証で
一致しない場合は (4) の方法 B に切り替えます。どちらでも「検証」を必ず行ってください
(名前やファイル名で信頼せず、実際に再署名している CA と一致することを確かめます)。

(1) OS トラストストアに登録する (方法 A)  ← まずこれ。多くのツールはこれだけで通る
--------------------------------------------------------------------------------
Netskope Client 導入済みなら、署名 CA が PEM でディスクに置かれています。DER 変換も名前
推測も不要です。Client が %ProgramData%\netskope\stagent\data\ に書き出すのは次の 2 つで、
両方を登録します (ルート + 中間)。

    %ProgramData%\netskope\stagent\data\nscacert.pem       ルート CA (自己署名)
                                                           例: CN=caadmin.netskope.com
    %ProgramData%\netskope\stagent\data\nstenantcert.pem   中間 = テナント CA (ルートが発行)
                                                           例: CN=ca.<テナント>.goskope.com
                                                           実際のサーバ証明書はこれが署名する

WSL から /mnt/c 経由で両方をコピーして登録します (1 ファイル 1 証明書)。

    sudo apt-get update && sudo apt-get install -y ca-certificates   # 最小イメージ対策
    sudo cp /mnt/c/ProgramData/netskope/stagent/data/nscacert.pem \
      /usr/local/share/ca-certificates/netskope-root.crt
    sudo cp /mnt/c/ProgramData/netskope/stagent/data/nstenantcert.pem \
      /usr/local/share/ca-certificates/netskope-tenant.crt
    sudo update-ca-certificates   # "2 added, 0 removed; done." 等が出れば登録成功

  ・リーフ (各サイトのサーバ証明書) を署名するのは中間なので、中間 (nstenantcert.pem) は
    必ず入れます。ルート単体で足りるのは Netskope が接続時に中間を提示する場合に限られ、
    保証されないため両方入れておくのが確実です。

  次の場合は方法 A が使えないか、正しくない可能性があります。(4) の方法 B へ:
  ・nscacert.pem.enc しか無い: Secure Configuration (encryptClientConfig) が有効で、
    平文の PEM がありません。方法 B を使うか、テナントのコンソール
    (Settings > Manage > Certificates) から取得します。
  ・BYOK / On-Prem HSM で署名している構成: 既定の Netskope CA が実際の署名 CA と
    一致しないことがあります。下の「検証」で一致しなければ方法 B へ。
  ・テナントの CA がローテーションされた: Client 本体は自動で更新されますが、
    コピーした .crt は古いままです。ローテーションのたびに取り直します。
  ・連結済みの nscacert_combined.pem がある環境・バージョンもあります。あれば 2 つの
    代わりにそれ 1 つを置いてもよいですが、常にあるとは限りません。
  ・ファイルの役割 (nscacert.pem=ルート、nstenantcert.pem=中間) はテナントによって
    違うこともあります。必ず下の「検証」で確かめてください。

検証
--------------------------------------------------------------------------------
「N added」だけでは中身は保証されません。設置した証明書のいずれかの subject が、
復号された接続のリーフの issuer と一致することが確証です (中間が署名しているなら
中間の subject = リーフの issuer)。

    # 設置した各 .crt の subject/issuer/CA:TRUE を確認
    for c in /usr/local/share/ca-certificates/netskope-*.crt; do
      echo "== $c =="; openssl x509 -in "$c" -noout -subject -issuer -ext basicConstraints
    done
    #   -> いずれかの subject がリーフの issuer と一致し、CA:TRUE であること

  ※ テストサイトに注意: example.com やピンニングのある著名サイトは Netskope のバイパス
     対象 (do-not-decrypt) のことが多く、公開証明書が返るため検証になりません。issuer が
     自テナントの CA (例 ca.<テナント>.goskope.com) になる復号対象サイトで確認します
     (-servername で SNI を送る。<入口> は Mirrored なら 127.0.0.1:3128、NAT なら
     <WSL GW IP>:3128):

    for h in www.wikipedia.org neverssl.com httpbin.org www.python.org; do
      echo -n "$h: "
      openssl s_client -connect $h:443 -servername $h -proxy <入口> </dev/null 2>/dev/null \
        | openssl x509 -noout -issuer
    done
    # issuer が自テナントの CA になるサイト (= 復号対象) で最終確認する:
    curl -sSI https://<復号対象サイト>    # TLS エラーなくヘッダが返ること

解除する場合は設置した .crt を削除して再生成します。

    sudo rm /usr/local/share/ca-certificates/netskope-*.crt
    sudo update-ca-certificates --fresh

これで OpenSSL を使うツール (curl / git / wget / Python の ssl など) は OS のトラスト
ストア (/etc/ssl/certs/ca-certificates.crt) 経由で Netskope CA を信頼します。
ca-certificates-java パッケージが入っていれば、Java の既定トラストストア (cacerts) にも
このとき自動で取り込まれます (下の (3) 参照)。

(2) OS ストアを見ないツール向けに、環境変数で CA を指す  ← 必要なものだけ
--------------------------------------------------------------------------------
Node.js や Python の requests / pip、AWS CLI などは OS トラストストアではなく自前の
CA バンドルを使うため、(1) だけでは証明書エラーになることがあります。その場合は次を
~/.bashrc に追加します (「8」の proxy 設定と同じ場所)。指す先を間違えると通常の TLS が
壊れるので、NODE_EXTRA_CA_CERTS は Netskope CA 単体を、それ以外は (1) で更新された
完全バンドルを指します。

    # 追加型: Node はこの 1 枚を組み込み CA に足す (Netskope CA 単体を指す)
    export NODE_EXTRA_CA_CERTS=/usr/local/share/ca-certificates/netskope-root.crt

    # 置き換え型: いずれも「公開 CA + Netskope」を含む完全バンドルを指す
    export SSL_CERT_FILE=/etc/ssl/certs/ca-certificates.crt   # OpenSSL 系全般
    export CURL_CA_BUNDLE=$SSL_CERT_FILE                      # curl / libcurl
    export REQUESTS_CA_BUNDLE=$SSL_CERT_FILE                  # Python requests / pip
    export AWS_CA_BUNDLE=$SSL_CERT_FILE                       # AWS CLI / SDK

  - curl / wget / OpenSSL 系は (1) だけで OS ストアを見るため、SSL_CERT_FILE /
    CURL_CA_BUNDLE は通常不要です。実用上必要になりやすいのは REQUESTS_CA_BUNDLE
    (requests / pip) と AWS_CA_BUNDLE です。
  - NODE_EXTRA_CA_CERTS は起動時に一度だけ読まれ、root 権限昇格 (setuid / file
    capabilities) 下のプロセスでは無視されます。Node v22.15 / v23.8 以降なら
    --use-system-ca (NODE_USE_SYSTEM_CA=1) で OS ストアも信頼でき、(1) だけで済みます。

(3) Java (JVM) を使う場合
--------------------------------------------------------------------------------
Java は上記の環境変数を一切読みません。CA は JVM のトラストストア (cacerts) で管理します。

  - Debian / Ubuntu 系で ca-certificates-java が入っていれば、(1) の update-ca-certificates
    実行時に既定の cacerts へ自動同期されるため、通常は追加作業は不要です。
  - 自動同期されない / 手動で入れたい場合は keytool で取り込みます
    (既定 cacerts のパスワードは changeit):

        keytool -importcert -alias netskope -file /usr/local/share/ca-certificates/netskope-root.crt \
          -keystore "$JAVA_HOME/lib/security/cacerts" -storepass changeit -noprompt

  - 中間 (netskope-tenant.crt) や (4) で取り出した CA も、別の -alias で同じように
    取り込みます。
  - 複数の JDK を使う場合は、アプリが実際に使う JDK ごとに取り込みます。JAVA_HOME が
    未設定なら、対象 JDK の lib/security/cacerts を直接指定します。
  - changeit は JDK 既定のパスワードです。変更済みの環境では実際の値を使います。
  - アプリが -Djavax.net.ssl.trustStore=<path> で独自トラストストアを指している場合は、
    その truststore にも上記 keytool で個別に取り込む必要があります。

(4) 証明書ストアから実際の署名 CA を取り出す (方法 B)
--------------------------------------------------------------------------------
方法 A が使えないとき、BYOK のとき、迷ったときの確実な方法です。信頼すべきは
「実際にステアリング対象の HTTPS を再署名している CA」で、名前での決め打ちは誤りやすい
ためです。

  ・既定の構成でも署名 CA の CN は ca.<テナント>.goskope.com 形式のことが多く、
    文字列「Netskope」を含みません。
  ・BYOK / 持ち込み CA の構成では、会社独自の名前で netskope / goskope を一切含まない
    ことがあります。
  ・Root CA (Remote Users) (eproxy.caadmin.netskope.com) は明示プロキシ専用で、通常の
    SSL インスペクションには使われません (選ぶと必ず失敗します)。
  ・中間 (テナント CA) が署名する構成や、CA のローテーション中で新旧 2 つのルートを
    同時に信頼すべき期間があります。1 枚に絞らず、必要な CA をすべて登録します。

まず Windows の PowerShell で候補を一覧します (名前を含まない BYOK 環境では
Where-Object の行を外して全件を見ます)。

    Get-ChildItem Cert:\CurrentUser\Root, Cert:\LocalMachine\Root, Cert:\LocalMachine\CA |
      Where-Object { $_.Subject -match "netskope|goskope" -or $_.Issuer -match "netskope|goskope" } |
      Sort-Object NotAfter -Descending |
      Format-List Subject, Issuer, Thumbprint, NotBefore, NotAfter

WSL 側で、実際に復号されている接続のリーフの issuer を確認します (<入口> と
<復号対象サイト> は「検証」と同じ):

    openssl s_client -connect <復号対象サイト>:443 -servername <復号対象サイト> \
      -proxy <入口> -showcerts </dev/null 2>/dev/null \
      | openssl x509 -noout -issuer -subject

表示された issuer に対応する CA を一覧から選び、Thumbprint を指定して DER (.cer) で
書き出します。中間が署名していればその中間も、ローテーション中なら新旧両方のルートも、
ファイル名を分けて繰り返します。

    $tp = "<確認した Thumbprint>"
    $cert = Get-ChildItem Cert:\CurrentUser\Root, Cert:\LocalMachine\Root, Cert:\LocalMachine\CA |
      Where-Object { $_.Thumbprint -eq $tp } | Select-Object -First 1
    if (-not $cert) { throw "Thumbprint $tp の証明書が見つかりません" }
    Export-Certificate -Cert $cert -FilePath "C:\Tools\wslproxy\netskope-ca.cer"

WSL 側で PEM (.crt) に変換して置き、(1) と同じく update-ca-certificates を実行して
「検証」を行います。

    sudo openssl x509 -inform der \
      -in /mnt/c/Tools/wslproxy/netskope-ca.cer \
      -out /usr/local/share/ca-certificates/netskope-ca.crt
    sudo update-ca-certificates

  ※ update-ca-certificates が取り込むのは「.crt 拡張子・PEM 形式・1 ファイル 1 証明書」
     だけです。DER のまま .crt という名前で置くと、黙って無視されたりバンドルが壊れたり
     します。変換は WSL 側の openssl x509 で行います (改行が LF になり、中身が証明書で
     あることの確認にもなります)。Windows の certutil -encode は CRLF を出すので
     避けます。


10. ファイアウォール (NAT のみ)
================================================================================
NAT モードで vEthernet(WSL) IP に bind する場合は、Windows 側で WSL サブネットからの
inbound を許可してください (OS 側での多層防御)。Mirrored モードでは不要です。

    New-NetFirewallRule -DisplayName "wslproxy.exe" -Direction Inbound -Action Allow `
      -Protocol TCP -LocalPort 3128 -RemoteAddress 172.28.64.0/20 `
      -Profile Private,Public

  - -RemoteAddress は実際の WSL サブネットに合わせ、172.16.0.0/12 のような広い範囲は
    避けます。
  - -Profile Private,Public は、会社ではつながるが自宅ではつながらない事故を避ける
    ために明示します。Windows Defender Firewall の許可ダイアログをオフィスの
    Private ネットワーク上で許可すると、Public プロファイルに許可が入らない場合が
    あります。その状態で自宅ネットワークが Public 判定になると、NAT の WSL から
    wslproxy に届きません。Domain プロファイルを使う管理された環境では、組織の
    ポリシーに従って Domain を含めるかを決めます。
  - ダブルクリック起動時に Windows Defender Firewall の許可ダイアログで許可した場合、
    規則はポート名ではなく wslproxy.exe の「プログラム許可」として登録されます。
    その規則を使う場合も、対象プロファイルが Private / Public の両方になっているか
    確認してください。管理しやすさと許可範囲を最小にするため、上の例のような
    「ポート + WSL サブネット限定」の規則を作る方をおすすめします。

    Get-NetFirewallRule |
      Where-Object { $_.DisplayName -like "*wslproxy*" } |
      Format-Table DisplayName,Enabled,Profile,Direction,Action

    「10」の例のように表示名 "wslproxy.exe" のポート規則を作っている場合は、
    次のコマンドで Private / Public の両方に揃えられます。

    Set-NetFirewallRule -DisplayName "wslproxy.exe" -Profile Private,Public

    一覧の Action が Block の規則も接続を妨げます。該当する規則がある場合は、
    管理者 PowerShell で削除してください。

    Get-NetFirewallRule |
      Where-Object { $_.DisplayName -like "*wslproxy*" -and $_.Action -eq "Block" } |
      Remove-NetFirewallRule

    ※ ダイアログ由来の wslproxy.exe プログラム規則や、表示名が別名の規則は、
       Windows Defender Firewall の
       「アプリまたは機能を Windows Defender Firewall で許可」から wslproxy.exe を探し、
       プライベート / パブリックの両方にチェックを入れてください。
  - Hyper-V Firewall が有効な環境 (Windows 11 22H2 以降の既定) では、Hyper-V Firewall
    側の許可も要るか確認します。個別の許可が必要な環境では、WSL の VMCreatorId を
    対象にした規則を足します。ID は固定値を使わず、実環境で確認します。下は代表例で、
    使えるパラメータは Windows のビルドによって違います。

    $wslVmCreatorId = (Get-NetFirewallHyperVVMCreator |
      Where-Object { $_.FriendlyName -match "WSL" } |
      Select-Object -First 1 -ExpandProperty VMCreatorId)

    New-NetFirewallHyperVRule -Name "wslproxy.exe" -DisplayName "wslproxy.exe" `
      -Direction Inbound -VMCreatorId $wslVmCreatorId `
      -Action Allow -Protocol TCP -LocalPorts 3128 -RemoteAddresses 172.28.64.0/20

  - Mirrored モードでは LAN 向け inbound 許可規則を追加しないでください (loopback
    bind のため不要)。WSL から 127.0.0.1:3128 に届かない場合は、Mirrored が有効か、
    Hyper-V Firewall で localhost の通信が許可されているかを確認します。


11. 動作確認
================================================================================
常用する前に、普段ログインしている Windows ユーザーで wslproxy を起動し、通信が
Netskope に載ることを確かめます (Netskope のステアリングはユーザー単位のことが
あるため)。

Windows 側で接続ログを追いかけます (log_dir を指定していなければ
%APPDATA%\wslproxy 配下):

    Get-Content -Wait -Tail 20 $env:APPDATA\wslproxy\connections.jsonl

WSL から (proxy の設定は「8」):

    curl -v https://example.com   # 成功し、接続ログと Netskope のログ/ポリシーに現れること
    curl -v http://example.com    # 平文 HTTP の転送

no_proxy の宛先がプロキシを通らないこと (接続ログに出ないこと) も確かめます:

    python3 -m http.server 18080 --bind 127.0.0.1 >/tmp/wsl-proxy-test.log 2>&1 &
    pid=$!
    curl -v http://127.0.0.1:18080   # WSL 内のサーバへ直接届くこと
    kill $pid

WSL 内の別サービスや開発用のホスト名を no_proxy に足した場合も、同じように
接続ログに残らず直接届くことを確かめます。

SOCKS5 を使うツールがあれば:

    curl -v --socks5-hostname <入口>:3128 https://example.com

Mirrored モードでは、プロキシを通さない直接の通信も Netskope に載るかを比べて
おきます。直接の通信も Netskope に現れる環境では、wslproxy が必要かどうかを
判断して記録しておきます。

    unset http_proxy https_proxy HTTP_PROXY HTTPS_PROXY
    curl -v https://example.com

NAT モードでは、同じ LAN の別の PC から <Windows の IP>:3128 に接続できないこと
(ファイアウォールとアプリの両方で拒否されていること) も確認しておくと安心です。


12. トラブルシューティング
================================================================================
[ダブルクリックしても起動しない / トレイにアイコンが出ない]
  初回は SmartScreen で止められていないか (「3. ステップ 2」)。それでも出ない場合は
  早期失敗の理由が %APPDATA%\wslproxy\events.jsonl に残る (config.toml や --log-dir で
  別のフォルダを指定していても、起動直後の失敗だけはここに残る)。%APPDATA% 自体が
  無い環境ではここに残せないので、--log-dir で指定したフォルダを確認する。
  config.toml の書き間違いは起動直後の失敗ではなく、トレイの「エラー」として出るので、
  トレイの「状態」で理由を見る。

[「既に起動済み」と出る]
  wslproxy が既に常駐している。トレイのアイコンから操作する。設定を変えたいときは
  config.toml を編集してトレイの「再起動」。

[SmartScreen の警告が毎回出る]
  wslproxy.exe を右クリック → プロパティ → 「許可する」(ブロックの解除) にチェック
  すると以後出なくなる (「3. ステップ 2」)。

[ログオン時に自動起動しない / 登録したのにトレイが出ない]
  トレイの「ログオン時に自動起動」のツールチップと、メニューに出る
  「自動起動のパスを更新 (…)」で原因が分かる。
  - 登録先の実行ファイルが見つかりません: zip の展開先を変えた・フォルダを移した・
    名前を変えたあと、登録が古い場所を指したまま。Windows は存在しない exe を何も
    言わずに飛ばす。「自動起動のパスを更新」をクリックして登録し直す。
  - 登録先が現在の実行ファイルと異なります: 古い版や別の場所の wslproxy.exe が登録
    されている。「自動起動のパスを更新」をクリックして登録し直す。
  - 登録済みですが Windows により無効化されています: タスクマネージャの
    「スタートアップ アプリ」や組織のポリシーで無効になっている。タスクマネージャで
    「有効」に戻す (wslproxy はこの設定を書き換えない)。
  - 古い版で自動起動を登録していた場合は、一度チェックを外して入れ直すと新しい形式で
    登録し直される。
  - どれにも当たらない場合は、events.jsonl でログオン時刻の daemon.started と、
    起動ごとに記録される startup.registration を見比べる。

[常駐がいつの間にか消えている]
  ログオフ / シャットダウンで終わった場合は events.jsonl に daemon.stopped
  (reason=logoff / shutdown) が残る (取れないこともある)。それも無ければ、クラッシュや
  タスクマネージャ・セキュリティソフトによる強制終了が疑われる。30 分ごとに記録される
  daemon.heartbeat の最後の時刻から、いつまで動いていたかの目安が分かる。

[NAT で接続できない]
  ファイアウォール規則と allow_cidr が実 WSL サブネットと一致しているか。WSL 再起動
  で vEthernet IP が変わっていないか。会社ではつながるが自宅ではつながらない場合は、
  Windows Defender Firewall の許可が Private だけに入り、現在のネットワークが Public
  判定になっていないかを確認する。ダブルクリック起動で許可した規則は wslproxy.exe の
  プログラム許可として登録されるため、その規則のプライベート / パブリック両方に
  チェックが入っているかを見る。Action が Block の wslproxy 規則がある場合は「10」の
  手順で削除する。auto で NAT になっている場合は、トレイの「状態」の「実効ネット
  ワーク」で listen_addr / allow_cidr が実際の WSL サブネットと合っているかも見る。

[Mirrored で接続できない]
  WSL の proxy URL が http://127.0.0.1:<port> か。.wslconfig が Mirrored か。
  トレイの「状態」で 127.0.0.1 に bind しているか。Hyper-V Firewall の localhost 通信が
  許可されているか。

[HTTPS で証明書エラー]
  まず Netskope CA を OS トラストストアに入れる (「9」(1))。Node / Python requests・pip /
  AWS CLI など自前 CA バンドルを使うツールは、それぞれ NODE_EXTRA_CA_CERTS (追加型) /
  REQUESTS_CA_BUNDLE / AWS_CA_BUNDLE (置き換え型は完全バンドルを指す) が必要 (「9」(2))。
  Java は cacerts トラストストアで管理 (「9」(3))。それでも通らない場合は、登録した CA が
  実際の署名 CA と一致しているかを「9」の「検証」で確かめ、違えば (4) の方法 B で
  取り出し直す。

[Netskope に乗らない / 一部の通信だけ素通りする]
  ほとんどの場合、その通信が wslproxy を経由せず直接出ている (= プロキシ環境変数が
  その実行に効いていない) のが原因です。環境変数は「設定したシェルとその子プロセス」
  にしか効かないため、別の実行環境へ渡ると抜け落ちます。主なパターン:

  - sudo で実行している (いちばん多い): sudo は既定 (env_reset) で環境変数を引き継がない
    ため、シェルで export した http_proxy / https_proxy が sudo 配下のコマンドへ渡らず、
    直接接続になります (sudo apt / sudo curl など)。対処はいずれか:
      ・sudo -E <コマンド>                         現在の環境変数を引き継ぐ
      ・sudo http_proxy=$http_proxy https_proxy=$https_proxy <コマンド>   個別に渡す
      ・visudo で env_keep を追加 (恒久化):
          Defaults env_keep += "http_proxy https_proxy no_proxy HTTP_PROXY HTTPS_PROXY NO_PROXY"
      ・apt は環境変数に頼らず /etc/apt/apt.conf.d/ に Acquire::http(s)::Proxy を設定する
        (「8」の apt 注記参照)

  - WSL 内のネイティブ docker engine で、コンテナの中から出ている: コンテナは環境変数も
    127.0.0.1 も WSL ホストと共有しないため、次の両方が必要です:
      (a) プロキシ環境変数をコンテナへ渡す:
            実行時:  docker run -e http_proxy=... -e https_proxy=... -e no_proxy=... ...
            ビルド時: docker build --build-arg http_proxy=... --build-arg https_proxy=... ...
                      (または ~/.docker/config.json の proxies。イメージ pull など Docker
                       デーモン自身の通信はデーモン側 proxy 設定が別途必要)
      (b) コンテナから到達できるアドレスを指す (127.0.0.1 は不可): Mirrored はコンテナから
          届かないため NAT モードにし、WSL の既定ゲートウェイ IP
          (ip -4 route show default) を渡します。例:
            docker run -e http_proxy=http://<WSL GW IP>:3128 \
                       -e https_proxy=http://<WSL GW IP>:3128 ...
          接続元は WSL サブネット内に収まるので NAT の allow_cidr でそのまま許可されます
          (組織内の宛先を通すなら allow_private_dest_* の調整も)。

  - wslproxy を普段と別のユーザーで動かしている: Netskope のステアリングはユーザー
    単位のことがある。普段ログインしているユーザーで起動し、自動起動も同じユーザーで
    登録する。

[auto が待機したまま listen しない]
  NAT 判定で vEthernet(WSL) 不在の正常系。WSL を起動してアダプタを生成する
  (.wslconfig を NAT にして wsl --shutdown → WSL を起動)。固定アドレスで即 listen
  したいなら network_mode = "nat" を明示。本当は Mirrored のはずなのに待機する場合は
  .wslconfig の networkingMode=mirrored を確認するか、network_mode = "mirrored" を
  明示する。出現を確かめる間隔は auto_poll_interval_ms で変えられる (既定 5 秒)。

[auto でエラーになる]
  トレイの「状態」またはログに、参照した .wslconfig のパスと原因が出る。よくある原因は
  .wslconfig が (存在するのに) 読めない、networkingMode の値が nat / mirrored 以外、
  NAT なのに vEthernet(WSL) が複数ある、の 3 つ。WSL を使うユーザーが wslproxy を
  動かすユーザーと違う場合は wslconfig_path で指定する。決められない環境では
  network_mode を明示する。

[auto でモードが切り替わらない]
  .wslconfig を書き換えただけでは WSL のネットワークは変わらない。wsl --shutdown で
  WSL を再起動する。Mirrored から NAT へ変えた直後は、vEthernet(WSL) ができるまで
  127.0.0.1 のまま「実行中 (切替待ち: …)」で動き続けるのが正常。WSL を NAT で起動して
  アダプタができると自動で切り替わる。

[Mirrored 運用なのに auto がときどき待機する / 不安定]
  別のプログラムが .wslconfig を書き換える環境では、書き換えの途中を読んで一瞬 NAT と
  誤読することがある。動作中なら Mirrored のまま動き続けるが、起動直後だと一時的に
  待機して待ち受けの開始が遅れる。さらに古い vEthernet (WSL ...) が残っていると、
  待機ではなく実体の無いそのアダプタの IP で待ち受けてしまう。こうした環境では
  network_mode = "mirrored" を明示する。残ったアダプタは下の手順で削除できる。

[Mirrored 運用なのに vEthernet (WSL ...) が ipconfig に残る]
  NAT で WSL を起動したときに作られたアダプタの残り (実体は HNS ネットワーク)。
  Windows を再起動すれば消えるが、管理者 PowerShell で再起動せずに削除できる
  (次に NAT で WSL を起動すると自動で作り直される)。

    # 1. WSL を止める
    wsl --shutdown
    # 2. HNS ネットワークの名前を確認する (何も出なければ既に消えている)
    #    名前は環境により "WSL" または "WSL (Hyper-V firewall)"
    Get-HnsNetwork | Select-Object Name, Type, ID
    # 3. 名前で絞って削除する
    Get-HnsNetwork | Where-Object { $_.Name -like "*WSL*" } | Remove-HnsNetwork
    # 4. ipconfig で vEthernet (WSL ...) が消えたことを確認する
    ipconfig

  - 絞り込みなしの Get-HnsNetwork | Remove-HnsNetwork は使わない。Docker Desktop
    (Windows コンテナ) や Windows Sandbox のネットワークまで消える。
  - -eq "WSL" のような完全一致にすると、実名が "WSL (Hyper-V firewall)" の環境で何も
    当たらず、Remove-HnsNetwork が入力待ち (InputObjects[0]:) で止まることがある。
    Ctrl+C で抜けて、手順 2 で名前を確かめる。
  - デバイスマネージャーでのアダプタ削除や Remove-VMSwitch は使わない。HNS
    ネットワークの一部だけが消えた中途半端な状態になることがある。
  - 作り直されたときに NAT のサブネットが変わることがある。network_mode = "nat" で
    listen_addr / allow_cidr を固定している場合や、ファイアウォール規則 (「10」) で
    サブネットを指定している場合は見直す。
  - 削除後にネットワークが不安定なときだけ Restart-Service hns を実行する (通常は不要)。
  - Get-HnsNetwork / Remove-HnsNetwork は Windows 標準の HostNetworkingService
    モジュールのコマンドで、追加のインストールは要らない。

[bind に失敗する (os error 10013 / 10048 / 10049)]
  エラーの文面に原因と対処が書かれている。
  - 10013 / 10048: そのポートを別のプログラムが使っているか、Windows / Hyper-V の
    予約範囲に入っている。netstat -ano | findstr :3128 で使用中のプロセスを、
    netsh int ipv4 show excludedportrange protocol=tcp で予約範囲を確認し、
    config.toml の port を空いている番号に変える。既定の 3128 は Squid の既定ポート
    でもあるので、同じ PC で Squid などが動いていると重なる。
  - 10049: listen アドレスがこの PC に無い (vEthernet(WSL) がまだ無い・IP が変わった
    など)。network_mode / listen_addr を見直す。

[ポート変更などの設定が効かない]
  config.toml を編集したら「再起動」で読み直したか。常駐しているときに
  --port などを付けて起動し直しても、動いている方には反映されない。

[トレイから操作できない / トレイにアイコンが無い]
  wslproxy が常駐していない (アイコンが出ていない = 動いていない)。別のユーザーで
  動いていないかも確認する。

[HTTP POST だけ失敗する]
  Content-Length が付いているか。Transfer-Encoding: chunked / Expect: 100-continue
  は未対応で拒否される。

[WSL 内のローカルサービスや組織内のサーバに届かない]
  その宛先が no_proxy に入っておらずプロキシ経由になり、内部宛先として拒否されて
  いないか (接続ログで outcome が rejected になる)。no_proxy に加えるか、プロキシ
  経由で通したいなら allow_private_dest_cidrs / allow_private_dest_hosts で許可する。

[接続ログに「非対応スキーム: https」(method が HTTP で宛先が :443) が並ぶ]
  クライアントが HTTPS を CONNECT ではなく平文の https:// 絶対 URL でプロキシへ送って
  いる。TLS を終端しない設計のため仕様どおり拒否される (不具合ではない。下の注記
  参照)。接続ログの ua で発生源を特定できる。

[QUIC / HTTP/3 が捕捉されない]
  本プロキシは TCP の HTTP/HTTPS のみ。クライアント側で HTTP/3 を無効化して
  CONNECT/TCP にフォールバックさせる。

--------------------------------------------------------------------------------
注記:「非対応スキーム: https」は不具合ではなく、仕様どおりの拒否です。

一部の HTTP クライアント (例: 一部バージョンの axios) は、HTTPS をプロキシ経由で出す
ときに CONNECT トンネルを張らず、https:// の絶対 URL を平文のままプロキシへ送ります。
本プロキシは TLS を終端しない設計のため、これを拒否します。

  - 発生源の特定: 接続ログの ua (要求 User-Agent) と dest (host:port) で切り分けられます。
  - 通したい場合 (クライアント側の是正): CONNECT を使う proxy agent に切り替えます。
    Node.js / axios なら proxy: false を設定したうえで httpsAgent に https-proxy-agent
    (HttpsProxyAgent) を渡すと、正しく CONNECT ...:443 で接続されます。VSCode 拡張など
    内部で axios を使うツールが発生源の場合は、こちら側の設定では直せません。


13. 制限事項 / 既知の制約
================================================================================
設計上、次の通信・操作は対象外または非対応です (いずれも仕様であり不具合では
ありません)。

  - 対象は HTTP/HTTPS と SOCKS5 の CONNECT のみ。生 TCP/UDP や QUIC / HTTP/3 を直接
    張る通信は扱いません (HTTP/3 はクライアント側で無効化し TCP にフォールバック
    させてください)。
  - SOCKS5 は CONNECT のみ対応です。BIND / UDP ASSOCIATE、SOCKS4/4a、ユーザー名・
    パスワード認証には対応しません。
  - TLS は終端しません。HTTPS は CONNECT トンネルとして中継するだけで、記録は宛先
    host:port と要求 User-Agent (ua) の粒度までです。
  - 待ち受け (WSL からの接続) は IPv4 のみで、IPv6 の接続元は拒否します。宛先は
    IPv4 / IPv6 の両方に対応します。
  - プロキシ認証は行いません。接続元 CIDR / loopback フィルタで代替します。
  - HTTP POST は Content-Length 必須。Transfer-Encoding: chunked /
    Expect: 100-continue は非対応で拒否します。
  - CONNECT を張らず https:// 絶対 URL を平文で送るクライアントは拒否します
    (詳細は「12」末尾の注記)。
  - Windows サービスでは動かしません。ログインユーザーの常駐アプリ専用です。
    ログオン前には起動しません。


14. アンインストール
================================================================================
常駐を止めて自動起動を解除し、配置物と OS 側に追加した設定を片付けます。

GUI だけで行う場合:

    1.  トレイの「ログオン時に自動起動」のチェックを外す (登録していた場合)
    2.  トレイの「終了」で常駐プロセスを止める
    3.  配置フォルダ (例 C:\Tools\wslproxy\) をフォルダごと削除する

ログ (%APPDATA%\wslproxy、または log_dir で指定したフォルダ) も不要なら削除します。

NAT モードで OS 側に設定を追加していた場合は、あわせて削除します。

  - ファイアウォール規則 (「10」で追加した場合):
        Remove-NetFirewallRule -DisplayName "wslproxy.exe"
  - vEthernet(WSL) アダプタ (NAT 運用をやめる場合。管理者 PowerShell。注意点は「12」):
        wsl --shutdown
        Get-HnsNetwork | Where-Object { $_.Name -like "*WSL*" } | Remove-HnsNetwork
  - WSL 側に登録した Netskope CA や ~/.bashrc の http_proxy 設定 (「8」「9」) は、
    他用途で使っていなければ各自で除去してください。


15. もっと詳しく / 問い合わせ先
================================================================================
  - config.example.toml … 全設定項目のコメント付き雛形 (本配布物に同梱)。
  - プロジェクトページ    : https://github.com/wslproxy/wslproxy
  - 不具合報告・要望      : https://github.com/wslproxy/wslproxy/issues
