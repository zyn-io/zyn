# The outside verifier as a container: zyn-object-replica and zyn-verifier,
# built from source, run as an unprivileged user. Build from the repo root:
#
#   docker build -f ops/verifier/Dockerfile -t zyn-verifier .
#
# Run with ops/verifier/compose.yml (the replica plus an attest loop).
FROM rust:1.93-bookworm AS build
WORKDIR /src
COPY . .
RUN CARGO_PROFILE_RELEASE_DEBUG=0 cargo build --release --locked -p zynzapd \
      --bin zyn-object-replica --bin zyn-verifier

FROM debian:bookworm-slim
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates \
 && rm -rf /var/lib/apt/lists/* \
 && useradd --system --uid 10551 --home /var/lib/zyn-verifier zyn-verifier \
 && install -d -o zyn-verifier -g zyn-verifier -m 700 /var/lib/zyn-verifier \
      /var/lib/zyn-verifier/replica /var/lib/zyn-verifier/keys \
 && install -d -o zyn-verifier -g zyn-verifier -m 755 /var/lib/zyn-verifier/public
COPY --from=build /src/target/release/zyn-object-replica /src/target/release/zyn-verifier /usr/local/bin/
USER zyn-verifier
WORKDIR /var/lib/zyn-verifier
ENTRYPOINT ["/usr/local/bin/zyn-object-replica"]
