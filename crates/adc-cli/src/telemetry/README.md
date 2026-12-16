# Trace export

`adc` can export its tracing spans as OpenTelemetry traces, in all three modes: one-shot CLI commands, `adc ingress-server` and `adc controller`. Export is off unless the environment asks for it. The spans are the ones the code already creates, so there is nothing to configure per command.

This module is also the only place that assembles the global subscriber: `telemetry::init(mode)` is called once from `main`, builds the console layers of the mode, adds the exporter layer when requested, and returns a `Guard` that flushes the exporter.

## Turning export on

| Variable | Effect |
|---|---|
| `OTEL_EXPORTER_OTLP_TRACES_ENDPOINT`, `OTEL_EXPORTER_OTLP_ENDPOINT` | Where traces go. The traces variable wins when both are set. An `http` or `https` URL is handed to the SDK, which exports OTLP over HTTP with protobuf and reads headers, timeout and the other `OTEL_EXPORTER_OTLP_*` settings itself. |
| `file:///absolute/path` as that endpoint | Append OTLP JSON Lines to the file, one batch per line, instead of using the SDK exporter. A local debugging aid, send traces to a collector for anything else. |
| `OTEL_SERVICE_NAME` | `service.name` of the resource, `adc` when unset. |
| `OTEL_SDK_DISABLED=true` | Turns export off. |

The `file://` scheme is an `adc` extension, not part of the OpenTelemetry specification. `config.rs` looks at the endpoint before the SDK does, so the SDK's HTTP exporter is never built for a file endpoint, and no `/v1/traces` is appended to the path. Only an absolute path is accepted: a host part (`file://host/x`), a relative path and the bare root turn export off. One endpoint means one destination, so a file and a collector cannot be used at once. Other OpenTelemetry programs that inherit the same variable will not understand a `file://` URL, so set it on the `adc` command only.

The file is created with mode `0600` because debug level spans carry request bodies. An exporter that cannot be built, for example an unwritable path, is skipped without any output, because nothing the exporter does may change what the console prints or the exit code. The resource carries `adc.mode` (`cli`, `ingress-server` or `controller`) and `service.version`.

## What one trace is

Every trace starts at a task root span named `adc <task>`, created from `ADC_TASK_SPAN_NAME` in `adc-sdk`. Everything the task does hangs under it: the dump, the diff, each `sync_event` and each `http_request`.

| Mode | A root span covers | How many |
|---|---|---|
| CLI | The whole command (`ping`, `dump`, `diff`, `sync`, `lint`, `validate`, `convert`, `controller crd`) | One per process |
| `adc ingress-server` | One `PUT /sync` or `PUT /validate` request | One per request |
| `adc controller` | One push to one gateway, attributes `adc.backend.namespace`, `adc.backend.name` and `adc.reason` | One per push |

A controller loop is woken by a watch event, a periodic resync, a retry or a lease change, and then every backend group is examined. Only a group that really calls the gateway gets a root span, so a wake that finds nothing to push produces no trace, and one wake that pushes to two gateways produces two. `adc.reason` says what woke the pass.

Spans that are not under a root are never exported, such as the version check of a backend while the controller resolves its targets. Spans of the progress display (`adc_stage`, `adc_info`) and everything whose target starts with `opentelemetry` are never exported either.

The exported spans carry these fields:

- `sync_event`: `resource_type`, `resource_name`, `event_type`, `cascaded_by` for a child removed with its parent, and `otel.status_code` (`OK` or `ERROR`) with `otel.status_description` for a failure. The console renderers read the same fields, so a change to them must keep `sync_slots`, `sync_report` and `sync_debug` rendering the same text.
- `http_request`: the OpenTelemetry HTTP client attributes such as `http.request.method`, `url.full` with credentials redacted, `http.response.status_code` and `error.type`. At debug level it also carries the request and response headers, with credential headers masked, and the request and response bodies.

## Filtering

The exporter has its own filter, so enabling export never changes the console output.

| Mode | Filter |
|---|---|
| CLI | `--verbose 0`: nothing, `RUST_LOG` cannot override it. `--verbose 1`: `warn` for dependencies and `info` for every crate of this workspace. `--verbose 2` and above: `debug` for the workspace crates. `RUST_LOG` replaces this rule above `--verbose 0`, an invalid value falls back to it. |
| `adc ingress-server` | `ADC_INGRESS_LOG_LEVEL`, the same value the console uses |
| `adc controller` | `RUST_LOG`, `info` by default, the same value the console uses |

Bodies are exported exactly as the level allows. At debug level they are not redacted, so a debug trace can contain any secret that travels in a gateway request or response, such as plugin configuration or consumer credentials. The operator who enables debug export owns that decision.

## Pitfalls

- **The console must not change.** The task root span and the `opentelemetry*` targets are excluded from every console layer, otherwise the text and JSON formatters would prefix each line with the root span. Each mode has a test that runs the same events with and without a root span and compares the console output byte for byte.
- **Flush before exit.** `main` calls `Guard::shutdown` before the error paths that call `process::exit`, which skips destructors. Shutdown waits at most five seconds and ignores failures.
- **Spans must be inherited.** A task spawned with `tokio::spawn` does not inherit the current span. Spawn with `.instrument(Span::current())`, or its spans fall out of the trace. `concurrent_map` and friends poll their futures inside the caller's task and need nothing.
- **Tests that look at spans need a global subscriber.** A callsite first reached by a test thread without any subscriber is cached as disabled for the whole process, so a span asserted on by a parallel test thread can vanish. The adc-cli tests call `telemetry::testing::ensure_global_default`, the adc-controller tests call `testing::ensure_global_subscriber`.
- **One-span traces.** Without the root rule every stray span would become a trace of its own. A new span that should be exported must be created inside a root span.
