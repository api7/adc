//! Black-box tests of the `adc` subcommands that need no live gateway: they
//! spawn the real binary and check its exit code, output and files. `lint` and
//! `convert` are fully offline. `ping` runs against a stub that answers every
//! request with `200`, and the remaining backend commands are checked only on
//! the failures that happen before any network call. Their behavior against a
//! real gateway is covered by `e2e_cli_apisix.rs`.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::{Command, Output};

const VALID_CONFIG: &str = r#"
services:
  - name: svc
    upstream:
      nodes:
        - host: 127.0.0.1
          port: 8080
          weight: 1
    routes:
      - name: route
        uris:
          - /hello
"#;

const OPENAPI_DOCUMENT: &str = r#"
openapi: 3.0.0
info:
  title: sample
  version: "1.0"
servers:
  - url: https://example.com/
paths:
  /hello:
    get:
      responses:
        "200":
          description: ok
"#;

/// A fresh scratch directory, which doubles as the working directory of the
/// spawned process so files such as `diff.yaml` never land in the repository.
/// The process id keeps concurrent `cargo test` runs apart, and the directory
/// is removed when the value drops.
struct Scratch(PathBuf);

impl std::ops::Deref for Scratch {
    type Target = std::path::Path;

    fn deref(&self) -> &std::path::Path {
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
        .join(format!("cli_offline_{}_{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    Scratch(dir)
}

fn write_file(dir: &std::path::Path, name: &str, content: &str) -> PathBuf {
    let path = dir.join(name);
    std::fs::write(&path, content).unwrap();
    path
}

/// An `adc` command with a clean environment, so the developer's own `ADC_*`
/// and `OTEL_*` variables cannot leak into a test.
fn command(dir: &std::path::Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_adc"));
    command.current_dir(dir);
    for (key, _) in std::env::vars() {
        if key.starts_with("ADC_") || key.starts_with("OTEL_") {
            command.env_remove(key);
        }
    }
    command
}

fn adc(dir: &std::path::Path, args: &[&str]) -> Output {
    command(dir).args(args).output().expect("failed to run the adc binary")
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

/// Answers every request on a loopback port with an empty `200`, which is all
/// the `apisix` backend's `ping` needs. Returns the server URL.
fn spawn_ok_stub() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { return };
            std::thread::spawn(move || {
                let mut buf = [0u8; 4096];
                let mut seen = Vec::new();
                while !seen.windows(4).any(|w| w == b"\r\n\r\n") {
                    match stream.read(&mut buf) {
                        Ok(0) | Err(_) => return,
                        Ok(n) => seen.extend_from_slice(&buf[..n]),
                    }
                }
                let _ = stream.write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
                );
            });
        }
    });
    format!("http://{addr}")
}

#[test]
fn lint_accepts_a_valid_configuration() {
    let dir = scratch_dir("lint_valid");
    let file = write_file(&dir, "adc.yaml", VALID_CONFIG);

    let output = adc(&dir, &["lint", "-f", file.to_str().unwrap()]);

    assert!(output.status.success(), "{}", stderr(&output));
    assert!(stdout(&output).contains("Configuration is valid."), "{}", stdout(&output));
}

/// Accepts OTLP over HTTP requests on a loopback port, answers each with an
/// empty `200`, and sends every request body through the channel. Returns the
/// endpoint URL.
fn spawn_trace_receiver() -> (String, std::sync::mpsc::Receiver<Vec<u8>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let (sender, receiver) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mut raw = Vec::new();
            let mut chunk = [0u8; 4096];
            let (head_end, length) = loop {
                let Ok(read) = stream.read(&mut chunk) else { break (0, 0) };
                if read == 0 {
                    break (0, 0);
                }
                raw.extend_from_slice(&chunk[..read]);
                if let Some(end) = raw.windows(4).position(|window| window == b"\r\n\r\n") {
                    let head = String::from_utf8_lossy(&raw[..end]).to_lowercase();
                    let length = head
                        .lines()
                        .find_map(|line| line.strip_prefix("content-length:"))
                        .and_then(|value| value.trim().parse::<usize>().ok())
                        .unwrap_or(0);
                    break (end + 4, length);
                }
            };
            while raw.len() < head_end + length {
                let Ok(read) = stream.read(&mut chunk) else { break };
                if read == 0 {
                    break;
                }
                raw.extend_from_slice(&chunk[..read]);
            }
            let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
            let _ = sender.send(raw[head_end.min(raw.len())..].to_vec());
        }
    });
    (url, receiver)
}

fn exported_bodies(receiver: &std::sync::mpsc::Receiver<Vec<u8>>, until: &str) -> Vec<u8> {
    let mut all = Vec::new();
    while let Ok(body) = receiver.recv_timeout(std::time::Duration::from_secs(10)) {
        all.extend(body);
        if all.windows(until.len()).any(|window| window == until.as_bytes()) {
            break;
        }
    }
    all
}

#[test]
fn a_successful_command_exports_its_root_span_to_the_trace_endpoint() {
    let dir = scratch_dir("trace_export_ok");
    let file = write_file(&dir, "adc.yaml", VALID_CONFIG);
    let (endpoint, receiver) = spawn_trace_receiver();

    let output = command(&dir)
        .args(["lint", "-f", file.to_str().unwrap()])
        .env("OTEL_EXPORTER_OTLP_ENDPOINT", endpoint)
        .output()
        .expect("failed to run the adc binary");

    assert!(output.status.success(), "{}", stderr(&output));
    let body = exported_bodies(&receiver, "adc lint");
    assert!(body.windows(8).any(|window| window == b"adc lint"), "exported {} bytes", body.len());
}

#[test]
fn a_failing_command_still_exports_its_root_span_before_it_exits() {
    let dir = scratch_dir("trace_export_failure");
    let (endpoint, receiver) = spawn_trace_receiver();

    let output = command(&dir)
        .args(["lint", "-f", "missing.yaml"])
        .env("OTEL_EXPORTER_OTLP_ENDPOINT", endpoint)
        .output()
        .expect("failed to run the adc binary");

    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    let body = exported_bodies(&receiver, "adc lint");
    assert!(body.windows(8).any(|window| window == b"adc lint"), "exported {} bytes", body.len());
}

/// A command stuck on an unresponsive gateway and then interrupted is the
/// case where its trace is most wanted.
#[test]
fn an_interrupted_command_exports_its_root_span_and_exits_130() {
    let dir = scratch_dir("trace_export_interrupt");
    let (endpoint, receiver) = spawn_trace_receiver();
    let gateway = TcpListener::bind("127.0.0.1:0").unwrap();
    let server = format!("http://{}", gateway.local_addr().unwrap());

    let mut child = command(&dir)
        .args(["ping", "--server", &server, "--token", "secret"])
        .env("OTEL_EXPORTER_OTLP_ENDPOINT", endpoint)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    // The gateway accepts the connection and never answers.
    let (_held, _) = gateway.accept().unwrap();
    std::thread::sleep(std::time::Duration::from_millis(300));
    // SAFETY: the pid is this test's own still running child.
    assert_eq!(unsafe { libc::kill(child.id() as i32, libc::SIGINT) }, 0);

    let status = child.wait().unwrap();
    assert_eq!(status.code(), Some(130));
    let body = exported_bodies(&receiver, "adc ping");
    assert!(body.windows(8).any(|window| window == b"adc ping"), "exported {} bytes", body.len());
}

#[test]
fn a_trace_file_receives_the_root_span_as_one_json_line() {
    let dir = scratch_dir("trace_file");
    let file = write_file(&dir, "adc.yaml", VALID_CONFIG);
    let trace = dir.join("trace.jsonl");

    let output = command(&dir)
        .args(["lint", "-f", file.to_str().unwrap()])
        .env("OTEL_EXPORTER_OTLP_ENDPOINT", format!("file://{}", trace.display()))
        .output()
        .expect("failed to run the adc binary");

    assert!(output.status.success(), "{}", stderr(&output));
    let text = std::fs::read_to_string(&trace).unwrap();
    let lines: Vec<_> = text.lines().collect();
    assert_eq!(lines.len(), 1, "{text}");
    let value: serde_json::Value = serde_json::from_str(lines[0]).unwrap();
    let spans = &value["resourceSpans"][0]["scopeSpans"][0]["spans"];
    assert!(spans.as_array().unwrap().iter().any(|span| span["name"] == "adc lint"), "{text}");
}

#[test]
fn an_unreachable_trace_endpoint_changes_neither_output_nor_exit_code() {
    let dir = scratch_dir("trace_unreachable");
    let file = write_file(&dir, "adc.yaml", VALID_CONFIG);
    let args = ["lint", "-f", file.to_str().unwrap()];
    let baseline = adc(&dir, &args);

    let started = std::time::Instant::now();
    let exporting = command(&dir)
        .args(args)
        .env("OTEL_EXPORTER_OTLP_ENDPOINT", "http://127.0.0.1:1")
        .output()
        .expect("failed to run the adc binary");

    assert_eq!(exporting.status.code(), baseline.status.code());
    assert_eq!(stdout(&exporting), stdout(&baseline));
    let clock = regex::Regex::new(r"\[\d\d:\d\d:\d\d [AP]M\]").unwrap();
    assert_eq!(
        clock.replace_all(&stderr(&exporting), "[TIME]"),
        clock.replace_all(&stderr(&baseline), "[TIME]")
    );
    assert!(started.elapsed() < std::time::Duration::from_secs(10), "{:?}", started.elapsed());
}

#[test]
fn lint_rejects_a_configuration_that_breaks_a_rule() {
    let dir = scratch_dir("lint_invalid");
    let file = write_file(
        &dir,
        "adc.yaml",
        "services:\n  - name: svc\n    path_prefix: no-leading-slash\n",
    );

    let output = adc(&dir, &["lint", "-f", file.to_str().unwrap()]);

    assert_eq!(output.status.code(), Some(1));
    assert!(stderr(&output).contains("path_prefix"), "{}", stderr(&output));
}

#[test]
fn lint_rejects_a_file_that_is_not_valid_yaml() {
    let dir = scratch_dir("lint_bad_yaml");
    let file = write_file(&dir, "adc.yaml", "services: [unclosed\n");

    let output = adc(&dir, &["lint", "-f", file.to_str().unwrap()]);

    assert_eq!(output.status.code(), Some(1));
}

#[test]
fn lint_fails_for_a_file_that_does_not_exist() {
    let dir = scratch_dir("lint_missing");

    let output = adc(&dir, &["lint", "-f", "missing.yaml"]);

    assert_eq!(output.status.code(), Some(1));
}

#[test]
fn lint_merges_several_files() {
    let dir = scratch_dir("lint_merge");
    let first = write_file(&dir, "a.yaml", VALID_CONFIG);
    let second = write_file(
        &dir,
        "b.yaml",
        "services:\n  - name: other\n    upstream:\n      nodes:\n        - host: 127.0.0.1\n          port: 8081\n          weight: 1\n",
    );

    let output = adc(
        &dir,
        &["lint", "-f", first.to_str().unwrap(), "-f", second.to_str().unwrap()],
    );

    assert!(output.status.success(), "{}", stderr(&output));
}

#[test]
fn convert_openapi_writes_a_configuration_that_lints_clean() {
    let dir = scratch_dir("convert");
    let spec = write_file(&dir, "openapi.yaml", OPENAPI_DOCUMENT);
    let output_path = dir.join("out.yaml");

    let output = adc(
        &dir,
        &[
            "convert",
            "openapi",
            "-f",
            spec.to_str().unwrap(),
            "-o",
            output_path.to_str().unwrap(),
        ],
    );

    assert!(output.status.success(), "{}", stderr(&output));
    let converted = std::fs::read_to_string(&output_path).unwrap();
    assert!(converted.contains("services:"), "{converted}");
    assert!(converted.contains("/hello"), "{converted}");

    let lint = adc(&dir, &["lint", "-f", output_path.to_str().unwrap()]);
    assert!(lint.status.success(), "{}", stderr(&lint));
}

#[test]
fn convert_openapi_defaults_the_output_to_adc_yaml_in_the_working_directory() {
    let dir = scratch_dir("convert_default_output");
    let spec = write_file(&dir, "openapi.yaml", OPENAPI_DOCUMENT);

    let output = adc(&dir, &["convert", "openapi", "-f", spec.to_str().unwrap()]);

    assert!(output.status.success(), "{}", stderr(&output));
    assert!(dir.join("adc.yaml").is_file());
}

#[test]
fn convert_openapi_requires_an_input_file() {
    let dir = scratch_dir("convert_no_input");

    let output = adc(&dir, &["convert", "openapi"]);

    assert_eq!(output.status.code(), Some(2));
}

#[test]
fn convert_openapi_fails_for_a_file_that_does_not_exist() {
    let dir = scratch_dir("convert_missing");

    let output = adc(&dir, &["convert", "openapi", "-f", "missing.yaml"]);

    assert_eq!(output.status.code(), Some(1));
    assert!(!dir.join("adc.yaml").exists());
}

#[test]
fn ping_succeeds_against_a_reachable_backend() {
    let dir = scratch_dir("ping_ok");
    let server = spawn_ok_stub();

    let output = adc(&dir, &["ping", "--server", &server, "--token", "secret"]);

    assert!(output.status.success(), "{}", stderr(&output));
    assert!(
        stdout(&output).contains("Connected to the \"apisix\" backend successfully!"),
        "{}",
        stdout(&output)
    );
}

#[test]
fn ping_reads_the_server_and_token_from_the_environment() {
    let dir = scratch_dir("ping_env");
    let server = spawn_ok_stub();

    let mut command = command(&dir);
    command
        .arg("ping")
        .env("ADC_SERVER", &server)
        .env("ADC_TOKEN", "secret");
    let output = command.output().unwrap();

    assert!(output.status.success(), "{}", stderr(&output));
}

#[test]
fn ping_fails_when_the_backend_is_unreachable() {
    let dir = scratch_dir("ping_unreachable");
    // Port 1 is reserved and never listens, so the connection is refused.
    let output = adc(&dir, &["ping", "--server", "http://127.0.0.1:1", "--token", "secret"]);

    assert_eq!(output.status.code(), Some(1));
    assert!(stderr(&output).contains("network request failed"), "{}", stderr(&output));
}

#[test]
fn ping_fails_without_a_token() {
    let dir = scratch_dir("ping_no_token");

    let output = adc(&dir, &["ping", "--server", "http://127.0.0.1:1"]);

    assert_eq!(output.status.code(), Some(1));
    assert!(stderr(&output).contains("token"), "{}", stderr(&output));
}

#[test]
fn ping_rejects_the_apisix_standalone_backend() {
    let dir = scratch_dir("ping_standalone");

    let output = adc(
        &dir,
        &["ping", "--backend", "apisix-standalone", "--server", "http://127.0.0.1:1", "--token", "secret"],
    );

    assert_eq!(output.status.code(), Some(2));
}

#[test]
fn backend_commands_fail_without_a_token_before_touching_the_network() {
    let dir = scratch_dir("no_token");
    let file = write_file(&dir, "adc.yaml", VALID_CONFIG);
    let file = file.to_str().unwrap();

    for args in [
        vec!["dump"],
        vec!["diff", "-f", file],
        vec!["sync", "-f", file],
        vec!["validate", "-f", file],
    ] {
        let output = adc(&dir, &args);
        assert_eq!(output.status.code(), Some(1), "{args:?}: {}", stderr(&output));
        assert!(stderr(&output).contains("token"), "{args:?}: {}", stderr(&output));
    }
}

#[test]
fn diff_sync_and_validate_fail_on_a_local_file_that_does_not_exist() {
    let dir = scratch_dir("missing_local_file");
    let server = spawn_ok_stub();

    for command in ["diff", "sync", "validate"] {
        let output = adc(
            &dir,
            &[command, "--server", &server, "--token", "secret", "-f", "missing.yaml"],
        );
        assert_eq!(output.status.code(), Some(1), "{command}: {}", stderr(&output));
    }
    assert!(!dir.join("diff.yaml").exists());
}

#[test]
fn diff_sync_and_validate_lint_the_local_file() {
    let dir = scratch_dir("lint_gate");
    let file = write_file(
        &dir,
        "adc.yaml",
        "services:\n  - name: svc\n    path_prefix: no-leading-slash\n",
    );
    let file = file.to_str().unwrap();
    let server = spawn_ok_stub();

    for command in ["diff", "sync", "validate"] {
        let output = adc(&dir, &[command, "--server", &server, "--token", "secret", "-f", file]);
        assert_eq!(output.status.code(), Some(1), "{command}: {}", stderr(&output));
        assert!(stderr(&output).contains("path_prefix"), "{command}: {}", stderr(&output));
    }
}

#[test]
fn conflicting_resource_type_filters_are_rejected() {
    let dir = scratch_dir("filter_conflict");

    let output = adc(
        &dir,
        &[
            "dump",
            "--token",
            "secret",
            "--include-resource-type",
            "route",
            "--exclude-resource-type",
            "ssl",
        ],
    );

    assert_eq!(output.status.code(), Some(2));
}

#[test]
fn an_unknown_subcommand_is_a_usage_error() {
    let dir = scratch_dir("unknown_subcommand");

    let output = adc(&dir, &["frobnicate"]);

    assert_eq!(output.status.code(), Some(2));
}
