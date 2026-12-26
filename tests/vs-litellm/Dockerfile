# The fake provider and load generator, and RelayOrb from this checkout.
FROM rust:1-bookworm AS build
WORKDIR /src
COPY tests/vs-litellm/bench tests/vs-litellm/bench
RUN cargo build --release --manifest-path tests/vs-litellm/bench/Cargo.toml
COPY Cargo.toml Cargo.lock rust-toolchain.toml README.md ./
COPY crates crates
RUN cargo build --release

FROM gcr.io/distroless/cc-debian12 AS bench
COPY --from=build /src/tests/vs-litellm/bench/target/release/bench /bench
ENTRYPOINT ["/bench"]

FROM gcr.io/distroless/cc-debian12 AS relayorb
COPY --from=build /src/target/release/relayorb /usr/local/bin/relayorb
ENTRYPOINT ["relayorb"]
