//! Black-box coverage of the backend subcommands (`ping`, `dump`, `diff`,
//! `sync`, `validate`) against a live APISIX, driven through the real `adc`
//! binary. The backend crates cover the backends themselves. This file
//! covers what only the command line layer does: flag and environment
//! handling, the exit code, the printed summary, and the files it writes.
//!
//! Bring up the gateway with `docker compose up -d` in `e2e/apisix`, then
//! run `cargo test -p adc-cli --test e2e_cli_apisix -- --ignored --test-threads=1`.
//! The server comes from `BACKEND_APISIX_SERVER` (default
//! `http://localhost:19180`) and the APISIX version from
//! `BACKEND_APISIX_VERSION`.
//!
//! Every test scopes its resources with its own `--label-selector`, so it
//! only ever reads, writes and deletes what it created.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const TOKEN: &str = "edd1c9f034335f136f87ad84b625c8f1";

fn server() -> String {
    std::env::var("BACKEND_APISIX_SERVER").unwrap_or_else(|_| "http://localhost:19180".to_string())
}

fn apisix_version() -> semver::Version {
    match std::env::var("BACKEND_APISIX_VERSION") {
        Ok(v) => semver::Version::parse(&v)
            .unwrap_or_else(|e| panic!("BACKEND_APISIX_VERSION={v:?} is not a valid semver: {e}")),
        Err(_) => semver::Version::new(999, 999, 999),
    }
}

/// A fresh scratch directory, removed when the value drops. The process id
/// keeps concurrent `cargo test` runs apart.
struct Scratch(PathBuf);

impl std::ops::Deref for Scratch {
    type Target = Path;

    fn deref(&self) -> &Path {
        &self.0
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn scratch_dir(name: &str) -> Scratch {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("e2e_cli_apisix_{}_{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    Scratch(dir)
}

/// Runs `adc <subcommand> <args>` against the live gateway, with the server
/// and token passed through the environment the way a deployment would. Any
/// `ADC_*` variable of the developer is dropped first.
fn adc(dir: &Path, subcommand: &str, args: &[&str]) -> Output {
    adc_with_env(dir, subcommand, args, &[])
}

fn adc_with_env(dir: &Path, subcommand: &str, args: &[&str], env: &[(&str, &str)]) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_adc"));
    for (key, _) in std::env::vars() {
        if key.starts_with("ADC_") || key.starts_with("OTEL_") || key == "RUST_LOG" {
            command.env_remove(key);
        }
    }
    command
        .arg(subcommand)
        .args(args)
        .current_dir(dir)
        .env("ADC_SERVER", server())
        .env("ADC_TOKEN", TOKEN)
        .envs(env.iter().copied());
    command.output().expect("failed to run the adc binary")
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn config(service: &str) -> String {
    format!(
        r#"services:
  - name: {service}
    upstream:
      scheme: http
      nodes:
        - host: 127.0.0.1
          port: 8080
          weight: 100
    routes:
      - name: {service}-route
        uris:
          - /{service}
"#
    )
}

fn write_file(dir: &Path, name: &str, content: &str) -> String {
    let path = dir.join(name);
    std::fs::write(&path, content).unwrap();
    path.to_str().unwrap().to_string()
}

/// Names of the services in a file written by `dump`.
fn dumped_service_names(path: &Path) -> Vec<String> {
    let value: serde_json::Value = adc_sdk::yaml::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    value
        .get("services")
        .and_then(|services| services.as_array())
        .map(|services| {
            services
                .iter()
                .filter_map(|s| s.get("name").and_then(|n| n.as_str()).map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

/// Removes everything carrying `label`, so a failed test does not leave
/// state behind for the next run.
fn cleanup(dir: &Path, label: &str) {
    let empty = write_file(dir, "empty.yaml", "services: []\n");
    adc(dir, "sync", &["-f", &empty, "--label-selector", label]);
}

#[test]
#[ignore]
fn ping_succeeds() {
    let dir = scratch_dir("ping");

    let output = adc(&dir, "ping", &[]);

    assert!(output.status.success(), "{}", stderr(&output));
    assert!(
        stdout(&output).contains("Connected to the \"apisix\" backend successfully!"),
        "{}",
        stdout(&output)
    );
}

#[test]
#[ignore]
fn ping_fails_with_a_wrong_token() {
    let dir = scratch_dir("ping_wrong_token");

    let output = adc(&dir, "ping", &["--token", "not-the-admin-key"]);

    assert_eq!(output.status.code(), Some(1));
    assert!(stderr(&output).contains("authentication failed"), "{}", stderr(&output));
}

#[test]
#[ignore]
fn sync_dump_and_diff_round_trip() {
    let dir = scratch_dir("round_trip");
    let label = "adc-cli-e2e=round-trip";
    cleanup(&dir, label);
    let file = write_file(&dir, "adc.yaml", &config("cli-e2e-round-trip"));

    let sync = adc(&dir, "sync", &["-f", &file, "--label-selector", label]);
    assert!(sync.status.success(), "{}{}", stdout(&sync), stderr(&sync));

    let dump_path = dir.join("dump.yaml");
    let dump = adc(
        &dir,
        "dump",
        &["-o", dump_path.to_str().unwrap(), "--label-selector", label],
    );
    assert!(dump.status.success(), "{}", stderr(&dump));
    assert!(stdout(&dump).contains("successfully"), "{}", stdout(&dump));
    assert_eq!(dumped_service_names(&dump_path), vec!["cli-e2e-round-trip"]);

    // Once synced, nothing is left to create or delete. Updates are not
    // asserted: the gateway fills in defaults the file does not carry.
    let diff = adc(&dir, "diff", &["-f", &file, "--label-selector", label]);
    assert!(diff.status.success(), "{}", stderr(&diff));
    let out = stdout(&diff);
    assert!(out.contains("0 will be created"), "{out}");
    assert!(out.contains("0 will be deleted"), "{out}");

    cleanup(&dir, label);
}

#[test]
#[ignore]
fn diff_is_clean_after_syncing_an_upstream_client_key() {
    let dir = scratch_dir("upstream_client_key");
    let label = "adc-cli-e2e=upstream-client-key";
    cleanup(&dir, label);
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../e2e/apisix");
    let tls = serde_json::json!({
        "client_cert": std::fs::read_to_string(fixtures.join("test-ssl.cer")).unwrap(),
        "client_key": std::fs::read_to_string(fixtures.join("test-ssl.key")).unwrap(),
    });
    let config = serde_json::json!({
        "services": [{
            "name": "cli-e2e-upstream-client-key",
            "upstream": {
                "scheme": "https",
                "nodes": [{ "host": "127.0.0.1", "port": 8443, "weight": 100 }],
                "tls": tls,
            },
        }],
    });
    let file = write_file(&dir, "adc.yaml", &config.to_string());

    let sync = adc(&dir, "sync", &["-f", &file, "--label-selector", label]);
    assert!(sync.status.success(), "{}{}", stdout(&sync), stderr(&sync));

    // The gateway returns the stored client_key encrypted, so it must not
    // count as a change. Other fields are not asserted: older gateways fill
    // in defaults the file does not carry.
    let diff = adc(&dir, "diff", &["-f", &file, "--label-selector", label]);
    assert!(diff.status.success(), "{}", stderr(&diff));
    let events: serde_json::Value =
        adc_sdk::yaml::from_str(&std::fs::read_to_string(dir.join("diff.yaml")).unwrap()).unwrap();
    let paths: Vec<&serde_json::Value> = events
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|event| event.get("diff").and_then(|d| d.as_array()))
        .flatten()
        .filter_map(|d| d.get("path"))
        .collect();
    assert!(
        !paths.iter().any(|p| p.as_array().is_some_and(|p| p.iter().any(|k| k == "client_key"))),
        "{paths:?}"
    );

    cleanup(&dir, label);
}

#[test]
#[ignore]
fn diff_reports_pending_changes_without_applying_them() {
    let dir = scratch_dir("diff_pending");
    let label = "adc-cli-e2e=diff-pending";
    cleanup(&dir, label);
    let file = write_file(&dir, "adc.yaml", &config("cli-e2e-diff-pending"));

    let diff = adc(&dir, "diff", &["-f", &file, "--label-selector", label]);

    assert!(diff.status.success(), "{}", stderr(&diff));
    let out = stdout(&diff);
    assert!(out.contains("create service: \"cli-e2e-diff-pending\""), "{out}");
    assert!(out.contains("2 will be created"), "{out}");
    assert!(dir.join("diff.yaml").is_file(), "diff should write its detail file");

    let dump_path = dir.join("dump.yaml");
    adc(&dir, "dump", &["-o", dump_path.to_str().unwrap(), "--label-selector", label]);
    assert!(dumped_service_names(&dump_path).is_empty(), "diff must not change the gateway");
}

#[test]
#[ignore]
fn sync_deletes_resources_that_left_the_file() {
    let dir = scratch_dir("sync_delete");
    let label = "adc-cli-e2e=sync-delete";
    cleanup(&dir, label);
    let file = write_file(&dir, "adc.yaml", &config("cli-e2e-sync-delete"));
    assert!(adc(&dir, "sync", &["-f", &file, "--label-selector", label]).status.success());

    let empty = write_file(&dir, "empty.yaml", "services: []\n");
    let sync = adc(&dir, "sync", &["-f", &empty, "--label-selector", label]);
    assert!(sync.status.success(), "{}{}", stdout(&sync), stderr(&sync));

    let dump_path = dir.join("dump.yaml");
    adc(&dir, "dump", &["-o", dump_path.to_str().unwrap(), "--label-selector", label]);
    assert!(dumped_service_names(&dump_path).is_empty());
}

#[test]
#[ignore]
fn sync_counts_deletes_cascaded_by_their_parent_as_applied() {
    if apisix_version() < semver::Version::new(3, 11, 0) {
        eprintln!("skipping: consumer credentials require apisix >= 3.11.0");
        return;
    }

    let dir = scratch_dir("sync_cascade");
    let label = "adc-cli-e2e=sync-cascade";
    cleanup(&dir, label);
    let file = write_file(
        &dir,
        "adc.yaml",
        r#"consumers:
  - username: cli_e2e_cascade
    credentials:
      - name: cli-e2e-cascade-key
        type: key-auth
        config:
          key: cli-e2e-cascade-key
"#,
    );
    let created = adc(&dir, "sync", &["-f", &file, "--label-selector", label]);
    assert!(created.status.success(), "{}{}", stdout(&created), stderr(&created));

    let empty = write_file(&dir, "empty.yaml", "services: []\n");
    let sync = adc(&dir, "sync", &["-f", &empty, "--label-selector", label, "--verbose", "2"]);
    let output = format!("{}{}", stdout(&sync), stderr(&sync));

    assert!(sync.status.success(), "{output}");
    assert!(output.contains("Sync completed: 2 applied, 0 failed"), "{output}");
    assert!(
        output.contains("No request sent, cascaded by deletion of consumer \"cli_e2e_cascade\""),
        "{output}"
    );
}

/// The same file under another label selector: the resources synced under
/// the first one are outside the compared set, so the diff plans creates
/// with their IDs, and the gateway replaces them.
#[test]
#[ignore]
fn sync_reports_a_create_that_replaced_an_existing_resource_as_an_update() {
    let dir = scratch_dir("sync_replace");
    let first = "adc-cli-e2e=replace-first";
    let second = "adc-cli-e2e=replace-second";
    cleanup(&dir, first);
    cleanup(&dir, second);
    let file = write_file(&dir, "adc.yaml", &config("cli-e2e-replace"));

    let created = adc(&dir, "sync", &["-f", &file, "--label-selector", first, "--verbose", "2"]);
    let output = format!("{}{}", stdout(&created), stderr(&created));
    assert!(created.status.success(), "{output}");
    assert!(output.contains("Sync completed: 2 applied, 0 failed"), "{output}");
    assert!(output.contains("success   Create service \"cli-e2e-replace\""), "{output}");
    assert!(!output.contains("replaced an existing resource"), "{output}");

    let replaced = adc(&dir, "sync", &["-f", &file, "--label-selector", second, "--verbose", "2"]);
    let output = format!("{}{}", stdout(&replaced), stderr(&replaced));
    assert!(replaced.status.success(), "{output}");
    assert!(output.contains("Sync completed: 2 applied (2 creates applied as updates), 0 failed"), "{output}");
    assert!(output.contains("success   Update service \"cli-e2e-replace\""), "{output}");
    assert!(output.contains("success   Update route \"cli-e2e-replace-route\""), "{output}");
    assert!(output.contains("service \"cli-e2e-replace\" ("), "{output}");
    assert!(output.contains("): replaced an existing resource"), "{output}");
    assert_eq!(output.matches("Check label selector and resource-type filters for the replaced resources").count(), 1, "{output}");

    cleanup(&dir, second);
}

#[test]
#[ignore]
fn sync_leaves_resources_outside_the_label_selector_alone() {
    let dir = scratch_dir("sync_scope");
    let mine = "adc-cli-e2e=scope-mine";
    let other = "adc-cli-e2e=scope-other";
    cleanup(&dir, mine);
    cleanup(&dir, other);
    let other_file = write_file(&dir, "other.yaml", &config("cli-e2e-scope-other"));
    assert!(adc(&dir, "sync", &["-f", &other_file, "--label-selector", other]).status.success());

    let mine_file = write_file(&dir, "mine.yaml", &config("cli-e2e-scope-mine"));
    assert!(adc(&dir, "sync", &["-f", &mine_file, "--label-selector", mine]).status.success());

    let dump_path = dir.join("dump.yaml");
    adc(&dir, "dump", &["-o", dump_path.to_str().unwrap(), "--label-selector", other]);
    assert_eq!(dumped_service_names(&dump_path), vec!["cli-e2e-scope-other"]);

    cleanup(&dir, mine);
    cleanup(&dir, other);
}

#[test]
#[ignore]
fn dump_with_id_keeps_the_resource_ids() {
    let dir = scratch_dir("dump_ids");
    let label = "adc-cli-e2e=dump-ids";
    cleanup(&dir, label);
    let file = write_file(&dir, "adc.yaml", &config("cli-e2e-dump-ids"));
    assert!(adc(&dir, "sync", &["-f", &file, "--label-selector", label]).status.success());

    let plain = dir.join("plain.yaml");
    let with_id = dir.join("with-id.yaml");
    adc(&dir, "dump", &["-o", plain.to_str().unwrap(), "--label-selector", label]);
    adc(&dir, "dump", &["-o", with_id.to_str().unwrap(), "--with-id", "--label-selector", label]);

    let plain = std::fs::read_to_string(plain).unwrap();
    let with_id = std::fs::read_to_string(with_id).unwrap();
    assert!(!plain.contains("\nid:") && !plain.contains("  id:"), "{plain}");
    assert!(with_id.contains("id:"), "{with_id}");

    cleanup(&dir, label);
}

#[test]
#[ignore]
fn validate_accepts_a_valid_configuration() {
    if apisix_version() < semver::Version::new(3, 17, 0) {
        eprintln!("skipping: validate requires apisix >= 3.17.0");
        return;
    }
    let dir = scratch_dir("validate_ok");
    let file = write_file(&dir, "adc.yaml", &config("cli-e2e-validate-ok"));

    let output = adc(&dir, "validate", &["-f", &file]);

    assert!(output.status.success(), "{}{}", stdout(&output), stderr(&output));
    assert!(stdout(&output).contains("Configuration is valid."), "{}", stdout(&output));
}

#[test]
#[ignore]
fn validate_rejects_a_plugin_with_an_invalid_configuration() {
    if apisix_version() < semver::Version::new(3, 17, 0) {
        eprintln!("skipping: validate requires apisix >= 3.17.0");
        return;
    }
    let dir = scratch_dir("validate_bad");
    let bad = config("cli-e2e-validate-bad").replace(
        "    routes:\n",
        "    routes:\n      - name: bad-plugin\n        uris:\n          - /bad\n        plugins:\n          limit-count:\n            count: not-a-number\n",
    );
    let file = write_file(&dir, "adc.yaml", &bad);

    let output = adc(&dir, "validate", &["-f", &file]);

    assert_eq!(output.status.code(), Some(1), "{}{}", stdout(&output), stderr(&output));
    assert!(stderr(&output).contains("configuration validation failed"), "{}", stderr(&output));
}

/// Runs `sync` with trace export to a file and returns the exported spans.
fn traced_sync(dir: &Path, file: &str, label: &str) -> (Output, Vec<serde_json::Value>) {
    let trace = dir.join("trace.jsonl");
    let endpoint = format!("file://{}", trace.display());
    let output = adc_with_env(
        dir,
        "sync",
        &["-f", file, "--label-selector", label, "--verbose", "2"],
        &[("OTEL_EXPORTER_OTLP_ENDPOINT", &endpoint)],
    );
    let mut spans = Vec::new();
    for line in std::fs::read_to_string(&trace).unwrap_or_default().lines() {
        let batch: serde_json::Value = serde_json::from_str(line).unwrap();
        for resource in batch["resourceSpans"].as_array().unwrap() {
            for scope in resource["scopeSpans"].as_array().unwrap() {
                spans.extend(scope["spans"].as_array().unwrap().iter().cloned());
            }
        }
    }
    (output, spans)
}

fn span_name(span: &serde_json::Value) -> &str {
    span["name"].as_str().unwrap()
}

/// The children of `parent` named `name`.
fn children<'a>(spans: &'a [serde_json::Value], parent: &serde_json::Value, name: &str) -> Vec<&'a serde_json::Value> {
    spans
        .iter()
        .filter(|span| span_name(span) == name && span["parentSpanId"] == parent["spanId"])
        .collect()
}

/// The OTLP status code: 0 unset, 1 ok, 2 error.
fn status_code(span: &serde_json::Value) -> i64 {
    span["status"]["code"].as_i64().unwrap_or(0)
}

fn attribute<'a>(span: &'a serde_json::Value, key: &str) -> Option<&'a serde_json::Value> {
    span["attributes"].as_array()?.iter().find(|attribute| attribute["key"] == key).map(|attribute| &attribute["value"])
}

#[test]
#[ignore]
fn sync_exports_one_trace_with_phases_events_and_requests() {
    let dir = scratch_dir("trace_ok");
    let label = "adc-cli-e2e=trace-ok";
    cleanup(&dir, label);
    let file = write_file(&dir, "adc.yaml", &config("cli-e2e-trace-ok"));

    let (output, spans) = traced_sync(&dir, &file, label);

    assert!(output.status.success(), "{}{}", stdout(&output), stderr(&output));
    let roots: Vec<_> = spans.iter().filter(|span| span["parentSpanId"].as_str().is_none_or(str::is_empty)).collect();
    assert_eq!(roots.len(), 1, "{spans:?}");
    let root = roots[0];
    assert_eq!(span_name(root), "adc sync");
    assert_eq!(status_code(root), 0);
    let trace_id = &root["traceId"];
    assert!(spans.iter().all(|span| &span["traceId"] == trace_id), "one trace only");

    for phase in ["adc load", "adc dump", "adc diff", "adc sync"] {
        assert_eq!(children(&spans, root, phase).len(), 1, "phase {phase}");
    }
    let dump = children(&spans, root, "adc dump")[0];
    let services = children(&spans, dump, "Fetch services");
    assert_eq!(services.len(), 1, "{spans:?}");
    let reads = children(&spans, services[0], "GET");
    assert_eq!(reads.len(), 1, "one list request for the services");
    assert!(attribute(reads[0], "adc.resource.collection").is_some_and(|value| value["stringValue"] == "services"));
    assert_eq!(children(&spans, dump, "Resolve references").len(), 1);
    assert!(children(&spans, dump, "GET").is_empty(), "every dump request sits in a group");
    let version = children(&spans, dump, "Detect gateway version");
    assert_eq!(version.len(), 1, "{spans:?}");
    assert_eq!(children(&spans, version[0], "GET").len(), 1);

    let push = children(&spans, root, "adc sync")[0];
    let events = children(&spans, push, "Create service \"cli-e2e-trace-ok\"");
    assert_eq!(events.len(), 1, "{spans:?}");
    assert!(attribute(events[0], "adc.resource.name").is_some_and(|value| value["stringValue"] == "cli-e2e-trace-ok"));
    let writes = children(&spans, events[0], "PUT");
    // A service with an inline upstream is written in more than one request.
    assert!(!writes.is_empty());
    for write in writes {
        assert_eq!(attribute(write, "http.response.status_code").unwrap()["intValue"], "201");
        assert_eq!(status_code(write), 0);
    }

    cleanup(&dir, label);
}

#[test]
#[ignore]
fn a_dump_groups_each_consumer_credentials_fetch_under_fetch_consumers() {
    if apisix_version() < semver::Version::new(3, 11, 0) {
        eprintln!("skipping: consumer credentials require apisix >= 3.11.0");
        return;
    }

    let dir = scratch_dir("trace_consumers");
    let label = "adc-cli-e2e=trace-consumers";
    cleanup(&dir, label);
    let file = write_file(
        &dir,
        "adc.yaml",
        "consumers:\n  - username: cli_e2e_trace_consumer\n    credentials:\n      - name: cli-e2e-trace-key\n        type: key-auth\n        config:\n          key: cli-e2e-trace-key\n",
    );
    let created = adc(&dir, "sync", &["-f", &file, "--label-selector", label]);
    assert!(created.status.success(), "{}{}", stdout(&created), stderr(&created));

    let (output, spans) = traced_sync(&dir, &file, label);

    assert!(output.status.success(), "{}{}", stdout(&output), stderr(&output));
    let root = spans.iter().find(|span| span_name(span) == "adc sync" && span["parentSpanId"].as_str().is_none_or(str::is_empty)).unwrap();
    let dump = children(&spans, root, "adc dump")[0];
    let consumers = children(&spans, dump, "Fetch consumers");
    assert_eq!(consumers.len(), 1, "{spans:?}");
    assert_eq!(children(&spans, consumers[0], "GET").len(), 1, "the consumers list request");
    let credentials = children(&spans, consumers[0], "Fetch credentials of consumer \"cli_e2e_trace_consumer\"");
    assert_eq!(credentials.len(), 1, "{spans:?}");
    assert_eq!(children(&spans, credentials[0], "GET").len(), 1, "the credentials request");

    cleanup(&dir, label);
}

#[test]
#[ignore]
fn a_failed_sync_marks_its_root_phase_event_and_request_as_errors() {
    let dir = scratch_dir("trace_failed");
    let label = "adc-cli-e2e=trace-failed";
    cleanup(&dir, label);
    let bad = config("cli-e2e-trace-failed").replace(
        "    routes:\n",
        "    routes:\n      - name: bad-plugin\n        uris:\n          - /bad\n        plugins:\n          limit-count:\n            count: not-a-number\n",
    );
    let file = write_file(&dir, "adc.yaml", &bad);

    let (output, spans) = traced_sync(&dir, &file, label);

    assert_eq!(output.status.code(), Some(1), "{}{}", stdout(&output), stderr(&output));
    let root = spans.iter().find(|span| span_name(span) == "adc sync" && span["parentSpanId"].as_str().is_none_or(str::is_empty)).unwrap();
    assert_eq!(status_code(root), 2);
    let push = children(&spans, root, "adc sync")[0];
    assert_eq!(status_code(push), 2);
    let failed: Vec<_> = spans
        .iter()
        .filter(|span| span_name(span) == "PUT" && attribute(span, "http.response.status_code").is_some_and(|value| value["intValue"] == "400"))
        .collect();
    assert!(!failed.is_empty(), "the gateway rejects the plugin: {spans:?}");
    for request in failed {
        assert_eq!(status_code(request), 2);
        let event = spans.iter().find(|span| span["spanId"] == request["parentSpanId"]).unwrap();
        assert_eq!(status_code(event), 2);
    }

    cleanup(&dir, label);
}
