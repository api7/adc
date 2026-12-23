# Trace export

`adc` can export its tracing spans as OpenTelemetry traces, in all three modes: one-shot CLI commands, `adc ingress-server` and `adc controller`. Export is off unless the environment asks for it. The spans are the ones the code already creates, so there is nothing to configure per command.

This module is also the only place that assembles the global subscriber: `telemetry::init(mode)` is called once from `main`, builds the console layers of the mode, adds the exporter layer when requested, and returns a `Guard` that flushes the exporter.

> **Warning: debug level traces contain secrets.** With `--verbose 2`, a `RUST_LOG` that enables debug, or `ADC_INGRESS_LOG_LEVEL=debug`, every gateway request and response body and header list, and the whole configuration event of each synced resource, are exported as they are, without redaction. That includes plugin configuration, consumer credentials and keys. Only the headers `Authorization`, `Cookie` and `Set-Cookie` and the `X-API-KEY` of the gateway client are masked. ADC does not redact or filter this data, so keeping it from leaking is the responsibility of the user. Before turning debug export on, make sure the collector, its storage and everyone who can read the traces are trusted with these secrets, or keep debug off. Never leave debug export on in a shared or production setup. A trace file that ADC creates for a `file://` endpoint is readable by its owner only, but it still holds the same data, and ADC never changes the permissions of a file that already exists.

## Turning export on

| Variable | Effect |
|---|---|
| `OTEL_EXPORTER_OTLP_TRACES_ENDPOINT`, `OTEL_EXPORTER_OTLP_ENDPOINT` | Where traces go. The traces variable wins when both are set. An `http` or `https` URL is handed to the SDK, which exports OTLP over HTTP with protobuf and reads headers, timeout and the other `OTEL_EXPORTER_OTLP_*` settings itself. |
| `file:///absolute/path` as that endpoint | Append OTLP JSON Lines to the file, one batch per line, instead of using the SDK exporter. A local debugging aid, send traces to a collector for anything else. |
| `OTEL_SERVICE_NAME` | `service.name` of the resource. `OTEL_RESOURCE_ATTRIBUTES` with a `service.name` works too, `adc` when neither is set. |
| `OTEL_SDK_DISABLED=true` | Turns export off. |

The `file://` scheme is an `adc` extension, not part of the OpenTelemetry specification. `config.rs` looks at the endpoint before the SDK does, so the SDK's HTTP exporter is never built for a file endpoint, and no `/v1/traces` is appended to the path. Only an absolute path is accepted: a host part (`file://host/x`), a relative path and the bare root turn export off. One endpoint means one destination, so a file and a collector cannot be used at once. Other OpenTelemetry programs that inherit the same variable will not understand a `file://` URL, so set it on the `adc` command only.

A file created by ADC has mode `0600` because debug level spans carry request bodies. An existing file is appended to as it is and keeps its permissions, so whether others can read it is up to the user. An exporter that cannot be built, for example an unwritable path, is skipped without any output, because nothing the exporter does may change what the console prints or the exit code. The resource carries `adc.mode` (`cli`, `ingress-server` or `controller`) and `service.version`.

## What one trace is

Every trace starts at a task root span named `adc <task>`, created from `ADC_TASK_SPAN_NAME` in `adc-sdk`. Everything the task does hangs under it. A task that loads, fetches, compares and pushes configuration has one phase span per step, and the `sync_event` and `http_request` spans hang under the phase that makes them:

```
adc sync
  adc load                 read and merge the local files (CLI and server only)
  adc dump                 fetch the gateway configuration
    Fetch services         one group per resource type, see below
      http_request GET ...
    Fetch consumers
      http_request GET ...
      Fetch credentials of consumer "alice"
        http_request GET ...
    Resolve references     assembly in memory, no request
  adc diff                 compare local and remote
  adc sync                 push the events
    sync_event Create service "demo-svc"
      http_request PUT ...
```

In `adc sync` and `adc diff`, `adc load` and `adc dump` run at the same time, so their spans overlap and both end before `adc diff` starts. If `adc load` fails, the pending `adc dump` is cancelled and its requests end without a status. The console still reports the two steps one after the other.

The dump has no spans of its own beyond its groups, so a reader sees what each request is for without opening it. Each `Fetch <collection>` group holds the requests that read one resource type, and a read that depends on an earlier answer gets its own group under the group that made it necessary: the credentials of each consumer (APISIX 3.11.0 and later, and API7), or the upstreams and routes of each service (API7, titled `Fetch service "<name>"`). Groups of different resource types and different consumers run concurrently, so they overlap. `Resolve references` covers the work after the reads, such as nesting routes and upstreams under their service. The first request of a backend asks the gateway for its version, which makes a `Detect gateway version` group under whichever phase comes first (the dump in a CLI command, the push in the ingress server). The standalone backend has `Probe servers` and `Fetch configuration`. Group spans carry no attributes besides a failure status, and the console never shows them.

The controller has `adc dump`, `adc diff` and `adc sync` under each push, one set per round. A request span exists only when a layer wants debug spans, so `http_request` is exported at `--verbose 2` or `RUST_LOG=...debug` and is absent at the default `--verbose 1`.

| Mode | A root span covers | How many |
|---|---|---|
| CLI | The whole command (`ping`, `dump`, `diff`, `sync`, `lint`, `validate`, `convert`, `controller crd`) | One per process |
| `adc ingress-server` | One `PUT /sync` or `PUT /validate` request | One per request |
| `adc controller` | One push to one gateway, attributes `adc.backend.namespace`, `adc.backend.name` and `adc.reason` | One per push |

A controller loop is woken by a watch event, a periodic resync, a retry or a lease change, and then every backend group is examined. Only a group that really calls the gateway gets a root span, so a wake that finds nothing to push produces no trace, and one wake that pushes to two gateways produces two. `adc.reason` says what woke the pass.

Spans that are not under a root are never exported, such as the version check of a backend while the controller resolves its targets. Spans of the progress display (`adc_stage`, `adc_info`) and everything whose target starts with `opentelemetry` are never exported either. Phase spans (`adc_phase`, from `adc-backend-core`) exist for export only, so the console layers hide them like the root span.

## Span names and attributes

Spans follow the OpenTelemetry semantic conventions wherever one exists, and the attribute names come from the `opentelemetry-semantic-conventions` crate, not from strings typed by hand. Data the conventions do not define lives under the `adc.` prefix, so it cannot clash with another vendor's attributes.

| Span | Name | Kind | Attributes |
|---|---|---|---|
| Task root, CLI and controller | `adc <task>` | internal | `adc.task`, `adc.mode`, and for the controller `adc.backend.namespace`, `adc.backend.name`, `adc.reason` |
| Task root, ingress-server | `{method} {route}`, such as `PUT /sync` | server | `http.request.method`, `http.route`, `http.response.status_code`, `error.type` on a 5xx, plus `adc.task` and `adc.mode` |
| Phase | `adc <phase>` | internal | `adc.phase` |
| Fetch group | `Fetch <collection>`, `Fetch credentials of consumer "<name>"`, `Fetch service "<name>"`, `Resolve references`, `Detect gateway version`, `Probe servers` or `Fetch configuration` | internal | none |
| `sync_event` | `{event type} {resource type} "{resource name}"`, such as `Create route "orders-list"`, the same text the console prints | internal | `adc.resource.type`, `adc.resource.name`, `adc.event.type` (the planned type), `adc.event.applied_as` (what the request did, only when the backend can tell, and then the name uses it), `adc.cascaded_by` for a child removed with its parent |
| `http_request` | `{method}`, such as `PUT` | client | `http.request.method`, `url.full` with credentials redacted, `server.address`, `server.port`, `network.protocol.version`, `http.response.status_code`, `error.type`, plus the `adc.*` data below |

Status follows the conventions too. A root, phase or `sync_event` span that failed has status `ERROR` and a description. A `sync` phase whose push returned failed results is an error too, even when the push itself succeeded, which is how a push that does not stop at the first failure reports. An `http_request` is an error on a transport failure or a response of 400 or above, with `error.type` set to the status code or to a short failure class. A server request is an error only for a 5xx, a 4xx leaves the span unset, because the conventions say a client mistake is not a server failure. A command interrupted with Ctrl-C is marked failed as well.

At debug level `http_request` also carries `adc.http.request.headers`, `adc.http.request.body`, `adc.http.response.headers` and `adc.http.response.body`. The conventions describe headers as one attribute per header name (`http.request.header.<name>`), but a `tracing` span can only declare field names at compile time, so the header lists are single `adc.*` strings. Each `sync_event` also gets a span event `adc.event` at debug level whose `adc.event.value` is the whole sync event as JSON, meaning the old and new resource values. It is a span event in the `adc_backend_core::export_only` target, which no console layer shows, so it never reaches the terminal. The console renderers read the same `adc.*` and status fields, so a change to them must keep `sync_slots`, `sync_report` and `sync_debug` rendering the same text.

## Filtering

The exporter has its own filter, so enabling export never changes the console output.

| Mode | Filter |
|---|---|
| CLI | `--verbose 0`: nothing, `RUST_LOG` cannot override it, and no exporter is built. `--verbose 1`: `warn` for dependencies and `info` for every crate of this workspace. `--verbose 2` and above: `debug` for the workspace crates. `RUST_LOG` replaces this rule above `--verbose 0`, an invalid value falls back to it. |
| `adc ingress-server` | `ADC_INGRESS_LOG_LEVEL`, the same value the console uses |
| `adc controller` | `RUST_LOG`, `info` by default, the same value the console uses |

The task root span is always exported whatever the filter says. Without that, a `RUST_LOG` naming only some crates would leave every span without a root and the trace would be empty.

Bodies and event values are exported exactly as the level allows, see the warning at the top. The operator who enables debug export owns that decision.

## Pitfalls

- **The console must not change.** The task root span and the `opentelemetry*` targets are excluded from every console layer, otherwise the text and JSON formatters would prefix each line with the root span. Each mode has a test that runs the same events with and without a root span and compares the console output byte for byte.
- **Flush before exit.** `main` calls `Guard::shutdown` before the error paths that call `process::exit`, which skips destructors. Shutdown waits at most five seconds and ignores failures. A one-shot command catches Ctrl-C, closes its root span as failed, flushes and exits with 130, the code a shell reports for SIGINT, so a hung command still leaves its trace.
- **Exporter noise on the console.** The exporter's HTTP client logs through `log`, which is bridged into tracing. At `RUST_LOG=debug` its connection lines (`reqwest`, `hyper`) can show on the console next to the gateway client's own. They are not exported, because they have no root span. Narrow `RUST_LOG`, for example `RUST_LOG=warn,adc=debug`, if they are in the way.
- **Spans must be inherited.** A task spawned with `tokio::spawn` does not inherit the current span. Spawn with `.instrument(Span::current())`, or its spans fall out of the trace. `concurrent_map` and friends poll their futures inside the caller's task and need nothing.
- **Tests that look at spans need a global subscriber.** A callsite first reached by a test thread without any subscriber is cached as disabled for the whole process, so a span asserted on by a parallel test thread can vanish. The adc-cli tests call `telemetry::testing::ensure_global_default`, the adc-controller tests call `testing::ensure_global_subscriber`.
- **One-span traces.** Without the root rule every stray span would become a trace of its own. A new span that should be exported must be created inside a root span.
