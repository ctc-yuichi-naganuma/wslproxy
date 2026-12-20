# WSL 側設定とネットワークモード (FR-W)

WSL 側はプロキシ環境変数を wslproxy の入口へ向ける。入口は WSL のネットワークモードで変わる。

- NAT: WSL から見た NAT デフォルトゲートウェイ IP (Windows 側 vEthernet(WSL) IP) で到達する。
- Mirrored: WSL から Windows の `127.0.0.1` / `localhost` で到達する。

wslproxy 側は `network_mode` (`auto` / `nat` / `mirrored`) で待受を決める。既定は `auto` で、`.wslconfig` の `networkingMode` から NAT / Mirrored を判定する。
WSL 側の具体的な設定手順は [利用者ガイド](../user-guide/README.txt) の 8 章を参照。

## 要件

| ID | 要件 |
|----|------|
| FR-W1 | WSL の `http_proxy` / `https_proxy` を、ネットワークモードに応じた Windows 側プロキシ URL に設定する。 |
| FR-W2 | NAT モードでは `http://<WSL NAT GW IP>:<port>` を使う。これは WSL から見た NAT デフォルトゲートウェイ IP (Windows 側 vEthernet IP) であり、`ip -4 route show default` から動的に取得する (再起動で変わるため固定しない)。 |
| FR-W3 | WSL 側の `no_proxy` / `NO_PROXY` を設定し、localhost・loopback・WSL 内ローカル開発用途の通信をプロキシへ流さない。 |
| FR-W4 | Netskope が TLS 復号・証明書差し替えを行う環境では、Netskope の Root / Intermediate CA を WSL の OS 信頼ストアに登録する。Java を使う場合は Java truststore へも登録する。 |
| FR-W5 | Mirrored モードでは `http://127.0.0.1:<port>` または `http://localhost:<port>` を使う。Windows 側プロキシは原則として loopback にのみ bind する。 |

`http_proxy` を尊重するのは proxy-aware なアプリ (curl, git, apt, 各言語の HTTP クライアント等) だけである。
`http_proxy` を見ず `ALL_PROXY` / SOCKS だけを喋るツール (一部の Go 製 CLI、`ssh ProxyCommand` 等) は SOCKS5 受け口 (FR-P9) で拾える。いずれのプロトコルにも該当しない生 TCP/UDP を直接張るアプリは対象外である ([スコープ外](README.md#スコープ外))。

WSL 内の別サービス、ローカル開発用ホスト名、組織内ドメインなど、プロキシ経由にしたくない宛先は `no_proxy` に加える。`no_proxy` に入っていない内部宛先はプロキシ経由になり、SEC-7 により拒否され得る。

Netskope CA は Windows の証明書ストアに入っていても WSL の Linux trust store には自動反映されない。TLS を検証するのは WSL 側アプリケーションなので、WSL 側へ登録する (手順は利用者ガイドの 9 章)。

## モード別の待受パラメータ

`network_mode` の既定は `auto` で、CLI も TOML も指定しない (設定ファイル不在を含む) 場合は `auto` で起動する (FR-C6)。`nat` / `mirrored` を明示した場合はそのモードに固定し、監視・再判定を行わない。

| モード | `listen_addr` | 許可元 | 備考 |
|--------|---------------|--------|------|
| `nat` (明示) | 明示必須 | `allow_cidr` 明示必須 | どちらかが未指定なら起動失敗。`listen_addr ∈ allow_cidr` を要求する。FW 規則が前提 (SEC-2)。 |
| `mirrored` (明示) | 既定 `127.0.0.1` | 既定 `allow_loopback_clients=true`、`allow_cidr` 未指定 | loopback 以外への bind は明示時だけ許可し、起動時に警告する。 |
| `auto` (既定) | 判定結果から自動決定 | 判定結果から自動決定 | 下記「auto の判定」。 |

明示設定でも検出値でも、値が `0.0.0.0` や IPv6 の場合、または NAT で CIDR と listen address が整合しない場合は起動失敗する (SEC-5)。

Mirrored は Windows 11 22H2 以降かつ WSL 側のサポートが必要で、環境によっては NAT へフォールバックする可能性がある。auto は `.wslconfig` の宣言を判定源にするだけで、OS が実際に Mirrored を適用したかまでは検出しない。WSL から `127.0.0.1:<port>` に到達できることを手動で確認する (確実を期すなら `network_mode=mirrored` を明示する)。

## auto の判定

auto は `.wslconfig` の `networkingMode` を判定源としてモードを決め、NAT のときだけ vEthernet(WSL) アダプタから `listen_addr` / `allow_cidr` を算出する。

判定は基本的に fail-closed とする。確証が得られない場合 (参照先 `.wslconfig` の未解決・読取不可・未対応値、NAT で候補アダプタが複数) は、明示設定を促して起動失敗する。
例外として、NAT と判定したが vEthernet(WSL) アダプタが不在の場合は起動失敗にせず、アダプタが現れるまで待機する (「vEthernet 出現待ち」)。ログオン直後で WSL がまだ起動しておらず、NAT アダプタが未生成のケースを正常系として扱うためである。
稼働中も `.wslconfig` の変更を監視し、モード変更に追従する。明示設定 (`nat` / `mirrored`) が常に escape hatch になる。

### アダプタの有無でモードを判定しない

`vEthernet (WSL)` / `vEthernet (WSL (Hyper-V firewall))` アダプタは、NAT モードで WSL を起動したときに作られる Hyper-V 仮想スイッチのホスト側 vNIC である。

- 一度作られると、環境によっては `wsl --shutdown` でも消えない。新しめの Store 版 WSL では、`wsl --shutdown` 後のユーティリティ VM 停止に伴って自動削除される環境もある。
- Windows 再起動で消える。
- `.wslconfig` を Mirrored に変えても NAT 由来のアダプタが残り、Mirrored 構成下でも `ipconfig` に現れ得る。クリーンな Mirrored (Windows 再起動後に Mirrored で WSL を起動) では稼働中でも不在である。
- 実体は、NAT 起動時に WSL サービスが HNS (Host Network Service) に作らせる HNS ネットワーク (名前は環境により `WSL` または `WSL (Hyper-V firewall)`) のホスト側 vNIC である。管理者 PowerShell の `Remove-HnsNetwork` で親ごと Windows 再起動なしに削除でき、次回 NAT で WSL を起動すれば再作成される (手順は利用者ガイドの 12 章)。再作成時に NAT サブネットが変わり得る。

したがってアダプタの有無はモードの指標にならない。アダプタは NAT と判明した後に接続パラメータを算出する材料としてだけ使う。

### 判定源

参照する `.wslconfig` のパスは FR-C10 の順 (CLI `--wslconfig-path` > TOML `wslconfig_path` > 実行プロセスの `%USERPROFILE%\.wslconfig`) で解決し、`[wsl2] networkingMode` を読む。

- `mirrored` (大文字小文字無視) → Mirrored。
- `nat` / キー無し / 解決したパスにファイルが存在しない → NAT (WSL の既定が NAT のため)。ファイル不在は正常な NAT 構成であり、起動失敗にしない。
- 参照先パスを解決できない (例: `%USERPROFILE%` が無く、CLI・TOML の指定も無い) → 判定不能 (fail-closed)。
- 解決したファイルが存在するのに読めない (権限等の I/O エラー)、`virtioproxy` などの未対応値、解析不能 → 判定不能 (fail-closed)。

`.wslconfig` は `[wsl2] networkingMode` を単純な `key = value` として読み、行内の最初の `;` / `#` 以降をコメントとして除く。有効値は `nat` / `mirrored` だけで、引用符で囲んだ値や値中に `;` / `#` を含む形式 (例: `networkingMode = "mirrored#x"`) はサポートしない。一般的な INI parser の全機能は再現しない。

NAT のとき、次をすべて満たす vEthernet(WSL) アダプタを 1 つ特定し、ホスト IPv4 を `listen_addr`、そのネットワーク (ホスト IPv4 を adapter prefix でマスク) を `allow_cidr` とする。

- up・IPv4 unicast・RFC1918 で、フレンドリ名 / 説明が WSL の Hyper-V vEthernet パターン (例: `vEthernet (WSL`…) に一致する。IPv6・link-local (169.254.0.0/16)・down は対象外。
- 候補が一意に存在: そのアダプタからパラメータを算出する。
- 候補が不在 (0 件): 起動失敗にせず、出現まで待機する。
- 候補が複数: 一意に決められないため起動失敗 (ambiguous)。候補一覧をログに出し、`network_mode` / `listen_addr` の明示を促す。

### 判定マトリクス

| `.wslconfig` networkingMode | vEthernet(WSL) アダプタ | 判定 |
|---|---|---|
| `mirrored` | 有無を問わない | **Mirrored** (`listen_addr=127.0.0.1` / `allow_loopback_clients=true`) |
| `nat` / 記述なし | 一意に存在 | **NAT** (アダプタから `listen_addr` / `allow_cidr` を算出。FW 規則が前提 (SEC-2)) |
| `nat` / 記述なし | 不在 (0 件) | 致命終了しない・仮 bind もしない。listener を bind せず待機中 (listen なし) とし、出現したら検出アドレスへ bind して実行中にする。待機中に `.wslconfig` が `mirrored` へ変われば `127.0.0.1` へ bind する。稼働中の再判定で不在 / 曖昧になった場合は現行 bind を維持する。 |
| `nat` / 記述なし | 複数 | **起動失敗 (ambiguous)**。候補一覧 (名前 / IPv4 / prefix) をログに出す。 |
| パス未解決 / 読取不可 / 未対応値 | — | **起動失敗**。対象パスと原因をログに出し、`wslconfig_path` の指定または `network_mode` の明示を促す。ファイルが存在しないだけなら起動失敗にせず NAT とする。 |

### パラメータの解決と上書き

auto NAT のパラメータは、通常の優先順位 (CLI > TOML > 既定。FR-C3) とは扱いを分ける。

- **`listen_addr`**: vEthernet(WSL) の検出値を使う。到達性の唯一の正は実在する vEthernet ホスト IP で、明示値は失効すると到達不能になるためである。CLI / TOML で明示しても auto では採用せず、明示があれば「auto では無視・固定は `network_mode=nat`」をログに残す。これは FR-C3 の明示的な例外である。
- **`allow_cidr`**: 既定は検出したアダプタネットワーク。明示がある場合は検出ネットワークとの積を採る。明示が検出ネットワークの部分集合なら絞り込みを尊重してその値を使い、検出より広い / 重ならない場合は警告して検出ネットワークを使う。open proxy を防ぐため、検出サブネットを超える許可はしない。
- 値を恒久的に固定したい (検出を一切使わない) 場合は `network_mode=nat` を明示する。
- アダプタ不在のときに、明示値で仮 bind することはしない。

auto Mirrored では、`listen_addr` の明示が既定の loopback を上書きする (警告つき)。

SEC-5 の検証 (`0.0.0.0` / IPv6 拒否) は明示値・検出値とも必ず通す。`listen_addr` と `allow_cidr` の整合は、auto NAT では「`listen_addr ∈ 検出ネットワーク` かつ `allow_cidr ⊆ 検出ネットワーク`」とする。`allow_cidr` をゲートウェイ IP を含まない部分集合へ絞っても弾かれないようにするためで、明示 `nat` の `listen_addr ∈ allow_cidr` とは別のルールである。

NAT で算出した `allow_cidr` が極端に広い (prefix が /16 より短い) 場合は警告する。Mirrored で loopback 以外に bind する設定も、明示 mirrored と同じく警告する。

起動時と再判定時に、決定したモード・`listen_addr`・`allow_cidr`・参照した `networkingMode` の値をログに出し (`net.auto_decided`)、運用者が検証できるようにする。

### 実行ユーザーと `.wslconfig`

`.wslconfig` は通常、WSL を使うログインユーザーの `%USERPROFILE%` 配下にある。常駐アプリはログインユーザーとして動くので、省略時はそのユーザーの `%USERPROFILE%\.wslconfig` を読む。

WSL 実行ユーザーと常駐アプリの実行ユーザーが異なる運用では、`--wslconfig-path` または `wslconfig_path` で対象ユーザーの `.wslconfig` を明示する。読めない場合は起動失敗し、エラーに対象パスと原因を含める。

参照先の解決と Netskope ステアリングの可否は別の問題である。後者はステアリングのスコープに依存し、環境ごとに実測する ([制約・前提](non-functional.md#制約前提))。

### 動的な再判定

FR-C10 で解決した `.wslconfig` を `auto_poll_interval_ms` 間隔のポーリングで監視し、`networkingMode` の変化を検知したら判定マトリクスで再判定する。再評価のきっかけは状態で 2 つに分かれる。

- **定常** (解決値が実 listener に bind 確定済み): `.wslconfig` の mtime が変わったときだけ再評価 (アダプタ列挙) する。
- **未解決 (切替保留)** (待機中、継続対象の読取不可・曖昧、または判定は解決したが新アドレスへまだ bind できていない): 現行 listener を維持したまま、mtime が変わらなくても毎ポーリング再評価を続け、vEthernet の出現や曖昧さの解消を検知し続ける。判定が解決し実 bind が確定したら定常へ戻る。

監視はポーリングを正とし、稼働中も待機中も同じ間隔・同じ機構を使う。定常時の負荷は数秒に 1 回の `.wslconfig` の stat で、切替保留中だけアダプタ列挙を伴う。`.wslconfig` の変更は `wsl --shutdown` → WSL 再起動まで実ネットワークに反映されないので、検知遅延 (最大 `auto_poll_interval_ms`) はその手順に埋もれる。
OS のファイル変更通知 (`ReadDirectoryChangesW` 等) は採用しない。(a) 待機中のアダプタ出現はファイル通知で検知できずポーリングが必須、(b) 通知バッファ溢れやネットワークパス上の `.wslconfig` ではフォールバック走査が結局必要、(c) 外部プロセスの非アトミック書換で過渡通知が多発する、ためで、機構を二重にしても実益が乏しい。

決定モードまたは `listen_addr` / `allow_cidr` が実際に変わり、新アドレスへの bind が確定した場合は、listener を新アドレスへ貼り替える (例: Mirrored bind 中に `.wslconfig` を NAT へ変え、vEthernet が出現した)。

- 貼り替えは bind-before-drop で行う。新アドレスを先に bind し、成功したときだけ現行の listener を止めて差し替える (`listener.rebinding`)。
- 新 bind に失敗したら現行の listener を維持して失敗を記録し (`listener.rebind_error`)、次のポーリングで再試行する。再試行中も稼働中の listener を落とさない。
- 確立済みの接続 (CONNECT トンネル等) は listener と独立なので、貼り替え時に強制切断せず、各接続のタイムアウト / 完了に委ねる。新規接続だけが新アドレスで受けられる。

再判定は常駐稼働を壊さない。再判定が読取不可・曖昧 (NAT と判定したがアダプタが不在 / 複数を含む) になったときは、最後に成功した bind を維持してエラーをログに残す (`net.reevaluate_error`。間引いて出す)。プロセスを落とさず、稼働中の listener を待機状態へ落とさない。
ここでの「維持」は listener を落とさない意味で、再評価そのものは止めない。これにより、NAT bind 中にアダプタが一瞬消えた場合 (同じ値へ戻る / 待機継続) は貼り替えず、Mirrored → NAT → アダプタ出現 (異なる値) では貼り替える。

運用上は「`.wslconfig` を書き換える → `wsl --shutdown` → WSL 再起動」をセットで行い、貼り替え後に WSL から到達できることを確かめる。

#### `.wslconfig` を外部プロセスが書き換える環境

端末によっては別プロセスが `.wslconfig` を書き換える (例: `networkingMode=Mirrored` の行が一時的に消え、後で復元される)。書換は mtime を変えて再判定を誘発し、非アトミックな書込みの途中状態を読むと「キー無し = NAT」と瞬間的に誤読し得る。

- 稼働中の再判定であれば、上記の規則で現行 (Mirrored) の bind を維持する。
- 起動直後の誤読では、一時的に vEthernet 出現待ちに入り、`.wslconfig` が `mirrored` に戻り次第 loopback bind へ復帰する。listen 開始が一時的に遅れ得る。
- NAT 由来のアダプタが残っている環境では、誤読時に待機ではなく、残存アダプタの IP へ bind してしまい、誤読が解消するまで到達できない listen になる。

実モードが Mirrored で `.wslconfig` が外部管理される環境では、`network_mode=mirrored` を明示して auto の NAT 分岐自体を避けるのが堅実である。残存アダプタは手動で削除できる (利用者ガイドの 12 章)。

### vEthernet 出現待ち

auto で起動し (無引数起動・ダブルクリック・起動時上書き付きのいずれも含む)、NAT と判定したが vEthernet(WSL) アダプタがまだ存在しない場合は、起動失敗にせず、仮 bind もせず、アダプタが現れるまでポーリングして待機する。待機中は listener を一切 bind しない。
アダプタ不在の窓では WSL もまだ NAT で起動しておらず、接続してくるクライアントがいないため、早期に listen する実利が無い。config に `listen_addr` / `allow_cidr` があっても、それで仮 listen しない。固定アドレスで即 listen したい場合は `network_mode=nat` を明示する。

- **適用範囲**: 待機 (listener を bind しない状態) は、まだ一度も検出値で bind に成功していない起動時だけに適用する。稼働中の再判定でアダプタが不在 / 曖昧になった場合は、現行 listener を維持したまま再評価を続ける (切替保留)。起動時の待機との違いは「現行 listener を落とすか」だけで、「再評価を止めるか」ではない。
- **切替保留の表示**: 稼働中の切替保留は状態を実行中のまま保つ (`状態` / トレイを「待機中」に落とさない)。トレイのツールチップに「実行中 (切替待ち: 理由)」を併記し、状態バッジを緑 / 水色のツートーンにし、`状態` ダイアログに `切替保留` 行 (待機なら出現待ちの理由、判定不能ならその理由、bind 未確定なら貼り替え待ちのターゲット) を出す (FR-A10 / FR-A13)。貼り替え確定 (bind 成功) または定常復帰で表示は消える。
- **待機状態の表現**: 待機中もトレイは起動したままで、状態は `エラー` ではなく待機中とし、「vEthernet(WSL) 出現待ち」と理由をトレイ / `状態` に出す。listener が無いので listen アドレスは「未確定」とする。auto のモード判定・vEthernet 検出・待機・ambiguous エラーはすべてトレイ起動後の状態機械で扱い、トレイ前の無音終了にしない。
- **待機ログの間引き**: 待機が長引いてもログを毎ポーリングで出さず、待機開始時と一定間隔 (数分ごと) に間引いて記録する。状態遷移 (待機開始 / bind 成功 / ambiguous) は毎回記録する。トレイのツールチップは常に待機理由を表示する。
- **ポーリング間隔**: `auto_poll_interval_ms` (既定 5000ms) を使う。1000ms 未満・0・負値は既定 5000ms に丸めて警告する。上限は設けないが、極端に長い値はモード切替の追従を遅らせる旨を起動時に警告する。同じ間隔で `.wslconfig` の変更も検知する。バックオフはせず一定間隔とする。
- **出現時**: アダプタが一意に出現したら検出パラメータを算出し、検出した vEthernet アドレスへ bind して実行中にする (明示 `allow_cidr` があれば検出ネットワークとの積)。出現したアダプタが複数なら ambiguous として待機を終え、エラー状態にする (トレイは維持)。
- **待機中の `.wslconfig` 変更**: `mirrored` へ変わったら Mirrored と判定して `127.0.0.1` に bind し、待機を終える。
- **制御との関係**: 待機中も通常の制御に応答する。トレイ `再起動` は設定を読み直して再判定し (モードが変わるか vEthernet が一意に出ていれば bind、NAT のままアダプタ不在なら待機を続ける)、`一時停止` で待機を止め (再開は `開始`)、`終了` で終了でき、`状態` は待機理由を返す。

## 受け入れ基準

| ID | 基準 |
|----|------|
| AC-1 | NAT では `http://<WSL NAT GW IP>:<port>`、Mirrored では `http://127.0.0.1:<port>` を WSL の proxy URL に設定し、WSL から `curl https://example.com` がプロキシ経由で成功し、Netskope のログ / ポリシーに該当通信が現れる。TLS 復号環境では WSL の CA 登録後に検証する。バックグラウンド常駐で同等に検証する。 |
| AC-3 | 運用検証: 対象ネットワークモード (NAT または Mirrored) で localhost デバッグ (Java attach 等) が正常動作する。 |
| AC-10 | セットアップ検証: `localhost` / `127.0.0.1` 宛ての HTTP 通信が `no_proxy` によりプロキシへ流れない。 |
| AC-11 | `network_mode=auto` (既定モード) で NAT / Mirrored が判定マトリクスどおりに決定され、`listen_addr` / 許可元条件がモードに応じて自動決定される。判定不能 (参照先未解決・読取不可・未対応値・NAT で候補複数) の場合は明示設定を促すエラーで起動失敗する。ただし NAT 判定で vEthernet(WSL) が不在の場合は起動失敗せず、出現までポーリング待機する。 |
| AC-16 | セットアップ検証: WSL 内の別サービスやローカル開発用 IP / ホスト名を `no_proxy` に入れた場合、その通信がプロキシに流れず直接到達する。 |
| AC-19 | `network_mode=nat` 明示で `listen_addr` / `allow_cidr` が未指定の場合、明示設定を促すエラーで起動失敗する。`network_mode=mirrored` では vEthernet 検出に依存せず `127.0.0.1` bind で起動できる。auto では vEthernet(WSL) 候補が複数件で一意に決められない場合に起動失敗するが、0 件 (不在) の場合は起動失敗せずアダプタ出現まで待機する。 |
| AC-23 | 運用検証: Mirrored では、プロキシなしの WSL 直接 egress とプロキシ経由 egress の両方で Netskope ステアリング有無を確認し、プロキシ介在が必要かを環境ごとに記録する。 |
| AC-27 | `network_mode=auto` で `.wslconfig` の `networkingMode` が `nat` または記述なしの場合、NAT と判定し、一意な vEthernet(WSL) アダプタのホスト IPv4 が `listen_addr`、そのネットワークが `allow_cidr` として採用される (FW 規則が前提)。auto NAT の `listen_addr` は検出値が優先し、明示 `listen_addr` は採用されない (固定は `network_mode=nat`)。明示 `allow_cidr` は検出ネットワークの部分集合なら絞り込みが尊重され (検出網との積)、超える / 重ならない場合は警告して検出網を使う。検出値・絞り込み値とも SEC-5 検証 (auto NAT では `listen_addr ∈ 検出網` / `allow_cidr ⊆ 検出網`) を通る。 |
| AC-28 | `network_mode=auto` で `.wslconfig` の `networkingMode=mirrored` の場合、vEthernet(WSL) アダプタの有無に関わらず Mirrored と判定し `127.0.0.1` に bind する。 |
| AC-29 | `network_mode=auto` で参照先 `.wslconfig` (FR-C10 の順で解決) を解決できない、または解決したファイルが存在するのに読めない / 未対応値、または NAT なのに vEthernet(WSL) 候補が複数の場合、理由 (対象パスを含む) をログに出して明示設定を促すエラーで起動失敗する。NAT 判定で vEthernet(WSL) 候補が不在 (0 件) の場合は起動失敗にせず、アダプタ出現までポーリング待機する。解決したパスにファイルが存在しないだけの場合は NAT 既定として扱う。 |
| AC-30 | `network_mode=auto` で稼働中に `.wslconfig` の `networkingMode` を変更し WSL を再起動すると、プロキシが再判定して listener を新モードのアドレスへ貼り替える。確立済み接続は強制切断されない。再判定が読取不可 / 曖昧 (NAT 判定だがアダプタ不在 / 複数を含む) な場合は現行 bind を維持しつつ再評価を継続し、アダプタが一意に出現して新アドレスへ bind 確定した時点で新モードのアドレスへ貼り替える (Mirrored bind → NAT 出現も含む)。現行 bind 維持中もプロセスは落ちず、稼働中 listener を待機状態へ落とさない (実行中を維持)。維持中 (切替保留) は `状態` の `切替保留` 行とトレイのツールチップ「実行中 (切替待ち: …)」+ ツートーンバッジで保留理由を確認でき、貼り替え確定で表示が消える (FR-A10 / FR-A13)。貼り替えは bind-before-drop で行い、新 bind 失敗中も現行 listener を落とさず再試行する。 |
| AC-34 | `network_mode=auto` で `--wslconfig-path` / `wslconfig_path` を指定すると、実行プロセスの `%USERPROFILE%` と異なる `.wslconfig` を参照して判定する。優先順位は CLI > TOML > 実行プロセスの `%USERPROFILE%` (FR-C10)。 |
| AC-37 | `network_mode` を CLI でも TOML でも指定しない場合 (設定ファイルが見つからない場合を含む) は、`auto` で起動する (既定値 `auto`、FR-C6)。`nat` / `mirrored` を明示した場合のみそのモードに固定する。 |
| AC-38 | `network_mode=auto` で NAT と判定したが vEthernet(WSL) アダプタが不在の状態で起動した場合、致命終了せず仮 bind もせず、`auto_poll_interval_ms` 間隔でアダプタ出現をポーリングして待機 (listen なし) する (config に `listen_addr` / `allow_cidr` があっても auto では仮 listen しない)。待機中は `状態` / トレイで状況 (vEthernet 出現待ち) を確認でき、一時停止 / 終了で制御できる。アダプタが一意に出現したら検出した vEthernet アドレスへ bind して実行中になる。待機中に `.wslconfig` が `mirrored` へ変われば `127.0.0.1` bind に切り替えて終える。固定アドレスで即 listen したい場合は `network_mode=nat` を明示する。 |

### 手動検証 (auto 稼働中の追従)

vEthernet の出現は自動化できないため、AC-30 は実機で確認する。「vEthernet 不在」へ戻すには、Windows 再起動の代わりに `Remove-HnsNetwork` (利用者ガイドの 12 章) を使える。

1. `.wslconfig` を Mirrored にして auto で起動し、`127.0.0.1` に bind されることを `状態` で確かめる。
2. `.wslconfig` を NAT へ書き換える。状態は実行中のまま、listen は `127.0.0.1` を維持し、ログに現行 bind 維持の旨 (`net.reevaluate_error`) が間引いて出る。`状態` / トレイが待機中に落ちず、`切替保留` 行とツールチップ「実行中 (切替待ち: …)」+ ツートーンバッジが出る。
3. `wsl --shutdown` → NAT で WSL を起動し、vEthernet(WSL) 出現後に自動で vEthernet へ貼り替わることを `状態` とログ (`listener.rebinding` / `net.auto_decided`) で確かめる。確立済み接続が切れず、`切替保留` の表示が消える。
4. 出現時に同じ `vEthernet_ip:port` を別プロセスで先に listen して bind 失敗を起こし、`listener.rebind_error` の間も Mirrored が無中断で維持され、競合解消後に自動で貼り替わることを確かめる。
5. 逆方向 (NAT → Mirrored) の貼り替えと、NAT 維持中のアダプタ一瞬消失で flapping しないことも確かめる。
