# scripts

## Install script

`install.sh` is what `https://run.api7.ai/adc/install` serves. `.github/workflows/update-s3-and-cloudfront.yaml` uploads it to S3 on every merge to `main` that changes it or the workflow, independent of any release tag.

- It downloads `adc_<version>_<os>_<arch>.tar.gz` from the GitHub release. The file names are defined in [.github/workflows/README.md](../.github/workflows/README.md#release-artifacts), keep both in step.
- The architecture mapping converts `x86_64` to `amd64` and `aarch64` to `arm64`. Linux arm64 reports `aarch64`, macOS reports `arm64` already.
- On Linux it selects the `linux_musl` archive when the system libc is musl, which it reads from the output of `ldd --version`, and the `linux` archive otherwise. `ldd` belongs to the system libc, so a glibc host that only has musl installed (for example Debian with the `musl` package) keeps the glibc build and its resolver behavior. Without `ldd`, a musl loader file (`/lib/ld-musl-*.so.1`) and no glibc loader means musl, so a glibc host with musl installed still gets the glibc build. The only mixed system this misjudges is Alpine with `gcompat` and without `ldd`, which gets the glibc build.
- When the musl archive does not exist for the requested version and a glibc loader (`/lib/ld-linux-*.so.*` or `/lib64/ld-linux-*.so.*`) exists, for example on Alpine with `gcompat`, it installs the `linux` archive instead.
- A missing archive, for example an old version without a musl build on a system with no glibc loader, fails with a message naming the file and the URL, and leaves no partial download behind.
- A change that makes the script request `linux_musl` archives must be merged after the first release that publishes them. The script is uploaded on every merge to `main`, so merging earlier breaks installs on musl systems for the latest version.
- `test-install.sh` runs `install.sh` in throwaway Alpine and Debian containers with stubbed `curl` and `uname`, so it needs docker and downloads nothing from GitHub. It checks the architecture mapping, the libc detection (including glibc hosts that have musl installed, with and without `ldd`), the glibc fallback and the failure messages. The `install-script` job in `.github/workflows/unit.yaml` runs it on every pull request. Add a case there whenever the selection logic changes.
- Only `install.sh` is uploaded, so adding another file here does not publish it.
- It is uploaded to the key `adc/install` without the extension, because that is the public URL, with the content type pinned to `binary/octet-stream` as it has always been served.

## npm packages

[npm](npm/README.md) builds and tests the `@api7/adc` packages that install the release binaries through npm and pnpm, and has the steps to create them on the registry the first time. Only `install.sh` is uploaded to S3, the npm packages are published by `.github/workflows/publish-npm.yaml`.
