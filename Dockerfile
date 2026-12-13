# Tensorust App Search compatibility server: static Rust binary, distroless runtime.
FROM rust:1-bookworm AS build
WORKDIR /src
COPY Cargo.toml Cargo.lock* ./
COPY src ./src
RUN cargo build --release && strip target/release/appsearch-shim

FROM gcr.io/distroless/cc-debian12
COPY --from=build /src/target/release/appsearch-shim /usr/local/bin/appsearch-shim
ENV BIND=0.0.0.0:3002
EXPOSE 3002
USER nonroot
ENTRYPOINT ["/usr/local/bin/appsearch-shim"]
