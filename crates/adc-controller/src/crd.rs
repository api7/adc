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
#[serde(rename_all = "camelCase")]
pub struct ADCConfigSpec {
    /// The `ADCBackend` in the same namespace this configuration is pushed
    /// to. Without it nothing is pushed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backend_ref: Option<BackendRef>,

    /// An ADC configuration as a YAML document.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config: Option<String>,

    /// An ADC configuration as a YAML object.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(schema_with = "object_schema")]
    pub config_object: Option<Value>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq, JsonSchema)]
pub struct BackendRef {
    pub name: String,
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
    /// The backend the conditions above were computed for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backend_ref: Option<String>,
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

/// The kind of gateway an `ADCBackend` describes.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash, JsonSchema)]
pub enum BackendType {
    #[serde(rename = "apisix")]
    Apisix,
    #[serde(rename = "api7ee")]
    Api7ee,
    #[serde(rename = "apisix-standalone")]
    ApisixStandalone,
}

/// A gateway the controller pushes to. The labels that bound what the
/// controller may delete are derived from the namespace and name.
#[derive(CustomResource, KubeSchema, Serialize, Deserialize, Clone, Debug)]
#[kube(
    group = "adc.api7.ai",
    version = "v1alpha1",
    kind = "ADCBackend",
    namespaced,
    status = "ADCBackendStatus"
)]
#[x_kube(validation = "size(self.servers) >= 1 && (self.type == 'apisix-standalone' || size(self.servers) == 1)")]
#[x_kube(validation = "(self.type == 'api7ee') == has(self.gatewayGroup)")]
#[serde(rename_all = "camelCase")]
pub struct ADCBackendSpec {
    /// The kind of gateway.
    #[serde(rename = "type")]
    pub backend_type: BackendType,

    /// Admin API URLs. Exactly one unless the type is apisix-standalone.
    #[x_kube(validation = "self.all(server, isURL(server))")]
    pub servers: Vec<String>,

    /// Gateway group, for api7ee only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gateway_group: Option<String>,

    /// The admin token.
    pub token: SecretValue,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tls: Option<TlsSpec>,

    /// Request timeout, for example 10s. Defaults to 10s.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout: Option<String>,

    /// Concurrent requests to the gateway. Defaults to 10.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_concurrency: Option<u32>,
}

/// Either an inline value or a reference to a key of a Secret in the same
/// namespace. Exactly one must be set.
#[derive(KubeSchema, Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
#[x_kube(validation = "has(self.value) != has(self.secretKeyRef)")]
#[serde(rename_all = "camelCase")]
pub struct SecretValue {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secret_key_ref: Option<SecretKeyRef>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq, JsonSchema)]
pub struct SecretKeyRef {
    pub name: String,
    pub key: String,
}

/// TLS settings. The client certificate and key are set together.
#[derive(KubeSchema, Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
#[x_kube(validation = "has(self.clientCert) == has(self.clientKey)")]
#[serde(rename_all = "camelCase")]
pub struct TlsSpec {
    /// PEM encoded CA certificate used to verify the gateway.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ca: Option<SecretValue>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_cert: Option<SecretValue>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_key: Option<SecretValue>,
    /// Skip verification of the gateway certificate.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skip_verify: Option<bool>,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ADCBackendStatus {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_generation: Option<i64>,
    #[serde(default)]
    pub conditions: Vec<Condition>,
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

    fn backend_crd_json() -> Value {
        serde_json::to_value(ADCBackend::crd()).unwrap()
    }

    #[test]
    fn adcbackend_crd_has_expected_identity() {
        let crd = backend_crd_json();
        assert_eq!(crd["spec"]["group"], "adc.api7.ai");
        assert_eq!(crd["spec"]["names"]["kind"], "ADCBackend");
        assert_eq!(crd["spec"]["scope"], "Namespaced");
        let versions = crd["spec"]["versions"].as_array().unwrap();
        assert_eq!(versions[0]["name"], "v1alpha1");
        assert!(versions[0]["subresources"]["status"].is_object());
    }

    #[test]
    fn adcbackend_crd_carries_the_validation_rules() {
        let text = backend_crd_json().to_string();
        for rule in [
            "has(self.value) != has(self.secretKeyRef)",
            "has(self.clientCert) == has(self.clientKey)",
            "self.all(server, isURL(server))",
            "size(self.servers) >= 1 && (self.type == 'apisix-standalone' || size(self.servers) == 1)",
            "(self.type == 'api7ee') == has(self.gatewayGroup)",
        ] {
            assert!(text.contains(rule), "missing the rule {rule}");
        }
    }

    #[test]
    fn backend_type_uses_the_documented_names() {
        let names: Vec<String> = [BackendType::Apisix, BackendType::Api7ee, BackendType::ApisixStandalone]
            .iter()
            .map(|t| serde_json::to_value(t).unwrap().as_str().unwrap().to_string())
            .collect();
        assert_eq!(names, ["apisix", "api7ee", "apisix-standalone"]);
    }

    #[test]
    fn a_full_spec_deserializes_from_the_documented_yaml() {
        let spec: ADCBackendSpec = serde_yaml_ng::from_str(
            "type: apisix\nservers: [http://a:9180]\ntoken:\n  secretKeyRef: {name: t, key: token}\ntls:\n  ca: {value: pem}\n  skipVerify: true\ntimeout: 5s\nrequestConcurrency: 4\n",
        )
        .unwrap();
        assert_eq!(spec.backend_type, BackendType::Apisix);
        assert_eq!(spec.token.secret_key_ref.as_ref().unwrap().key, "token");
        assert_eq!(spec.tls.unwrap().ca.unwrap().value.as_deref(), Some("pem"));
        assert_eq!(spec.request_concurrency, Some(4));
    }

    #[test]
    fn adcconfig_schema_has_an_optional_backend_ref() {
        let crd = crd_json();
        let spec = &crd["spec"]["versions"][0]["schema"]["openAPIV3Schema"]["properties"]["spec"];
        assert_eq!(spec["properties"]["backendRef"]["properties"]["name"]["type"], "string");
        let required = spec["required"].as_array().cloned().unwrap_or_default();
        assert!(!required.iter().any(|r| r == "backendRef"), "{required:?}");
        assert_eq!(spec["properties"]["backendRef"]["required"][0], "name");
    }

    #[test]
    fn adcconfig_status_records_the_backend_ref() {
        let crd = crd_json();
        let status = &crd["spec"]["versions"][0]["schema"]["openAPIV3Schema"]["properties"]["status"];
        assert_eq!(status["properties"]["backendRef"]["type"], "string");
    }

    #[test]
    fn a_spec_with_a_backend_ref_deserializes() {
        let spec: ADCConfigSpec = serde_yaml_ng::from_str("config: x\nbackendRef:\n  name: prod\n").unwrap();
        assert_eq!(spec.backend_ref.unwrap().name, "prod");
    }
}
