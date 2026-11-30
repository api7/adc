# adc-controller

**Experimental.** This crate is a trial of running ADC as a Kubernetes controller. It is not meant for external users, its behavior may change without notice, and the `adc controller` subcommand is hidden from `adc --help` on purpose.

The controller watches every `ADCConfig` in the cluster, merges them into one ADC configuration, and pushes that configuration to a single gateway with the same diff and sync code the CLI uses. Everything runs in one process, there is no HTTP hop and no child process.

## Commands

```
adc controller crd   # print the ADCConfig CRD as YAML, for development
adc controller run   # run the controller
```

`crd` is a debugging aid. The CRD is generated from the Rust types, so there is no checked-in manifest to keep in sync. Re-run it after any change to `src/crd.rs` and re-apply the result.

## The ADCConfig resource

Group `adc.api7.ai`, version `v1alpha1`, namespaced, with a status subresource. Exactly one of `config` (a YAML document in a string) and `configObject` (a YAML object) must be set. The API server enforces this with a CEL rule.

```yaml
apiVersion: adc.api7.ai/v1alpha1
kind: ADCConfig
metadata:
  name: httpbin
spec:
  config: |
    services:
      - name: httpbin
        upstream:
          nodes:
            - host: httpbin.org
              port: 80
              weight: 1
        routes:
          - name: anything
            uris: [/anything]
```

`configObject` takes the same document as a native YAML object. Its schema preserves unknown fields, validation of the content happens in the controller.

## Running

`adc controller run` takes the same backend flags and environment variables as the other `adc` commands, plus a few of its own.

| Flag | Environment | Notes |
|---|---|---|
| `--backend` | `ADC_BACKEND` | `apisix`, `api7ee` or `apisix-standalone` |
| `--server` | `ADC_SERVER` | comma separated for apisix-standalone |
| `--token` | `ADC_TOKEN` | comma separated for apisix-standalone. Prefer the environment variable so the token stays out of the process list |
| `--gateway-group` | `ADC_GATEWAY_GROUP` | api7ee only |
| `--label-selector` | `ADC_LABEL_SELECTOR` | **required**, see below |
| `--lease-namespace` | `POD_NAMESPACE` | required |
| `--lease-name` | | default `adc-controller` |
| `--lease-duration`, `--renew-deadline` | | default 15s and 10s, the renew deadline must be shorter |
| `--debounce` | | quiet period before a pass, default 2s |
| `--resync-interval` | | full pass even without changes, default 10m, catches drift on the gateway |

TLS flags (`--ca-cert-file`, `--tls-client-cert-file`, `--tls-client-key-file`, `--tls-skip-verify`), `--timeout` and `--request-concurrent` behave as in the CLI.

There is exactly one gateway per controller. The code keeps it behind `adc_sdk::Backend`, so a future resource that selects a gateway per config only has to change how the backend is looked up.

### Label selector is the deletion boundary

The gateway dump is filtered by the label selector on the client side for every backend, so the controller only ever updates or deletes services, ssls, consumers and consumer groups that carry those labels. Resources created by other tools are invisible to deletes. The unfiltered dump is still used to protect them from overwrites: when a resource the controller wants to create has the same id as a gateway resource outside the selector, it is quarantined with the message `id is used by a resource outside the label selector` instead of being pushed, and it is retried automatically once the other resource is gone. The check covers the id of the resource itself. On apisix, a service also writes a standalone upstream with the same id, and that upstream id is not checked against upstreams created by other tools, so do not reuse a service id for an upstream outside the selector.

Global rules and plugin metadata have no labels. They are managed as a whole: once at least one `ADCConfig` is accepted, any global rule or plugin metadata on the gateway that is not in the merged configuration is deleted, whoever created it. An empty selector would make every resource on the gateway look like the controller's own and delete the ones not in any `ADCConfig`, so the flag is required and `managed-by` is not accepted as a key. Every selector pair is written into the labels of the merged resources, and the controller adds `managed-by=adc`.

Choose a selector no other tool on the same gateway uses.

### RBAC

The service account needs:

- `adc.api7.ai`, resources `adcconfigs`: `get`, `list`, `watch`
- `adc.api7.ai`, resources `adcconfigs/status`: `patch`
- `coordination.k8s.io`, resources `leases`: `get`, `list`, `watch`, `create`, `update`, `patch` in `--lease-namespace`

The controller watches `ADCConfig` in all namespaces, so the first two rules need a ClusterRole. The lease rule can be a namespaced Role.

## How a pass works

1. Every `ADCConfig` is parsed and linted. A config that fails either gets `Accepted=False` and is left out, the others proceed. A left out config is treated as if it did not exist, so as long as at least one other config is accepted, the resources it previously owned are deleted from the gateway. Fix the config rather than leave it broken.
2. Resource ids are computed and conflicts are resolved, see below.
3. If no config was accepted the pass stops. An empty merge result would delete everything the controller manages. This also means deleting the last `ADCConfig` leaves its resources on the gateway, remove them by hand (or keep one empty `ADCConfig`, which pushes an empty configuration and clears them).
4. The gateway is dumped, the differ produces events, quarantined resources are filtered out, and the events are dry-run with `validate` when the backend supports it.
5. Events are pushed. Statuses are written back, only where they changed.

A pass is skipped when the merged configuration equals the last one that was pushed, except on the periodic resync and after a failure.

### Ids and conflicts

The effective id of a resource is its explicit `id`, otherwise what the differ would generate: `sha1(name)` for a service, `sha1("<parent name>.<name>")` for nested routes, stream routes, upstreams and credentials, the username for a consumer, the plugin name for global rules and plugin metadata. The controller does not reimplement this, it diffs each config against an empty gateway and reads the ids from the resulting events, so it always agrees with what a sync uses.

When two configs claim the same `(type, id)`, the one created first keeps it (ties break on `namespace/name`). The later config loses the whole top-level resource, for example a service together with its routes, and gets `Degraded=True` with reason `Conflict` naming the owner. Its other resources are still applied.

### Quarantine

A resource the gateway rejects is quarantined instead of blocking everything else.

- Quarantine is applied by dropping the create and update events of that resource after the diff. It is not removed from the desired state, because that would delete the previous version from the gateway. The version already on the gateway therefore stays as the last known good.
- Delete events are never dropped, so removing a broken resource from its config still cleans up the old version.
- Dropping the create of a top-level resource also drops the creates nested under it, so no orphan route is left. An update of a service does not hold back its routes.
- The entry lives in `status.quarantined` with a hash of the content that failed. It is released as soon as the content differs, the state survives restarts and leader changes. There is no timed retry: if the cause was on the gateway (for example a plugin that was not enabled), change the resource in any way, or remove its entry from the status, to try again.
- Only non-retriable failures that can be attributed to an event quarantine a resource. Transport errors and 5xx responses are retried with exponential backoff (5s up to 5m) and never quarantine.
- A route that fails because its service failed to create is a consequence and is not quarantined.

How failures are found depends on the backend.

| Backend | Dry-run with `validate` | Failure while pushing |
|---|---|---|
| apisix, api7ee | when the version supports it, one call reports every bad resource | each event reports its own result, so the resource at fault is quarantined and the pass re-diffs and pushes again, at most three rounds |
| apisix-standalone | required, 3.17.0 or newer | the whole document is one atomic write and the error does not name a resource, so nothing is quarantined, the gateway keeps its state and the pass is retried |

`validate` checks each resource on its own, schema and plugin configuration. It does not check references between resources, a route pointing at a missing service passes. ADC nests routes under services, so the structure keeps references consistent, but an explicit id that points at nothing is not caught.

For apisix-standalone the controller refuses to start below 3.17.0, because without `validate` a single bad resource would block every update with no way to find it.

### Status

| Condition | Meaning |
|---|---|
| `Accepted` | the config parsed. `False` with reason `InvalidConfig` otherwise |
| `Synced` | pushed to the gateway. `False` with reason `BackendRejected` when the whole update was refused and no resource could be blamed, in which case every accepted config shows it |
| `Degraded` | `True` with reason `Conflict` or `Quarantined` when part of the config was left out, `False` with reason `AsExpected` otherwise |

`status.quarantined` lists the held back resources, `status.observedGeneration` follows `metadata.generation`. `lastTransitionTime` only changes when a condition flips.

## Leader election

Replicas share a Lease. All replicas keep the watch cache warm, only the leader pushes. Election uses the `kube-lease-manager` crate. Before status writes the controller checks the lease, and a pass in progress is abandoned when the lease is lost. A request already sent to the gateway is not cancelled, so a deposed leader can finish one in-flight write.

The fencing is best effort. The crate does not report a failed renewal, so a leader that can no longer reach the API server keeps believing it leads until its lease has expired and another replica has taken over, and both may push during that window. A graceful shutdown releases the lease.

## Logging

`adc controller run` logs like a server, independent of the CLI's `--verbose`. Lines go to stderr with a timestamp and the target. `--log-format json` (`ADC_LOG_FORMAT`) switches to one JSON object per line. The level comes from `RUST_LOG` and defaults to `info`, an invalid value falls back to `info`.

| Level | What it shows |
|---|---|
| `info` | startup settings, leader election changes, one line per sync pass with its outcome, what is pushed to the gateway, status updates, retries, shutdown |
| `warn` | ADCConfig resources that were not accepted, quarantined resources and why, gateway rejections, lease loss, failed status writes |
| `debug` | why a pass started, the merge result, every diff and gateway answer per round |

For example `RUST_LOG=warn,adc_controller=debug` raises only the controller. Resource ids and error messages are logged, the gateway token never is.

## Testing

```
cargo test -p adc-controller
```

Unit tests use a scripted `Backend` to cover the engine and reconcile logic. The gateway behavior is covered by ignored e2e tests against real gateways, run serially:

```
# apisix-standalone, 3.17.0 or newer
BACKEND_APISIX_IMAGE=3.17.0-debian docker compose -f e2e/apisix-standalone/docker-compose.yaml up -d apisix_1
cargo test -p adc-controller --test e2e_standalone -- --ignored --test-threads=1

# apisix on etcd, older than 3.17.0 so the push-time path is exercised
BACKEND_APISIX_IMAGE=3.14.1-debian docker compose -f e2e/apisix/docker-compose.yaml up -d apisix_http etcd
cargo test -p adc-controller --test e2e_apisix -- --ignored --test-threads=1
```

The `controller-kind` workflow runs the whole controller against a throwaway kind cluster and a standalone gateway. Nothing in this crate is tested against a real cluster from a developer machine.

## Pitfalls

- Changing `src/crd.rs` changes the CRD. Re-apply it, the API server keeps the old schema otherwise.
- Two controllers with different selectors on the same gateway keep their services, ssls, consumers and consumer groups apart, but global rules and plugin metadata have no labels and are managed as a whole, so each controller deletes the ones the other pushed. Run one controller per gateway unless neither of them uses global rules or plugin metadata. Two with overlapping selectors will delete each other's resources.
- A config that sets no labels still gets the selector labels, so a resource written by hand on the gateway with the same labels is treated as managed.
