# ADC Documentation

API Declarative CLI (ADC) manages Apache APISIX and API7 Enterprise configuration from local YAML or JSON files. Use it to export existing gateway configuration, review drift, validate proposed changes, and apply the desired state through the gateway Admin API.

## Get Started

[Install ADC](../README.md#installation), then [connect to a gateway and preview your first change](./guides/workflow.md). The workflow uses an empty test environment. If the target already contains resources, check how ADC identifies them before syncing.

## Manage Existing Configuration

- [Adopt existing resources](./guides/resource-ids.md) by preserving their IDs and checking for unexpected replacements.
- [Share a backend across teams](./guides/label-selector.md) by selecting the resources each team manages and checking for ID conflicts.
- [Deploy through CI/CD](./guides/ci-cd.md) with protected credentials, approval, drift detection, and rollback.

## Debug and Observe

- [Debug with OpenTelemetry traces](./guides/tracing.md) by sending what ADC does to Jaeger or a file, reading a trace, and keeping debug traces from leaking secrets.

## Reference

- [CLI commands and options](./reference/cli.md)
- [Configuration files and resource fields](./reference/configuration.md)
- [Environment variables and gateway expressions](./reference/configuration.md#variables)
- [OpenAPI conversion and `x-adc-*` extensions](./reference/openapi-converter.md)

## Component Notes

These files describe implementation-specific behavior for ADC backends:

- [Apache APISIX backend](../crates/adc-backend-apisix/README.md)
- [Apache APISIX Standalone backend for the Ingress Controller](../crates/adc-backend-apisix-standalone/README.md)
- [API7 Enterprise backend](../crates/adc-backend-api7/README.md)

These files describe how the `adc` binary behaves:

- [Trace export](../crates/adc-cli/src/telemetry/README.md) covers the environment variables that turn on OpenTelemetry export, what one trace contains for a command, a server request and a controller push, and how verbosity filters it.
