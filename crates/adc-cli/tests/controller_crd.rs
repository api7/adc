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
