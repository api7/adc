FROM rust:1-alpine AS builder

WORKDIR /build

COPY Cargo.toml Cargo.lock ./
COPY crates ./crates

RUN cargo build --release --locked -p adc-cli

FROM gcr.io/distroless/static-debian13:nonroot

COPY --from=builder /build/target/release/adc /adc

ENTRYPOINT [ "/adc" ]
