# Boots

[![CI](https://github.com/1eedaegon/boots/actions/workflows/ci.yml/badge.svg?branch=main&event=push)](https://github.com/1eedaegon/boots/actions/workflows/ci.yml?query=branch%3Amain)
[![crates.io](https://img.shields.io/crates/v/boots.svg)](https://crates.io/crates/boots)
[![MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)

## Install

```sh
cargo install --locked --git https://github.com/1eedaegon/boots boots
```

Rust 1.100+. Node.js 24+ for frontends. [Releases](https://github.com/1eedaegon/boots/releases)

## Generate a project

```sh
boots init my-app --server api,stream,grpc,graphql --web vite
cd my-app
boots test
cargo run -p my-app-api
```

- Web: `--web vite` or `--web nextjs`
- Tauri: `--desktop` and `--mobile`
- Rust packages: `--cli` and `--lib`

`boots init --help` lists all options. See [workspace layout](docs/modular-workspace.md).

| Command | Output |
| --- | --- |
| `boots doctor` | Disk usage by directory |
| `boots status` | Targets and available build tools |
| `boots plan --component api` | API build plan |
| `boots build --component api` | Local API binary |
| `boots build --component api --output image` | Local OCI image |
| `boots test --native` | Rust, frontend, and native Tauri checks |

## Checks

```sh
cargo fmt --all -- --check
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo test --locked --workspace
```
