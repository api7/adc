# API7 Enterprise Backend for ADC

## Supported Features

| Features      | Supported |
| ------------- | --------- |
| Dump to ADC   | ✅         |
| Sync from ADC | ✅         |

## Supported Versions

| Versions | Supported                                                                                       |
| -------- | ----------------------------------------------------------------------------------------------- |
| 3.5.x    | ⚠️ Deprecated ([dropped from 0.33.0, no longer tested](https://github.com/api7/adc/issues/676)) |
| 3.6.x    | ⚠️ Deprecated ([dropped from 0.33.0, no longer tested](https://github.com/api7/adc/issues/676)) |
| 3.7.x    | ⚠️ Deprecated ([dropped from 0.33.0, no longer tested](https://github.com/api7/adc/issues/676)) |
| 3.8.25   | ✅                                                                                               |
| 3.9.25   | ✅                                                                                               |
| 3.10.11  | ✅                                                                                               |

## Cascaded deletes

Deleting a service removes its routes, stream routes and upstreams, and deleting a consumer removes its credentials. When a sync deletes both a parent and one of these children, the backend sends only the parent delete. Once it succeeds, each child is reported to the sync progress as completed, but none appears in the sync results. If the parent delete fails, the children are not reported at all. Child deletes whose parent is kept are still sent.

As a consequence, the sync results can be shorter than the event list, so do not count applied events from them.

## Running E2E tests locally

The E2E tests are `#[ignore]`d and run against a live dashboard started from [`e2e/api7`](../../e2e/api7/docker-compose.yaml) with `docker compose up -d`.

Export `API7_ADMIN_INITIAL_PASSWORD` before starting the dashboard. For a development image, generate a strong initial password with `export API7_ADMIN_INITIAL_PASSWORD="Aa1!$(openssl rand -hex 24)"`. For the older releases pinned in the E2E matrix, use the image's factory login password.

The tests bootstrap their own token, so also generate `export BACKEND_API7_ROTATED_ADMIN_PASSWORD="Aa1!$(openssl rand -hex 24)"` once per dashboard instance. Keep it in the same environment for subsequent test processes so they can sign in after the initial password is rotated.

Run the bootstrap test first, then the suite:

```bash
cargo test -p adc-backend-api7 --test e2e_init -- --ignored
cargo test -p adc-backend-api7 -- --ignored --test-threads=1
```
