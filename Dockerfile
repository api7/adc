FROM rust:1-trixie AS builder

RUN cargo install cargo-auditable --locked

WORKDIR /build

COPY Cargo.toml Cargo.lock ./
COPY crates ./crates

RUN cargo run --locked -p third-party-licenses -- --output /THIRD_PARTY_LICENSES

RUN cargo auditable build --release --locked -p adc-cli

FROM gcr.io/distroless/cc-debian13:nonroot

COPY --from=builder /build/target/release/adc /adc
COPY --from=builder /THIRD_PARTY_LICENSES /usr/share/licenses/adc/THIRD_PARTY_LICENSES

ENTRYPOINT [ "/adc" ]
