# ドキュメント

wslproxy のドキュメントの地図です。読む人の目的ごとに置き場所を分けています。

## 使う人へ

| 文書 | 内容 |
|------|------|
| [user-guide/README.txt](user-guide/README.txt) | 利用者ガイド。導入、WSL 側の設定、ファイアウォール、Netskope CA の登録、トラブルシュート。配布 zip に `README.txt` として同梱されます |

## 仕様: 何をするか

[spec/](spec/README.md) に、外から見た振る舞いと要件 (FR / SEC / NFR) と受け入れ基準 (AC) を置きます。
要件 ID の接頭辞ごとにファイルを分けています。対応表は [spec/README.md](spec/README.md) にあります。

## 設計: どう作っているか

| 文書 | 内容 |
|------|------|
| [architecture/README.md](architecture/README.md) | 全体構成、守るべき制約、セキュリティ上の注意 |
| [architecture/modules.md](architecture/modules.md) | `src/` の各モジュールの責務 |
| [architecture/proxy.md](architecture/proxy.md) | 受け口の判定、SOCKS5、DNS、宛先候補の順序、中継 |
| [architecture/logging.md](architecture/logging.md) | 非ブロッキングのログ書き出し、ローテーション、劣化の可観測化 |
| [architecture/web-ui.md](architecture/web-ui.md) | `/live` と `/report` の配信、レポート生成、画面の設計 |
| [adr/](adr/README.md) | 設計判断の記録。採用案、却下した代替案、機能を撤去した理由 |

spec と architecture には現状だけを書きます。「なぜそうなったか」の経緯は ADR に書きます。

## 開発する人へ

| 文書 | 内容 |
|------|------|
| [../CONTRIBUTING.md](../CONTRIBUTING.md) | ブランチ、コミット、PR の規約 |
| [development/setup.md](development/setup.md) | Windows ネイティブの開発環境の構築 |
| [development/testing.md](development/testing.md) | ビルドと検証の方針、手動検証、スモークテスト |
| [development/releasing.md](development/releasing.md) | バージョンの上げ方、CHANGELOG、配布 zip の作成 |

## その他

| 文書 | 内容 |
|------|------|
| [samples/conn-report-sample.html](samples/conn-report-sample.html) | 接続ログレポートのサンプル (架空データ)。ブラウザでそのまま開けます |
