# Label Selector

`--label-selector` scopes ADC operations to resources with matching labels. Use it when multiple teams, applications, or CI pipelines manage separate parts of the same backend.

Without a selector, `adc sync` reconciles all resources in the command scope. If team A and team B sync separate files to the same backend without partitioning, one team can accidentally delete the other team's resources. A selector excludes nonmatching services from the deletion list. Two teams can still write to the same service if they use the same ID.

## Basic Usage

Preview changes for one team. Review global rules and plugin metadata separately because selectors do not filter them.

```bash
adc diff -f team-a.yaml --label-selector team=a
```

You can provide multiple labels in one flag or repeat the flag:

```bash
adc diff -f catalog.yaml --label-selector team=catalog,env=prod
adc diff -f catalog.yaml --label-selector team=catalog --label-selector env=prod
```

Matching uses exact string equality. Multiple labels are combined with AND, so a resource must match every key-value pair to be included.

ADC does not support wildcards, OR expressions, or key-exists selectors. There is no `ADC_*` environment variable for label selectors; pass them as command-line flags.

## How Remote Filtering Works

For `dump`, and for the remote side of `diff` and `sync`, ADC filters remote resources by label.

Remote filtering applies to top-level resource collections that carry labels, such as:

- `services`
- `consumers`
- `consumer_groups`
- `ssls`
- other label-bearing top-level resource collections supported by the backend

Remote filtering does not apply to `global_rules` or `plugin_metadata`. These resources are keyed by plugin name and are treated as global configuration.

For API7 Enterprise, ADC passes label filters to the Admin API for top-level resources. For each matching service, ADC fetches its routes or stream routes without applying the selector again. A matching consumer group includes its nested consumers.

With the `apisix` backend, ADC sends the selector on separate requests for services, routes, stream routes, and upstreams. It also checks the labels on the assembled configuration locally. Check the labels on related resources before relying on a filtered inventory.

## How Local Label Injection Works

ADC also applies the selector to the local file. It merges the selector labels into each local top-level resource and selected nested resources. For `diff` and `sync`, this happens before ADC compares the local file with the backend. For `validate`, this happens before ADC sends the local resources for backend validation.

For example, this command:

```bash
adc diff -f catalog.yaml --label-selector team=catalog
```

turns a local service like this:

```yaml
services:
  - name: catalog
    routes:
      - name: list-products
        uris:
          - /products
```

into an in-memory configuration equivalent to:

```yaml
services:
  - name: catalog
    labels:
      team: catalog
    routes:
      - name: list-products
        labels:
          team: catalog
        uris:
          - /products
```

If the file already has the same label key, the selector value wins.

This behavior keeps future runs stable. Resources created under a selector remain visible to that selector, and nested resources do not produce repeated diffs just because the backend copy has labels added by an earlier sync.

## Share One Backend Across Teams

In an API7 Enterprise gateway group, two services named `catalog` get the same generated ID even if one team selects `team=a` and the other selects `team=b`. Team B's diff can show a create because it excludes team A's service. If team B has write access, syncing that ID can overwrite team A's service.

Before syncing, [check the target IDs](./resource-ids.md#check-ids-across-label-selectors). The following API7 Enterprise example assumes that the teams use distinct IDs and that each file includes all services and routes owned by that team.

```bash
# Team A
adc sync -f team-a.yaml --label-selector team=a --backend api7ee --include-resource-type service

# Team B
adc sync -f team-b.yaml --label-selector team=b --backend api7ee --include-resource-type service
```

To inspect one partition:

```bash
adc dump --with-id -o team-a-inventory.yaml --label-selector team=a --backend api7ee --include-resource-type service
```

On the `apisix` backend, a service-only filter can omit routes, stream routes, and upstreams from the inventory and comparison. For a partition that includes those resources, omit `--include-resource-type service` and exclude global configuration with `--exclude-resource-type global_rule --exclude-resource-type plugin_metadata`. Preview the entire selected partition before syncing.

## Important Limits

- Do not use label selectors to split ownership of routes inside one shared service. Keep the service and its routes under one owner.
- Use `--gateway-group` for API7 Enterprise gateway group isolation. Use `--label-selector` when teams share a gateway group or when the backend is Apache APISIX.
- Be careful with `global_rules` and `plugin_metadata`. They are global and are not filtered by label selector.

## Related

- [Resource IDs](./resource-ids.md)
- [CLI Command Reference](../reference/cli.md#common-backend-options)
