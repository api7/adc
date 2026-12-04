# scripts

## Install script

`install.sh` is what `https://run.api7.ai/adc/install` serves. `.github/workflows/update-s3-and-cloudfront.yaml` uploads it to S3 on every merge to `main` that changes it or the workflow, independent of any release tag.

- It downloads `adc_<version>_<os>_<arch>.tar.gz` from the GitHub release. The file names are defined in [.github/workflows/README.md](../.github/workflows/README.md#release-artifacts), keep both in step.
- The architecture mapping converts `x86_64` to `amd64` and `aarch64` to `arm64`. Linux arm64 reports `aarch64`, macOS reports `arm64` already.
- On Linux it selects the `linux_musl` archive when a musl loader (`/lib/ld-musl-*.so.1`) exists, and the `linux` archive otherwise. A wrong guess is harmless because the musl build is static and also runs on glibc systems.
- A host can have a musl loader without being a musl system, for example Debian with the `musl` package. When the musl archive does not exist for the requested version and a glibc loader (`/lib/ld-linux-*.so.*` or `/lib64/ld-linux-*.so.*`) exists, it installs the `linux` archive instead.
- A missing archive, for example an old version without a musl build on a system with no glibc loader, fails with a message naming the file and the URL, and leaves no partial download behind.
- A change that makes the script request `linux_musl` archives must be merged after the first release that publishes them. The script is uploaded on every merge to `main`, so merging earlier breaks installs on musl systems for the latest version.
- Only `install.sh` is uploaded, so adding another file here does not publish it.
- It is uploaded to the key `adc/install` without the extension, because that is the public URL, with the content type pinned to `binary/octet-stream` as it has always been served.
