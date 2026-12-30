# Boots

[![CI](https://github.com/1eedaegon/boots/actions/workflows/ci.yml/badge.svg?branch=main&event=push)](https://github.com/1eedaegon/boots/actions/workflows/ci.yml?query=branch%3Amain)
[![crates.io](https://img.shields.io/crates/v/boots.svg)](https://crates.io/crates/boots)
[![MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)

## Install

```sh
cargo install --locked --git https://github.com/1eedaegon/boots boots
```

Rust 1.100+. Node.js 24+ for frontends. [Releases](https://github.com/1eedaegon/boots/releases)

## Create an app

```sh
boots app my-app
cd my-app
boots dev
```

This creates a backend and one UI that runs as a web, desktop and mobile app. Records and flows are declared in
`crates/core/app.yaml`, and each step of a flow is a Rust function. The engine in `crates/flow` provides sign-in, permissions,
PostgreSQL storage, retries, undo steps, webhooks, live updates, OpenAPI and a typed client. Its source is copied into the app.

`AGENTS.md` documents all of this for coding agents. `boots check` formats, lints and tests, and prints only failures.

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
| `boots dev --desktop` | Server, web and desktop app, rebuilt as files change |
| `boots check` | Failures from formatting, linting and tests of an app |
| `boots upgrade` | Replaces the engine with the one in the installed boots, then runs `boots check` and the engine tests |
| `boots doctor` | Disk usage by directory |
| `boots status` | Targets and available build tools |
| `boots plan --component api` | API build plan |
| `boots build --component api` | Local API binary |
| `boots build --component api --output image` | Local OCI image |
| `boots test --native` | Rust, frontend, and native Tauri checks |

## Build profiles

```sh
boots build --component api --profile release
boots build --component api --profile debug
```

`dev` and `debug` use Cargo's dev profile and Tauri debug builds. OCI images default to `release`. Web builds use the framework's build script.

## Deploy

```sh
boots deploy --backend compose --dry-run
boots deploy --backend helm --image ghcr.io/org/my-app-api:v1 --namespace apps --dry-run
boots deploy --backend kustomize --image ghcr.io/org/my-app-api:v1 --namespace apps --dry-run
boots deploy --backend systemd --binary target/x86_64-unknown-linux-gnu/release/my-app-api --dry-run
boots deploy --backend aws --image 123456789012.dkr.ecr.eu-west-1.amazonaws.com/my-app-api:v1 --region eu-west-1 --dry-run
boots deploy --backend vercel --dry-run
boots deploy --backend cloudflare --dry-run
```

Remove `--dry-run` to deploy. Compose, Helm and Kustomize run containers on your own infrastructure. An app created with `boots app` can also be deployed to `aws` (ECS Express Mode and RDS), `vercel` (Vercel and Supabase) or `cloudflare` (Workers, Containers and your own PostgreSQL). `boots app NAME --deploy vercel --postgres 17` stores both choices in `boots.toml`, and `boots deploy` then needs no `--backend`. Helm and Kustomize use a published image and the current Kubernetes context unless `--context` is set. Compose builds locally. systemd installs the supplied Linux binary as a user service.

## Checks

```sh
cargo fmt --all -- --check
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo test --locked --workspace
```
