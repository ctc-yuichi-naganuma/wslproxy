# wslproxy

English | [日本語](README.ja.md)

**wslproxy** is a Windows-native HTTP forward proxy, written in Rust, that relays WSL2 internet traffic through a Windows user process.

Security clients such as Netskope capture sockets opened by Windows user-mode processes, but WSL2 traffic can bypass them. wslproxy runs as a tray-resident app on the Windows host. WSL tools point `http_proxy` / `https_proxy` at it, and its outbound connections are Windows sockets, so the security client captures them. One result: WSL can reach destinations that only accept connections from the client's egress IPs.

wslproxy does not terminate or decrypt TLS. It relays HTTPS as `CONNECT` tunnels.

```
WSL app ──http(s)_proxy──▶ wslproxy.exe (Windows process) ──connect()──▶ [captured by Netskope etc.] ──▶ Internet
```

## Features

- Supports WSL2 **NAT** and **Mirrored** networking. The default `network_mode = "auto"` reads `.wslconfig` and re-binds when it changes.
- Relays `CONNECT` tunnels, plain HTTP, and SOCKS5.
- Refuses to act as an open proxy. It accepts connections only from your own WSL, restricts destination ports, and denies private destinations by default.
- Runs as a single tray app: start, pause, restart, quit, status, and auto-start at logon.
- Writes JSONL connection logs and event logs, with size-based rotation.
- Serves a local live traffic view and a connection log report on `127.0.0.1`.

## Getting started

Download the zip from [GitHub Releases](https://github.com/wslproxy/wslproxy/releases), extract it, and double-click `wslproxy.exe`. The user guide is in the bundled `README.txt` ([docs/user-guide/README.txt](docs/user-guide/README.txt)). It is currently written in Japanese, and covers WSL-side proxy settings, firewall rules and CA registration.

## Building from source

wslproxy builds and runs on Windows only. Do not build it inside WSL. The development environment is described in [docs/development/setup.md](docs/development/setup.md).

```powershell
cargo build --release
cargo fmt --check
cargo test
cargo clippy --all-targets -- -D warnings
```

## Documentation

The documentation is written in Japanese. Start from [docs/README.md](docs/README.md).

| Document | Contents |
|----------|----------|
| [docs/spec/](docs/spec/README.md) | Specification: requirements, scope, acceptance criteria |
| [docs/architecture/](docs/architecture/README.md) | Design: structure, module responsibilities, design constraints |
| [docs/development/](docs/development/setup.md) | Development environment, testing policy, release procedure |
| [docs/adr/](docs/adr/README.md) | Architecture decision records |

## Contributing

Issues and pull requests are welcome. Please read [CONTRIBUTING.md](CONTRIBUTING.md) first.

## License

Licensed under either of

- MIT License ([LICENSE-MIT](LICENSE-MIT))
- Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE))

at your option.

Unless you explicitly state otherwise, any contribution intentionally submitted for inclusion in this project by you, as defined in the Apache-2.0 license, shall be dual licensed as above, without any additional terms or conditions.
