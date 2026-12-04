# e2e

Docker Compose stacks and fixtures that the `#[ignore]`d end to end tests of the backend crates run against. CI starts them in `.github/workflows/e2e.yaml`.

| Directory | Used by | Notes |
|---|---|---|
| `apisix` | `adc-backend-apisix`, `adc-cli` (`e2e_cli_apisix`) | Three APISIX instances (plain HTTP, mTLS, no stream proxy) on one etcd. `docker-compose.ci.yaml` is layered on top in CI so the admin ports are published on random host ports. |
| `apisix-standalone` | `adc-backend-apisix-standalone`, `adc-cli` | Three standalone APISIX instances. Every test restarts them itself, so no state survives between tests. |
| `api7` | `adc-backend-api7` | An API7 Enterprise dashboard and its database. `testdata/` holds the event fixtures the tests load and `certs/` the SSL fixtures. |

- The Rust tests locate these directories relative to the crate, for example `../../../e2e/apisix`, so moving a directory means updating the tests that read from it.
- The image tags come from environment variables (`BACKEND_APISIX_IMAGE`, `API7_DASHBOARD_IMAGE`, `API7_IMAGE_TAG`), so the compose files carry a default tag and CI overrides it per matrix entry.
- Instructions for running the API7 tests locally are in the [adc-backend-api7 README](../crates/adc-backend-api7/README.md#running-e2e-tests-locally). Each test file's module doc says how to bring up its stack.
