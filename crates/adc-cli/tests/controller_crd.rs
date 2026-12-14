//! `adc controller crd` prints a parseable CRD for `ADCConfig` and `ADCBackend`.

use std::process::Command;

#[test]
fn controller_crd_prints_both_crds() {
    let output = Command::new(env!("CARGO_BIN_EXE_adc"))
        .args(["controller", "crd"])
        .output()
        .expect("failed to run the adc binary");
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    let text = String::from_utf8(output.stdout).unwrap();
    let crds: Vec<serde_json::Value> =
        text.split("\n---\n").map(|doc| adc_sdk::yaml::from_str(doc).unwrap()).collect();
    assert_eq!(crds.len(), 2);
    assert_eq!(crds[0]["spec"]["names"]["kind"], "ADCConfig");
    assert_eq!(crds[1]["spec"]["names"]["kind"], "ADCBackend");
    assert!(crds.iter().all(|crd| crd["spec"]["group"] == "adc.api7.ai"));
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
            "--log-format",
            "json",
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

/// The CRDs inside the install manifest are the ones the binary prints.
#[test]
fn install_manifest_carries_the_current_crds() {
    let printed = Command::new(env!("CARGO_BIN_EXE_adc"))
        .args(["controller", "crd"])
        .output()
        .expect("failed to run the adc binary");
    let printed: Vec<serde_json::Value> = String::from_utf8(printed.stdout)
        .unwrap()
        .split("\n---\n")
        .map(|doc| adc_sdk::yaml::from_str(doc).unwrap())
        .collect();
    let manifest = include_str!("../../adc-controller/install.yaml");
    let installed: Vec<serde_json::Value> = manifest
        .split("\n---\n")
        .filter_map(|doc| adc_sdk::yaml::from_str::<serde_json::Value>(doc).ok())
        .filter(|doc| doc["kind"] == "CustomResourceDefinition")
        .collect();
    assert_eq!(installed, printed, "regenerate the CRDs in crates/adc-controller/install.yaml");
}

/// The controller reads every kind the Ingress translation depends on, and writes Events.
#[test]
fn install_manifest_grants_the_ingress_resources() {
    let manifest = include_str!("../../adc-controller/install.yaml");
    let role = manifest
        .split("\n---\n")
        .filter_map(|doc| adc_sdk::yaml::from_str::<serde_json::Value>(doc).ok())
        .find(|doc| doc["kind"] == "ClusterRole" && doc["metadata"]["name"] == "adc-controller")
        .expect("the controller ClusterRole");
    let allows = |group: &str, resource: &str, verbs: &[&str]| {
        role["rules"].as_array().unwrap().iter().any(|rule| {
            let has = |field: &str, wanted: &str| rule[field].as_array().is_some_and(|items| items.iter().any(|item| item == wanted));
            has("apiGroups", group) && has("resources", resource) && verbs.iter().all(|verb| has("verbs", verb))
        })
    };
    let read = ["get", "list", "watch"];
    assert!(allows("networking.k8s.io", "ingresses", &read));
    assert!(allows("networking.k8s.io", "ingressclasses", &read));
    assert!(allows("", "services", &read));
    assert!(allows("", "secrets", &read));
    assert!(allows("discovery.k8s.io", "endpointslices", &read));
    assert!(allows("events.k8s.io", "events", &["create", "patch"]));
}
