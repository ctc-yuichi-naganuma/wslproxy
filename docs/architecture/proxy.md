# 接続処理

`proxy/` / `http.rs` / `netfilter.rs` の設計。モジュール一覧は [modules.md](modules.md#proxy)、要件は [proxy.md (仕様)](../spec/proxy.md) と [security.md](../spec/security.md)。

## 接続 1 本の流れ

```
accept loop: conn_id 採番 → ConnContext 構築 → overload なら reject (spawn 前)
tokio::spawn → handle_connection
  接続元フィルタ (許可外は即切断 + rejected) → srcproc 解決 → tap Opened
  request フェーズ総 deadline を確定 → sniff_protocol (先頭 1 バイトを peek)
    0x05     → handle_socks5
    それ以外 → read_request_head → CONNECT: handle_connect / その他: http.rs
  establish_upstream → relay_and_finish
```

## 受け口の判定 (FR-P9)

- 接続元フィルタ通過・tap `Opened` の直後に、request フェーズの総 deadline (`header_total_timeout_ms`) を 1 度だけ確定する。
- 先頭 1 バイトを peek (非消費) し、`0x05` なら SOCKS5、それ以外は HTTP 経路。SOCKS5 の greeting と HTTP メソッド (ASCII 英大文字) は衝突しない。
- deadline は sniff・HTTP ヘッダ読取・SOCKS5 ハンドシェイクで共有する (`read_request_head` は引数で受ける)。受け口ごとに張り直すと実効上限が伸びるため。

## SOCKS5

- greeting (認証なし) → CONNECT request (ATYP = IPv4 / DOMAINNAME / IPv6) を読んで (host, port) を確定し、HTTP CONNECT と同じ `establish_upstream` と `relay_and_finish` に合流する。`outcome="closed"` の分類も同じ。
- HTTP ステータスが無いので接続ログは `status=null`・`ua="-"`。
- REP コードは `ProxyError.reason` から射影する: `internal_dest_denied` → `0x02`、DNS / upstream 系 → `0x04`、その他 → `0x01`。
- 方針拒否 (認証必須 = method `0xFF`、BIND / UDP ASSOCIATE = REP `0x07`) は `reason=socks_unsupported`・`outcome="rejected"`。request 全体 (ATYP に応じた DST.ADDR/PORT まで) を読み切ってから応答する。未読バイトが残ると close 時の RST で応答が消えるので、drain 待ちに頼らず構造的に避ける。
- 残長を決められない不正 ATYP だけは即 REP `0x08` で切断する (`request_parse_error`)。

## upstream の確立

### DNS

- Windows 側で IPv4/IPv6 に解決し (FR-P8)、SEC-7/8 を通った同じ IP へ connect する。
- `lookup_host` は `resolve_within` で `dns_timeout_ms` (既定 5000ms) に包み、リゾルバのハングで permit を占有しない。超過は `504`。`dns_timeout_ms` は接続試行の予算 (`connect_attempt_total_timeout_ms`) と独立。
- 失敗の詳細分類 `DnsErrorKind` は発生源が直接確定する: `resolve_within` のタイムアウト、`resolve_host` の lookup 失敗 (`classify_lookup_error`。WSAHOST_NOT_FOUND → host_not_found)、AAAA のみ、`split_host_port`。文字列から推測しない。

### 候補の順序とフィルタ (FR-P8)

`filter_candidates` が (1) 全候補を SEC-7/8 で判定 → (2) 許可済みを `interleave_by_family` で IPv4 先頭の family インターリーブ (v4, v6, v4, v6, …) に並べる → (3) `max_resolved_ips_to_try` の cap、の順で処理する。

- 判定ループで cap の break をしないことが重要。break すると、拒否 IP が先に並んだとき cap が片方の family だけで埋まる。
- cap は許可済みにだけ効くので、`rejected` / `had_internal` は常に全候補の結果。403 / 502 の分岐は順序にも cap にも依存しない。
- cap と順序を `filter_candidates` に閉じ、`connect_candidates` に cap 前の集合を渡す事故を塞ぐ。
- 全候補が拒否なら `403`、全候補が接続失敗なら `502` / `504`。

中継装置が TCP を終端する構成では、宛先に届く前に接続が成立し、後続候補を試行しない場合がある ([ADR-0011](../adr/0011-ipv4-first-candidate-order.md))。

### 接続試行の予算

- 試行件数の上限と全体のタイムアウトを設け、`connect_timeout_ms × レコード数` の長時間待ちをしない。
- 総予算は NFR-8 の 2 ラウンド方式 (probe → 残予算の等分) で配り、先頭候補が食い尽くして後続 family へフォールバックできない配分を避ける。
- seam の `connect_candidates` は `tunnel.rs` 内 private で、呼び出し元は `establish_upstream` 1 箇所に構造的に限られる。

## 内部宛先判定 (SEC-7/8)

`netfilter.rs` の `InternalDestPolicy`。Mirrored でも維持する。

- 拒否: loopback / link-local / multicast / broadcast / unspecified / RFC1918 / CGNAT (`100.64.0.0/10`)。
- 拒否: Windows ホスト自身の全アダプタのアドレス (起動時と auto 再判定時に再収集)。
- 拒否: 特殊用途レンジの静的 denylist (`0.0.0.0/8` / `192.0.0.0/24` / `192.0.2.0/24` / `198.51.100.0/24` / `203.0.113.0/24` / `198.18.0.0/15` / `192.88.99.0/24` / `240.0.0.0/4`) を OR 判定。
- IPv6: loopback / link-local / ULA / multicast / unspecified を既定拒否。IPv4-mapped / compatible、NAT64、6to4 は埋め込み IPv4 を取り出し、deny / allow の両方に同じ IPv4 規則を適用する。
- `allow_private_dest_cidrs` は両 family を受ける。
- 自前の `Cidr` で判定し、`std` の unstable な `is_benchmarking` / `is_documentation` / `is_reserved` に依存しない。
- RFC 6890 の完全網羅は謳わない (AS112 系は対象外)。IANA IPv4 Special-Purpose Address Registry の他の非公開用途レンジは、互換性影響を確認しながら追加できる。

## 中継

- `copy_bidirectional` だけには頼らない。`connect_idle_timeout_ms` を正しく扱うため、上り・下りとも無通信の期間を測れる独自のコピー処理を使う。
- 上り/下りのバイト数を記録する。write がタイムアウト・shutdown・I/O 失敗で打ち切られても、実際に送れた分までを計上する。
- `CONNECT host:443\r\n\r\n` と TLS ClientHello が 1 回の read に併合されても、先読みバイトを落とさず、200 応答後に upstream へ先に送ってから中継する (平文 HTTP と対称)。
- 各 write は `write_timeout_ms` と shutdown に競合させ、backpressure で詰まった write をアイドル (既定 30 分) ではなく `write_timeout_ms` で打ち切る。CONNECT の 200 応答、拒否・エラーの HTTP 応答、SOCKS5 の method 選択 / REP 応答も同じ (NFR-5)。
- 片側の EOF (half-close) では対応する peer の書込側だけ shutdown して FIN を伝え、逆方向は自身の EOF / アイドル / shutdown まで続ける。送信後に half-close して応答を待つプロトコル (gRPC など) の応答を切り詰めないため。
- `relay` は終了理由 `RelayEnd` (`BothEof` / `IdleTimeout` / `Shutdown` / `Closed(ClosedReason, 詳細)` / `Error`) を返し、`relay.closed` の `end_reason` と接続ログの outcome / reason をこの 1 つから導く。
- peer の reset / abort は `closed_reason_for(RelayPeer, io::ErrorKind)` が `ConnectionReset` / `ConnectionAborted` を発生源で判定する。client 側は reset と abort を区別し、upstream 側は `upstream_reset` に束ねる ([ADR-0009](../adr/0009-closed-outcome-for-peer-reset.md))。

## 接続ログの発行 (ConnContext)

- 接続 1 本の不変文脈 (`conn_id` / `client` / `start` / `method` / `dest` / `ua`) を owned で持つ。`tokio::spawn` の境界を move で跨ぐため借用を持たず、`&LogManager` は finish の引数で受ける。
- accept loop の採番直後に作り、overload 拒否 (spawn 前) を含む全発行点を `finish_ok` / `finish_fault` / `reject` に統一する。すべて `ConnLog::new` を通る。
- 失敗は `ConnFault` (outcome + `reason` + `error` を対で持ち、`From<&ProxyError>` で射影。`Ok` は表現不能) が運ぶ。`Closed` を作れるのは `ClosedReason` を要求する `ConnFault::closed` (relay 経路) だけ。
- `finish_ok` は reason / error を受けないので `outcome=Ok ⟺ reason=None` がコンパイル時に閉じる。`ConnLog::new` の assert は最終防壁 ([logging.md](logging.md#接続ログの不変条件))。
- proxy 側の失敗は `ProxyError { kind: FailureKind {Rejected, Error} }`。常に失敗で、構築入口は `rejected()` / `error()`。outcome へは `outcome()` で射影する。
