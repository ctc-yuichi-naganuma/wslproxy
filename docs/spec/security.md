# アクセス制御 / セキュリティ (SEC)

接続元を自分の WSL に限定し、**open forward proxy にしない**。
組織ネットワーク内の open proxy は踏み台化・経由元偽装・横展開の足場となり、監査指摘の対象となる。そのため複数の層で防御する。

- OS: NAT ではファイアウォールで inbound を WSL サブネットに限る (SEC-2)。Mirrored では loopback に bind する。
- アプリ: 接続元 IP のフィルタ (SEC-3)、宛先ポートの制限 (SEC-6)、内部宛先の拒否 (SEC-7/8)。

これらは HTTP CONNECT・平文 HTTP・SOCKS5 の全受け口に同じく適用する ([プロキシ動作](proxy.md))。
ログに記録しない情報は [ロギング](logging.md)、ライブトラフィックの listener の防御は [ライブトラフィック](live-traffic.md) を参照。

## 要件

| ID | 要件 | 優先度 |
|----|------|--------|
| SEC-1 | 接続元を WSL から到達するために必要な範囲へ限定する。NAT では WSL サブネット、Mirrored では loopback からの接続だけを既定で許可する。 | 必須 |
| SEC-2 | NAT で vEthernet(WSL) IP に bind する場合は、Windows ファイアウォールで inbound `<port>` を WSL サブネットだけに許可する (OS による強制)。Mirrored で loopback に bind する場合は LAN 向け inbound 規則を追加しない。本アプリは firewall 規則を作成せず、運用手順で設定・検証する (自動作成支援は**未実装**)。 | 必須・最優先 |
| SEC-3 | アプリ層でも接続元 IP をフィルタし、対象外は即切断して `rejected` ログを残す (多層防御)。 | 必須 |
| SEC-4 | 許可元は設定可能とする。`network_mode=nat` を明示した場合は `allow_cidr` の明示を必須とし、`network_mode=mirrored` を明示した場合は loopback だけを既定で許可する。既定の `network_mode=auto` では NAT 判定時に vEthernet(WSL) から `allow_cidr` を検出する。NAT と判定したがアダプタが不在の場合は起動失敗にせず出現まで待機し、候補が複数で一意に決められない場合だけ起動失敗とする ([ネットワークモード](network.md#auto-の判定))。 | 必須 |
| SEC-5 | バインド先は `0.0.0.0` ではなく、NAT では vEthernet(WSL) アダプタ IP、Mirrored では `127.0.0.1` を既定とする。`network_mode=nat` を明示した場合は `listen_addr` の明示を必須とし、既定の `network_mode=auto` では未指定時に自動決定する。 | 必須 |
| SEC-6 | 宛先ポートを既定で 80/443 だけに制限し、設定で変更可能にする。`allow_dest_ports` に `0` を含む指定は無効ポートとして起動失敗にする。 | 必須 |
| SEC-7 | 宛先 IP が loopback、link-local、multicast、unspecified、Windows ホスト自身、IPv4 の broadcast / RFC1918 / CGNAT (`100.64.0.0/10`)、IPv6 の ULA (`fc00::/7`) などの内部・特殊用途レンジに解決される場合は既定で拒否する。IPv4-mapped / IPv4-compatible IPv6、well-known NAT64 (`64:ff9b::/96`)、6to4 (`2002::/16`) は埋め込まれた IPv4 を取り出し、拒否と `allow_private_dest_cidrs` の双方で同じ IPv4 規則を適用する。IPv4 の追加拒否レンジは `0.0.0.0/8`、`192.0.0.0/24`、TEST-NET、`198.18.0.0/15`、`192.88.99.0/24`、`240.0.0.0/4` とする。DNS は Windows 側プロキシで 1 回解決し、内部レンジ判定を通った同じ IPv4/IPv6 アドレスへ connect する。 | 必須 (既定有効) |
| SEC-8 | 内部宛先への例外が必要な場合は、`reject_private_destinations` 全体を無効化するのではなく、`allow_private_dest_cidrs` / `allow_private_dest_hosts` で最小範囲を明示許可できるようにする。既定は空リストとする。 | 必須 |

## 接続元の制限

モード別の `listen_addr` / 許可元の既定と、明示時の検証規則は [ネットワークモード](network.md#モード別の待受パラメータ) にある。

- listener は IPv4 だけで、IPv6 の接続元は拒否する (接続ログ `reason=ipv6_rejected`)。
- 接続元フィルタで拒否した接続は、宛先を確定できないので接続ログに `method="UNKNOWN"` / `dest="-"` で記録する。
- NAT の `allow_cidr` は実際の WSL サブネットに合わせ、広すぎる CIDR は避ける。auto NAT では検出サブネットを超える許可はしない。

### ファイアウォール (運用前提)

NAT では WSL から Windows 側 `127.0.0.1` に到達できないため、vEthernet(WSL) IP への bind が必須で、Windows ファイアウォール (Hyper-V ファイアウォールが有効な環境ではその側も) の inbound 許可が前提になる。

- 規則は `<port>` + WSL サブネット限定とし、`172.16.0.0/12` のような広い範囲を使わない。
- プロファイルは Private と Public の両方を対象にする。許可ダイアログを Private ネットワーク上で許可しただけでは Public に許可が入らず、Public と判定されたネットワークで WSL から到達できなくなるためである。Domain プロファイルを含めるかは組織ポリシーに従う。
- ダブルクリック起動時の許可ダイアログで許可すると、ポート規則ではなく `wslproxy.exe` のプログラム許可として登録されることがある。管理しやすさと最小許可のため、ポート + サブネット限定の規則を明示的に作ることを推奨する。
- `wslproxy` に対する Block 規則があれば到達できない。
- Hyper-V ファイアウォールで個別許可が必要な環境では、WSL の VMCreatorId を対象にした規則も追加する。固定 GUID は使わず実環境の ID を確認する。
- Mirrored で `127.0.0.1` に bind する場合は、LAN から到達可能な inbound 許可規則を追加しない。WSL から届かない場合は Mirrored が有効か、Hyper-V ファイアウォールの localhost 通信が許可されているかを確認する。

手順は [利用者ガイド](../user-guide/README.txt) の 10 章を参照。

## 宛先の制限

- 宛先ポートは `allow_dest_ports` (既定 `[80, 443]`。空にはできない) で制限し、許可外は `403` で拒否する。
- 内部宛先の判定には、loopback / link-local / multicast / broadcast / unspecified / RFC1918 / CGNAT に加えて、Windows ホスト自身の全ローカルアダプタのアドレスを使う。ホスト自身のアドレスは起動時と `network_mode=auto` の再判定時に収集し直す。
- 特殊用途レンジの拒否対象は `0.0.0.0/8` / `192.0.0.0/24` / TEST-NET の 3 つ (`192.0.2.0/24`・`198.51.100.0/24`・`203.0.113.0/24`) / benchmarking `198.18.0.0/15` / `192.88.99.0/24` / `240.0.0.0/4` で、静的な CIDR 拒否リストとして OR 判定する。
- RFC 6890 の完全網羅は謳わない (AS112 系は拒否対象に含めない)。IANA IPv4 Special-Purpose Address Registry の他の非公開用途レンジは、互換性への影響を確認しながら既定拒否へ加え得る。
- Mirrored でもこの判定を維持する。
- 解決結果の全候補を先に判定してから接続候補を絞る ([プロキシ動作](proxy.md#候補-ip-の順序))。全候補が拒否されれば `403` で、接続ログは `outcome="rejected"` / `reason=internal_dest_denied` とする。

ホスト自身の IP アドレスの列挙は SEC-7 の必須入力である。

- 起動時に列挙できない場合は、ホスト自身の GUA を外部アドレスと誤認しないよう起動を fail-closed で拒否し、always-on イベント `net.host_addrs_collect_failed` を記録する。
- auto の再評価時に再列挙が失敗した場合は、直前の正常な集合を保ち、理由が変わったときだけ always-on イベント `net.host_addrs_refresh_failed` を記録する。空集合への置き換えは行わない。

## 残存リスク

- プロキシ認証は行わない。NAT では許可 CIDR 内の WSL から到達できる任意のプロセス、Mirrored では同じ Windows ホスト上の loopback に到達できるプロセスも、このプロキシを利用できる。接続元フィルタ、loopback bind、宛先制限でリスクを下げる前提である。
- 組織内部で GUA を内部用途へ割り当てている場合、一般の外部 GUA とアドレス属性だけでは区別できない。Windows ホスト自身との完全一致以外の内部 GUA を拒否するには、`allow_private_dest_cidrs` ではなく上位のファイアウォール等で制限する必要がある。

## 受け入れ基準

| ID | 基準 |
|----|------|
| AC-2 | 運用検証: 同一 LAN の別端末から `<port>` へ接続できない (手動設定した SEC-2 とアプリ層の SEC-3 が機能している)。 |
| AC-5 | 許可外の接続元が `rejected` として記録され、中継されない。 |
| AC-12 | NAT では明示した vEthernet(WSL) の Windows 側 IP に bind し、Mirrored では既定で `127.0.0.1` に bind する。どちらも `0.0.0.0` では listen しない (SEC-5)。 |
| AC-13 | CONNECT で許可外ポート (例: `:22`) への接続が `403` で拒否され、`rejected` として記録される (SEC-6)。平文 HTTP にも同じ制限を適用する。 |
| AC-14 | 宛先が `127.0.0.1` / RFC1918 / CGNAT (`100.64.0.0/10`) / Windows ホスト自身などの内部・特殊用途 IP に解決される場合、既定で `403` となり中継されない (SEC-7)。特殊用途レンジ (`0.0.0.0/8` / `192.0.0.0/24` / TEST-NET `192.0.2.0/24`・`198.51.100.0/24`・`203.0.113.0/24` / benchmarking `198.18.0.0/15` / `192.88.99.0/24` / `240.0.0.0/4`) も同様に `403` となる (RFC 6890 の完全網羅は謳わず、AS112 系は含めない)。 |
| AC-21 | 内部宛先は既定で拒否されるが、`allow_private_dest_cidrs` / `allow_private_dest_hosts` に明示した宛先だけは許可される。 |
| AC-22 | 運用検証: Mirrored で既定設定を使う場合、同一 LAN の別端末から `<port>` へ接続できず、WSL からは `127.0.0.1:<port>` で接続できる。 |
| AC-33 | `network_mode=auto` の再判定時には Windows ホスト自身の IPv4 アドレス集合も更新され、再判定後に追加されたホスト自 IP への宛先接続は既定で拒否される。 |

手動検証: `curl -v https://198.18.0.1` のような特殊用途レンジ宛ての CONNECT / HTTP が `403` で拒否されて `rejected` ログに残ること、`allow_private_dest_cidrs` に当該レンジを明示すると許可されることを確かめる。
