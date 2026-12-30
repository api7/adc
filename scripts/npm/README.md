# npm packages

`@api7/adc` installs the native `adc` binary through npm, pnpm and yarn. The binaries are not built here. They are the ones from the release archives, repackaged without any change.

## Packages

| Package | Contents |
|---|---|
| `@api7/adc` | A Node.js launcher, `install.js` and the list of platform packages in `optionalDependencies`. |
| `@api7/adc.<platform>` | The binary for one platform, `os`, `cpu` and, on Linux, `libc` restrict where npm installs it. It includes the `THIRD_PARTY_LICENSES` file of the archive. |

The platforms are `linux-x64`, `linux-arm64`, `linux-x64-musl`, `linux-arm64-musl`, `darwin-x64`, `darwin-arm64`, `win32-x64` and `win32-arm64`. [`adc/lib/platform.js`](adc/lib/platform.js) is the only list of them. The launcher, `install.js` and the build script all read it, so adding a platform means adding one entry there, plus the archive in the release workflow.

The main package pins every platform package to its own exact version. All nine packages always share one version, the version of the release.

## How a user gets the binary

- `bin/adc` in the main package is a Node.js launcher. It finds the platform package next to it, preferring the matching libc on Linux and falling back to the other one, because the musl binary is static and runs on glibc as well. It starts the binary and passes arguments, exit code and signals through.
- When install scripts run, `install.js` replaces `bin/adc` with a hard link to the native binary, or a copy when linking fails. After that `adc` starts without Node.js. The file is replaced with a rename, never written in place, because the original may be shared with a package store.
- When install scripts do not run, the launcher keeps working. This is the case for `--ignore-scripts`, and pnpm 10 and later blocks the scripts of dependencies by default. Starting through the launcher costs one Node.js startup.
- `install.js` does nothing on Windows. The shims that npm creates there point to the launcher file, so the launcher stays.
- A missing platform package makes the launcher print the package it expected and the options that skip optional dependencies. `install.js` never fails the installation.

pnpm 11 fails `pnpm add` with `ERR_PNPM_IGNORED_BUILDS` while the build script of `@api7/adc` is not approved, and `pnpm approve-builds` or `allowBuilds` fixes that. The package works either way.

## Building the packages

```bash
node scripts/npm/build-packages.mjs --version <version> --assets <directory with the archives> --out <directory> [--checksums SHA256SUMS] [--asset-version <version in the archive names>]
```

The script reads `adc_<asset version>_<platform>.<tar.gz|zip>` for every platform, checks the SHA-256 sums when `--checksums` is given, extracts the binary and `THIRD_PARTY_LICENSES` and writes one directory per package. It prints the directories, platform packages first and the main package last. It needs `tar` and `unzip`.

The version has to be semver. Release workflow runs for pull requests use `0.0.0-pr.<number>` while their archives are named `pr-<number>`, which is what `--asset-version` is for.

## Tests

- `node --test "scripts/npm/test/*.test.mjs"` covers the platform table, libc detection, the build script and the launcher with `install.js` against fake binaries. The `npm` job in `unit.yaml` runs it.
- `smoke-test.sh` installs the packed packages with npm, npm with `--ignore-scripts`, pnpm 10 and a global npm install, and runs `adc --version`. It expects the native binary after a normal install and the launcher after `--ignore-scripts`, pnpm and on Windows.
- The `npm-packages` job in `release.yaml` runs it with the real archives on glibc and in an Alpine container for musl, and `npm-smoke` runs it on Linux arm64, macOS arm64 and Windows x64 and arm64. `draft-release` waits for both, so a broken package blocks the draft release. Linux x64 and macOS x64 are the only platforms whose package is built but never installed in CI.

## Publishing

`publish-npm.yaml` runs when a release is published, which is the point where a person publishes the draft from the GitHub UI. It downloads the assets of that release, verifies the release and every asset with `gh release verify` and `gh release verify-asset`, checks `SHA256SUMS`, builds the packages with the script above and publishes them. Nothing is compiled there, the packages contain exactly what the release contains.

- The release has to be an immutable release, otherwise the verification fails and nothing is published. See [Immutable releases](../../.github/workflows/README.md#immutable-releases).
- The platform packages are published first and the main package last. A version that is already on the registry is skipped, so a rerun after a partial failure is safe. A failed publish of the main package leaves platform packages behind, rerun the workflow.
- Versions with a prerelease part go to the `next` dist-tag, all others to `latest`.
- The workflow authenticates with npm trusted publishing and holds no token. The file name `publish-npm.yaml` is part of the trust configuration on npmjs.com, so renaming the file breaks publishing until the configuration is recreated.

### Creating the packages for the first time

Trusted publishing can only be configured for a package that already exists, so the first version of each of the nine packages is published by hand as a placeholder.

1. Generate the placeholders: `node scripts/npm/build-packages.mjs --bootstrap --out /tmp/adc-bootstrap`. It prints nine directories with a `package.json` at version `0.0.0` and no binary.
2. Log in as a member of the `@api7` organization on npm who may publish there: `npm login`.
3. Publish every directory: `npm publish <directory> --access public --tag bootstrap`. Add `--otp <code>` when the account uses two-factor authentication. The `bootstrap` tag keeps the placeholder away from `latest`.
4. On the day the first real release is published, open each of the nine packages on npmjs.com, Settings, Trusted publishing, choose GitHub Actions and fill in: organization `api7`, repository `adc`, workflow file name `publish-npm.yaml`, no environment. In Allowed actions select `npm publish`, because the workflow publishes directly.
5. Publish the draft release. The first successful publish validates each configuration.
6. Afterwards set Publishing access of each package to "Require two-factor authentication and disallow tokens".

A new trusted publisher configuration expires when it has no successful publish within two days. That is why step 4 happens right before the release and not together with step 3. An expired configuration is deleted and created again.
