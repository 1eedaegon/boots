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
| `crates/flow` | The engine, copied into the project. `boots upgrade` replaces it |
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
| `aws` | ECS Express Mode, with an HTTPS address | Amazon RDS, made with it |
| `vercel` | The web app, a function and a daemon on Vercel | Supabase |
| `cloudflare` | Workers for the web app, a container for the server | Yours, such as Supabase or Neon |

`deploy = "compose"` in `boots.toml`, or `--deploy` when the workspace is made, is used when `--backend` is left out.

`postgres = 18` in `boots.toml`, or `--postgres` when the app is made, is the major version of the Compose database: 15 to 19. The engine is tested with each. Compose is not started if `deploy/compose.yaml` runs another major version than `boots.toml` says, because PostgreSQL does not read the data of another one.

The last three are for a flow server, such as `boots app` makes, and the generated README says how to set each up once. Their files (`deploy/aws/stack.yaml`, `vercel.json`, `deploy/cloudflare/`) are written when the stack is chosen or first deployed to, and are the project's own from then on. RDS has PostgreSQL up to 18, and Supabase runs 17, which is what `--deploy vercel` picks for development as well.

Flows work on after a request is answered. ECS and Cloudflare run the server all the time. A Vercel function stops between requests, so there the server runs as `answer`, which leaves that work to a daemon of the same image over the same database. AWS Lambda is not offered, because it freezes the server once it has answered.
