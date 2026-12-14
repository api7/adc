//! Which Ingresses go to which `ADCBackend`, translated and ready to merge.

use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;

use k8s_openapi::api::core::v1::ObjectReference;
use k8s_openapi::api::networking::v1::Ingress;
use serde_json::Value;

use super::class::{Ownership, backend_of, default_classes, ownership};
use super::snapshot::Snapshot;
use super::translate::translate;
use super::{IngressReport, Issue};
use crate::crd::ADCBackend;
use crate::groups::GroupKey;
use crate::merge::{CrRef, SourceKind};

/// One translated Ingress, ready to join the merge of its group.
pub struct IngressInput {
    pub source: CrRef,
    pub reference: ObjectReference,
    /// An ADC configuration document, not yet stamped with the selector labels.
    pub document: Value,
    pub issues: Vec<Issue>,
    /// Every ssl the Ingress asks for, also those another Ingress keeps in its own document.
    pub ssl_ids: Vec<String>,
}

pub struct IngressPlan {
    pub groups: BTreeMap<GroupKey, Vec<IngressInput>>,
    /// Owned Ingresses that have no usable `ADCBackend`.
    pub unresolved: Vec<IngressReport>,
}

pub fn source_of(ingress: &Ingress) -> CrRef {
    CrRef {
        kind: SourceKind::Ingress,
        namespace: ingress.metadata.namespace.clone().unwrap_or_default(),
        name: ingress.metadata.name.clone().unwrap_or_default(),
        created: ingress.metadata.creation_timestamp.clone(),
        generation: ingress.metadata.generation.unwrap_or_default(),
    }
}

pub fn reference_of(ingress: &Ingress) -> ObjectReference {
    ObjectReference {
        api_version: Some("networking.k8s.io/v1".into()),
        kind: Some("Ingress".into()),
        name: ingress.metadata.name.clone(),
        namespace: ingress.metadata.namespace.clone(),
        uid: ingress.metadata.uid.clone(),
        ..ObjectReference::default()
    }
}

/// Ingresses of other controllers never appear in the result.
pub fn plan(snapshot: &Snapshot, backends: &[Arc<ADCBackend>], controller: &str) -> IngressPlan {
    let existing: HashSet<GroupKey> = backends
        .iter()
        .map(|backend| GroupKey { namespace: backend.metadata.namespace.clone().unwrap_or_default(), backend: backend.metadata.name.clone().unwrap_or_default() })
        .collect();
    let defaults = default_classes(snapshot.classes(), controller).len();
    if defaults > 1 {
        tracing::warn!(count = defaults, "several default IngressClasses belong to this controller, using the first by name");
    }
    let mut staged: BTreeMap<GroupKey, Vec<(IngressInput, Vec<Value>)>> = BTreeMap::new();
    let mut unresolved = Vec::new();
    for ingress in snapshot.ingresses() {
        let Ownership::Mine(class) = ownership(ingress, snapshot.classes(), controller) else { continue };
        let source = source_of(ingress);
        let reference = reference_of(ingress);
        let unresolved_with = |issue: Issue| IngressReport { source: source.clone(), reference: reference.clone(), issues: vec![issue], synced: false };
        let key = match backend_of(&class) {
            Ok(key) => key,
            Err(issue) => {
                unresolved.push(unresolved_with(issue));
                continue;
            }
        };
        if !existing.contains(&key) {
            let why = format!("ADCBackend {}/{} does not exist", key.namespace, key.backend);
            unresolved.push(unresolved_with(Issue::new("BackendNotFound", why)));
            continue;
        }
        let translated = translate(ingress, snapshot);
        let ssl_ids = translated.ssls.iter().filter_map(|ssl| ssl["id"].as_str().map(String::from)).collect();
        let input = IngressInput { source, reference, document: translated.document, issues: translated.issues, ssl_ids };
        staged.entry(key).or_default().push((input, translated.ssls));
    }

    // The earliest Ingress keeps an SSL several of them ask for.
    let mut groups = BTreeMap::new();
    for (key, mut list) in staged {
        list.sort_by(|a, b| a.0.source.sort_key().cmp(&b.0.source.sort_key()));
        let mut seen = HashSet::new();
        let mut inputs = Vec::new();
        for (mut input, ssls) in list {
            let fresh: Vec<Value> = ssls.into_iter().filter(|ssl| seen.insert(ssl["id"].as_str().unwrap_or_default().to_string())).collect();
            if !fresh.is_empty() {
                input.document["ssls"] = Value::Array(fresh);
            }
            inputs.push(input);
        }
        groups.insert(key, inputs);
    }
    IngressPlan { groups, unresolved }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::ingress::DEFAULT_CONTROLLER_NAME as OURS;
    use crate::testing::*;

    fn backend(namespace: &str, name: &str) -> Arc<ADCBackend> {
        let spec = adc_sdk::yaml::from_str("type: apisix\nservers: [http://gw:9180]\ntoken: {value: t}\n").unwrap();
        let mut backend = ADCBackend::new(name, spec);
        backend.metadata.namespace = Some(namespace.into());
        Arc::new(backend)
    }

    fn key(namespace: &str, name: &str) -> GroupKey {
        GroupKey { namespace: namespace.into(), backend: name.into() }
    }

    fn snapshot(ingresses: Vec<Arc<Ingress>>, classes: Vec<Arc<k8s_openapi::api::networking::v1::IngressClass>>) -> Snapshot {
        Snapshot::new(ingresses, classes, vec![api_service()], vec![api_slice(&["10.0.0.1"])], vec![])
    }

    #[test]
    fn foreign_ingresses_are_absent_from_the_plan() {
        let classes = vec![ingress_class("theirs", "traefik.io/ingress-controller", Some("b"))];
        let plan = plan(&snapshot(vec![web_ingress("web", "theirs", 1)], classes), &[backend("ns", "b")], OURS);
        assert!(plan.groups.is_empty());
        assert!(plan.unresolved.is_empty());
    }

    #[test]
    fn several_default_classes_warn_once_per_pass_however_many_ingresses_have_no_class() {
        let (logs, _guard) = capture_logs();
        let default = |name: &str| {
            let mut class = (*ingress_class(name, OURS, Some("b"))).clone();
            class.metadata.annotations = Some([("ingressclass.kubernetes.io/is-default-class".to_string(), "true".to_string())].into());
            Arc::new(class)
        };
        let classless = |name: &str| {
            let mut ingress = (*web_ingress(name, "ignored", 1)).clone();
            ingress.spec.as_mut().unwrap().ingress_class_name = None;
            Arc::new(ingress)
        };
        let snapshot = snapshot(vec![classless("a"), classless("b"), classless("c")], vec![default("one"), default("two")]);
        plan(&snapshot, &[backend("ns", "b")], OURS);
        assert_eq!(logs.text().matches("several default IngressClasses").count(), 1, "{}", logs.text());
    }

    #[test]
    fn an_owned_ingress_is_grouped_under_its_class_backend() {
        let classes = vec![ingress_class("ours", OURS, Some("b"))];
        let plan = plan(&snapshot(vec![web_ingress("web", "ours", 1)], classes), &[backend("ns", "b")], OURS);
        let inputs = &plan.groups[&key("ns", "b")];
        assert_eq!(inputs.len(), 1);
        assert_eq!(inputs[0].source.kind, SourceKind::Ingress);
        assert_eq!(inputs[0].document["services"].as_array().unwrap().len(), 1);
        assert_eq!(inputs[0].reference.kind.as_deref(), Some("Ingress"));
    }

    #[test]
    fn an_ingress_through_a_class_may_target_a_backend_in_another_namespace() {
        let class = {
            let mut class = (*ingress_class("ours", OURS, Some("shared"))).clone();
            class.spec.as_mut().unwrap().parameters.as_mut().unwrap().namespace = Some("platform".into());
            Arc::new(class)
        };
        let plan = plan(&snapshot(vec![web_ingress("web", "ours", 1)], vec![class]), &[backend("platform", "shared")], OURS);
        assert_eq!(plan.groups[&key("platform", "shared")].len(), 1);
    }

    #[test]
    fn invalid_class_parameters_leave_the_ingress_unresolved_with_an_issue() {
        let classes = vec![ingress_class("ours", OURS, None)];
        let plan = plan(&snapshot(vec![web_ingress("web", "ours", 1)], classes), &[backend("ns", "b")], OURS);
        assert!(plan.groups.is_empty());
        assert_eq!(plan.unresolved[0].issues[0].reason, "ParametersMissing");
        assert!(!plan.unresolved[0].synced);
    }

    #[test]
    fn a_missing_backend_leaves_the_ingress_unresolved_with_an_issue() {
        let classes = vec![ingress_class("ours", OURS, Some("gone"))];
        let plan = plan(&snapshot(vec![web_ingress("web", "ours", 1)], classes), &[backend("ns", "b")], OURS);
        assert_eq!(plan.unresolved[0].issues[0].reason, "BackendNotFound");
    }

    #[test]
    fn identical_tls_entries_collapse_to_the_earliest_owner() {
        let tls: Vec<k8s_openapi::api::networking::v1::IngressTLS> =
            serde_json::from_value(json!([{ "hosts": ["a.example.com"], "secretName": "cert" }])).unwrap();
        let with_tls = |name: &str, secs: i64| {
            let mut ingress = (*web_ingress(name, "ours", secs)).clone();
            ingress.spec.as_mut().unwrap().tls = Some(tls.clone());
            Arc::new(ingress)
        };
        let secret: Arc<k8s_openapi::api::core::v1::Secret> = {
            let mut secret: k8s_openapi::api::core::v1::Secret =
                serde_json::from_value(json!({ "metadata": { "name": "cert", "namespace": "ns" } })).unwrap();
            secret.data = Some(
                [("tls.crt", TLS_CERT), ("tls.key", TLS_KEY)].iter().map(|(k, v)| (k.to_string(), k8s_openapi::ByteString(v.as_bytes().to_vec()))).collect(),
            );
            Arc::new(secret)
        };
        let classes = vec![ingress_class("ours", OURS, Some("b"))];
        let snapshot = Snapshot::new(vec![with_tls("late", 9), with_tls("early", 1)], classes, vec![api_service()], vec![], vec![secret]);
        let plan = plan(&snapshot, &[backend("ns", "b")], OURS);
        let inputs = &plan.groups[&key("ns", "b")];
        assert_eq!(inputs.iter().map(|i| i.source.name.as_str()).collect::<Vec<_>>(), vec!["early", "late"]);
        assert_eq!(inputs[0].document["ssls"].as_array().unwrap().len(), 1);
        assert!(inputs[1].document.get("ssls").is_none());
        assert_eq!(inputs[0].ssl_ids.len(), 1);
        assert_eq!(inputs[1].ssl_ids, inputs[0].ssl_ids, "the later Ingress still depends on the shared ssl");
    }
}
