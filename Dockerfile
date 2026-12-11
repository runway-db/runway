# The runway command on a distroless Debian base.
#
#   docker build -t runway .
#   docker run --rm -v "$PWD:/work" runway status --url sqlite:///work/app.db
#
# Behind a TLS-inspecting proxy, pass its CA so cargo can reach crates.io:
#   docker build --secret id=ca,src=proxy-ca.pem -t runway .

ARG RUST_VERSION=1
# The release workflow pins this by digest, and rebuilds when it changes.
ARG BASE_IMAGE=gcr.io/distroless/cc-debian13:nonroot

FROM rust:${RUST_VERSION}-slim-trixie AS build
WORKDIR /src
COPY . .
RUN --mount=type=secret,id=ca,required=false \
    --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    if [ -s /run/secrets/ca ]; then export CARGO_HTTP_CAINFO=/run/secrets/ca; fi \
    && cargo build --release --locked -p runway-cli \
    && cp target/release/runway /runway

FROM ${BASE_IMAGE}
COPY --from=build /runway /usr/local/bin/runway
WORKDIR /work
ENTRYPOINT ["/usr/local/bin/runway"]
CMD ["--help"]
