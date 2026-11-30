//! `adc controller crd` prints a parseable CRD for `ADCConfig`.

use std::process::Command;

#[test]
fn controller_crd_prints_the_adcconfig_crd() {
    let output = Command::new(env!("CARGO_BIN_EXE_adc"))
        .args(["controller", "crd"])
        .output()
        .expect("failed to run the adc binary");
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    let crd: serde_json::Value = serde_yaml_ng::from_slice(&output.stdout).unwrap();
    assert_eq!(crd["spec"]["names"]["kind"], "ADCConfig");
    assert_eq!(crd["spec"]["group"], "adc.api7.ai");
}

/// A startup failure under `--log-format json` is still one JSON object on stderr. No cluster is
/// reachable: `KUBECONFIG` names a missing file and `HOME` is empty.
#[test]
fn controller_startup_errors_follow_the_log_format() {
    let home = std::env::temp_dir().join(format!("adc-controller-json-error-{}", std::process::id()));
    std::fs::create_dir_all(&home).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_adc"))
        .args([
            "controller",
            "run",
            "--log-format",
            "json",
            "--backend",
            "apisix",
            "--server",
            "http://127.0.0.1:1",
            "--token",
            "t",
            "--label-selector",
            "a=b",
            "--lease-namespace",
            "ns",
        ])
        .env("KUBECONFIG", home.join("missing"))
        .env("HOME", &home)
        .env_remove("KUBERNETES_SERVICE_HOST")
        .env("RUST_LOG", "info")
        .output()
        .expect("failed to run the adc binary");
    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&output.stderr);
    let last = stderr.lines().last().expect("an error line");
    let line: serde_json::Value = serde_json::from_str(last).unwrap_or_else(|_| panic!("not JSON: {stderr}"));
    assert_eq!(line["level"], "ERROR");
}
