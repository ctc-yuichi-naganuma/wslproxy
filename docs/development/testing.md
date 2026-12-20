# ビルドと検証

開発環境の構築は [setup.md](setup.md)、リリースは [releasing.md](releasing.md)、設計は [アーキテクチャ](../architecture/README.md)。

## 引き渡し前の必須チェック

実質的なコード変更を引き渡す前に必ず実行する。

```powershell
cargo fmt --check
cargo test
cargo clippy --all-targets -- -D warnings
cargo build
```

- 先頭 3 つは CI (`.github/workflows/ci.yml`) と同じ。CI は加えて `cargo build --release --bins` を確認する。
- `cargo build` で `wslproxy.exe` が生成されることを確かめる。リンクとリソース埋め込み (`build.rs`) の失敗はここでしか出ない。
- 単一テストは `cargo test <test_name>`、単一モジュールは `cargo test <module>::`。
- Windows 専用クレートを `cfg(windows)` 前提で使うので、ビルドとテストは Windows で行う。
- 証明書の失効確認に失敗した場合は [setup.md の手順 3](setup.md) を参照する。

## 配布前の検査

- PowerShell 7 で `./scripts/test-release-archive.ps1` を実行する。正常な zip、ユーザーパスの混入、同梱ファイルの過不足を検証する。CI でも実行する。
- `./scripts/package-release.ps1` は圧縮後の zip を検査する。`-SkipBuild` でも同じ検査を通す。詳細は [リリース手順](releasing.md) を参照。

## 自動テストの方針

### seam への注入で決定論的に

実ネットワークや実時間に依存させない。`establish_upstream` の候補処理は `interleave_by_family` / `filter_candidates` / `connect_candidates` の seam ユニットで検証する ([proxy.md](../architecture/proxy.md#upstream-の確立))。

- 対象: family インターリーブ、多 IP フォールバックの継続、private と public の混在時の部分フィルタ、拒否 IP が先に並んでも cap 内に両 family が残ること (`max_resolved_ips_to_try >= 2` かつ両 family に許可済み候補がある場合)、cap、probe / patient ラウンドの予算配分と 504、総予算が `probe × 候補数` より小さい fail-fast 設定での一巡。
- 候補と connector を seam へ直接注入し、実 DNS の非決定性を避ける。per-attempt のタイムアウトは hang する connector + `start_paused`、総予算切れは `total=Duration::ZERO` で駆動する。
- 予算配分 (どの候補へいつ何秒の枠を与えたか) は、全候補 hang の connector に試行時刻を記録させ、`start_paused` の仮想時間で逐語的に固定する。総予算の deadline は `timeout` と同じ tokio の時計なので仮想時間で動く (production では `std::time::Instant` と同じ挙動)。
- 到達不能アドレスへ実ソケットで接続する非 hermetic なテストは置かない。
- dual-stack フォールバックの成功系 (AC-53b) は、IPv6 側だけ注入 connector で hang させ IPv4 側は実 loopback listener にする混成で、OS の IPv6 経路の有無に依存させない。
- E2E は単一候補の配線回帰 (`establish_upstream_*`) にとどめる。
- `srcproc` の取得ポリシーも closure 注入で検証する。

### 構造を固定するテスト

見た目が普通でも壊れていることに気づけない性質は、構造をテストで固定する。

- テンプレートの構造 (reduced-motion の網羅 / プレースホルダの行数 / `inert` と `#hmeta` の `aria-hidden` の付け外し): `report.rs`。
- 共有 CSS/JS がインライン化され外部参照が無いこと: `shared_css_is_inlined_and_no_external_refs_remain` (`report.rs` / `live_traffic.rs`)。
- サンプル HTML の追従: `sample_matches_expanded_template` (`report.rs`)。

## スモークテスト

`.claude/skills/run-wslproxy/` のスクリプトは、ビルドした実バイナリを起動して実際に通信させる統合確認。

- `smoke.ps1`: mirrored モードで起動し、curl で CONNECT 成功 / ポート拒否 / 内部宛先拒否 / 平文 HTTP の転送とポート拒否 / SOCKS5 の成功と REP 拒否 / 接続元拒否を叩く。接続ログと動作ログの分離・各フィールドを検証し、Ctrl+C で graceful shutdown する。
- `smoke-ssm-tunnel.ps1`: ローカルの長寿命 TCP エコーサーバへの CONNECT トンネルで、バイナリ双方向中継・keepalive によるアイドルリセット・アイドル超過の切断・接続ログのバイト数を検証する。
- `send-ctrlc.ps1`: 指定 PID のコンソールへ CTRL_C_EVENT を送る補助 (別プロセスとして呼ぶ)。

- 器は `examples/smoke-run.rs`。`--bins` に含まれないので `cargo build --release --example smoke-run` で別途ビルドする (`target\release\examples\smoke-run.exe`)。単一インスタンス mutex を取らないので常駐中の `wslproxy.exe` と並走できる (既定ポートは 18080 / 18081)。
- 実行: プロジェクトルートで `pwsh -NoProfile -File .\.claude\skills\run-wslproxy\smoke.ps1`。
- `network_mode=auto` は実機の `.wslconfig` と vEthernet(WSL) に依存するので対象外。runner を `--network-mode auto` で起動し、`net.auto_decided` / `listener.bound` で判定結果を確かめる。

## テンプレートの目視確認

`templates/conn-report.html` / `templates/live_traffic.html` の外観は自動テストの対象外。変更したらブラウザで確認する。

- リポジトリ上のテンプレートはそのまま開けばよい (共有 CSS/JS は相対パスで読まれる)。
- レポートは `/report` の実画面 (と `/report/export` の成果物) と `docs/samples/conn-report-sample.html` の両方を開く。
- 見る点:
  - チャートとヒートマップのコントラスト、フィルタ行の折り返し、検索ハイライト。
  - フォーカス指標: ボタン系は Tab で白リング、入力欄はクリックでも Tab でも紫枠だけで二重にならない。
  - sticky なフィルタバーを下へスクロールして固定させてから先頭へ戻し、トグルチップの位置が動かないこと。合成レイヤ昇格でレイヤ原点が整数にスナップされるため、バー内の縦オフセットが小数だと 1px ずれる。
  - プレースホルダ: 待ち状態と描画後を続けて見比べ、データ到着でレイアウトが跳ねないこと。跳ねたら [web-ui.md](../architecture/web-ui.md#プレースホルダ) の (a)〜(c) のどれを崩したかで切り分ける。
- トークンを変えたらライブトラフィックと並べてトーンのずれを見る。

### サンプル HTML の追従

- テンプレートを直したら `docs/samples/conn-report-sample.html` も必ず追従させる。サンプルは展開後テンプレートとデータ 2 行だけが違う関係で、`sample_matches_expanded_template` が確認する。
- テンプレートとサンプルを直接 `diff` しても共有 CSS/JS の展開分が出るので比較にならない。
- 追従は「展開後テンプレートのデータ 2 行を、現行サンプルの実データで置き換える」だけでよい。

## 配布バイナリの実行時依存

- MSVC の CRT は静的リンクする (`.cargo/config.toml` の `target-feature=+crt-static`)。実行時依存は Windows 標準の Universal CRT (`api-ms-win-crt-*`) だけで、`VCRUNTIME140.dll` を要求しない。VC++ ランタイム未導入のクリーンな Windows 10/11 でも起動でき、利用者ガイドの「ランタイム追加不要」と一致する。
- 依存はすべて pure-Rust (flate2 も miniz_oxide) で、静的リンクと競合する C リンクは無い。
- 確認: `dumpbin /dependents target\release\wslproxy.exe` で `VCRUNTIME140.dll` が出ないこと。

## 手動検証

次に依存する挙動は自動テストできない。実施した手動検証と環境の前提を記録する。

- バックグラウンド常駐、タスクトレイ、スタートアップ登録 (制御系はトレイのメニューで確認する)
- ファイアウォール規則
- WSL のネットワークモード (NAT / Mirrored / auto)
- Netskope のステアリング。Mirrored ではプロキシなしの直接 egress もステアリングされる環境があり得るので、直接とプロキシ経由の差分も記録する。

手順は [利用者ガイド](../user-guide/README.txt) と [常駐アプリの仕様](../spec/resident-app.md) を参照。

古いビルドの常駐が残っていないかは、`Get-Process wslproxy | Select Path,StartTime` を `target\debug\wslproxy.exe` の更新時刻と比べて判別する。
