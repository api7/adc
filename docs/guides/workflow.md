# Use ADC for Declarative Configuration

ADC compares the gateway configuration in your YAML or JSON files with the resources on an Apache APISIX or API7 Enterprise backend. You can review the proposed changes before applying them and check for drift afterward.

Run the example on an empty test backend or an empty API7 Enterprise gateway group because the sync covers the entire target. If you share a target, [define the scope](./label-selector.md) and [check resource IDs](./resource-ids.md) before continuing. A sync can delete resources that your file omits.

## Prerequisites

- [Install ADC](../../README.md#installation). The example uses ADC 0.33.2 with API7 Enterprise 3.9.10 or later, or Apache APISIX 3.17 or later with the etcd-backed Admin API.
- An Apache APISIX or API7 Enterprise Admin API endpoint is reachable from the machine or CI runner that runs ADC.
- You have an Admin API key or API7 Enterprise dashboard token.
- For API7 Enterprise, you know the target gateway group.

## Configure the Backend

ADC reads configuration from command-line flags, environment variables, and `.env` files. Command-line flags take precedence over environment variables, and environment variables take precedence over `.env` values.

Choose one backend and replace the sample address and credential. Keep tokens and `.env` files out of version control.

For API7 Enterprise, select the gateway group you want to manage.

```bash
export ADC_BACKEND=api7ee
export ADC_SERVER=https://localhost:7443
export ADC_TOKEN='<dashboard-token>'
export ADC_GATEWAY_GROUP=default
```

For Apache APISIX, review the [experimental backend limitations](../../crates/adc-backend-apisix/README.md#known-issueslimitations) and use the Admin API address.

```bash
export ADC_BACKEND=apisix
export ADC_SERVER=http://localhost:9180
export ADC_TOKEN='<admin-api-key>'
```

For a single command, you can override the environment settings with [command-line flags](../reference/cli.md#using-command-line-flags).

If the backend uses a self-signed certificate, use `--ca-cert-file` with a trusted CA certificate. For local testing, you can use `--tls-skip-verify`.

Run `adc ping` to check connectivity. A successful response does not establish write access or confirm your choice of gateway group.

```bash
adc ping
```

## Create a Configuration File

If you already have resources, [export them with their IDs](./resource-ids.md#adopt-existing-resources) before editing them. You can also [convert an OpenAPI specification](#convert-openapi-to-adc).

For the empty test target, save the following as `adc.yaml` and replace `<api-key>` with a test credential. The service exposes `GET /ip` and the consumer has a `key-auth` credential.

```yaml title="adc.yaml"
services:
  - name: httpbin-service
    upstream:
      scheme: http
      type: roundrobin
      nodes:
        - host: httpbin.org
          port: 80
          weight: 100
    routes:
      - name: get-ip
        uris:
          - /ip
        methods:
          - GET
        plugins:
          key-auth: {}

consumers:
  - username: demo-user
    credentials:
      - name: primary-key
        type: key-auth
        config:
          key: <api-key>
```

See [Configuration Reference](../reference/configuration.md) for the supported fields.

## Check the File Locally

Run `adc lint` before comparing or syncing:

```bash
adc lint -f adc.yaml
```

`lint` checks local syntax and ADC schema rules. It does not connect to the backend.

## Validate Against the Backend

Ask the backend to check the configuration without applying it.

```bash
adc validate -f adc.yaml
```

Resolve any reported errors, such as unsupported plugin configurations, before continuing.

## Preview Changes

Run `adc diff` before applying a file:

```bash
adc diff -f adc.yaml
```

Inspect `diff.yaml` in the current directory. On an empty target, expect creates for the sample service, route, consumer, and credential. Stop if you see unexpected changes, especially deletions. The file can contain credentials, so keep it private.

## Apply Changes

Run `adc sync` with the same file, target, and scope. ADC recalculates the changes against the live backend, so review the diff again if the target has changed.

```bash
adc sync -f adc.yaml
```

Run the comparison again to check the result.

```bash
adc diff -f adc.yaml
```

An empty list (`[]`) in `diff.yaml` means ADC found no further changes. If differences remain, compare the affected fields with the stored values. For example, APISIX can fill in defaults that differ from the original file.

## Convert OpenAPI to ADC

ADC can generate configuration from OpenAPI 2.0 and OpenAPI 3.x specifications:

```bash
adc convert openapi -f openapi.yaml -o converted.yaml
```

Plain OpenAPI documents describe APIs, not gateway-specific behavior. Add `x-adc-*` extensions when you need to control generated service names, route names, plugins, labels, upstream defaults, or route defaults. See [OpenAPI Converter Reference](../reference/openapi-converter.md).

## Suggested CI Flow

`lint`, `validate`, `diff`, and `sync` are the building blocks, but they are not a complete production pipeline on their own. Lint every pull request without credentials. After review, plan against the target backend (`validate` when the backend supports it, then `diff`), then sync only from an approved job that uses the same ownership scope.

See [Manage Gateway Configuration in CI/CD](./ci-cd.md) for production guidance on ownership scopes, protected credentials, plan artifacts, deployment approvals, drift detection, verification, and rollback.

## Related

- [CLI Command Reference](../reference/cli.md)
- [Configuration Reference](../reference/configuration.md)
- [Resource IDs](./resource-ids.md)
- [Label Selector](./label-selector.md)
- [Manage Gateway Configuration in CI/CD](./ci-cd.md)
