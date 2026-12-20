# wslproxy 仕様

この文書群は wslproxy が「何をするか」(外から見た振る舞いと要件) を定める。
「どう作っているか」は [設計](../architecture/README.md)、利用者向けの手順は [利用者ガイド](../user-guide/README.txt)、設計判断の経緯は [ADR](../adr/README.md) にある。

## 背景と目的

wslproxy は WSL のインターネット向け通信を Windows プロセス経由で中継する。
**wslproxy 自身は TLS を終端・復号しない。** HTTPS は `CONNECT` トンネルとして双方向に中継する。

WSL2 は NAT モードまたは Mirrored モードで運用したい。
VirtioProxy モードは WSL 内からの `127.0.0.1` 通信を Windows ホストへリダイレクトするため、Java リモートデバッグ (JDWP) をはじめとする localhost 依存の動作が壊れる可能性がある。
Mirrored モードは WSL と Windows 間の localhost 相互接続を前提にできるため、NAT とは別の待受構成を取れる。ただし localhost / JDWP の意味が NAT と変わり得るため、対象ユースケースごとに検証する。

Netskope などのセキュリティクライアントは、Windows プロセスの通信と WSL からの直接通信を
異なる経路で扱うことがある。wslproxy は、WSL の localhost やデバッグ接続を維持しながら、
プロキシ対応アプリの通信に Windows 側の経路を利用できるようにする。
入口は、NAT では Windows 側 vEthernet(WSL) IP、Mirrored では Windows 側 localhost とする。

## 設計方針

wslproxy は「egress を Windows プロセス経由にする」機能だけを提供し、WSL の localhost 挙動には影響を与えない。結果として次を両立する。

- WSL は NAT または Mirrored のまま → `127.0.0.1` が正常で、デバッガ等が動作する。
- プロキシを指定した通信は Windows プロセスが中継する。

つまり「ステアリング (egress 経路)」と「ループバック挙動」を分離する。

## 全体像

```
WSL アプリ ──http(s)_proxy=<mode-specific endpoint>:3128──▶ wslproxy (Windows プロセス)
                                                              └─ connect() ─▶ [セキュリティクライアント等] ─▶ Internet
```

- Windows 上でログインユーザーの常駐アプリとして動作する。Windows サービス登録は行わず、スタートアップ登録によりログオン時にバックグラウンド起動する ([常駐アプリ](resident-app.md))。
- 実行ファイルは GUI サブシステムの `wslproxy.exe` 1 つで、トレイ + プロキシを持つ常駐本体である。ダブルクリック / スタートアップの対象で、コンソールウィンドウを生成しない。
- 日常操作 (`開始` / `一時停止` / `再起動` / `終了` / `状態` / 自動起動の登録 / ライブトラフィック / 接続ログレポート) はすべてトレイから行う。コマンドラインで受けるのは起動時の設定上書きだけである。
- 常駐アプリは単一インスタンスとし、制御はプロセス内に閉じる。
- NAT モードでは、WSL から見た NAT デフォルトゲートウェイ IP (Windows 側 vEthernet IP) で到達する。Mirrored モードでは、WSL から Windows の `127.0.0.1` / `localhost` で到達する ([ネットワークモード](network.md))。
- プロキシの outbound `connect()` は Windows プロセスのソケットなので、Windows 側の通信ポリシーが適用される。
- 受け口は HTTP `CONNECT`・平文 HTTP・SOCKS5 CONNECT の 3 つで、同じ listener ポートで受ける ([プロキシ動作](proxy.md))。
- 接続ログ / 動作ログを JSONL で出力し ([ロギング](logging.md))、それを読むブラウザ向けの接続ログレポート ([レポート](report.md)) とライブトラフィック ([ライブトラフィック](live-traffic.md)) を提供する。

## 実装ステータス

個別要件のうち、未実装のものだけを「未実装」と明記する。明記の無い要件は実装済みである。

実装済みの中核は次のとおり。

- 常駐アプリとしてのバックグラウンド起動、スタートアップ起動、トレイからの `開始` / `一時停止` / `再起動` / `終了` 制御。
- CONNECT トンネル、平文 HTTP 転送、SOCKS5 CONNECT、接続元フィルタ、宛先ポート制限、内部宛先拒否。
- 接続ログ / 動作ログを分離した JSONL ログとサイズローテーション。
- 設定ファイル / CLI 上書き (CLI > TOML > 既定)。
- `network_mode=nat|mirrored` の明示指定と、既定モード `network_mode=auto` (`.wslconfig` の `networkingMode` 判定、vEthernet(WSL) 検出、`.wslconfig` 変更時の listener 動的貼り替え、NAT 判定時の vEthernet 出現待ち)。
- 接続ログレポートとライブトラフィック。

アプリの外で手動セットアップする運用前提: Windows Firewall / Hyper-V Firewall 規則、WSL 側の `http_proxy` / `https_proxy` / `no_proxy`、必要に応じた CA の登録とセキュリティクライアントのログ確認。手順は [利用者ガイド](../user-guide/README.txt) にある。

未実装 (設計上は残すが現行コードベースに含めない) のものは次のとおり。

- ファイアウォール規則の作成支援 (SEC-2)。本アプリは規則を作成せず、運用手順で手動設定・検証する。
- クエリ用途のログ保存 (SQLite) と日次ローテーション (FR-L4 の残部。任意)。サイズローテーションは実装済み。
- ログ出力の一般化 (FR-L6。任意)。
- 詳細なログビューア。
- より豊富なトレイ通知。balloon 等のリッチ通知は未実装で、トレイからの通知はツールチップ更新 + ログへ縮退する (AC-36 が許容する正規の代替経路)。

## スコープ外

- WSL 全通信の透過捕捉 (iptables REDIRECT / TUN が必要で一段重い)。
- 本プロキシによる TLS の終端・復号 (中間者復号)、フル URL / 内容のロギング。
- プロキシ認証。接続元フィルタで代替する。HTTP・SOCKS5 いずれの受け口でもユーザ認証は実装しない。
- SOCKS5 の CONNECT 以外 (`BIND` / `UDP ASSOCIATE`) と SOCKS4/4a。SOCKS5 は CONNECT コマンドのサブセットのみ対応する (FR-P9)。生 UDP を張るアプリ (DNS-over-UDP を直接投げる等) も対象外。
- IPv6 listener / IPv6 接続元フィルタ。宛先側は dual-stack (FR-P8) だが、入口側は IPv4 のみで IPv6 接続元を拒否する。
- proxy-aware でない生 TCP/UDP アプリ、QUIC / HTTP/3 の直接 egress。
- Windows サービスとしての起動、ログオン前の起動。
- 自動更新 (self-update)。撤去済み (経緯は [ADR-0001](../adr/0001-remove-self-update.md))。
- console CLI バイナリとフォアグラウンド実行。撤去済み (経緯は [ADR-0014](../adr/0014-remove-console-cli-binary.md))。
- プロセス外からの制御・状態観測 (制御 IPC)。撤去済み (経緯は [ADR-0015](../adr/0015-remove-control-ipc.md))。
- 接続ログレポートの静的ファイル生成経路。撤去済み (経緯は [ADR-0013](../adr/0013-drop-static-report-generation.md))。

## 要件 ID と文書の対応

要件 ID はコードとテストから参照されるため変えない。各 ID は下表のファイルでちょうど 1 回定義される。

| 接頭辞 | 内容 | ファイル |
|--------|------|----------|
| `FR-P` | プロキシ動作 (CONNECT / 平文 HTTP / SOCKS5) | [proxy.md](proxy.md) |
| `FR-W` | WSL 側設定とネットワークモード | [network.md](network.md) |
| `SEC` | アクセス制御 / セキュリティ | [security.md](security.md) |
| `FR-C` | 設定 | [configuration.md](configuration.md) |
| `FR-A` | 常駐アプリ制御 | [resident-app.md](resident-app.md) |
| `FR-L` | ロギング | [logging.md](logging.md) |
| `FR-R` | 接続ログ分析レポート | [report.md](report.md) |
| `FR-D` | ライブトラフィック | [live-traffic.md](live-traffic.md) |
| `NFR` | 非機能要件 | [non-functional.md](non-functional.md) |

受け入れ基準 (`AC` / `AC-R` / `AC-D` / `AC-L`) は、関係の深いファイルの末尾「受け入れ基準」節にある。

| 受け入れ基準 | ファイル |
|--------------|----------|
| プロキシ動作・SOCKS5・dual-stack (AC-9, 17, 24〜26, 31, 49〜53) | [proxy.md](proxy.md) |
| WSL 側設定・network_mode・auto 判定 (AC-1, 3, 10, 11, 16, 19, 23, 27〜30, 34, 37, 38) | [network.md](network.md) |
| 接続元 / 宛先制限 (AC-2, 5, 12〜14, 21, 22, 33) | [security.md](security.md) |
| 設定 (AC-8, 15, 39) | [configuration.md](configuration.md) |
| 常駐アプリ・トレイ (AC-6, 7, 20, 35, 36, 40, 44, 45, 47, 54) | [resident-app.md](resident-app.md) |
| ロギング (AC-4, 18, 41〜43, 46, 48, AC-L9) | [logging.md](logging.md) |
| レポート (AC-R1〜R10) | [report.md](report.md) |
| ライブトラフィック (AC-D1〜D8) | [live-traffic.md](live-traffic.md) |
| graceful shutdown (AC-32) | [non-functional.md](non-functional.md) |
