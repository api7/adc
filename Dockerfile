FROM rust:1-trixie AS builder

RUN cargo install cargo-auditable --locked

WORKDIR /build

COPY Cargo.toml Cargo.lock ./
COPY crates ./crates

RUN cargo auditable build --release --locked -p adc-cli

FROM gcr.io/distroless/cc-debian13:nonroot

COPY --from=builder /build/target/release/adc /adc

ENTRYPOINT [ "/adc" ]
