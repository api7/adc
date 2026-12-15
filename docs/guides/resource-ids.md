# Resource IDs

ADC matches local resources to remote resources by resource ID. ADC normally uses the explicit `id` in the local configuration and generates an ID from the name when it is absent. Check the resulting IDs in `diff.yaml`, especially when adopting a service and its routes.

This matters most when adopting resources that already exist on the backend. A resource created through a UI or Admin API may have a server-generated ID that does not match the ID ADC would derive from its name. If ADC cannot match the IDs, it treats the local resource and remote resource as different resources.

## Why IDs Matter

`adc sync` is a reconciliation operation. For each resource in scope, ADC compares the local desired state with the remote state and computes create, update, and delete events.

If an existing remote resource has ID `abc123`, but the local file describes a similar resource with generated ID `def456`, ADC does not treat that as an in-place update. It sees:

- one remote resource to delete
- one local resource to create

Depending on the resource, that replacement can cause traffic disruption, break references that use the old ID, or create unnecessary audit history.

## Generated IDs

When no explicit `id` is set, ADC derives IDs deterministically.

| Resource type       | Generated ID                                    |
| ------------------- | ----------------------------------------------- |
| Consumer            | `username`                                      |
| Global rule         | Plugin name (see [Global Rules](../reference/configuration.md#global-rules) for backend rules that break this convention) |
| Plugin metadata     | Plugin name                                     |
| Service             | `sha1(name)`                                    |
| SSL                 | `sha1(snis.join(','))`                          |
| Upstream            | `sha1("<service-name>.<upstream-name>")`        |
| Route               | `sha1("<service-name>.<route-name>")`           |
| Stream route        | `sha1("<service-name>.<stream-route-name>")`    |
| Consumer credential | `sha1("<consumer-username>.<credential-name>")` |

For resources that ADC created and continues to manage, you normally do not need to write IDs by hand. ADC will generate the same ID from the same names on every run.

## Check IDs Across Label Selectors

Labels do not contribute to generated IDs. In a shared API7 Enterprise gateway group, check for conflicts before the first sync or after changing names, IDs, or selectors.

### Compare the Preview with the Inventory

For example, suppose team B wants to create a service named `catalog`. Configure the [API7 Enterprise backend](./workflow.md#configure-the-backend) and preview the same file and scope that team B will sync.

```bash
adc diff -f team-b.yaml --backend api7ee --label-selector team=b --include-resource-type service
```

Check each proposed create in `diff.yaml`. The terminal summary shows names. The file also includes `resourceId` and, for nested events, `parentId`.

With read access to the whole gateway group, export the current IDs without a selector. Use a new, private file and keep it separate from the file you sync.

```bash
adc dump --backend api7ee --with-id -o inventory.yaml
```

Compare each proposed ID with the exported IDs of the same resource type. If your access is limited, ask the group administrator to check the IDs. For named upstreams, have the administrator verify IDs directly under the parent service. A failed upstream listing can leave them out of an otherwise successful export.

### Resolve an ID Conflict

If another team owns a matching ID, agree on ownership before syncing.

- **Keep both services.** Use separate runs for services with the same name. ADC rejects duplicate service names in one input set, even with explicit IDs. Assign distinct IDs such as `catalog-a` and `catalog-b`. If both services have a route named `list`, give those routes distinct IDs too. Generated route IDs use the service and route names, so changing only the service ID leaves the route ID unchanged. Choose distinct hosts or paths to route traffic.
- **Transfer ownership.** Coordinate the selector change with the previous owner and [preserve the exported IDs](#adopt-existing-resources). If the new selector hides the original service, ADC can propose a create and recalculate nested IDs.

Run the filtered diff again. Verify the service ID and each nested event's `resourceId` and `parentId` against the intended targets. Stop if any differ.

## Rename Behavior

If a resource uses a generated ID, renaming it changes the generated ID. ADC will treat that as deleting the old resource and creating a new one.

To rename a resource without changing its backend ID:

1. Export the resource with explicit IDs.
2. Keep the `id` field in the file.
3. Change the display name or resource name while preserving the `id`.
4. Run `adc diff` and confirm the change is an update, not a delete and create.

## Adopt Existing Resources

To manage resources created through a UI or Admin API, export them to a new, private file. Keep the `id` fields so ADC can match each resource to its existing backend ID.

```bash
adc dump --with-id -o baseline.yaml
```

Compare the export with the same backend. Disable automatic labeling for this comparison to [preserve existing labels](./label-selector.md#preserve-existing-labels).

```bash
adc diff -f baseline.yaml --no-managed-by-label
```

An empty `diff.yaml` list means ADC found no changes. Investigate any proposed replacements before syncing. If you intend to manage only part of the export, isolate those resources in a separate file and repeat the comparison with the intended [scope](./label-selector.md).

Keep credentials out of version control. Replace secret values with [environment variable references](../reference/configuration.md#variables) before committing the configuration and check the diff again with those variables set.

## Related

- [Use ADC for Declarative Configuration](./workflow.md)
- [CLI Command Reference](../reference/cli.md#adc-dump)
- [Configuration Reference](../reference/configuration.md)
