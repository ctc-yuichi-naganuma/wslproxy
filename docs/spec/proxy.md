# プロキシ動作 (FR-P)

wslproxy は 1 つの listener ポートで HTTP `CONNECT`・平文 HTTP・SOCKS5 CONNECT を受け、宛先へ Windows プロセスのソケットで接続して中継する。
どの受け口でも TLS は終端・復号しない。

接続元の制限・宛先の制限は [セキュリティ](security.md)、タイムアウトや同時接続数の上限は [非機能要件](non-functional.md)、記録内容は [ロギング](logging.md) を参照。

## 要件

| ID | 要件 |
|----|------|
| FR-P1 | TCP ポート (既定 `3128`、変更可。[設定](configuration.md)) で listen する。 |
| FR-P2 | HTTP `CONNECT` メソッドをサポートし、`200 Connection Established` 応答後に双方向バイト中継を行う。**本プロキシは TLS を終端・復号しない**。 |
| FR-P3 | 宛先への outbound 接続は Windows プロセスのソケットとして確立する (Netskope 捕捉の前提条件)。 |
| FR-P4 | 平文 HTTP リクエストを転送する。`http_proxy` を設定したツールが送る absolute-form URI (例: `GET http://example.com/path HTTP/1.1`) をパースし、転送先 host / port / path を決定する。対応外の HTTP 機能は `501 Not Implemented` で拒否する (FR-P7)。 |
| FR-P5 | HTTPS は HTTP `CONNECT` トンネルとして扱い、TLS は終端しない。 |
| FR-P6 | CONNECT リクエストのヘッダ最大サイズ、読み取りタイムアウト、不正リクエスト時の応答コードを定義し、過大ヘッダや不完全リクエストで接続を保持し続けない。平文 HTTP にも同じ制限を適用する。 |
| FR-P7 | 平文 HTTP の対応範囲を HTTP/1.0 / HTTP/1.1 に限定し、HTTP/2 以降や WebSocket Upgrade は対象外として明示的に拒否する。 |
| FR-P8 | 宛先側は IPv4/IPv6 dual-stack とする。DNS の A/AAAA 結果と bracketed IPv6 リテラル (`[2001:db8::1]:443`) を CONNECT・平文 HTTP・SOCKS5 で扱う。接続元 listener は WSL NAT / Mirrored の到達性と最小 bind のため IPv4 のままとする。候補 IP の試行順序は **IPv4 先頭の family インターリーブ** (v4, v6, v4, v6 …) とする (詳細は下記「候補 IP の順序」)。 |
| FR-P9 | **SOCKS5 の CONNECT コマンド**を、HTTP CONNECT / 平文 HTTP と同じ listener の追加受け口としてサポートする (RFC 1928 のサブセット)。`ALL_PROXY` / SOCKS しか喋らないツール (一部の Go 製 CLI、`ssh ProxyCommand` 等) の egress を拾うためで、`curl --socks5-hostname` / `ALL_PROXY=socks5h://` からの CONNECT 相当の疎通を提供する。宛先ポート制限 (SEC-6)・内部宛先拒否 (SEC-7/8)・DNS 解決とレンジ判定の同一 IP connect は HTTP CONNECT と同じパイプラインを通す。BIND / UDP ASSOCIATE とユーザ認証は非対応で明示拒否する。SOCKS 経路でも TLS を終端・復号しない (詳細は下記「SOCKS5 受け口」)。 |

## プロトコル判定

接続元フィルタ (SEC-3) を通過した接続の先頭 1 バイトを消費せずに覗き、`0x05` なら SOCKS5、それ以外は HTTP 経路へ振り分ける。
SOCKS5 の greeting は `0x05` で始まり、HTTP のリクエスト行は ASCII 英大文字のメソッドで始まるため衝突しない。
SOCKS5 受け口の追加によって HTTP CONNECT / 平文 HTTP の挙動は変わらない。

リクエストフェーズ (プロトコル判定・HTTP ヘッダ読取・SOCKS5 ハンドシェイク) の総 deadline `header_total_timeout_ms` は接続 1 本につき 1 度だけ確定し、全段階で同じ予算を共有する。
各 read には per-read の沈黙検知 `header_timeout_ms` も適用する。総 deadline だけでは 1 バイトずつの遅延送信で総 deadline まで接続を保持できてしまうためである。

## CONNECT 中継

- `CONNECT host:443` のヘッダと TLS ClientHello が同じ read に併合された場合、ヘッダ終端より後の先読みバイトを捨てず、200 応答の後に upstream へ先に転送してから中継を始める。
- 上り / 下りのバイト数を数える。write が timeout / shutdown / I/O 失敗で途中打ち切りになった場合も、実際に送信できたバイト数までを計上する。
- 片側の EOF (half-close) では、対応する相手側の書込方向だけを shutdown して FIN を伝える。逆方向は自身の EOF / idle / graceful shutdown まで中継を続ける。送信完了後に half-close して応答を待つプロトコル (gRPC 等) の応答を切り詰めないためである。
- 各 write (中継データ、CONNECT の 200 応答、拒否 / エラーの HTTP 応答、SOCKS5 の method 選択 / REP 応答) は `write_timeout_ms` と shutdown の双方と競合させる。backpressure で詰まった write を idle (CONNECT 既定 30 分) ではなく `write_timeout_ms` で打ち切る (NFR-5)。
- アイドル判定は上り / 下りとも無通信の期間で行う。TLS keep-alive やアプリケーション層のセッション状態は解釈しない ([非機能要件](non-functional.md))。

## 平文 HTTP

平文 HTTP は **1 接続 1 リクエスト** として処理し、完了後に close する。persistent connection / pipelining / HTTP/2 は対象外とする。

- `Proxy-Connection` は転送先へ送らない。`Connection` は hop-by-hop ヘッダとして扱い、`Connection` に列挙された拡張 hop-by-hop ヘッダも転送先へ送らない。
- 宛先 host は absolute-form URI を優先し、origin-form URI の場合は `Host` ヘッダから決める。
- absolute-form とみなすのは、request-target の先頭が RFC 3986 の scheme 形式に続いて `://` を持つ場合 (`^[A-Za-z][A-Za-z0-9+.-]*://` 相当の先頭一致) に限る。`/r?url=http://example.com` のように origin-form の path / query に現れる `://` では判定しない。
- ヘッダは構文解析して扱い、文字列分割だけで host / port / path を処理しない。
- リクエストボディは `Content-Length` が明示された場合だけ、そのバイト数を upstream へストリーム転送する。
- `Transfer-Encoding: chunked`、`Expect: 100-continue`、複数または不正な `Content-Length`、HTTP/1.1 で `Host` が欠落したリクエストは拒否する。ボディ境界が不明な接続を保持し続けないためである。
- upstream へ送るリクエストには `Connection: close` を付ける。
- レスポンスは、`Content-Length` があればそのバイト数で完了とし、upstream が接続を維持していてもクライアント接続を閉じる。無ければ upstream の EOF または `http_idle_timeout_ms` までクライアントへ転送する。
- ボディの上限 `max_body_bytes` は NFR-7 を参照。

### エラー時の応答コード

| 条件 | 応答 |
|------|------|
| 不正なリクエスト行、必須ヘッダ欠落、ヘッダ上限超過 | `400 Bad Request` |
| absolute-form の非 HTTP スキーム (`https://` 等) | `400 Bad Request` |
| 読み取りタイムアウト、不完全リクエスト | `408 Request Timeout` |
| 未対応 HTTP 機能 (chunked request body、Upgrade 等) | `501 Not Implemented` |
| `Expect: 100-continue` | `417 Expectation Failed` |
| 宛先ポートが許可外 (SEC-6) | `403 Forbidden` |
| 宛先 IP が内部レンジとして拒否 (SEC-7) | `403 Forbidden` |
| 名前解決失敗、接続可能な IP 宛先なし | `502 Bad Gateway` |
| upstream 接続失敗 | `502 Bad Gateway` |
| 名前解決タイムアウト、upstream 接続タイムアウト | `504 Gateway Timeout` |

### absolute-form の非 HTTP スキーム

平文 HTTP 経路に absolute-form の `https://…` (および `ftp://` / `ws://` / `wss://` 等すべての非 HTTP スキーム) が届いた場合は、`400 Bad Request` で拒否する。接続ログの `error` は `非対応スキーム: <scheme>` とする。

本プロキシは TLS を終端しない (FR-P5) ため、HTTPS は必ず `CONNECT host:443` トンネルで受ける。`https://` を平文転送経路で受理することはなく、これは意図した fail-closed の動作である。
判定はスキームで行い、forward proxy 本来の平文中継経路である absolute-form の `http://` は通常どおり通す。
WebSocket は、`wss://` は `CONNECT` 経由 (平文経路では非対応スキームとして拒否)、`http://` + `Upgrade: websocket` は `501` (FR-P7) で、どちらも平文経路では中継しない。

この拒否が観測されるのは、一部の HTTP クライアントが HTTPS をプロキシ経由で送る際に `CONNECT` を張らず、`https://` の絶対 URL・ヘッダを平文のままプロキシへ送るためである。
代表例の axios は、この regression を 1.0〜1.16.0 に抱え、v1.16.1 で修正した ([axios issue 6320](https://github.com/axios/axios/issues/6320)、[release v1.16.1](https://github.com/axios/axios/releases/tag/v1.16.1)、関連 [axios issue 4531](https://github.com/axios/axios/issues/4531))。
修正前の版は現場に残り、同様に誤投げするクライアントは axios 以外にもあり得るため、本プロキシは特定クライアントの修正に依存せず fail-closed で受ける (defense-in-depth)。

absolute-form の `https://…` が平文でプロキシに届いた時点で、URL・ヘッダ・Cookie は client→proxy 区間とプロキシ自身に既に平文で露出している。したがって `400` は「この 1 回の漏洩を防ぐ」ものではない。
`400` の価値は、(a) 平文で受けた内容をプロキシが origin 向けに TLS を起こして中継すること、つまり漏洩を正常系として追認・常態化することを避ける、(b) クライアントを是正させて将来のリクエストを止める、の 2 点にある。
これは「本プロキシは TLS を終端・復号しない」「記録粒度は宛先 `host:port` まで」という方針と直結する。

記録と漏洩防止の制約:

- request line を受信して宛先 host が判明しているので、接続ログに `dest=host:port` と要求 `User-Agent` (`ua`) を記録し、発生源 (拡張機能・WSL 側ツール等) を特定できるようにする。path / query は残さない。
- 拒否経路では path / query / Cookie / request line 全体を、接続ログ以外 (動作ログの debug / error、`400` のレスポンスボディ等) へも漏らさない。`400` 応答は本文を持たず (`Content-Length: 0`)、接続ログの `error` はスキーム名に限る。
- クライアント側の是正策は、`CONNECT` を行う proxy agent の利用である (Node.js / axios なら `proxy: false` + `https-proxy-agent`)。本プロキシ側で `https://` を平文受理する対応は行わない。

## SOCKS5 受け口

SOCKS5 は HTTP CONNECT と同じ TCP ポートで受ける (判定は「プロトコル判定」)。実装範囲は RFC 1928 の CONNECT コマンドのサブセットに限る。

- **greeting**: `VER=0x05` で、method 一覧に `0x00` (認証なし) が含まれれば `05 00` を返して受理する。含まれない (認証必須クライアント) 場合は `05 FF` (no acceptable methods) を返して切断し、接続ログ `outcome="rejected"` / `reason=socks_unsupported` を残す。ユーザ認証は実装せず、接続元フィルタ (SEC-3) で代替する。
- **request**: `VER=0x05 CMD RSV ATYP DST.ADDR DST.PORT`。
  - `RSV` は `0x00` だけを受理する。非 0 はプロトコル不正 (`REP=0x01`、`reason=request_parse_error`) とし、upstream 確立へ進めない。
  - `ATYP` は `IPv4(0x01)` / `DOMAINNAME(0x03)` / `IPv6(0x04)` を受理する。IPv6 は FR-P8 のとおり HTTP CONNECT の `[addr]:port` と同じパイプラインへ通す。
  - `CMD=CONNECT(0x01)` だけを受理する。`BIND(0x02)` / `UDP ASSOCIATE(0x03)` は `REP=0x07` (command not supported) で拒否する (`reason=socks_unsupported`)。
  - 拒否を判定する前に、ATYP に応じた `DST.ADDR` / `DST.PORT` まで request 全体を読み切ってから応答・切断する。未読バイトを残して close すると OS が FIN ではなく RST を送り、直前の拒否応答がクライアントに届く前に破棄され得るためである。
  - 残長を決められない不正な ATYP だけは、即座に `REP=0x08` (address type not supported) で切断する (`reason=request_parse_error`)。
- **確立後**: `DOMAINNAME` は Windows 側で 1 回解決し、HTTP CONNECT と同じ内部宛先フィルタ (SEC-7/8)・宛先ポート制限 (SEC-6)・候補接続を通す。upstream 確立に成功したら `REP=0x00` (`BND.ADDR=0.0.0.0`、`BND.PORT=0`) を返し、以降は CONNECT と同じ双方向中継に合流する。
- **upstream 失敗の REP**: 内部宛先 / ポート拒否は `0x02` (connection not allowed by ruleset)、名前解決 / 接続失敗は `0x04` (host unreachable)、その他は `0x01` (general failure)。
- **記録**: SOCKS には `User-Agent` に相当する情報が無いので接続ログ `ua="-"`、HTTP ステータスも無いので `status=null`、`method="SOCKS5"` とする。記録粒度は HTTP CONNECT と同じ `host:port` まで (ATYP=IPv6 は `[addr]:port`)。
- **保護**: ハンドシェイク完了までは HTTP のヘッダ読取と同じ総 deadline と per-read 沈黙検知を適用し、不完全なハンドシェイクで接続を保持し続けない (FR-P6 と対称)。

## 名前解決と候補接続

DNS は Windows 側で 1 回解決し、内部宛先判定 (SEC-7/8) を通った同じ IP アドレスへ connect する。

名前解決自体を `dns_timeout_ms` (既定 5000ms) で打ち切る。Windows リゾルバがハングしても接続枠を長時間占有しないためで、超過時は `504 Gateway Timeout` を返す。`dns_timeout_ms` は接続試行予算 (`connect_attempt_total_timeout_ms`) とは独立に持つ。

### 候補 IP の順序

適用順序は「内部宛先フィルタ (SEC-7/8) で全候補を判定 → 許可済み候補を family インターリーブ → `max_resolved_ips_to_try` の cap を適用」とする。

- インターリーブは解決結果を family で分け、先頭を IPv4 に固定し、以降は 2 family を交互に並べる。family 内の順序はリゾルバが返した順序 (Windows の getaddrinfo は RFC 6724 で並べ替え済み) を保つ。単一 family / IP リテラルでは並べ替えは起きない。
- これにより、両 family に許可済み候補があり cap が 2 以上なら、cap が片方の family だけで埋まらず、一方の family が到達不能でも他方へフォールバックできる。cap=1 では候補が 1 つしか残らないため IPv4 が選ばれる。
- 判定を先に全件行うのは、判定ループの途中で cap により打ち切ると、拒否される IP が先行した場合 (`private-v4, v6, private-v4, v6, public-v4` 等) に許可済みの片方の family だけで cap が埋まり、後方の公開 IP が評価されないまま落ちるためである。per-IP の判定は順序に依存しないので、並べ替えの位置は判定結果を変えない。
- 中継装置が先に TCP を終端する場合、接続成立後に宛先側で失敗しても次の候補は試行しない。先頭候補の選択は [ADR-0011](../adr/0011-ipv4-first-candidate-order.md) を参照。

### 接続試行の予算

候補への接続は、試行件数 (`max_resolved_ips_to_try`) と合計時間 (`connect_attempt_total_timeout_ms`) で上限を設け、`connect_timeout_ms × 候補数` を積み上げない。予算の配分は NFR-8 の 2 ラウンド方式に従う。
全候補が拒否されれば `403`、全候補が接続失敗なら `502` / `504` を返す。

upstream への TCP 接続が成立した後に相手が切断する経路 は、候補フォールバックの対象外とする。確立済みトンネルを別候補へ張り直すと非冪等な通信を壊すためである。

HTTP CONNECT・平文 HTTP・SOCKS5 は upstream 確立の処理を共有するので、上記はすべての受け口に同時に効く。

## 受け入れ基準

| ID | 基準 |
|----|------|
| AC-9 | HTTP URL へのリクエストがプロキシ経由で転送でき、対応外の HTTP 機能 (HTTP/2、WebSocket Upgrade 等) は `501 Not Implemented` で拒否される。 |
| AC-17 | 平文 HTTP の `Content-Length` 付き POST がプロキシ経由で転送でき、`Transfer-Encoding: chunked` や `Expect: 100-continue` は定義済み応答で拒否される。 |
| AC-24 | CONNECT トンネルが `connect_idle_timeout_ms` を超えて無通信の場合に切断され、設定値を延ばすと同じ無通信テストで切断までの時間が延びる。平文 HTTP では `http_idle_timeout_ms` が使われる。 |
| AC-25 | 複数 A レコードの宛先で接続失敗候補が続いても、全体接続試行上限または試行件数上限に従って `502` / `504` を返す。 |
| AC-26 | 平文 HTTP レスポンスに `Content-Length` がある場合、upstream が接続を維持しても指定バイト数の転送完了でクライアント接続を閉じる。 |
| AC-31 | 平文 HTTP の origin-form request-target に `://` を含む path / query があっても absolute-form と誤判定せず、`Host` ヘッダの宛先へ転送される。 |
| AC-49 | **SOCKS5 CONNECT 疎通**: `curl --socks5-hostname <proxy> https://example.com` / `ALL_PROXY=socks5h://<proxy>` からの CONNECT 相当の疎通が、HTTP CONNECT と同じ upstream 経路・中継で成功する。接続ログは `method="SOCKS5"` / `ua="-"` / `status=null` / `outcome="ok"` で 1 レコード残り、`dest` に `host:port` (DOMAINNAME は解決前のホスト名:port、IPv4 リテラルは `ip:port`、IPv6 は `[addr]:port`) を記録する。確立後に peer が RST で切断した場合は CONNECT と同じく `outcome="closed"` / `reason=client_reset`・`upstream_reset` になる。 |
| AC-50 | **SOCKS5 でも多層防御が HTTP 経路と同等に効く**: 接続元フィルタ (SEC-3)・宛先ポート制限 (SEC-6)・内部宛先拒否 (SEC-7/8)・DNS 解決とレンジ判定の同一 IP connect が SOCKS5 経路でも同じパイプラインを通る (ATYP=IPv6 も FR-P8 の判定を通る)。ポート / 内部宛先で拒否される場合は SOCKS reply `REP=0x02` を返し、接続ログ `outcome="rejected"` / `reason=internal_dest_denied` を残す。名前解決 / 接続失敗は `REP=0x04`。 |
| AC-51 | **SOCKS5 拒否系**: (a) 認証必須クライアント (greeting に `0x00` 無し) は `05 FF` を返して切断、(b) `CMD=BIND` / `UDP ASSOCIATE` は request 全体を読み切ってから `REP=0x07` で拒否、のそれぞれで接続ログ `outcome="rejected"` / `reason=socks_unsupported` が 1 レコード残る。不正 / 切り詰めハンドシェイクは総 deadline (`header_total_timeout_ms`) 内で打ち切られ、接続を保持し続けない (`reason=header_timeout` / `request_parse_error`)。 |
| AC-52 | **プロトコル自動判定**: 同一 listener ポートで、先頭バイト `0x05` の接続は SOCKS5、ASCII 英大文字メソッドで始まる接続は HTTP CONNECT / 平文 HTTP 経路へ振り分けられる。SOCKS5 受け口があっても HTTP CONNECT / 平文 HTTP の挙動は変わらない。 |
| AC-53 | **dual-stack の候補順序とフォールバック (FR-P8 / NFR-8)**: AAAA が先行する dual-stack 宛先で、(a) 解決結果が AAAA 多数 + A 少数でも、`max_resolved_ips_to_try` の cap 後に A 候補が最低 1 つ残り、かつ先頭候補が IPv4 になる。内部レンジで拒否される A レコードが混在し、公開 A が解決結果の後方にある場合も同様。(b) 先頭候補が接続失敗 / 無応答でも次の候補へフォールバックして接続が成立し、その所要は概ね `connect_probe_timeout_ms` 程度に留まる (先頭候補が `connect_timeout_ms` を丸ごと消費して総予算を使い切らない)。総予算が `connect_probe_timeout_ms × 候補数` より小さい設定でも、各ラウンドは残予算を残候補数で等分し、先頭候補が予算を独占しない (等分は予算配分上の保証で、実時間ではタイマ粒度により 1 試行が枠を数 ms 超え得る。総予算が候補数 × タイマ粒度を下回る極小設定では全候補に届かない)。(c) 候補が 1 つだけの宛先では probe ラウンドを行わず、`connect_timeout_ms` と総予算だけで律する。CONNECT / 平文 HTTP / SOCKS5 の 3 受け口で同時に効く。**非保証**: upstream への TCP 接続が成立した後に相手が切断する経路は候補フォールバックの対象外で、接続ログは `outcome="ok"` / `end_reason=both_eof` のまま残る。 |
