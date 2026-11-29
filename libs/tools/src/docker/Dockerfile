FROM rust:1-trixie AS builder

WORKDIR /build

COPY Cargo.toml Cargo.lock ./
COPY crates ./crates

RUN cargo build --release --locked -p adc-cli

FROM gcr.io/distroless/cc-debian13:nonroot

COPY --from=builder /build/target/release/adc /adc

ENTRYPOINT [ "/adc" ]
