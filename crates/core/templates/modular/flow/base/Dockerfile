{{web_stage}}FROM rust:slim-trixie AS builder
WORKDIR /app
RUN apt-get update && apt-get install -y --no-install-recommends cmake g++ make && rm -rf /var/lib/apt/lists/*
COPY . .
# Named here for who builds it without arguments, as Vercel does.
ARG PACKAGE={{project_name}}-api
ARG PROFILE=release
RUN if [ -f Cargo.lock ]; then set -- --locked; fi \
    && cargo build --profile "$PROFILE" -p "$PACKAGE" "$@" \
    && if [ "$PROFILE" = dev ]; then PROFILE=debug; fi \
    && cp "target/$PROFILE/$PACKAGE" /application

FROM debian:trixie-slim
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates && rm -rf /var/lib/apt/lists/*
COPY --from=builder /application /usr/local/bin/application
{{web_copy}}ENV BIND_ADDRESS=0.0.0.0:8080
EXPOSE 8080
USER 65534:65534
ENTRYPOINT ["/usr/local/bin/application"]
