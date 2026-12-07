# Modular workspace implementation

## Product requirements

Create a workspace from selected server, client, CLI and library components. Inspect platform support, preview builds, execute them and run the generated project's tests through Boots. Keep the existing generator commands available.

## Architecture

A generated `boots.toml` records components and optional target preferences. The same typed configuration drives workspace membership and the local build planner. Domain use cases define outbound ports. The API composes adapters, and the optional stream component consumes events from the selected adapter.

## System design

Cargo builds Rust packages, npm builds web assets, and the Tauri CLI builds desktop and mobile packages. Cross runs containerized Rust builds, and Docker Buildx produces OCI output. The generated Cargo test workspace member holds integration tests. Both the local test command and generated CI use the workspace's normal entry points.

## Technical design

Stable Rust is the default toolchain. Platform-specific SDK validation is best-effort before execution. A mobile build requires the appropriate platform SDK. The initial stream adapter uses in-process delivery with no persistence.

## Implementation tasks

1. Add command-level regression tests for scaffold, plan and test.
2. Compose the modular scaffold and the event delivery example.
3. Add planning and execution using the selected tools.
4. Exercise generated output and run the existing CLI suite.

## Optional server protocols

The API crate owns the HTTP, gRPC, and GraphQL adapters. gRPC uses Protobuf
and HTTP/2 on the existing server listener. GraphQL uses JSON over HTTP.
Each adapter invokes the same publish use case and event port. Generated
protocol tests exercise a Tonic client and GraphQL operations, while the
existing Stream test verifies the SSE consumer.
