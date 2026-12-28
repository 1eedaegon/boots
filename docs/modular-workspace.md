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
