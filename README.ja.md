# wslproxy

[English](README.md) | 日本語

**wslproxy** は、WSL2 のインターネット向け通信を Windows のユーザープロセス経由で中継する、Windows ネイティブの HTTP フォワードプロキシです (Rust 製)。

Netskope などのセキュリティクライアントは Windows のユーザーモードプロセスが開くソケットを捕捉しますが、WSL2 の通信はそこを素通りすることがあります。wslproxy は Windows 上でタスクトレイに常駐します。WSL 側のツールが `http_proxy` / `https_proxy` で wslproxy を指すと、外向きの接続は Windows のソケットになり、セキュリティクライアントに捕捉されます。その結果、接続元 IP をセキュリティクライアントの出口 IP に制限している宛先へも、WSL から到達できるようになります。

wslproxy 自身は TLS を終端・復号しません。HTTPS は `CONNECT` トンネルとして中継します。

```
WSL のアプリ ──http(s)_proxy──▶ wslproxy.exe (Windows プロセス) ──connect()──▶ [Netskope 等が捕捉] ──▶ インターネット
```

## 機能

- WSL2 の **NAT** と **Mirrored** の両方のネットワークモードに対応します。既定の `network_mode = "auto"` は `.wslconfig` を読んで判定し、変更されたら待ち受けを貼り替えます。
- `CONNECT` トンネル、平文 HTTP、SOCKS5 を中継します。
- open proxy になりません。接続元を自分の WSL に限り、宛先ポートを制限し、プライベートな宛先は既定で拒否します。
- 1 つのトレイアプリで動きます。開始、一時停止、再起動、終了、状態確認、ログオン時の自動起動をトレイから操作します。
- 接続ログと動作ログを JSONL で出力します。サイズによるローテーションに対応します。
- ライブトラフィック画面と接続ログレポートを `127.0.0.1` で配信します。

## 使い始める

[GitHub Releases](https://github.com/wslproxy/wslproxy/releases) から zip をダウンロードして展開し、`wslproxy.exe` をダブルクリックします。WSL 側のプロキシ設定、ファイアウォール規則、CA 証明書の登録などの手順は、同梱の `README.txt` ([docs/user-guide/README.txt](docs/user-guide/README.txt)) にあります。

## ソースからビルドする

Windows 上でのみビルド・実行できます。WSL の中ではビルドしません。開発環境の構築は [docs/development/setup.md](docs/development/setup.md) を参照してください。

```powershell
cargo build --release
cargo fmt --check
cargo test
cargo clippy --all-targets -- -D warnings
```

## ドキュメント

ドキュメントの全体像は [docs/README.md](docs/README.md) にあります。

| 文書 | 内容 |
|------|------|
| [docs/spec/](docs/spec/README.md) | 仕様。要件、スコープ、受け入れ基準 |
| [docs/architecture/](docs/architecture/README.md) | 設計。構成、モジュール責務、設計上の制約 |
| [docs/development/](docs/development/setup.md) | 開発環境、検証方針、リリース手順 |
| [docs/adr/](docs/adr/README.md) | 設計判断の記録 |

## コントリビューション

Issue や Pull Request を歓迎します。まず [CONTRIBUTING.md](CONTRIBUTING.md) を読んでください。

## ライセンス

次のいずれかを選択して利用できます。

- MIT License ([LICENSE-MIT](LICENSE-MIT))
- Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE))

明示的な表明がない限り、本プロジェクトへ意図的に提出されたコントリビューションは、Apache-2.0 の定義に従い、追加の条件なしで上記のデュアルライセンスの下で提供されるものとします。
