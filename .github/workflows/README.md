# Workflows

Only the release related workflows are described here.

## Release artifacts

`release.yaml` runs on every push to `main` and decides by itself whether the version needs a release, see [Cutting a release](#cutting-a-release). The build jobs upload their archives as workflow artifacts, and the `draft-release` job turns them into a draft GitHub release. See [Immutable releases](#immutable-releases).

| Implementation | Archive name | Files inside |
|---|---|---|
| Rust | `adc_<version>_<os>_<arch>.{tar.gz,zip}` | `adc` (`adc.exe` on Windows), `LICENSE`, `THIRD_PARTY_LICENSES` |
| Rust debug info | `adc_<version>_<os>_<arch>_debuginfo.{tar.gz,zip}` | `adc.debug` (Linux), `adc.dSYM` (macOS), `adc.pdb` (Windows) |

- `<os>` is `linux`, `linux_musl`, `darwin` or `windows`, `<arch>` is `amd64` or `arm64`. `linux_musl` is the static musl build described in [Linux musl static binary](#linux-musl-static-binary), the `linux` archives are the glibc build.
- The `check-release` job is the only place that decides the version. It runs `cargo metadata` and reads the version of `adc-cli`, which inherits it from `[workspace.package]` in `Cargo.toml`, so bump that first. Every other job takes it from the job's `version` output. The release tag is `v<version>`. The job runs on `ubuntu-latest` because it needs `cargo`, which `ubuntu-slim` does not have.
- Pull requests with the `test/build` label build the same archives and upload them as workflow artifacts. They never create a release, `draft-release` only runs for pushes.

### License files

- Every build generates `THIRD_PARTY_LICENSES` for its target with [`crates/third-party-licenses`](../../crates/third-party-licenses/README.md), which explains what to do when the generation fails. The archives have it next to the binary, the Docker image has it in `/usr/share/licenses/adc/`.
- `scripts/check-licenses.py` compares the file with the crates whose source paths are in the built binary. The `licenses` job in `docker.yaml` runs it for the image, the `npm-packages` job for every archive.
- The `Unit Test` workflow generates the file for all release targets, so a dependency update without a license text fails in its pull request and not in the release.

### Linux glibc floor

- The Linux job builds inside `almalinux:8` (glibc 2.28) so the binary runs on any glibc 2.28 or newer system. The `Check glibc floor` step fails when the binary references a newer `GLIBC_*` symbol version, which can happen after a toolchain or dependency change.
- `adc-linux-smoke` runs the built binary in Debian 11, Debian 12, Ubuntu 22.04 and Ubuntu 24.04 containers for both architectures. `draft-release` waits for it, so a failure blocks the release.
- The binary is not static. Alpine and other musl systems use the [musl build](#linux-musl-static-binary) instead.
- The Linux job uses a container, so it can only use the JavaScript actions and shell tools available in that image. Install extra tools in the `Install build dependencies` step.

### Linux musl static binary

- `adc-linux-musl` builds `x86_64-unknown-linux-musl` on `ubuntu-latest` and `aarch64-unknown-linux-musl` on `ubuntu-24.04-arm`, directly on the runner without a container. The result is a static binary that runs on any Linux distribution, including Alpine.
- The musl libc linked into the binary comes from the Rust toolchain, so `rustup update stable` is what keeps it current. `musl-tools` only provides `musl-gcc` and the headers that cc-rs uses to compile the C dependencies (`aws-lc-sys` and `libmimalloc-sys`), its musl version can differ from the linked one, with no known effect.
- The `adc-cli` crate uses `mimalloc` as the global allocator on musl targets only, because the default musl allocator is slow under multithreaded load. glibc builds do not contain it. DNS resolution is not changed and follows the default behavior of the libraries.
- The `Check static linking` step fails when the binary has a program interpreter or a `NEEDED` entry, which can happen after a toolchain or dependency change.
- The workflow artifact is named `adc_linux_musl_<arch>`. It must differ from the glibc `adc_linux_<arch>`, because artifact names are unique within a workflow run.
- `adc-linux-musl-smoke` runs the built binary in Alpine 3.23 and Debian 12 containers for both architectures. Besides `--version` and `--help` it lints a small configuration, which runs the multithreaded runtime and the validation code on top of `mimalloc`. `draft-release` waits for it, so a failure blocks the release.

### npm packages

- `npm-packages` in `release.yaml` builds the npm packages from the archives of the run and installs them with npm and pnpm on glibc and in an Alpine container, and `npm-smoke` repeats the installation on Linux arm64, macOS arm64 and Windows. `draft-release` waits for both. It runs for pull requests with the `test/build` label too, with the version `0.0.0-pr.<number>`.
- `publish-npm.yaml` runs when a release is published, verifies it and publishes the packages. It is not part of `release.yaml`, because the release is published by a person after the workflow ends.
- The file name `publish-npm.yaml` is part of the trusted publisher configuration on npmjs.com. Do not rename it without recreating that configuration. The packages, the first publish by hand and the trust configuration are described in [npm](../../scripts/npm/README.md).

## Cutting a release

1. Merge the change that bumps `version` under `[workspace.package]` in `Cargo.toml` to `main`.
2. The workflow runs for that push. The `check-release` job looks for the tag `v<version>` and for a draft release of the same name. When neither exists, the build jobs and `draft-release` run. Otherwise only `check-release` runs, which takes seconds.
3. When it finishes, open the draft release `v<version>`, check the assets and the target commit, and publish it from the GitHub UI. Publishing creates the tag at the target commit. No tag is pushed by hand. `release.yaml` does not run again on the new tag because it only listens to `main`. Publishing starts `publish-npm.yaml`, which listens to published releases, so a tag pushed on its own does not start it.
4. Run `gh release verify <tag>` to check the result.

- The draft is pinned to the commit that first triggered it. Commits merged to `main` while the draft waits do not change it, because the draft already exists. To release a later commit instead, delete the draft and re-run the `Release` run of that commit from the Actions page.
- If the build fails, fix `main` without changing the version. The next push has no draft yet, so it tries again.
- Pushes are serialized by a concurrency group, so two quick merges cannot both decide that the same version is unreleased. GitHub keeps only one waiting run per group, so of several queued pushes only the latest is checked.
- A version that was never released triggers a release as soon as it lands on `main`, so a mistaken version bump creates a draft. Nothing is released until someone publishes it, delete the draft to drop it.
- `check-release` needs `contents: write` because drafts are only visible to a token with write access.
- Lookups of the tag and of the draft stop the job when they fail. Only an HTTP 404 on the tag counts as absent, and the draft list is captured before it is tested, so an API error is never read as "nothing exists yet" and cannot lead to a second draft.

## Immutable releases

The repository must have Immutable releases enabled in its settings (Settings, General, Releases) before a release is published. Once an immutable release is published, its assets and tag can no longer be added, replaced, deleted or moved. Only the title, notes and pre-release flag stay editable. The setting applies to releases published after it is turned on, and turning it off does not unlock releases that already exist. It can only be changed by a repository admin.

- Build jobs must not touch the release. They only upload workflow artifacts named `adc_<os>_<arch>`. `draft-release` is the only job that creates the release, and it only creates a draft. A person publishes the draft from the GitHub UI after reviewing it.
- A draft has no tag. The tag appears and is locked at the moment of publishing, at the commit the draft targets.
- `draft-release` uploads every archive plus `SHA256SUMS`, then compares the draft's asset list with what it uploaded.
- Everything that can fail has to run before the draft is published. A release that is published with a wrong or incomplete asset set cannot be repaired, the only way out is a new version.
- A draft is not protected and has no tag. Publishing is the point of no return. Deleting a published immutable release does not free its tag name, so never delete a release to retry. The workflow never deletes or changes an existing draft, and `draft-release` fails when a draft or the tag already exists.
- The `Check release assets` step holds the exact list of expected archives and fails on both a missing and an unexpected file. When a new platform or archive is added, update that list in the same change.
- Publishing happens outside the workflow, so nothing verifies the result automatically. After publishing, run `gh release verify <tag>` and `gh release verify-asset <tag> <file>`. Both fail when the release has no attestation, which is also what happens when the repository setting is off.

### Testing the release flow

- Build only: add the `test/build` label to a pull request. It builds and uploads the archives as workflow artifacts and creates no release.
- Draft creation: it runs for the first push to `main` with an unreleased version, so a real test needs the workflow merged and a version that has no tag. It stops at the draft, which is safe on the real repository: delete the draft afterwards. No tag exists before publishing, so nothing is burned. Check with `git ls-remote --tags origin` that the tag was not created. Never publish a test draft. Deleting the draft makes the next push to `main` create it again, so remove it only after the test run is done.
- To exercise publishing and verification as well, use a throwaway repository with Immutable releases enabled. A test tag published there is burned, which does not matter there.

## Docker images

`docker.yaml` builds the root `Dockerfile` and publishes the image to `docker.io/api7/adc` and `ghcr.io/api7/adc` for `linux/amd64` and `linux/arm64`. Release tags produce `<version>` and `latest`, and pushes to `main` produce `dev`. The workflow runs on pushes to `main`, tags and pull requests, but only pushes images on `push` events.

- The image builds `adc-cli` in `rust:1-trixie` and runs it on `gcr.io/distroless/cc-debian13:nonroot`. The runtime image provides glibc, libgcc and CA certificates, so the binary must stay glibc based. Moving to a static musl binary would require changing the base image as well.
- The Docker build context is the repository root. `.dockerignore` excludes `target`, keep it excluded or the context becomes very large.
- The entrypoint is the CLI binary itself, so arguments are passed straight to `adc`.
