# scripts

## Install script

`install.sh` is what `https://run.api7.ai/adc/install` serves. `.github/workflows/update-s3-and-cloudfront.yaml` uploads it to S3 on every merge to `main` that changes it or the workflow, independent of any release tag.

- It downloads `adc_<version>_<os>_<arch>.tar.gz` from the GitHub release. The file names are defined in [.github/workflows/README.md](../.github/workflows/README.md#release-artifacts), keep both in step.
- The architecture mapping only converts `x86_64` to `amd64`. On Linux arm64 `uname -m` reports `aarch64`, which is not mapped.
- Only `install.sh` is uploaded, so adding another file here does not publish it.
- It is uploaded to the key `adc/install` without the extension, because that is the public URL, with the content type pinned to `binary/octet-stream` as it has always been served.
