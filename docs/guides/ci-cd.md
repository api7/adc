# Manage Gateway Configuration in CI/CD

Use ADC in a CI/CD pipeline to validate and deploy declarative Apache APISIX or API7 Enterprise configuration. The pipeline checks proposed configuration, shows the expected gateway changes, waits for the required approval, and then reconciles the target gateway with the reviewed files.

The CI/CD runner deploys configuration by running ADC and calling the gateway Admin API. ADC does not watch a Git repository and `adc.yaml` is not a Kubernetes resource, so Argo CD and Flux cannot apply it. If you also use a Kubernetes GitOps controller, run ADC in a separate CI job.

## Prerequisites

- Install ADC on the CI/CD runner or use the published `api7/adc` container image. Pin a released version instead of `latest` or `dev`.
- Store the declarative configuration in version control. See [Use ADC for Declarative Configuration](./workflow.md) to create or adopt an `adc.yaml` file.
- Ensure that the runner can reach the target Admin API.
- Create a dedicated credential for the pipeline. Restrict it to the target gateway group or environment when the backend can scope that identity.
- Decide which resources each pipeline owns before its first deployment. See [Label Selector](./label-selector.md) if more than one team or tool shares a backend.

The examples use ADC `0.32.0` and a file at `gateway/adc.yaml`. Change the version and path to match your repository.

> **Apache APISIX backend:** The ADC Apache APISIX backend is experimental. Although current APISIX releases are tested, some APISIX resources or equivalent configuration forms do not round-trip to an identical representation and can produce a persistent diff. Validate the exact resource types and APISIX version used by your pipeline before adopting automatic production synchronization. See [Apache APISIX backend notes](../../crates/adc-backend-apisix/README.md).

## Run ADC in CI

Install a pinned ADC release on the runner, or run the published image. The image is available from Docker Hub (`api7/adc`) and GitHub Container Registry (`ghcr.io/api7/adc`) for `linux/amd64` and `linux/arm64`.

The image entrypoint is the `adc` binary, so pass the subcommand directly. ADC writes `diff.yaml` into the current working directory, so mount the repository and set the container workdir to that mount.

The image runs as uid `65532` by default, which usually cannot write to a mounted checkout. Run the container as the host user with `--user "$(id -u):$(id -g)"` so that ADC can create `diff.yaml` and the file keeps your ownership. Do not make the checkout world-writable: on a shared runner another local user could replace the configuration files before `sync` reads them.

```bash
ADC_IMAGE=api7/adc:0.32.0

docker run --rm \
  --user "$(id -u):$(id -g)" \
  -v "${PWD}:/work" \
  -w /work \
  "$ADC_IMAGE" \
  lint -f gateway/adc.yaml
```

For trusted jobs that run `validate`, `diff`, `sync`, or `dump`, add `-e ADC_BACKEND -e ADC_SERVER -e ADC_TOKEN` before `"$ADC_IMAGE"`. For API7 Enterprise, also add `-e ADC_GATEWAY_GROUP`. Mount CA and mutual TLS files read-only. Only non-secret CA material may be stored in the repository. Never commit the client private key used with `ADC_TLS_CLIENT_KEY_FILE`; supply it from a protected secret and mount it read-only:

```bash
-v "/path/to/gateway-ca.pem:/certs/gateway-ca.pem:ro" \
-e ADC_CA_CERT_FILE=/certs/gateway-ca.pem
```

For stronger supply-chain reproducibility, pin the image digest recorded by your artifact policy in addition to the release version.

## Define an Ownership Scope

`adc sync` can create, update, and delete resources in its command scope. A remote resource that is in scope but absent from the local files can be deleted. Do not let independent pipelines reconcile the same unpartitioned backend.

Use a label selector to limit the remote comparison to one team and environment. The examples exclude global rules and plugin metadata because the pipeline does not own them.

```bash
adc diff \
  -f gateway/adc.yaml \
  --exclude-resource-type global_rule \
  --exclude-resource-type plugin_metadata \
  --label-selector team=catalog,env=production
```

ADC applies the selector labels to local resources in memory. Use the same selector and resource filters for `validate`, `diff`, `sync`, exports, and scheduled drift checks. Keep each service and its routes under one owner.

For API7 Enterprise, also set the target gateway group with `ADC_GATEWAY_GROUP` or `--gateway-group`. If you omit it, ADC uses `default`. When teams share a group, [check IDs across selectors](./resource-ids.md#check-ids-across-label-selectors). A filtered create can overwrite another team's resource with the same ID.

By default, ADC adds `managed-by: adc` to supported local resources. This label does not restrict which remote resources ADC compares. See [Label Selector](./label-selector.md) for backend differences and how to preserve existing labels.

Label selectors leave global rules and plugin metadata unfiltered. If you include these types, `adc sync` can delete remote entries even when the corresponding section is absent from the file. Remove the exclusions only if the pipeline manages all entries of those types.

## Store Connection Settings Securely

Configure backend connection settings as protected CI/CD secrets instead of committing a `.env` file:

| Setting             | Apache APISIX | API7 Enterprise               |
| ------------------- | ------------- | ----------------------------- |
| `ADC_BACKEND`       | `apisix`      | `api7ee`                      |
| `ADC_SERVER`        | Admin API URL | API7 Enterprise Admin API URL |
| `ADC_TOKEN`         | Admin API key | Dashboard API token           |
| `ADC_GATEWAY_GROUP` | Not used      | Target gateway group          |

Use a trusted CA certificate with `ADC_CA_CERT_FILE` when the endpoint uses a private certificate authority. Store a client certificate and key in `ADC_TLS_CLIENT_CERT_FILE` and `ADC_TLS_CLIENT_KEY_FILE` if the endpoint requires mutual TLS. Do not use `ADC_TLS_SKIP_VERIFY` in a production pipeline.

Do not expose write-capable credentials to workflows triggered from untrusted forks. Run local lint checks without secrets for every pull request, and restrict backend validation, planning, and deployment jobs to trusted code and protected environments.

## Check Pull Requests

Run `lint` for every proposed change. It verifies ADC syntax and schema rules without connecting to a backend:

```bash
adc lint -f gateway/adc.yaml
```

For trusted pull requests, also produce a diff against a non-production backend. Run `validate` first when the backend supports it:

```bash
adc validate \
  -f gateway/adc.yaml \
  --exclude-resource-type global_rule \
  --exclude-resource-type plugin_metadata \
  --label-selector team=catalog,env=staging

adc diff \
  -f gateway/adc.yaml \
  --exclude-resource-type global_rule \
  --exclude-resource-type plugin_metadata \
  --label-selector team=catalog,env=staging
```

`validate` asks the backend to check the proposed resources without applying them. It requires API7 Enterprise 3.9.10 or later, or Apache APISIX 3.17 or later. For earlier releases of the etcd-backed APISIX Admin API, skip `validate`. `diff` prints a summary and writes the complete machine-readable plan to `diff.yaml`. Upload `diff.yaml` as a CI artifact so reviewers can inspect creates, updates, and deletions.

`diff.yaml` is the complete plan, not a summary. Its `oldValue` and `newValue` fields carry the full resource bodies, which can include consumer keys and other secrets in plugin configuration. Treat it as sensitive: publish it only as a protected artifact that is readable by the people who may approve deployments, give it a short retention period, or redact secret-bearing fields before publishing. The same rule applies to every other `diff.yaml` upload in this guide.

ADC has no apply-plan command. Reviewers inspect `diff.yaml`; they do not apply that file. `adc diff` also exits successfully when it finds differences. If a policy requires the job to fail on drift, inspect `diff.yaml` explicitly as shown in [Detect Drift](#detect-drift).

## Plan and Deploy a Change

Keep planning and deployment as separate jobs. The plan job publishes `diff.yaml`. Include `validate` in that job when the backend supports it. The deployment job should require environment approval, recalculate the diff against the latest backend state, and then synchronize the reviewed configuration.

Use the same ADC version, files, backend, gateway group, resource filters, and label selector in both jobs. If any of these inputs differ, the approved plan does not describe the deployment scope.

### Plan

Omit `validate` when the backend does not implement it.

```bash
adc validate \
  -f gateway/adc.yaml \
  --exclude-resource-type global_rule \
  --exclude-resource-type plugin_metadata \
  --label-selector team=catalog,env=production

adc diff \
  -f gateway/adc.yaml \
  --exclude-resource-type global_rule \
  --exclude-resource-type plugin_metadata \
  --label-selector team=catalog,env=production
```

Review `diff.yaml`, paying particular attention to unexpected deletions and the target IDs of proposed creates. A large or unexpected deletion usually means that a file, selector, gateway group, or resource filter does not match the intended ownership scope.

### Deploy

After approval, recalculate the plan from the reviewed files.

```bash
adc validate \
  -f gateway/adc.yaml \
  --exclude-resource-type global_rule \
  --exclude-resource-type plugin_metadata \
  --label-selector team=catalog,env=production

adc diff \
  -f gateway/adc.yaml \
  --exclude-resource-type global_rule \
  --exclude-resource-type plugin_metadata \
  --label-selector team=catalog,env=production
```

Compare the new `diff.yaml` with the approved artifact. If the changes differ, stop and review the new plan. When the changes match, deploy with the same options.

```bash
adc sync \
  -f gateway/adc.yaml \
  --exclude-resource-type global_rule \
  --exclude-resource-type plugin_metadata \
  --label-selector team=catalog,env=production
```

Serialize deployments that target the same ownership scope. For example, a GitHub Actions deployment workflow can use:

```yaml
concurrency:
  group: adc-production-catalog
  cancel-in-progress: false
```

Do not cancel a deployment after `adc sync` has started. ADC sends resource operations through the Admin API and does not apply the entire plan as one atomic transaction. Concurrent requests can succeed before a later request fails. If a runner or request fails partway through, preserve the logs, correct the failure, and run the same desired configuration again to converge the backend.

Use `--request-concurrent` to reduce request concurrency when the Admin API is rate limited. It changes request parallelism, not the ownership or deletion scope.

## Verify a Deployment

Run the same diff immediately after synchronization:

```bash
adc diff \
  -f gateway/adc.yaml \
  --exclude-resource-type global_rule \
  --exclude-resource-type plugin_metadata \
  --label-selector team=catalog,env=production
```

For configuration that round-trips without backend normalization, `diff.yaml` should contain an empty list:

```yaml
[]
```

If the same diff remains after a successful sync, inspect whether the backend populated defaults or normalized an equivalent configuration form. Align the source file with a stable ADC representation when possible, and test the result again. Do not enable a failing drift job, and do not suppress repeated events blindly: a persistent diff can also indicate a failed operation or real drift. Some Apache APISIX versions fill defaults such as route `priority` and upstream `hash_on`; see [Apache APISIX backend notes](../../crates/adc-backend-apisix/README.md). Test the exact APISIX version your pipeline uses before treating an empty `diff.yaml` as the expected post-sync result.

Then run application-level smoke tests through the gateway. ADC verifies and reconciles gateway configuration, but it does not prove that upstream applications, DNS, certificates, or external dependencies behave as expected.

## Detect Drift

After confirming that the desired configuration produces a stable empty diff, run a scheduled `diff` with the same target and ownership settings as the deployment job. The following check fails when `adc diff` itself fails, or when `diff.yaml` contains one or more events. It removes any stale `diff.yaml` first, so a failed run on a reused runner cannot pass on an old result:

```bash
set -euo pipefail
rm -f diff.yaml

adc diff \
  -f gateway/adc.yaml \
  --exclude-resource-type global_rule \
  --exclude-resource-type plugin_metadata \
  --label-selector team=catalog,env=production

test -f diff.yaml
if [ "$(tr -d '[:space:]' < diff.yaml)" != "[]" ]; then
  echo "Gateway configuration drift detected. Review diff.yaml."
  exit 1
fi
```

Upload `diff.yaml` as a protected artifact even when the job fails, without relaxing the access and retention rules above. Investigate whether the difference came from an intentional emergency change, another automation system, an incorrect ownership scope, or a failed deployment. Do not automatically overwrite unexplained production drift before reviewing it.

## Roll Back

Gateway configuration should be rolled back from the same version-controlled source of truth:

1. Revert the configuration commit or select a previously approved revision.
2. Run `lint` and `diff` against the target backend. Run `validate` when the backend supports it.
3. Review the rollback plan for destructive changes.
4. Run `sync` with the same ownership scope used for deployment.
5. Run `adc diff` again with the same scope. Confirm that `diff.yaml` contains `[]` or only the normalization differences you observed after a previous successful sync (see [Verify a Deployment](#verify-a-deployment)). Investigate any other difference as a failed operation or real drift. Then repeat the application smoke tests.

Keep exported backups when you adopt existing resources or when your operational policy requires an independent recovery artifact:

```bash
adc dump \
  --with-id \
  --exclude-resource-type global_rule \
  --exclude-resource-type plugin_metadata \
  --label-selector team=catalog,env=production \
  -o gateway-backup.yaml
```

Store the backup in an access-controlled location and set a retention period. When restoring it, keep the same exclusions. Removing a section from a file without excluding the resource type can cause ADC to delete the remote entries.

## Map the Model onto Your CI System

Provider YAML differs, but the job boundaries should not:

- Every pull request: `lint` only, with no Admin API credentials.
- Trusted code only: `diff` against a non-production backend (and `validate` when supported), then upload `diff.yaml` as a protected artifact.
- Protected production environment: recalculate the plan, review unexpected operations, then `sync`.
- One concurrency group per ownership scope for jobs that can call `sync`. Do not cancel an in-progress sync when a newer job is queued.
- Scheduled drift detection: `diff` only. Do not grant that job permission to `sync`.

## Related

- [Use ADC for Declarative Configuration](./workflow.md)
- [Resource IDs](./resource-ids.md)
- [Label Selector](./label-selector.md)
- [CLI Command Reference](../reference/cli.md)
