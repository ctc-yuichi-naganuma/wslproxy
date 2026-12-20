# 非機能要件 (NFR) と制約・前提

## 非機能要件

| ID | 要件 |
|----|------|
| NFR-1 | 非同期 I/O で複数接続を同時に処理する。 |
| NFR-2 | 1 接続のエラーが他の接続やプロセス全体に波及しない (接続を独立したタスク単位で隔離する)。 |
| NFR-3 | ログ出力が並行接続で行混在しない。 |
| NFR-4 | 常駐運用に耐える (長時間安定、リークなし)。 |
| NFR-5 | accept 停止、接続確立、DNS 名前解決 (`dns_timeout_ms`)、ヘッダ読み取り (per-read の `header_timeout_ms` と総時間の `header_total_timeout_ms` の二段)、中継・応答の各書き込み (`write_timeout_ms`)、アイドル接続、graceful shutdown にはタイムアウトを設け、無期限待ちを避ける。中継 / 応答の書き込みは、backpressure で詰まった 1 回の write を `write_timeout_ms` で打ち切り、アイドルのタイムアウト (CONNECT 既定 30 分) を流用しない。 |
| NFR-6 | 最大同時接続数を設定でき、上限到達時は新規接続を拒否または短時間で close して資源枯渇を避ける。 |
| NFR-7 | 平文 HTTP のリクエストボディは `max_body_bytes` を超える場合に拒否できる。バッファリングせずストリーム転送しながらカウンタで上限超過を検知する。既定は実用上十分な値にしつつ、無制限にはしない。 |
| NFR-8 | DNS で複数の A/AAAA レコードが返った場合でも、接続試行の合計時間または試行件数に上限を設ける。`connect_timeout_ms` を候補数分だけ無制限に積み上げない。**総予算 (`connect_attempt_total_timeout_ms`) の配分は、先頭候補が予算を独占して後続候補が 1 度も試行されない配分にしない**: 候補が 2 つ以上ある場合は、まず全候補を短い上限 (`connect_probe_timeout_ms`) で一巡する probe ラウンドを行い、それでも確立できなければ上限を `connect_timeout_ms` へ引き上げて再度一巡する。**どちらのラウンドでも 1 試行の枠は「残予算 ÷ 残候補数」を超えない** (下限は設けない)。候補が 1 つの場合は probe ラウンドを行わず、`connect_timeout_ms` と総予算だけで律する。どのラウンドでも総予算を超えず、全滅時は AC-25 のとおり `502` / `504` を返す。 |
| NFR-9 | graceful shutdown の停止通知は、CONNECT・平文 HTTP・SOCKS5 CONNECT の**全受け口**の接続処理が購読し、長時間のリクエストボディ転送・レスポンス転送・トンネル中継の最中でも drain 期限まで停止要求に反応する (応答・拒否の write も shutdown と競合させる)。リクエストフェーズ (プロトコル判定〜ヘッダ / ハンドシェイク読取) と upstream の確立は停止通知に反応せず、FR-P6 の読取 deadline と DNS / 接続のタイムアウトで有界とする。 |

### アイドルのタイムアウト

- 平文 HTTP のアイドル判定には `http_idle_timeout_ms` (既定 5 分) を使う。
- CONNECT / SOCKS5 トンネルのアイドル判定には `connect_idle_timeout_ms` (既定 30 分) を使う。TLS keep-alive やアプリケーション層のセッション状態は解釈せず、プロキシから見て上り / 下りとも無通信の状態が続いたら切断する。
- SSE、long-polling、DB 接続のトンネルなど、長時間アイドルになり得る用途では `connect_idle_timeout_ms` を延ばす。

### graceful shutdown

トレイの `一時停止` / `再起動` / `終了` (および検証専用 runner の Ctrl+C) で停止通知を出し、listener を止めて、処理中の接続を `shutdown_timeout_ms` まで drain してから close する ([常駐アプリ](resident-app.md#graceful-shutdown))。

## 制約・前提

- WSL は NAT モードまたは Mirrored モードで運用する。VirtioProxy は対象外とする。
- NAT モードでは、Windows 側の `127.0.0.1` への bind は WSL から到達できないため使えない。vEthernet(WSL) の Windows 側 IP に bind する。
- Mirrored モードでは、WSL から Windows 側の `127.0.0.1` / `localhost` に到達できる前提とし、既定で loopback に bind する。
- NAT の vEthernet(WSL) の IP / サブネットは再起動で変わり得る。
- Mirrored モードは Windows 11 22H2 以降かつ WSL 側のサポートが必要で、環境によっては NAT へフォールバックする可能性がある。auto は `.wslconfig` の `networkingMode` の宣言を判定源にするだけで、OS が実際に Mirrored を適用したかまでは検出しないため、WSL から `127.0.0.1:<port>` に到達できることを手動で確かめる (確実を期すなら `network_mode=mirrored` を明示する)。
- Windows 11 22H2 以降では Hyper-V ファイアウォールが既定で有効である。
- 組み込みの `autoProxy=true` (Windows 11 22H2 以降) は環境変数設定の自動化には役立つが、トンネルモードでは、egress を Windows ソケットに通す本プロキシの代わりにはならない。
- 本アプリはログインユーザーのプロセスとして動く。Netskope のステアリングが対話ユーザー単位の環境でも、そのユーザーでログオンしている限り outbound が Netskope に捕捉されることを期待する。ただし環境に依存するため、常駐運用の前に、普段ログインしている Windows ユーザーで起動して Netskope のログに出ることを実測する。
- スタートアップ起動はユーザーのログオン後にだけ成立する。ログオン前の起動や、全ユーザー共通のシステムサービスとしての起動は対象外とする。
- 既定の `network_mode=auto` は `.wslconfig` の `networkingMode` を判定源にする。参照する `.wslconfig` は FR-C10 の順で解決する。常駐アプリの実行ユーザーと WSL の実行ユーザーが異なる場合は、`--wslconfig-path` / `wslconfig_path` で対象ユーザーの `.wslconfig` を明示する。NAT 判定時に vEthernet(WSL) アダプタが不在の場合 (例: ログオン直後で WSL 未起動) は、起動失敗ではなく出現まで待機する ([ネットワークモード](network.md#vethernet-出現待ち))。
- Netskope が TLS 復号・証明書差し替えを行う場合、TLS を検証するのは WSL 側のアプリケーションである。Windows の証明書ストアに Netskope CA が入っていても WSL 側の Linux trust store には自動反映されないため、WSL に CA を登録する (FR-W4。手順は [利用者ガイド](../user-guide/README.txt) の 9 章)。
- 本プロキシが扱うのは TCP の HTTP / HTTPS / SOCKS5 CONNECT だけである。UDP / QUIC の直接 egress は `no_proxy` の外でも捕捉できないので、クライアント側で HTTP/3 を無効化し CONNECT / TCP へフォールバックさせる。

## 受け入れ基準

| ID | 基準 |
|----|------|
| AC-32 | graceful shutdown 中、CONNECT と平文 HTTP のどちらの長時間転送も停止通知を受けて drain 期限内に終了処理へ進む。 |
