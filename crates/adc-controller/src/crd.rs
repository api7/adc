//! The `ADCConfig` custom resource.

use k8s_openapi::apimachinery::pkg::apis::meta::v1::Condition;
use kube::{CustomResource, KubeSchema};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Exactly one of `config` and `configObject` must be set.
#[derive(CustomResource, KubeSchema, Serialize, Deserialize, Clone, Debug)]
#[kube(
    group = "adc.api7.ai",
    version = "v1alpha1",
    kind = "ADCConfig",
    namespaced,
    status = "ADCConfigStatus"
)]
#[x_kube(validation = "has(self.config) != has(self.configObject)")]
pub struct ADCConfigSpec {
    /// An ADC configuration as a YAML document.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config: Option<String>,

    /// An ADC configuration as a YAML object.
    #[serde(default, rename = "configObject", skip_serializing_if = "Option::is_none")]
    #[schemars(schema_with = "object_schema")]
    pub config_object: Option<Value>,
}

fn object_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
    schemars::json_schema!({
        "type": "object",
        "x-kubernetes-preserve-unknown-fields": true,
    })
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ADCConfigStatus {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_generation: Option<i64>,
    #[serde(default)]
    pub conditions: Vec<Condition>,
    #[serde(default)]
    pub quarantined: Vec<QuarantinedResource>,
}

/// A resource the controller refuses to push until its content changes.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct QuarantinedResource {
    pub resource_type: String,
    pub id: String,
    pub content_hash: String,
    pub message: String,
}

#[cfg(test)]
mod tests {
    use kube::CustomResourceExt;
    use serde_json::Value;

    use super::*;

    fn crd_json() -> Value {
        serde_json::to_value(ADCConfig::crd()).unwrap()
    }

    #[test]
    fn crd_has_expected_identity() {
        let crd = crd_json();
        assert_eq!(crd["spec"]["group"], "adc.api7.ai");
        assert_eq!(crd["spec"]["names"]["kind"], "ADCConfig");
        let versions = crd["spec"]["versions"].as_array().unwrap();
        assert_eq!(versions.len(), 1);
        assert_eq!(versions[0]["name"], "v1alpha1");
        assert!(versions[0]["subresources"]["status"].is_object());
    }

    #[test]
    fn crd_schema_preserves_unknown_fields_for_config_object() {
        let crd = crd_json();
        let spec = &crd["spec"]["versions"][0]["schema"]["openAPIV3Schema"]["properties"]["spec"];
        let object = &spec["properties"]["configObject"];
        assert_eq!(object["type"], "object");
        assert_eq!(object["x-kubernetes-preserve-unknown-fields"], true);
    }

    #[test]
    fn crd_declares_exclusive_config_validation() {
        let crd = crd_json();
        let spec = &crd["spec"]["versions"][0]["schema"]["openAPIV3Schema"]["properties"]["spec"];
        let rules = spec["x-kubernetes-validations"].as_array().unwrap();
        assert!(rules.iter().any(|r| {
            let rule = r["rule"].as_str().unwrap_or_default();
            rule.contains("config") && rule.contains("configObject")
        }));
    }
}
