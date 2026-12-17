# Debug with OpenTelemetry Traces

ADC can export what it does as OpenTelemetry traces. A trace shows the steps one command, one ingress server request or one controller push went through, how long each step took, which gateway requests ADC made, and which step failed. Use it when a sync is slow, when you need to know exactly what ADC sent to the gateway, or when a CI run fails and the console output does not say enough.

Export is off unless you set an endpoint. Turning it on never changes what the console prints or the exit code.

> **Debug traces contain secrets.** With `--verbose 2`, a debug `RUST_LOG` or `ADC_INGRESS_LOG_LEVEL=debug`, the traces carry every gateway request and response body and the whole configuration of each synced resource, including plugin configuration and credentials. ADC does not redact or filter this data, so keeping it from leaking is your responsibility. See [Protect secrets](#protect-secrets) before you turn debug export on.

## Look at a Trace in Jaeger

Start Jaeger, which accepts OTLP over HTTP on port 4318 and shows traces on port 16686. The ports are bound to the loopback address, because Docker publishes a port on every network interface otherwise, and anyone who can reach the page can read the traces:

```bash
docker run --rm --name jaeger -p 127.0.0.1:16686:16686 -p 127.0.0.1:4318:4318 jaegertracing/jaeger:latest
```

After [configuring the backend](./workflow.md#configure-the-backend), run a command with the endpoint set. `adc diff` only reads the gateway, so it is safe to try on any backend:

```bash
export OTEL_EXPORTER_OTLP_ENDPOINT=http://localhost:4318
adc diff -f adc.yaml --verbose 2
```

`adc sync` makes the same trace with the changes it pushes as well. It deletes the resources on the backend that the files do not describe, so run it against an isolated test environment, or only after you have reviewed the output of `adc diff`.

Open `http://localhost:16686`, choose the service `adc` and select **Find Traces**. Each command is one trace. The command exports its spans when it finishes, and waits at most five seconds for the collector to accept them.

Any collector that accepts OTLP over HTTP with protobuf works the same way. ADC does not export over gRPC, so use the HTTP port of your collector (4318 by default), not 4317. The SDK reads `OTEL_EXPORTER_OTLP_HEADERS`, `OTEL_EXPORTER_OTLP_TIMEOUT` and the other `OTEL_EXPORTER_OTLP_*` variables itself, which is how you send traces to a collector that needs a token. Set `OTEL_SERVICE_NAME` to change the service name from `adc`, for example to tell CI runs from local ones.

## Read a Trace

A trace has a root span for the whole task, one span per step, and the work of each step underneath:

```text
adc sync                                      the whole command
  adc load                                    read and merge the local files
  adc dump                                    read the gateway configuration
    Detect gateway version
      GET
    Fetch services
      GET
    Fetch consumers
      GET
      Fetch credentials of consumer "alice"
        GET
    Resolve references
  adc diff                                    compare local and remote
  adc sync                                    push the changes
    Create route "orders-list"
      PUT
```

- **Steps.** `adc load` and `adc dump` run at the same time in `adc sync` and `adc diff`, so their bars overlap in the timeline and both end before `adc diff` starts.
- **Fetch groups.** `adc dump` has one `Fetch <collection>` group for each resource type it reads, so you can see what each request is for and how long each type took. A read that depends on an earlier answer sits in its own group inside the group that needed it, such as the credentials of each consumer. `Resolve references` is the work after the reads, such as nesting routes under their service, and makes no request.
- **Sync events.** Each change that `adc sync` pushes is a span named like the console line, such as `Create route "orders-list"`. The requests it made are underneath. A resource removed together with its parent, such as the credentials of a deleted consumer, appears as its own event with no request.
- **Requests.** Each gateway request is a span named by its method, `GET` or `PUT`. Its attributes hold the URL, the response status and, in debug mode, the headers and bodies.

A span that failed is marked as an error with a description. A failed sync marks the request that was rejected, the event it belongs to, the `adc sync` step and the root, so you can follow the red spans down to the cause. A `404` on the credentials of a consumer that has none is also marked, because the OpenTelemetry HTTP conventions count any status of 400 or above as an error. It is a normal answer, not a failure.

[Trace export](../../crates/adc-cli/src/telemetry/README.md) lists every span name and attribute.

## Answer Common Questions

**Where did the time go?** Compare the length of the steps. A long `adc dump` points at the gateway: open its groups to see which resource type is slow, or whether one consumer's credentials request is the outlier. A long `adc sync` step with many events means many changes: the requests of one event run one after another, and events run in parallel up to `--request-concurrent`.

**Which request failed, and why?** Follow the error spans down to the request. Its `http.response.status_code` and `url.full` say what the gateway answered and where. With `--verbose 2` it also has `adc.http.response.body`, which carries the gateway's own error message, for example `unknown plugin [no-such-plugin]`. The event above it names the resource.

**What exactly does ADC send?** With `--verbose 2`, a request span has `adc.http.request.body`. Each sync event also has a span event `adc.event` whose `adc.event.value` is the change as JSON: the new value for a create, the old and new values for an update.

**What did the dump read?** The requests under `adc dump` have `adc.resource.collection` and `url.full`, for example `services` and `http://gateway:9180/apisix/admin/services?page=1`.

**What is the ingress server or the controller doing?** Set the same `OTEL_*` variables on the process or the container. The ingress server makes one trace for each `PUT /sync` or `PUT /validate` request, and the controller makes one for each push to a gateway, with the attribute `adc.reason` saying what triggered it. A pass of the controller that finds nothing to push makes no trace. The level of detail follows `ADC_INGRESS_LOG_LEVEL` for the ingress server and `RUST_LOG` for the controller, because `--verbose` applies to commands only.

## Choose the Level of Detail

| Setting | What the trace has |
|---|---|
| `--verbose 0` | Nothing. No exporter is built, whatever the endpoint says. |
| `--verbose 1`, the default | The steps, the fetch groups and the sync events with their status. No gateway requests. |
| `--verbose 2` | Everything above, plus the gateway requests with their headers and bodies, and the `adc.event` of each sync event. |
| `RUST_LOG` | Replaces the rule above for any `--verbose` above 0. `RUST_LOG=warn,adc=debug` gives the debug detail of ADC only. |

The gateway requests are only recorded at debug level. If a trace has the steps and events but no `GET` or `PUT` spans, raise the detail.

## Save a Trace to a File

You do not need a collector to look at a trace. A `file://` endpoint with an absolute path appends the spans to that file as OTLP JSON, one batch per line:

```bash
OTEL_EXPORTER_OTLP_ENDPOINT=file://$PWD/trace.jsonl adc diff -f adc.yaml --verbose 2
```

The `file://` form is an ADC extension, so set it on the `adc` command only, not for the whole shell. A relative path or a host name in the URL turns export off. On Linux and macOS, ADC creates the file readable by its owner only. It does not set permissions on Windows, so a new file there gets the access rules of its folder: create it in a folder that only you can read and check its permissions. ADC appends to an existing file as it is, on every system, without changing its permissions.

You can view the file in the Jaeger UI without a collector. On the Search page, open the **Upload** tab and choose the file, and Jaeger lists the traces in it. Open one to see the same timeline as a trace sent to Jaeger. A file that several runs appended to shows one trace per run. The upload only lives in your browser, so a reload drops it and you upload the file again. This was checked with Jaeger 2.23.0, and other versions may differ.

With [`jq`](https://jqlang.org), you can answer the questions above from the file. List the slowest spans in milliseconds:

```bash
jq -r '.resourceSpans[].scopeSpans[].spans[]
  | [.name, (((.endTimeUnixNano|tonumber) - (.startTimeUnixNano|tonumber)) / 1e6 | floor)]
  | @tsv' trace.jsonl | sort -t$'\t' -k2 -nr | head
```

List the spans that failed, with their description:

```bash
jq -r '.resourceSpans[].scopeSpans[].spans[]
  | select(.status.code == 2) | [.name, .status.message] | @tsv' trace.jsonl
```

Print the gateway's answer to the requests it rejected:

```bash
jq -r '.resourceSpans[].scopeSpans[].spans[]
  | select(.name == "PUT" and .status.code == 2)
  | .attributes[] | select(.key == "adc.http.response.body") | .value.stringValue' trace.jsonl
```

Print the change behind one sync event:

```bash
jq -r '.resourceSpans[].scopeSpans[].spans[]
  | select(.name | startswith("Create route"))
  | .events[]? | select(.name == "adc.event")
  | .attributes[] | select(.key == "adc.event.value") | .value.stringValue' trace.jsonl
```

## Protect Secrets

A trace made at debug level holds the same data as the requests: plugin configuration, consumer credentials and keys, certificates and private keys. ADC masks only the headers `Authorization`, `Cookie` and `Set-Cookie`, and the `X-API-KEY` it sends to the gateway. Everything else is exported as it is.

You are responsible for keeping this data from leaking. Before you turn debug export on:

- Send the traces only to a collector, storage and viewers that you trust with these secrets.
- Do not leave debug export on in a shared or production setup, and do not set it in a CI job whose traces other people can read.
- Treat a trace file like the configuration it was made from. Delete it when you are done.

At the default `--verbose 1`, with no debug `RUST_LOG` or `ADC_INGRESS_LOG_LEVEL=debug` set, the trace has no bodies and no event values, so it carries resource names and timings but no configuration. A debug `RUST_LOG` overrides `--verbose 1`, so check the environment of the process before you rely on this.

## Troubleshoot Missing Traces

ADC never reports an exporter problem on the console, because export must not change what the console prints. When no trace shows up, check the cause in this order:

1. **The endpoint.** `OTEL_EXPORTER_OTLP_ENDPOINT` or `OTEL_EXPORTER_OTLP_TRACES_ENDPOINT` must be set, and be an `http` or `https` URL or an absolute `file://` path. If both are set, the traces variable wins. `OTEL_SDK_DISABLED=true` turns export off.
2. **The verbosity.** `--verbose 0` exports nothing.
3. **The collector.** Point the endpoint at a file, as above. If the file has the spans and the collector does not show them, the problem is the connection: the port (4318 for HTTP, not 4317), the address that is reachable from where ADC runs, or the headers the collector expects.
4. **The service name.** The trace is under the service `OTEL_SERVICE_NAME`, which is `adc` when unset, so a search for another service name finds nothing.
5. **Long running processes.** The ingress server and the controller export in batches while they run, and the controller makes a trace only for a pass that pushes something.
