# API Declarative CLI (ADC)

ADC is a command line utility that interfaces with API7 Enterprise and Apache APISIX Admin APIs.

## Supported Backends

Choose a backend with `--backend` or `ADC_BACKEND`.

- [API7 Enterprise](crates/adc-backend-api7/README.md) (`api7ee`)
- [Apache APISIX](crates/adc-backend-apisix/README.md) (`apisix`, experimental)

The Ingress Controller also uses an [Apache APISIX Standalone backend](crates/adc-backend-apisix-standalone/README.md). It is unavailable as a CLI `--backend` option.

## Supported Converters

ADC converts [OpenAPI 2.0 and 3.x specifications](docs/reference/openapi-converter.md) to ADC configuration.

## Installation

The easiest way to install ADC is through the install script:

```bash
curl -sL "https://run.api7.ai/adc/install" | sh
```

Or, with npm or pnpm, which download the native binary of your platform, including Alpine and other musl systems:

```bash
npm install --global @api7/adc
```

To run ADC without installing it, use `npx` or `pnpm dlx`. The first run downloads the native binary of your platform, later runs reuse the cache:

```bash
npx @api7/adc --version
npx @api7/adc diff -f adc.yaml
```

Pin a version with `npx @api7/adc@<version> ...` so that CI runs are reproducible. With pnpm, use `pnpm dlx @api7/adc ...` instead.

You can also download the appropriate binary from the [releases page](https://github.com/api7/adc/releases):

Pre-built binaries for `amd64` and `arm64` on Linux, Windows, and macOS are available now.

The Docker images are published as `api7/adc:<version>`, also to `ghcr.io/api7/adc`. The default Linux binaries require glibc 2.28 or newer. Alpine and other musl systems use the static `adc_<version>_linux_musl_<arch>.tar.gz` archives, which the install script selects automatically there. See [Workflows](.github/workflows/README.md) for the release details, including the [musl build](.github/workflows/README.md#linux-musl-static-binary), [scripts](scripts/README.md) for the install script, and [npm packages](scripts/npm/README.md) for the npm packages.

## Configure ADC

You can configure ADC through environment variables or command line flags. Run `adc help [command]` to see the available configuration options for a command.

For a first deployment, follow the [ADC workflow](docs/guides/workflow.md). To use a `.env` file, choose one of the following examples and replace the placeholder with your credential. Keep the file private.

### Example API7 Enterprise Configuration

```bash
ADC_BACKEND=api7ee
ADC_SERVER=https://localhost:7443
ADC_TOKEN='<dashboard-token>'
ADC_GATEWAY_GROUP=default
```

### Example Apache APISIX Configuration

```bash
ADC_BACKEND=apisix
ADC_SERVER=http://localhost:9180
ADC_TOKEN='<admin-api-key>'
```

## Usage

This section highlights some of the common ADC commands.

### Check Connectivity

The `ping` command verifies the configuration by trying to connect to the configured backend:

```bash
adc ping
```

### Dump Configuration in ADC Format

When [adopting existing resources](docs/guides/resource-ids.md#adopt-existing-resources), export their IDs to a new, private file. The following examples assume `adc.yaml` does not already exist.

```bash
adc dump --with-id -o adc.yaml
```

For API7 Enterprise, ask the gateway group administrator to verify that the export includes each service's named upstreams before using it for adoption. A successful dump can omit them if the upstream listing fails.

### Show the Difference between Local and Remote Configuration

The `diff` command compares the configuration in the specified ADC configuration file with the current configuration of the backend:

```bash
adc diff -f adc.yaml
```

### Synchronize Local Configuration

Review `diff.yaml` before syncing. A sync can delete resources missing from the file. On a shared backend, [check the scope](docs/guides/label-selector.md) and [verify IDs](docs/guides/resource-ids.md#check-ids-across-label-selectors) before running any sync. The example assumes you manage the whole target.

```bash
adc sync -f adc.yaml
```

### Convert API Specifications

Convert an OpenAPI 2.0 or 3.x specification to a separate ADC file.

```bash
adc convert openapi -f openapi.yaml -o converted.yaml
```

### Verify ADC Configuration

The `lint` command verifies the provided ADC configuration file locally.

```bash
adc lint -f adc.yaml
```

## Documentation

See the [`docs/`](docs/README.md) folder for the CLI command reference, configuration file reference, and a full ADC workflow guide.

## Development

### Build

ADC is built with Cargo:

```bash
cargo build --release -p adc-cli
./target/release/adc -h
```

## License

This project is licensed under the [Apache 2.0 License](LICENSE).
