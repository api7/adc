# Configuration Reference

ADC uses configuration files to define services, consumers, global rules, plugin metadata, and SSL certificates. The configuration file can be YAML or JSON and is the desired state that ADC commands read locally, compare, validate, and sync.

This document describes the configuration file structure and variable syntax. See the [CLI Command Reference](./cli.md) for CLI usage.

For the exhaustive schema, including every field and validation rule, use the generated [`schema.json`](../../schema.json). It is exported from the resource model in the `adc-sdk` crate with `cargo run -p adc-sdk --bin export-schema`.

## Configuration File Structure

An ADC configuration file has the following top-level keys:

```yaml
services: # Service definitions with routes and upstreams
consumers: # Consumer definitions with credentials and optional group_id
consumer_groups: # Shared plugin configuration for consumers (APISIX)
global_rules: # Global plugin configurations
plugin_metadata: # Plugin metadata configurations
ssls: # SSL certificate configurations
```

All keys are optional, but `adc sync` is a reconciliation operation. A remote resource that is in the command scope but absent from the local file can be deleted. To manage only part of a backend, scope the command with `--include-resource-type`, `--exclude-resource-type`, or `--label-selector`.

## Example Configuration

```yaml title="adc.yaml"
services:
  - name: httpbin-service
    labels:
      deployment: production
    upstream:
      name: Default Upstream
      scheme: http
      type: roundrobin
      hash_on: vars
      nodes:
        - host: httpbin.org
          port: 80
          weight: 100
          priority: 0
      timeout:
        connect: 60
        send: 60
        read: 60
      retry_timeout: 0
      keepalive_pool:
        size: 320
        idle_timeout: 60
        requests: 1000
      pass_host: pass
    routes:
      - uris:
          - /ip
        name: get-ip
        labels:
          app: catalog
        methods:
          - GET
        enable_websocket: false
        priority: 0
      - uris:
          - /anything/*
        name: anything
        methods:
          - GET
          - POST
        plugins:
          proxy-rewrite:
            uri: /get

consumer_groups:
  - id: engineers
    name: engineers
    plugins:
      limit-count:
        count: 200
        time_window: 60
        rejected_code: 503
        group: grp_engineers

consumers:
  - username: internal-user
    labels:
      organisation: ACME
    credentials:
      - name: primary-key
        labels:
          type: internal
        type: key-auth
        config:
          key: <internal-api-key>

  - username: partner-user
    labels:
      organisation: API7.ai
    group_id: engineers
    credentials:
      - name: primary-key
        type: key-auth
        config:
          key: <partner-api-key>

global_rules:
  prometheus:
    _meta:
      disable: false
    prefer_name: false
```

## Consumer groups (Apache APISIX)

Consumer groups are a top-level resource. Membership is flat: set `consumers[].group_id` to the group's `id` (or, when `id` is omitted, to the id derived from `name`). Nested consumers under `consumer_groups` are not supported. Prefer an explicit `id` when the group id must appear in plugins such as `consumer-restriction` (`type: consumer_group_id`). API7 Enterprise does not sync consumer groups yet.

## Variables

When a value contains a variable, first decide whether ADC should substitute it while reading the file or the gateway should receive it for runtime evaluation.

| Intent | YAML value |
| --- | --- |
| Read an environment variable where ADC runs | `'${API_KEY}'` |
| Read an environment variable on the data plane | `'$env://API_KEY'` |
| Pass a literal expression through ADC to the gateway | `'\${remote_addr}'` |

### Data Plane Environment Variables (`$env://`)

For fields that support environment references, ADC passes `$env://` through to the gateway. For example, to resolve a `key-auth` credential on Apache APISIX, make `API_KEY` available to each gateway worker.

```yaml
consumers:
  - username: api-user
    credentials:
      - name: api-key
        type: key-auth
        config:
          key: '$env://API_KEY'
```

### ADC Environment Variables (`${ENV}`)

ADC 0.12.0 and later substitute `${NAME}` in string values when the name contains only ASCII letters, digits, and underscores. An unset variable becomes an empty string. Set the required variables in the environment where ADC runs before loading the file.

```yaml
consumers:
  - username: api-user
    credentials:
      - name: api-key
        type: key-auth
        config:
          key: ${API_KEY}
```

Check that `API_KEY` is set before previewing the configuration. Keep the resulting `diff.yaml` private because it can contain the resolved value.

### Built-in Variables (`${...}`)

ADC 0.19.1 and later support escaping expressions such as `${remote_addr}` for plugin fields that accept gateway variables. In YAML, use a single-quoted string to preserve the backslash. For example, this route or service plugin uses the client IP as its rate-limit key.

```yaml
plugins:
  limit-count:
    count: 10
    time_window: 60
    key_type: var_combination
    key: '\${remote_addr}'
```

Run `adc diff` before syncing. For a new or changed plugin, check that the proposed key in `diff.yaml` is `${remote_addr}`. The gateway resolves it when processing the request.

A name containing a dot, such as `${http_x_user_info.low_rate_limit}`, does not match ADC's environment variable syntax. ADC passes it through without an escape.

## Schema Reference

### Service

| Field               | Type    | Required | Description                                                                                      |
| ------------------- | ------- | -------- | ------------------------------------------------------------------------------------------------ |
| `id`                | string  | No       | Explicit backend ID. Keep this field when adopting resources exported with `adc dump --with-id`. |
| `name`              | string  | Yes      | Unique service name. If `id` is omitted, ADC generates the service ID from this name.            |
| `description`       | string  | No       | Free-form description.                                                                           |
| `labels`            | object  | No       | Key-value labels.                                                                                |
| `upstream`          | object  | No       | Upstream configuration.                                                                          |
| `routes`            | array   | No       | Route definitions.                                                                               |
| `stream_routes`     | array   | No       | Stream (TCP/UDP) route definitions.                                                              |
| `plugins`           | object  | No       | Service-level plugins.                                                                           |
| `path_prefix`       | string  | No       | Prefix prepended to every route URI in this service.                                             |
| `strip_path_prefix` | boolean | No       | Strip the matched route prefix before forwarding.                                                |

### Route (nested under service)

| Field              | Type    | Required | Description                             |
| ------------------ | ------- | -------- | --------------------------------------- |
| `id`               | string  | No       | Explicit backend ID.                    |
| `name`             | string  | Yes      | Route name (unique within the service). |
| `uris`             | array   | Yes      | URI paths to match.                     |
| `methods`          | array   | No       | HTTP methods to match.                  |
| `hosts`            | array   | No       | Host headers to match.                  |
| `labels`           | object  | No       | Key-value labels.                       |
| `plugins`          | object  | No       | Route-level plugins.                    |
| `priority`         | integer | No       | Route matching priority (higher wins).  |
| `enable_websocket` | boolean | No       | Enable WebSocket proxying.              |

### Upstream (nested under service)

| Field            | Type   | Required | Description                                                                                      |
| ---------------- | ------ | -------- | ------------------------------------------------------------------------------------------------ |
| `id`             | string | No       | Explicit backend ID for named upstreams.                                                         |
| `name`           | string | No       | Upstream name.                                                                                   |
| `scheme`         | string | No       | Protocol: `http`, `https`, `grpc`, `grpcs`.                                                      |
| `type`           | string | No       | Load balancing algorithm: `roundrobin`, `chash`, `ewma`, `least_conn`.                           |
| `hash_on`        | string | No       | Hash key source for `chash`: `vars`, `header`, `cookie`, `consumer`.                             |
| `nodes`          | array  | No       | Backend nodes (`host`, `port`, `weight`, `priority`). Required unless service discovery is used. |
| `service_name`   | string | No       | Service discovery name. Use with `discovery_type` instead of `nodes`.                            |
| `discovery_type` | string | No       | Service discovery type. Use with `service_name` instead of `nodes`.                              |
| `discovery_args` | object | No       | Additional service discovery arguments.                                                          |
| `timeout`        | object | No       | Timeout settings (`connect`, `send`, `read`) in seconds.                                         |
| `pass_host`      | string | No       | Host header behavior: `pass`, `node`, `rewrite`.                                                 |
| `keepalive_pool` | object | No       | Connection pool settings.                                                                        |
| `retry_timeout`  | number | No       | Retry timeout in seconds (`0` = no limit).                                                       |
| `checks`         | object | No       | Active/passive health check configuration.                                                       |

### Consumer

| Field         | Type   | Required | Description                 |
| ------------- | ------ | -------- | --------------------------- |
| `username`    | string | Yes      | Unique consumer name.       |
| `labels`      | object | No       | Key-value labels.           |
| `credentials` | array  | No       | Authentication credentials. |
| `plugins`     | object | No       | Consumer-level plugins.     |

### Credential (nested under consumer)

| Field    | Type   | Required | Description                                                             |
| -------- | ------ | -------- | ----------------------------------------------------------------------- |
| `id`     | string | No       | Explicit backend ID.                                                    |
| `name`   | string | Yes      | Credential name.                                                        |
| `type`   | string | Yes      | Authentication type: `key-auth`, `basic-auth`, `jwt-auth`, `hmac-auth`. |
| `config` | object | Yes      | Type-specific configuration.                                            |
| `labels` | object | No       | Key-value labels.                                                       |

### Global Rules

Global rules are defined as a map of plugin name to plugin configuration, applied to every request regardless of route:

```yaml
global_rules:
  plugin-name:
    _meta:
      disable: false
    # plugin-specific configuration
```

ADC manages exactly one plugin per global rule, and the rule's ID is the plugin name. A global rule on the backend that does not follow this convention (it holds several plugins, no plugin, or its ID differs from its plugin name) cannot be expressed in this map. `adc dump` shows such a rule as a placeholder keyed by the rule's real ID, with the whole rule nested under `plugins`:

```yaml
global_rules:
  limit-count: # compliant rule, shown as the plugin configuration
    count: 10
  legacy-rules: # non-compliant rule, shown as a placeholder
    plugins:
      request-id: {}
      file-logger:
        path: logs/file.log
```

API7's Admin API only accepts a global rule that holds one plugin and whose ID is that plugin's name, so rules written through it are always compliant.

When global rules are in scope, check each placeholder ID in `adc diff`. ADC proposes a deletion if the ID is absent from the local configuration, even when the file omits all global rules. If a local rule has the same ID, ADC can propose an update that replaces the existing plugins. Review both operations before running `adc sync`. Do not copy a placeholder entry into a configuration file, since its key is a rule ID rather than a plugin name.

### Plugin Metadata

Plugin metadata configures shared, plugin-wide settings (as opposed to per-route/per-service plugin configuration), defined as a map of plugin name to metadata:

```yaml
plugin_metadata:
  plugin-name:
    # plugin-specific metadata
```

## Additional Resources

- [CLI Command Reference](./cli.md)
- [ADC Workflow Guide](../guides/workflow.md)
