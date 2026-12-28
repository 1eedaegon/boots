# Workspace layout

| Path | Contents |
| --- | --- |
| `boots.toml` | Components and build targets |
| `crates/core` | Domain logic and ports |
| `crates/lib` | Shared API and event types |
| `crates/server/api` | HTTP, gRPC, and GraphQL adapters |
| `crates/server/stream` | SSE adapter |
| `apps/client` | Web and Tauri apps |
| `tests/tests` | Integration tests |
| `contracts` | OpenAPI, AsyncAPI, and the event schema |

The API binds to port 8080 by default. HTTP uses `/health` and `/publish`. The optional adapters add `/graphql`, `/events`, and the gRPC service in `crates/server/api/proto/service.proto`. The example event bus runs in memory.

| Target | Tool |
| --- | --- |
| Rust | Cargo |
| Rust in a container | Cross and Docker |
| OCI image | Docker Buildx |
| Web | npm |
| Desktop and mobile | Tauri and the target SDK |

## Flows

`boots app NAME` is `boots init NAME --server flow --web vite --desktop --mobile`. It differs from the layout above:

| Path | Contents |
| --- | --- |
| `crates/core/app.yaml` | Records, roles and flows |
| `crates/core/src/lib.rs` | A handler for each step |
| `crates/flow` | The engine, owned by the project |
| `apps/client/web` | The UI, which the desktop and mobile apps show too |
| `AGENTS.md` | How to write all of this |

The API is under `/api`; `/api/openapi.json` describes it. Flows do not go with stream, gRPC, GraphQL, `--cli`, `--lib` or Next.js.

## Deploy

Deployment targets the API binary. Compose builds the workspace locally.
Helm and Kustomize use a registry image. systemd installs a Linux binary and
unit in the current user's directories. `--dry-run` prints the deployment
commands without applying them.

| `--backend` | Runs | PostgreSQL |
| --- | --- | --- |
| `compose` | Containers on one machine | Its own container |
| `helm`, `kustomize` | Containers on Kubernetes | Yours, in `DATABASE_URL` |
| `systemd` | A Linux binary, no container | Yours |
| `cloud-run` | Serverless, on Google Cloud | Yours, such as Cloud SQL |

`deploy = "compose"` in `boots.toml`, or `--deploy` when the workspace is made, is used when `--backend` is left out.

`postgres = 18` in `boots.toml`, or `--postgres` when the app is made, is the major version of the Compose database: 15 to 19. The engine is tested with each. Compose is not started if `deploy/compose.yaml` runs another major version than `boots.toml` says, because PostgreSQL does not read the data of another one.

Cloud Run replaces the service that `deploy/cloud-run/service.yaml` describes. It takes x86 images. With `minScale: "0"` nothing runs while nobody uses the app, and flows that go by time wait for the next request; `boots deploy` says so if the app has any. AWS Lambda is not offered: it freezes the server once it has answered, and flows work on after that.
