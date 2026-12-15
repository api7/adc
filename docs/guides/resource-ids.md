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

1. Run `adc diff -f team-b.yaml --backend api7ee --label-selector team=b --include-resource-type service` with the same gateway group and resource filters you plan to sync. In `diff.yaml`, check the resource type and `resourceId` of each proposed create. For nested events, also check `parentId` when present.
2. With permission to read the whole group, run `adc dump --backend api7ee --with-id -o inventory.yaml` against the same group without a selector. Use a new, private file. If access is limited, ask the group administrator to check the IDs. For named upstreams, have the administrator verify the IDs directly under the parent service. A failed upstream listing can leave them out of an otherwise successful export.
3. Compare the proposed IDs with the exported IDs for the same resource type. If another team owns a matching ID, stop and agree on ownership before syncing.

To keep two services named `catalog`, assign distinct, stable IDs such as `catalog-a` and `catalog-b`. If both have a route named `list`, give those routes distinct IDs too. Changing only the service ID leaves the generated route ID unchanged because it uses both names. Choose distinct hosts or paths so requests reach the intended service. Run the filtered diff again and verify the new IDs.

To take over an existing service instead, [preserve its exported IDs](#adopt-existing-resources) and coordinate the selector change with its previous owner. If the new selector hides the original service, ADC can propose a create and recalculate nested IDs. Check the service ID and compare each nested event’s `resourceId` and `parentId` with the export. Stop if any target differs from the resource you intend to adopt.

## Rename Behavior

If a resource uses a generated ID, renaming it changes the generated ID. ADC will treat that as deleting the old resource and creating a new one.

To rename a resource without changing its backend ID:

1. Export the resource with explicit IDs.
2. Keep the `id` field in the file.
3. Change the display name or resource name while preserving the `id`.
4. Run `adc diff` and confirm the change is an update, not a delete and create.

## Adopt Existing Resources

Before pointing ADC at resources that were created outside ADC, export the current backend state with IDs:

```bash
adc dump --with-id -o adc.yaml
```

Then confirm that ADC sees no changes:

```bash
adc diff -f adc.yaml
```

If the diff is empty, commit the file and use it as the starting point for ADC-managed configuration.

Keep the exported `id` fields. Removing them later can cause ADC to fall back to generated IDs and replace the resources on the next sync.

## Related

- [Use ADC for Declarative Configuration](./workflow.md)
- [CLI Command Reference](../reference/cli.md#adc-dump)
- [Configuration Reference](../reference/configuration.md)
