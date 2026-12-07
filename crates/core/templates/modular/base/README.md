# {{project_name}}

Run `boots doctor` for directory disk usage. Use `boots status`, `boots plan`, `boots build`, and `boots test` from this workspace. Configure the default build targets in `boots.toml`. The default target is the current host.

Rust unit tests live alongside their source. Add cross-component tests under `tests/tests/`. `boots test` runs the Rust suite and, when selected, compiles the web and native app frontends. Add frontend test scripts to their `package.json` files. Run `boots test --native` to include the Rust tests for Tauri apps on a suitably configured host.

For an API workspace, run `cargo run -p {{project_name}}-api` and visit `http://localhost:8080/health`. With Stream enabled, subscribe using `curl -N http://localhost:8080/events` and publish a sample event using `curl -X POST http://localhost:8080/publish`. Events are live and in memory.

Server projects define their shared event envelope in `contracts/event.schema.json`.
`contracts/openapi.yaml` describes HTTP and `contracts/asyncapi.yaml` describes SSE when Stream is enabled.
If selected, Tonic serves `boots.v1.Api` over HTTP/2 using `crates/server/api/proto/service.proto`,
and GraphQL handles JSON requests at `POST /graphql`. Both use the API listener on port 8080 by default.
The generated protocol tests run through `boots test`.

Run `npm install && npm run dev` from a generated client directory for frontend development. Desktop and mobile packaging use the Tauri CLI and the SDK for the selected platform.
