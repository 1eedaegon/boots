FROM rust:slim-trixie AS builder
WORKDIR /app
COPY . .
ARG PACKAGE
ARG PROFILE=release
RUN if [ -f Cargo.lock ]; then set -- --locked; fi \
    && cargo build --profile "$PROFILE" -p "$PACKAGE" "$@" \
    && if [ "$PROFILE" = dev ]; then PROFILE=debug; fi \
    && cp "target/$PROFILE/$PACKAGE" /application

FROM debian:trixie-slim
COPY --from=builder /application /usr/local/bin/application
ENV BIND_ADDRESS=0.0.0.0:8080
EXPOSE 8080
USER 65534:65534
ENTRYPOINT ["/usr/local/bin/application"]
