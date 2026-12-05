# API Declarative CLI (ADC)

ADC is a command line utility that interfaces with API7 Enterprise and Apache APISIX Admin APIs.

## Supported Backends

The following backend types are supported in ADC:

1. [API7 Enterprise](crates/adc-backend-api7/README.md)
2. [Apache APISIX](crates/adc-backend-apisix/README.md)
3. [Apache APISIX Standalone](crates/adc-backend-apisix-standalone/README.md)

## Supported Converters

The following converters are supported to convert API specifications to ADC configuration:

1. [OpenAPI Spec 3](docs/reference/openapi-converter.md)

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

ADC supports dotenv, so you can store and use your environment variables in a `.env` file. The examples below show how to configure ADC for both API7 Enterprise and Apache APISIX backends.

### Example API7 Enterprise Configuration

```bash
ADC_BACKEND=api7ee
ADC_SERVER=https://localhost:7443
ADC_TOKEN=<token generated from the dashboard>
```

### Example Apache APISIX Configuration

```bash
ADC_SERVER=http://localhost:9180
ADC_TOKEN=<APISIX Admin API key>
```

## Usage

This section highlights some of the common ADC commands.

### Check Connectivity

The `ping` command verifies the configuration by trying to connect to the configured backend:

```bash
adc ping
```

### Dump Configuration in ADC Format

The `dump` command fetches the current configuration of the backend and saves it in the ADC configuration file format:

```bash
adc dump -o adc.yaml
```

### Show the Difference between Local and Remote Configuration

The `diff` command compares the configuration in the specified ADC configuration file with the current configuration of the backend:

```bash
adc diff -f adc.yaml
```

### Synchronize Local Configuration

The `sync` command synchronizes the configuration in the specified ADC configuration file with the backend:

```bash
adc sync -f adc.yaml
```

### Convert API Specifications

The `convert` command converts API specifications to ADC configuration. Currently, it supports converting an OpenAPI 3 specification to ADC configuration.

```bash
adc convert openapi -f openapi.yaml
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
