# CLI Command Reference

API Declarative CLI (ADC) is a command-line tool for managing Apache APISIX and API7 Enterprise declaratively. ADC compares local configuration files with the backend state exposed by the Admin API and applies the changes needed to match the desired state.

The declarative configuration serves as the single source of truth that developers can manage through their existing version control systems.

ADC has the following general syntax:

```shell
adc [command] [options]
```

with global options:

- `-v, --version` to check the version
- `-h, --help` to print the help menu of the command
- `--verbose <integer>` to set the verbosity level for logs (`0`, `1`, or `2`)

## Configuring ADC

Configure ADC with environment variables, a `.env` file, or command-line flags. Flags override environment variables for that command.

### Using Environment Variables

ADC supports environment variables for backend connection and TLS options. For example, you can configure the backend type and address using the `ADC_BACKEND` and `ADC_SERVER` environment variables, respectively.

```shell
export ADC_BACKEND=api7ee
export ADC_SERVER=https://localhost:7443
```

You can also configure these options in a `.env` file, which ADC loads automatically:

```text title=".env"
ADC_BACKEND=api7ee
ADC_SERVER=https://localhost:7443
```

### Using Command-Line Flags

You can pass the same values as command-line flags. For example:

```shell
adc ping --backend api7ee --server "https://localhost:7443"
```

Other options, such as label selectors, resource type filters, input files, and output files, must be passed as command-line flags. Run `adc help [command]` to see all options for a command.

### Exporting Traces

ADC can export what it does as OpenTelemetry traces, which helps when a sync is slow or fails in CI. Each command becomes one trace, with its load, dump, diff and sync steps and every synced resource as spans under it. A failed command, or one interrupted with Ctrl-C, leaves a trace marked as an error.

Export is off unless you set an OTLP endpoint, for example `OTEL_EXPORTER_OTLP_ENDPOINT`. `--verbose` and `RUST_LOG` then decide how much detail is exported:

- `--verbose 0` exports nothing, whatever the endpoint and `RUST_LOG` say.
- `--verbose 1`, the default, exports the steps and the synced resources.
- `--verbose 2`, or a debug `RUST_LOG` at any verbosity above 0, also exports the gateway requests, with their headers and bodies.

**Debug traces contain secrets.** At the debug level the traces include request and response bodies and the whole configuration of each synced resource, without redaction. That can include plugin configuration and credentials. ADC does not redact or filter this data, so the user is responsible for keeping it from leaking. Send such traces only to a collector you trust, or keep debug off.

For a walkthrough, see [Debug with OpenTelemetry traces](../guides/tracing.md). For the variables, the contents of a trace and the filtering rules, see [Trace export](../../crates/adc-cli/src/telemetry/README.md#turning-export-on), [what one trace is](../../crates/adc-cli/src/telemetry/README.md#what-one-trace-is) and [the filtering rules](../../crates/adc-cli/src/telemetry/README.md#filtering).

## Common Backend Options

The options below include global options and backend connection options used by commands that talk to a backend (`ping`, `sync`, `dump`, `diff`, `validate`). Use the Env Variable column to see which options can be configured through the environment.

| Option                                   | Default Value           | Description                                                                                                     | Valid Values                              | Env Variable               |
| ---------------------------------------- | ----------------------- | --------------------------------------------------------------------------------------------------------------- | ----------------------------------------- | -------------------------- |
| `--verbose <integer>`                    | `1`                     | Verbosity level for logs. `0` no logs, `1` basic logs, `2` debug logs.                                          | `0`, `1` or `2`                           |                            |
| `--backend <backend>`                    | `apisix`                | Type of backend to connect to.                                                                                  | `apisix` or `api7ee`                      | `ADC_BACKEND`              |
| `--server <string>`                      | `http://localhost:9180` | HTTP address of the backend.                                                                                    |                                           | `ADC_SERVER`               |
| `--token <string>`                       |                         | Token for ADC to connect to the backend.                                                                        |                                           | `ADC_TOKEN`                |
| `--gateway-group <string>`               | `default`               | Gateway group to operate on (only supported for the `api7ee` backend).                                          |                                           | `ADC_GATEWAY_GROUP`        |
| `--label-selector <labelKey=labelValue>` |                         | Scope this command to resources matching the given label(s). See [Label Selector](../guides/label-selector.md). |                                           |                            |
| `--include-resource-type <string>`       |                         | Only include the specified resource type(s). Mutually exclusive with `--exclude-resource-type`.                 |                                           |                            |
| `--exclude-resource-type <string>`       |                         | Exclude the specified resource type(s). Mutually exclusive with `--include-resource-type`.                      |                                           |                            |
| `--no-managed-by-label`                  | Off                     | Skip automatic `managed-by: adc` labeling for `diff`, `validate`, and `sync`. See [Preserve Existing Labels](../guides/label-selector.md#preserve-existing-labels). | | |
| `--timeout <duration>`                   | `10s`                   | Time limit for each backend HTTP request, for example `30s` or `10m`. | | |
| `--ca-cert-file <string>`                |                         | Path to the CA certificate to verify the backend.                                                               |                                           | `ADC_CA_CERT_FILE`         |
| `--tls-client-cert-file <string>`        |                         | Path to the mutual TLS client certificate to verify the backend.                                                |                                           | `ADC_TLS_CLIENT_CERT_FILE` |
| `--tls-client-key-file <string>`         |                         | Path to the mutual TLS client key to verify the backend.                                                        |                                           | `ADC_TLS_CLIENT_KEY_FILE`  |
| `--tls-skip-verify`                      | `false`                 | Disable verification of the backend TLS certificate.                                                            |                                           | `ADC_TLS_SKIP_VERIFY`      |

`--tls-client-cert-file` and `--tls-client-key-file` must be provided together.

If a command times out, check the backend response and logs. Increasing `--timeout` changes how long ADC waits for each request. It does not extend a server or database deadline.

## Commands

### `adc ping`

Check connectivity with the configured backend.

#### Sample Usage

```shell
# Check connectivity with the configured backend
adc ping

# Check connectivity with a specified backend
adc ping --backend apisix --server http://192.168.1.21:9180
```

### `adc lint`

Lint the local configuration file(s) to ensure it meets ADC requirements. Runs entirely locally; it does not connect to a backend.

| Option                   | Description      |
| ------------------------ | ---------------- |
| `-f, --file <file-path>` | File(s) to lint. |

#### Sample Usage

```shell
# Lint the specified configuration file
adc lint -f adc.yaml

# Lint multiple configuration files
adc lint -f service-a.yaml -f service-b.yaml
```

### `adc sync`

Synchronize the local configuration to the backend. This is a reconciliation operation: it creates, updates, and deletes resources on the backend to match the desired state described by the local file(s).

In addition to the [common backend options](#common-backend-options):

| Option                           | Default Value | Description                                                                  |
| -------------------------------- | ------------- | ---------------------------------------------------------------------------- |
| `-f, --file <file-path>`         |               | Configuration file(s) to synchronize. Repeatable; supports glob expressions. |
| `--no-lint`                      |               | Disable the lint check that runs before syncing.                             |
| `--request-concurrent <integer>` | `10`          | Number of concurrent requests sent to the backend.                           |

#### Sample Usage

```shell
# Synchronize configuration from a single file
adc sync -f adc.yaml

# Synchronize configuration from multiple files
adc sync -f service-a.yaml -f service-b.yaml

# Synchronize only the input files, keeping exports and diff.yaml outside the glob
adc sync -f "services/*.yaml" -f common.yaml

# Synchronize configuration to a specific API7 Enterprise gateway group
adc sync -f adc.yaml --backend api7ee --gateway-group production

# Synchronize configuration without lint check
adc sync -f adc.yaml --no-lint

# Synchronize configuration with debug logs
adc sync -f adc.yaml --verbose 2

# Synchronize configuration to a specific backend
adc sync -f service-a.yaml -f service-b.yaml --backend api7ee --server https://localhost:7443

# Synchronize only specified resource types from the configuration file
adc sync -f adc.yaml --include-resource-type global_rule --include-resource-type plugin_metadata

# Synchronize the reviewed application scope without global rules or plugin metadata
adc sync -f adc.yaml --label-selector app=catalog \
  --exclude-resource-type global_rule \
  --exclude-resource-type plugin_metadata
```

### `adc dump`

Save the backend configuration to a local file. Choose a new output path to avoid overwriting `adc.yaml`. Treat exports as sensitive because they can contain credentials.

In addition to the [common backend options](#common-backend-options):

| Option                     | Default Value | Description                                                        |
| -------------------------- | ------------- | ------------------------------------------------------------------ |
| `-o, --output <file-path>` | `adc.yaml`    | Path of the file to save the configuration to.                     |
| `--with-id`                |               | Inline each resource's backend-assigned `id` into the dumped file. |

Use `--with-id` when adopting resources that were originally created outside ADC, such as resources created through a UI or the Admin API. It preserves the backend-assigned IDs in the dumped file so later syncs can update those resources in place instead of replacing them. See [Resource IDs](../guides/resource-ids.md).

For the `api7ee` and `apisix` backends, `adc dump` exports SSL certificates with an empty `key` field, even with `--with-id`. The Admin APIs omit private keys, so the dump alone cannot restore SSL resources.

Before restoring, retrieve the matching private key for each certificate from an authorized source or have the certificate reissued with a new key pair. In a controlled environment, confirm that each key matches its certificate and test TLS connections before switching traffic.

#### Sample Usage

```shell
# Save backend configuration to the default adc.yaml file
adc dump

# Save backend configuration to a specified file
adc dump -o service-configuration.yaml

# Save only specified resource types from the backend
adc dump --include-resource-type global_rule --include-resource-type plugin_metadata

# Export the same application scope to a separate file
adc dump -o catalog.yaml --label-selector app=catalog \
  --exclude-resource-type global_rule \
  --exclude-resource-type plugin_metadata

# Save remote resource IDs in a separate inventory
adc dump --with-id -o inventory.yaml

# Save configuration from a specified backend
adc dump -o api7ee-dump.yaml --backend api7ee --server https://localhost:7443
```

### `adc diff`

Preview changes without applying them. Inspect `diff.yaml` in the current directory for the target IDs and full resource values, which can include credentials. See [Check IDs Across Label Selectors](../guides/resource-ids.md#check-ids-across-label-selectors) before syncing a shared gateway group.

In addition to the [common backend options](#common-backend-options):

| Option                   | Description                                                              |
| ------------------------ | ------------------------------------------------------------------------ |
| `-f, --file <file-path>` | Configuration file(s) to compare. Repeatable; supports glob expressions. |
| `--no-lint`              | Disable the lint check that runs before diffing.                         |

#### Sample Usage

```shell
# Compare configuration in a specified file with the backend configuration
adc diff -f adc.yaml

# Compare configuration in multiple specified files with the backend configuration
adc diff -f service-a.yaml -f service-b.yaml

# Compare configuration in multiple files by glob expression
adc diff -f "services/*.yaml" -f common.yaml

# Compare configuration in the specified files with a specific backend
adc diff -f service-a.yaml -f service-b.yaml --backend api7ee --server https://localhost:7443
```

### `adc validate`

Validate the local configuration file(s) against backend-specific validation rules without applying any changes. Unlike `lint`, which only checks local ADC schema rules, `validate` asks the configured backend to validate the resources described by the local file.

In addition to the [common backend options](#common-backend-options):

| Option                   | Description                                         |
| ------------------------ | --------------------------------------------------- |
| `-f, --file <file-path>` | File(s) to validate.                                |
| `--no-lint`              | Disable the lint check that runs before validating. |

#### Sample Usage

```shell
# Validate configuration from a single file
adc validate -f adc.yaml

# Validate configuration from multiple files
adc validate -f service-a.yaml -f service-b.yaml

# Validate configuration against the API7 Enterprise backend
adc validate -f adc.yaml --backend api7ee --gateway-group default

# Validate configuration without lint check
adc validate -f adc.yaml --no-lint
```

### `adc convert openapi`

Convert an OpenAPI specification to ADC configuration. The converter accepts OpenAPI 2.0 (Swagger) and OpenAPI 3.x specifications in either JSON or YAML format.

| Option                           | Default Value | Description                                           |
| -------------------------------- | ------------- | ----------------------------------------------------- |
| `-f, --file <openapi-file-path>` |               | OpenAPI specification file(s) to convert. Repeatable. |
| `-o, --output <output-path>`     | `adc.yaml`    | Output file path.                                     |

#### Sample Usage

```shell
# Convert OpenAPI specification in YAML format to ADC configuration and write to the default adc.yaml file
adc convert openapi -f openapi.yaml

# Convert OpenAPI specification in JSON format to ADC configuration and write to a specified file
adc convert openapi -f openapi.json -o converted-adc.yaml

# Convert multiple OpenAPI specifications to a single ADC configuration
adc convert openapi -f openapi.yaml -f openapi.json
```

To configure plugins, labels, upstream defaults, and other fields on the converted output, annotate the OpenAPI specification with `x-adc-*` extensions. See the [OpenAPI Converter Reference](./openapi-converter.md) for the full extension reference.

### `adc help`

Print the general help menu or the help menu for the specified command.

#### Sample Usage

```shell
adc help [command]
```
