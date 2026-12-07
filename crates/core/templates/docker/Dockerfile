FROM rust:slim-trixie AS builder

WORKDIR /app
COPY . .

{{docker_build_dependencies}}RUN cargo build --release -p {{project_name}}-cli

FROM debian:trixie-slim

RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates curl && rm -rf /var/lib/apt/lists/*

COPY --from=builder /app/target/release/{{project_name}} /usr/local/bin/{{project_name}}

EXPOSE 8080

ENTRYPOINT ["{{project_name}}"]
