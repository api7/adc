# Workflows

Only the release related workflows are described here.

## Release artifacts

`release.yaml` runs on `v*.*.*` tags and uploads archives to the GitHub release.

| Implementation | Archive name | Binary inside |
|---|---|---|
| Rust | `adc_<version>_<os>_<arch>.{tar.gz,zip}` | `adc` |
| Rust debug info | `adc_<version>_<os>_<arch>_debuginfo.{tar.gz,zip}` | `adc.debug` (Linux), `adc.dSYM` (macOS), `adc.pdb` (Windows) |

- `<os>` is `linux`, `linux_musl`, `darwin` or `windows`, `<arch>` is `amd64` or `arm64`. `linux_musl` is the static musl build described in [Linux musl static binary](#linux-musl-static-binary), the `linux` archives are the glibc build.
- The version comes from the tag. The Linux job fails the release when the tag does not match `version` under `[workspace.package]` in `Cargo.toml`, so bump that first.
- Pull requests with the `test/build` label build only the Rust archives and upload them as workflow artifacts.

### Linux glibc floor

- The Linux job builds inside `almalinux:8` (glibc 2.28) so the binary runs on any glibc 2.28 or newer system. The `Check glibc floor` step fails when the binary references a newer `GLIBC_*` symbol version, which can happen after a toolchain or dependency change.
- `adc-linux-smoke` runs the built binary in Debian 11, Debian 12, Ubuntu 22.04 and Ubuntu 24.04 containers for both architectures. It runs after the archives are uploaded, so a failure does not block the upload.
- The binary is not static. Alpine and other musl systems use the [musl build](#linux-musl-static-binary) instead.
- The Linux job uses a container, so it can only use the JavaScript actions and shell tools available in that image. Install extra tools in the `Install build dependencies` step.

### Linux musl static binary

- `adc-linux-musl` builds `x86_64-unknown-linux-musl` on `ubuntu-latest` and `aarch64-unknown-linux-musl` on `ubuntu-24.04-arm`, directly on the runner without a container. The result is a static binary that runs on any Linux distribution, including Alpine.
- The musl libc linked into the binary comes from the Rust toolchain, so `rustup update stable` is what keeps it current. `musl-tools` only provides `musl-gcc` and the headers that cc-rs uses to compile the C dependencies (`aws-lc-sys` and `libmimalloc-sys`), its musl version can differ from the linked one, with no known effect.
- The `adc-cli` crate uses `mimalloc` as the global allocator on musl targets only, because the default musl allocator is slow under multithreaded load. glibc builds do not contain it. DNS resolution is not changed and follows the default behavior of the libraries.
- The `Check static linking` step fails when the binary has a program interpreter or a `NEEDED` entry, which can happen after a toolchain or dependency change.
- The workflow artifact is named `adc_linux_musl_<arch>`. It must differ from the glibc `adc_linux_<arch>`, because artifact names are unique within a workflow run.
- `adc-linux-musl-smoke` runs the built binary in Alpine 3.23 and Debian 12 containers for both architectures. Besides `--version` and `--help` it lints a small configuration, which runs the multithreaded runtime and the validation code on top of `mimalloc`. It runs after the archives are uploaded, so a failure does not block the upload.

## Docker images

`docker.yaml` builds the root `Dockerfile` and publishes the image to `docker.io/api7/adc` and `ghcr.io/api7/adc` for `linux/amd64` and `linux/arm64`. Release tags produce `<version>` and `latest`, and pushes to `main` produce `dev`. The workflow runs on pushes to `main`, tags and pull requests, but only pushes images on `push` events.

- The image builds `adc-cli` in `rust:1-trixie` and runs it on `gcr.io/distroless/cc-debian13:nonroot`. The runtime image provides glibc, libgcc and CA certificates, so the binary must stay glibc based. Moving to a static musl binary would require changing the base image as well.
- The Docker build context is the repository root. `.dockerignore` excludes `target`, keep it excluded or the context becomes very large.
- The entrypoint is the CLI binary itself, so arguments are passed straight to `adc`.
