# adc-controller

**Experimental.** This crate is a trial of running ADC as a Kubernetes controller. It is not meant for external users, its behavior may change without notice, and the `adc controller` subcommand is hidden from `adc --help` on purpose.

The controller watches every `ADCConfig` and `ADCBackend` in the cluster. An `ADCConfig` names the `ADCBackend` it is pushed to, the configs of one backend are merged into one ADC configuration, and that configuration is pushed to the backend's gateway with the same diff and sync code the CLI uses. Everything runs in one process, there is no HTTP hop and no child process.

## Commands

```
adc controller       # run the controller
adc controller crd   # print the ADCConfig and ADCBackend CRDs as YAML, for development
```

The CRDs are generated from the Rust types. `install.yaml` carries a copy, and a test in `adc-cli` fails when the copy differs from the output of `adc controller crd`. After any change to `src/crd.rs`, replace the two CRD documents in `install.yaml` with that output.

## The ADCConfig resource

Group `adc.api7.ai`, version `v1alpha1`, namespaced, with a status subresource. Exactly one of `config` (a YAML document in a string) and `configObject` (a YAML object) must be set. The API server enforces this with a CEL rule.

```yaml
apiVersion: adc.api7.ai/v1alpha1
kind: ADCConfig
metadata:
  name: httpbin
spec:
  backendRef:
    name: prod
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

`backendRef.name` names an `ADCBackend` in the same namespace. A config without a `backendRef` is never pushed, see [The ADCBackend resource](#the-adcbackend-resource).

## The ADCBackend resource

Group `adc.api7.ai`, version `v1alpha1`, namespaced, with a status subresource. It describes one gateway. An `ADCConfig` can only reference an `ADCBackend` in its own namespace, there is no cross namespace reference and no cluster scoped backend.

```yaml
apiVersion: adc.api7.ai/v1alpha1
kind: ADCBackend
metadata: { name: prod, namespace: team-a }
spec:
  type: apisix              # apisix | api7ee | apisix-standalone
  servers: [http://apisix-admin:9180]
  token:                    # exactly one of value and secretKeyRef
    secretKeyRef: { name: prod-token, key: token }
  tls:
    ca: { secretKeyRef: { name: prod-ca, key: ca.crt } }
    clientCert: { secretKeyRef: { name: prod-client, key: tls.crt } }
    clientKey: { secretKeyRef: { name: prod-client, key: tls.key } }
    skipVerify: false
  timeout: 10s
  requestConcurrency: 10
```

- `servers` is a list of URLs. `apisix` and `api7ee` take exactly one, `apisix-standalone` takes one or more.
- `gatewayGroup` is required for `api7ee` and not allowed for the other types.
- `token`, `tls.ca`, `tls.clientCert` and `tls.clientKey` each take exactly one of `value` and `secretKeyRef`. `clientCert` and `clientKey` are set together or not at all. The API server enforces these rules with CEL, the controller checks them again.
- A `secretKeyRef` names a Secret in the namespace of the `ADCBackend`.

### Inline values or Secrets

A `value` is readable by everyone who can read the `ADCBackend`, which is usually a wider group than those who can read Secrets. Use it for trying things out and use `secretKeyRef` otherwise.

Secrets are read with `get` on every pass and never watched, so the controller needs no `list` or `watch` on Secrets. A rotated credential is picked up by the next pass, which is at most one `--resync-interval` away, or sooner if anything else triggers a pass. A missing Secret is retried on the usual failure timer, it does not wait for the resync.

### The selector is derived

The deletion boundary of a backend is not configurable. The controller labels everything it pushes with `adc-backend=<namespace>.<name>` and only sees resources that carry that label, plus `managed-by=adc`, see [Label selector is the deletion boundary](#label-selector-is-the-deletion-boundary). The value must stay within 256 characters, otherwise the backend is `Ready=False` with reason `InvalidSpec`.

Several backends can therefore point at one gateway without deleting each other's services, ssls, consumers and consumer groups. If two of them want the same resource id, the later pass is held back by the collision check and the resource lands in `status.quarantined` of its `ADCConfig`. Global rules and plugin metadata carry no labels and are still managed as a whole, so do not use them from two backends on one gateway.

Deleting a backend and creating it again under the same name gives the same selector, so the resources already on the gateway are taken over. Resources on the gateway that carry other labels are never taken over.

### Backend status

| Condition | Meaning |
|---|---|
| `Ready` | `True` when the spec is valid, every Secret was read, the backend was built and the version is supported. `False` with reason `InvalidSpec`, `SecretNotFound`, `SecretInvalid` or `UnsupportedVersion` otherwise |

A gateway that is merely unreachable does not make a backend `Ready=False`. It shows as `Synced=False` on the configs and is retried with backoff.

### Deleting and moving

- Deleting an `ADCBackend` makes its configs `ResolvedRefs=False` with reason `BackendNotFound`. What was pushed stays on the gateway, because the controller has no credentials left to clean it.
- Pointing a config at another backend pushes it to the new gateway and removes it from the old one on that gateway's next pass, provided another config of the old backend is still accepted. Otherwise the old gateway keeps the resources, like when the last config of a backend is deleted. The quarantine of the config is dropped when its backend changes.

## Installing

```
kubectl apply -f https://raw.githubusercontent.com/api7/adc/main/crates/adc-controller/install.yaml
```

`install.yaml` creates the namespace `adc-system`, both CRDs, a service account with the RBAC below (except Secret access) and a one replica Deployment. The image tag is `dev`, pin it to a release tag for anything long lived. Create `ADCBackend` and `ADCConfig` objects afterwards, and grant Secret access if a backend uses `secretKeyRef`.

### Trial gateways

`example/` holds two self-contained manifests for trying the controller. Each creates a gateway, a token Secret, the Role that lets the controller read it, an `ADCBackend` named `gateway` and a sample `ADCConfig` that references it. Apply `install.yaml` first.

| File | Gateway | Namespace | `type` |
|---|---|---|---|
| `example/apisix-etcd.yaml` | APISIX 3.21.0 with a single node etcd | `apisix` | `apisix` |
| `example/apisix-standalone.yaml` | APISIX 3.21.0 in standalone mode | `apisix-standalone` | `apisix-standalone` |

Both use a fixed example admin key and keep nothing on disk. The etcd variant stores its data in memory, so after the etcd pod restarts, restart the apisix pod too, otherwise its Admin API can keep answering 404.

## Running

`adc controller` takes only the options of the controller itself. Everything about a gateway lives in `ADCBackend` objects.

| Flag | Environment | Notes |
|---|---|---|
| `--lease-namespace` | `POD_NAMESPACE` | required |
| `--lease-name` | | default `adc-controller` |
| `--lease-duration`, `--renew-deadline` | | default 15s and 10s, the renew deadline must be shorter |
| `--debounce` | | quiet period before a pass, default 2s |
| `--resync-interval` | | full pass even without changes, default 10m, catches drift on the gateway and picks up rotated Secrets |
| `--log-format` | `ADC_LOG_FORMAT` | `text` or `json`, see [Logging](#logging) |

Durations are written like `30s`, `10m` or `1h10m`, with units from `ns` to `w`. Months and years are rejected.

Each backend is merged and pushed on its own. A failing backend does not hold up the others, and only the failed ones are forced again on a retry.

### Label selector is the deletion boundary

The gateway dump is filtered by the backend's selector on the client side for every backend, so the controller only ever updates or deletes services, ssls, consumers and consumer groups that carry those labels. Resources created by other tools are invisible to deletes. The unfiltered dump is still used to protect them from overwrites: when a resource the controller wants to create has the same id as a gateway resource outside the selector, it is quarantined with the message `id is used by a resource outside the label selector` instead of being pushed, and it is retried automatically once the other resource is gone. The check covers the id of the resource itself. On apisix, a service also writes a standalone upstream with the same id, and that upstream id is not checked against upstreams created by other tools, so do not reuse a service id for an upstream outside the selector.

Global rules and plugin metadata have no labels. They are managed as a whole: once at least one `ADCConfig` of a backend is accepted, any global rule or plugin metadata on that backend's gateway that is not in the merged configuration is deleted, whoever created it.

### RBAC

The service account needs:

- `adc.api7.ai`, resources `adcconfigs`: `get`, `list`, `watch`
- `adc.api7.ai`, resources `adcconfigs/status`: `patch`
- `adc.api7.ai`, resources `adcbackends`: `get`, `list`, `watch`
- `adc.api7.ai`, resources `adcbackends/status`: `patch`
- core, resources `secrets`: `get`
- `coordination.k8s.io`, resources `leases`: `get`, `list`, `watch`, `create`, `update`, `patch` in `--lease-namespace`

The controller watches `ADCConfig` and `ADCBackend` in all namespaces, so the `adcconfigs` and `adcbackends` rules need a ClusterRole. The lease rule can be a namespaced Role. A ClusterRole with `secrets` `get` lets the controller read every Secret in the cluster. `install.yaml` grants no Secret access. For every namespace that holds a backend with a `secretKeyRef`, add a Role and RoleBinding there:

```yaml
apiVersion: rbac.authorization.k8s.io/v1
kind: Role
metadata: { name: adc-controller-secrets, namespace: team-a }
rules:
  - apiGroups: [""]
    resources: ["secrets"]
    verbs: ["get"]
---
apiVersion: rbac.authorization.k8s.io/v1
kind: RoleBinding
metadata: { name: adc-controller-secrets, namespace: team-a }
roleRef: { apiGroup: rbac.authorization.k8s.io, kind: Role, name: adc-controller-secrets }
subjects:
  - { kind: ServiceAccount, name: adc-controller, namespace: adc-system }
```

Without it the backend is `Ready=False`. A ClusterRole with `secrets` `get` also works but lets the controller read every Secret in the cluster.

## How a pass works

1. Every `ADCBackend` is resolved: its Secrets are read and its gateway client is built, or reused while the object generation and the Secret versions are unchanged. The `ADCConfig` resources are grouped by the backend they reference, and the steps below run once per group. A config without a usable backend (no `backendRef`, a backend that does not exist, a backend that is not `Ready`) is left out of every group and gets `ResolvedRefs=False`.
2. Every `ADCConfig` of the group is parsed and linted. A config that fails either gets `Accepted=False` and is left out, the others proceed. A left out config is treated as if it did not exist, so as long as at least one other config is accepted, the resources it previously owned are deleted from the gateway. Fix the config rather than leave it broken.
3. Resource ids are computed and conflicts are resolved within the group, see below.
4. If no config of the group was accepted the pass stops. An empty merge result would delete everything the controller manages. This also means deleting the last `ADCConfig` leaves its resources on the gateway, remove them by hand (or keep one empty `ADCConfig`, which pushes an empty configuration and clears them).
5. The gateway is dumped, the differ produces events, quarantined resources are filtered out, and the events are dry-run with `validate` when the backend supports it.
6. Events are pushed. Statuses are written back, only where they changed.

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

For apisix-standalone a backend below 3.17.0 is `Ready=False` with reason `UnsupportedVersion`, because without `validate` a single bad resource would block every update with no way to find it.

### Status

| Condition | Meaning |
|---|---|
| `Accepted` | the config parsed. `False` with reason `InvalidConfig` otherwise |
| `ResolvedRefs` | `True` when the referenced `ADCBackend` exists and is `Ready`. `False` with reason `NoBackendRef`, `BackendNotFound` or `BackendNotReady` (the message carries the backend's own reason) otherwise. Such a config is not pushed and its `Synced` is `False` with reason `BackendNotResolved` |
| `Synced` | pushed to the gateway. `False` with reason `BackendRejected` when the whole update was refused and no resource could be blamed, in which case every accepted config shows it |
| `Degraded` | `True` with reason `Conflict` or `Quarantined` when part of the config was left out, `False` with reason `AsExpected` otherwise |

`status.backendRef` records the backend the status was computed for, and a quarantine is only carried over while it matches the current reference. `status.quarantined` lists the held back resources, `status.observedGeneration` follows `metadata.generation`. `lastTransitionTime` only changes when a condition flips.

## Leader election

Replicas share a Lease. All replicas keep the watch cache warm, only the leader pushes. Election uses the `kube-lease-manager` crate. Before status writes the controller checks the lease, and a pass in progress is abandoned when the lease is lost. A request already sent to the gateway is not cancelled, so a deposed leader can finish one in-flight write.

The fencing is best effort. The crate does not report a failed renewal, so a leader that can no longer reach the API server keeps believing it leads until its lease has expired and another replica has taken over, and both may push during that window. A graceful shutdown releases the lease.

## Logging

`adc controller` logs like a server, independent of the CLI's `--verbose`. Lines go to stderr with a timestamp and the target. `--log-format json` (`ADC_LOG_FORMAT`) switches to one JSON object per line. The level comes from `RUST_LOG` and defaults to `info`, an invalid value falls back to `info`.

| Level | What it shows |
|---|---|
| `info` | startup settings, leader election changes, a backend becoming ready or not, one line per sync pass with its outcome, what is pushed to the gateway, status updates, retries, shutdown |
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

The e2e tests also cover two backends sharing one gateway. The `controller-kind` workflow runs the whole controller against a throwaway kind cluster and a standalone gateway, with an `ADCBackend` created through the API. Nothing in this crate is tested against a real cluster from a developer machine.

## Pitfalls

- Changing `src/crd.rs` changes the CRDs. Re-apply both, the API server keeps the old schema otherwise.
- Backends that share a gateway keep their services, ssls, consumers and consumer groups apart, but global rules and plugin metadata have no labels and are managed as a whole, so each backend deletes the ones the other pushed. Do not use global rules or plugin metadata from two backends on one gateway.
- A config that sets no labels still gets the selector labels, so a resource written by hand on the gateway with the same labels is treated as managed.
- An inline `value` credential is stored unencrypted in etcd and is visible to everyone who can read the `ADCBackend`. A rotated Secret takes effect on the next pass, not immediately.
- Only the namespaced `ADCBackend` exists. A config cannot reference a backend of another namespace.
