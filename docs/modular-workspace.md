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
