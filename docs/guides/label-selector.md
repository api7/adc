# Label Selector

Use `--label-selector` to narrow the remote resources ADC compares with your local files. When two teams share a backend, this keeps one team's sync from deleting the other team's nonmatching services. Labels do not change resource IDs. A sync can still overwrite a resource outside the selector if the IDs match.

## Basic Usage

After [configuring the backend](./workflow.md#configure-the-backend), preview changes for one team. Exclude global rules and plugin metadata unless the team owns all of them. Label selectors leave both types unfiltered.

```bash
adc diff -f team-a.yaml --label-selector team=a \
  --exclude-resource-type global_rule \
  --exclude-resource-type plugin_metadata
```

You can provide multiple labels in one flag or repeat the flag:

```bash
adc diff -f catalog.yaml --label-selector team=catalog,env=prod
adc diff -f catalog.yaml --label-selector team=catalog --label-selector env=prod
```

ADC compares label values exactly and requires every selector pair to match. Extra labels on a remote resource do not exclude it. For example, `team=catalog` also selects services labeled `team=catalog,env=production`. Keep the environment in the selector if your file covers only one environment.

ADC does not support wildcards, OR expressions, or key-exists selectors. There is no `ADC_*` environment variable for label selectors; pass them as command-line flags.

## How Remote Filtering Works

For `dump`, and for the remote side of `diff` and `sync`, ADC filters remote resources by label.

A selector can match labeled services, consumers, and SSL certificates. If an in-scope resource is missing from the local files, `adc sync` can delete it. Keep each service and its routes under one owner.

For API7 Enterprise, ADC passes label filters to the Admin API for top-level resources. For each matching service, ADC fetches its routes or stream routes without applying the selector again.

With the `apisix` backend, ADC sends the selector on separate requests for services, routes, stream routes, and upstreams. ADC rechecks service, consumer, and SSL certificate labels locally. For routes, stream routes, and upstreams, it relies on server-side filtering. Verify the returned resources and [check IDs against an unfiltered inventory](./resource-ids.md#check-ids-across-label-selectors) before syncing.

## How Local Label Injection Works

ADC applies selector labels to the local configuration in memory before `diff`, `validate`, and `sync`. It adds the labels to supported resources, including routes and stream routes inside services. If a label already exists, the selector value wins. Keep unrelated resources out of the input files because the selector can relabel them.

For example, save this service as `catalog.yaml`.

```yaml
services:
  - name: catalog
    routes:
      - name: list-products
        uris:
          - /products
```

Preview it with a team label.

```bash
adc diff -f catalog.yaml --label-selector team=catalog
```

For a new service, look for `team: catalog` and `managed-by: adc` on both the service and its route in `diff.yaml`. ADC leaves `catalog.yaml` unchanged.

### Preserve Existing Labels

By default, ADC adds or overwrites `managed-by: adc`. The first diff after importing a resource can therefore show a label-only update. This label does not limit the sync scope. ADC rejects `managed-by` as a selector key.

To keep an existing `managed-by` value, retain it in your file and pass `--no-managed-by-label` consistently to `diff`, `validate`, and `sync`. The flag disables automatic labeling. It does not restore labels missing from your file.

## Share One Backend Across Teams

In an API7 Enterprise gateway group, two services named `catalog` get the same generated ID even if one team selects `team=a` and the other selects `team=b`. Team B's diff can show a create because it excludes team A's service. If team B has write access, syncing that ID can overwrite team A's service.

When the backend reports that such a create replaced an existing resource, `adc sync` prints a warning for that resource and counts it as an update in its progress, its `--verbose 2` output and its final summary. The APISIX backend reports it whenever the resource's request succeeds on the first attempt. A request that needed a retry keeps its planned create, because the first attempt may already have created the resource. The API7 Enterprise backend reports it only for control plane versions that distinguish a created resource from a replaced one. On older versions the event stays a create.

Use separate files and runs for the two teams. In each file, include all the team's services and routes with distinct IDs. The following example uses the `api7ee` backend and the gateway group selected in [backend setup](./workflow.md#configure-the-backend).

Preview team B's changes, then [check the target IDs](./resource-ids.md#check-ids-across-label-selectors) before applying them.

```bash
adc diff -f team-b.yaml --backend api7ee --label-selector team=b --include-resource-type service
```

If you change any IDs, rerun the diff and compare the new targets with a fresh unfiltered inventory. Once the preview matches your intended changes, sync with the same options.

```bash
adc sync -f team-b.yaml --backend api7ee --label-selector team=b --include-resource-type service
```

To inspect team B's services and routes, export them to a new, private file.

```bash
adc dump --with-id -o team-b-inventory.yaml --backend api7ee --label-selector team=b --include-resource-type service
```

## Important Limits

- On API7 Enterprise, `--gateway-group` chooses the target. Teams in separate gateway groups can select their own group instead of sharing a label scheme.
- On the `apisix` backend, a service-only filter can omit routes, stream routes, and upstreams from the comparison and export. For a team that owns all matching resources except global rules and plugin metadata, use the exclusions in [Basic Usage](#basic-usage) consistently for preview, sync, and export.

## Related

- [Resource IDs](./resource-ids.md)
- [CLI Command Reference](../reference/cli.md#common-backend-options)
