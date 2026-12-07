# Boots

Scaffold, build, and test modular Rust workspaces.

[![CI](https://github.com/1eedaegon/boots/actions/workflows/ci.yml/badge.svg?branch=main&event=push)](https://github.com/1eedaegon/boots/actions/workflows/ci.yml?query=branch%3Amain)
[![crates.io](https://img.shields.io/crates/v/boots.svg)](https://crates.io/crates/boots)
[![MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)

## Quick start

```sh
cargo install --locked --git https://github.com/1eedaegon/boots boots
boots init my-app --server api,stream,grpc,graphql --web vite
cd my-app
boots test
cargo run -p my-app-api
```

Use Rust 1.100+ with the stable toolchain. Generated frontends require Node.js 24+. Choose `--web nextjs` for SSR, `--desktop` or `--mobile` for Tauri, and `--cli` or `--lib` for Rust packages.

The API serves `/health`, `/graphql`, and `/events` when their adapters are selected. The generated `contracts/` directory contains OpenAPI, AsyncAPI, and the shared event schema.

| Command | Purpose |
| --- | --- |
| `boots doctor` | Show disk usage by directory |
| `boots status` | Show platform and build tool availability |
| `boots plan --component api` | Preview build readiness |
| `boots build --component api` | Build the API locally |
| `boots build --component api --output image` | Build a local OCI image with Docker Buildx |
| `boots test --native` | Include Tauri Rust packages in the test run |

Run `boots init --help` for all options. Existing `service`, `cli`, `lib`, and `sample` commands are also available. Published versions are listed on [crates.io](https://crates.io/crates/boots) and [GitHub Releases](https://github.com/1eedaegon/boots/releases).

## Development

```sh
cargo fmt --all -- --check
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo test --locked --workspace
```
