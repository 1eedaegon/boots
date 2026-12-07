# {{project_name}}

```sh
boots doctor
boots plan
boots build
boots test
```

Configure targets in `boots.toml`. Add integration tests in `tests/tests/` and use `boots test --native` to include native Tauri Rust tests.

For an API workspace, run `cargo run -p {{project_name}}-api`. The listener defaults to port 8080. Optional adapters expose `/events`, `/graphql`, and the gRPC service in `crates/server/api/proto/service.proto`. See `contracts/` for the HTTP and event schemas.

Run `npm install && npm run dev` from a generated client directory. Native builds use the target platform's SDK.
