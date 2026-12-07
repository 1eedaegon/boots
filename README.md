# Boots

Bootstrap a Rust template generator for building modular architectures (monorepo)

[![Crates.io](https://img.shields.io/crates/v/boots.svg)](https://crates.io/crates/boots)
[![Test](https://github.com/1eedaegon/boots/workflows/Test/badge.svg)](https://github.com/1eedaegon/boots/actions)
[![Build](https://github.com/1eedaegon/boots/workflows/Build/badge.svg)](https://github.com/1eedaegon/boots/actions)
[![License](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)

## Installation

### Using Cargo
  
```bash
cargo install boots
```

### Using Pre-built Binaries

Download pre-built binaries for your platform from [Releases](https://github.com/1eedaegon/boots/releases):

#### Linux & macOS

```bash
# Linux x64
curl -LO https://github.com/1eedaegon/boots/releases/latest/download/boots-linux-x64.tar.gz
tar xzf boots-linux-x64.tar.gz
sudo mv boots cargo-boots /usr/local/bin/

# macOS ARM64 (Apple Silicon)
curl -LO https://github.com/1eedaegon/boots/releases/latest/download/boots-darwin-arm64.tar.gz
tar xzf boots-darwin-arm64.tar.gz
sudo mv boots cargo-boots /usr/local/bin/
```

#### Windows (PowerShell)

```powershell
Invoke-WebRequest -Uri "https://github.com/1eedaegon/boots/releases/latest/download/boots-windows-x64.zip" -OutFile "boots.zip"
Expand-Archive -Path boots.zip -DestinationPath .
Move-Item boots.exe,cargo-boots.exe "$env:USERPROFILE\.cargo\bin\"
```

## Usage

### Modular Workspace

```bash
boots init my-app --server api,stream --web vite --desktop --mobile --cli --lib
cd my-app
boots doctor
boots status
boots plan --component api
boots build --component api
boots test
```

`boots doctor` totals each immediate directory recursively, including hidden
directories, and displays the largest first. It skips symlink targets.

Use `--web nextjs` for Next.js SSR. The Rust workspace contains `crates/core`,
the selected `crates/server/{api,stream}`, `crates/cli`, `crates/lib`, and the
shared integration-test crate under `tests/`. Web, desktop, and mobile
applications live under `apps/client/`. Tauri uses Vite for both native apps.
Run `boots test --native` to include Tauri Rust packages on a host with their
system dependencies.

The API binary exposes `GET /health`. With Stream, open `GET /events` and
call `POST /publish` to send a sample event to active SSE subscribers.

```bash
boots init my-api --server api,stream,grpc,graphql
cd my-api
boots test
cargo run -p my-api-api
```

The optional gRPC adapter uses Tonic over HTTP/2 on the same listener as Axum.
Its Protobuf definition lives in `crates/server/api/proto/service.proto`.
The async-graphql adapter exposes `POST /graphql` for queries and mutations.

Server projects include the shared Rust contract in `crates/lib`.
HTTP publish receipts, gRPC responses, GraphQL event fields, and SSE data
share `version`, `eventType`, and `data`. The generated `contracts/` directory
contains the shared JSON Schema and OpenAPI description. Stream also adds
AsyncAPI. `boots test` checks both optional adapters and compares the
HTTP publish receipt with the SSE event.

```bash
boots build --component desktop
boots build --component mobile --target android
boots build --component mobile --target ios
boots build --component api --executor container --output image
```

By default, builds target the host. Override the targets in `boots.toml` or
with `--target`. OCI output defaults to Linux of the host architecture and
supports GNU amd64/arm64 targets for the API and CLI. Docker Buildx loads one
local image per target. Containerized Rust artifacts use `cross` and Docker.
Mobile builds require the platform SDK, installed Rust targets, and signing
configuration where applicable. iOS initialization also requires XcodeGen,
libimobiledevice, and CocoaPods. Generated frontends require Node.js 24 or newer. Templates use current stable toolchain and framework versions, with dependency versions bounded by compatible peer requirements. First-time mobile builds initialize the
native Tauri project inside the generated app.

### Service Project (Full-stack)

Create a service with API, runtime server, CLI, and core modules:

```bash
# Basic service
boots service my-api

# With PostgreSQL support
boots service my-api --options postgres

# With PostgreSQL and gRPC
boots service my-api --options postgres,grpc

# With all options
boots service my-api --options postgres,grpc,http

# Using cargo subcommand
cargo boots service my-api --options postgres
```

### CLI Project

Create a CLI application with core and optional modules:

```bash
# Basic CLI
boots cli my-tool

# With HTTP client
boots cli my-tool --options client

# With client and persistence
boots cli my-tool --options client,persistence
```

### Library Project

Create a minimal library with examples:

```bash
boots lib my-crate
```

## Generated Project Structures

### Service Project

```
my-api/
├── crates/
│   ├── api/           # HTTP/gRPC handlers and routes
│   ├── cli/           # Command-line interface
│   ├── core/          # Business logic and domain types
│   └── runtime/       # Server startup and configuration
├── .github/
│   └── workflows/     # CI/CD (build, test, release)
├── Cargo.toml         # Workspace configuration
├── Dockerfile
├── Makefile
└── README.md
```

**Runtime Features:**
- Health endpoint: `GET /health` returns `{"healthy": true}`
- Metrics endpoint: `GET /metrics` returns Prometheus format

### CLI Project

```
my-tool/
├── crates/
│   ├── cli/           # Command-line interface
│   ├── client/        # HTTP client (with --options client)
│   └── core/          # Business logic
├── Cargo.toml
├── Dockerfile
├── Makefile
└── README.md
```

### Library Project

```
my-crate/
├── crates/
│   └── core/
│       ├── src/
│       └── examples/  # Example usage
├── Cargo.toml
├── Dockerfile
├── Makefile
└── README.md
```

## Options Reference

### Service Options

| Option | Description |
|--------|-------------|
| `postgres` | Add PostgreSQL support with sqlx and migrations |
| `sqlite` | Add SQLite support |
| `grpc` | Add gRPC support with tonic and proto directory |
| `http` | HTTP API (enabled by default) |

### CLI Options

| Option | Description |
|--------|-------------|
| `client` | Add HTTP client module with reqwest |
| `persistence` | Add local file-based persistence |

## Examples

### Create and Run a Service

```bash
boots service my-api --options postgres,grpc
cd my-api
cargo build --all
cargo run -p my-api-cli -- --port 8080
```

Test the endpoints:
```bash
curl http://localhost:8080/health
# {"healthy":true}

curl http://localhost:8080/metrics
# # HELP up Server is up
# up 1
```

### Create and Run a CLI Tool

```bash
boots cli my-tool --options client
cd my-tool
cargo run -p my-tool-cli -- --help
```

### Create a Library

```bash
boots lib my-crate
cd my-crate
cargo build
cargo run --example basic
```

## Development

```bash
# Build
cargo build --all

# Test
cargo test --all

# Lint
cargo clippy --all -- -D warnings

# Format
cargo fmt --all
```

## Contributing

Contributions are welcome! Please feel free to submit a Pull Request.

## License

This project is licensed under the [MIT License](LICENSE)
