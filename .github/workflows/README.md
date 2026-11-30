# Workflows

Only the release related workflows are described here.

## Release artifacts

`release.yaml` runs on `v*.*.*` tags and uploads archives to the GitHub release.

| Implementation | Archive name | Binary inside |
|---|---|---|
| Rust | `adc_<version>_<os>_<arch>.{tar.gz,zip}` | `adc` |
| Rust debug info | `adc_<version>_<os>_<arch>_debuginfo.{tar.gz,zip}` | `adc.debug` (Linux), `adc.dSYM` (macOS), `adc.pdb` (Windows) |

- `<os>` is `linux`, `darwin` or `windows`, `<arch>` is `amd64` or `arm64`.
- The version comes from the tag. The Linux job fails the release when the tag does not match `version` under `[workspace.package]` in `Cargo.toml`, so bump that first.
- Pull requests with the `test/build` label build only the Rust archives and upload them as workflow artifacts.

### Linux static binary

- The Linux job builds the `x86_64-unknown-linux-musl` and `aarch64-unknown-linux-musl` targets on the Ubuntu runners. Rust links musl targets statically, so the binary needs no system libc or dynamic loader and runs on any Linux distribution.
- `musl-tools` provides `<arch>-linux-musl-gcc`, which cc-rs picks by default to compile the C code in `aws-lc-sys` against musl.
- The `Check static linking` step fails when the binary has a program interpreter or a `NEEDED` entry, which can happen after a toolchain or dependency change.
- `adc-linux-smoke` runs the built binary in Debian, Ubuntu and Alpine containers for both architectures. It runs after the archives are uploaded, so a failure does not block the upload.

## Docker images

`docker.yaml` builds the root `Dockerfile` and publishes the image to `docker.io/api7/adc` and `ghcr.io/api7/adc` for `linux/amd64` and `linux/arm64`. Release tags produce `<version>` and `latest`, and pushes to `main` produce `dev`. The workflow runs on pushes to `main`, tags and pull requests, but only pushes images on `push` events.

- The image builds `adc-cli` in `rust:1-alpine` and runs it on `gcr.io/distroless/static-debian13:nonroot`. The binary is static like the one in the release archives, so the runtime image only needs to provide CA certificates.
- The Docker build context is the repository root. `.dockerignore` excludes `target`, keep it excluded or the context becomes very large.
- The entrypoint is the CLI binary itself, so arguments are passed straight to `adc`.
