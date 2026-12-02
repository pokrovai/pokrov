FROM rust:1.94-trixie AS builder

WORKDIR /app

COPY Cargo.toml Cargo.lock ./
COPY src ./src
COPY crates ./crates

RUN cargo build --release -p pokrov-runtime --features ner

FROM debian:trixie-slim

RUN useradd --uid 10001 --create-home --shell /usr/sbin/nologin pokrov
WORKDIR /app

COPY --from=builder /app/target/release/pokrov-runtime /usr/local/bin/pokrov-runtime
COPY config/pokrov.example.yaml /app/config/pokrov.yaml

# NER models are not bundled. Mount a model directory at /app/models and
# enable `ner.enabled` in the config to use NER at runtime.
USER pokrov
EXPOSE 8080

ENTRYPOINT ["/usr/local/bin/pokrov-runtime"]
CMD ["--config", "/app/config/pokrov.yaml"]
