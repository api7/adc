//! Which Ingresses belong to this controller and which `ADCBackend` they use.

use std::sync::Arc;

use k8s_openapi::api::networking::v1::{Ingress, IngressClass};

use super::Issue;
use crate::groups::GroupKey;

/// The class annotation Ingresses carried before `spec.ingressClassName`.
const LEGACY_CLASS_ANNOTATION: &str = "kubernetes.io/ingress.class";
const DEFAULT_CLASS_ANNOTATION: &str = "ingressclass.kubernetes.io/is-default-class";

pub enum Ownership {
    NotMine,
    Mine(Arc<IngressClass>),
}

/// Only an Ingress that names a class of this controller, or names none while
/// this controller owns the default class, is mine.
pub fn ownership(ingress: &Ingress, classes: &[Arc<IngressClass>], controller: &str) -> Ownership {
    let owned = |class: &&Arc<IngressClass>| is_owned(class, controller);
    let named = ingress
        .spec
        .as_ref()
        .and_then(|spec| spec.ingress_class_name.clone())
        .or_else(|| ingress.metadata.annotations.as_ref()?.get(LEGACY_CLASS_ANNOTATION).cloned());
    let found = match named {
        Some(name) => classes.iter().filter(owned).find(|class| class.metadata.name.as_deref() == Some(name.as_str())),
        None => default_classes(classes, controller).into_iter().next(),
    };
    match found {
        Some(class) => Ownership::Mine(class.clone()),
        None => Ownership::NotMine,
    }
}

fn is_owned(class: &Arc<IngressClass>, controller: &str) -> bool {
    class.spec.as_ref().and_then(|spec| spec.controller.as_deref()) == Some(controller)
}

/// The default classes of this controller, the first by name first.
pub fn default_classes<'a>(classes: &'a [Arc<IngressClass>], controller: &str) -> Vec<&'a Arc<IngressClass>> {
    let is_default = |class: &Arc<IngressClass>| {
        class.metadata.annotations.as_ref().and_then(|a| a.get(DEFAULT_CLASS_ANNOTATION)).is_some_and(|v| v == "true")
    };
    let mut defaults: Vec<&Arc<IngressClass>> = classes.iter().filter(|class| is_owned(class, controller) && is_default(class)).collect();
    defaults.sort_by(|a, b| a.metadata.name.cmp(&b.metadata.name));
    defaults
}

/// The `ADCBackend` an `IngressClass` points at through `spec.parameters`.
pub fn backend_of(class: &IngressClass) -> Result<GroupKey, Issue> {
    let name = class.metadata.name.as_deref().unwrap_or_default();
    let invalid = |why: &str| Issue::new("ParametersInvalid", format!("IngressClass {name}: {why}"));
    let Some(parameters) = class.spec.as_ref().and_then(|spec| spec.parameters.as_ref()) else {
        return Err(Issue::new("ParametersMissing", format!("IngressClass {name} has no spec.parameters")));
    };
    if parameters.api_group.as_deref() != Some("adc.api7.ai") || parameters.kind != "ADCBackend" {
        return Err(invalid("spec.parameters must reference an ADCBackend of group adc.api7.ai"));
    }
    if parameters.scope.as_deref() != Some("Namespace") {
        return Err(invalid("spec.parameters.scope must be Namespace"));
    }
    let Some(namespace) = parameters.namespace.clone() else {
        return Err(invalid("spec.parameters.namespace is required"));
    };
    Ok(GroupKey { namespace, backend: parameters.name.clone() })
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::ingress::DEFAULT_CONTROLLER_NAME;

    fn class(name: &str, controller: &str, default: bool) -> Arc<IngressClass> {
        let annotations = if default { json!({ DEFAULT_CLASS_ANNOTATION: "true" }) } else { json!({}) };
        Arc::new(
            serde_json::from_value(json!({
                "metadata": { "name": name, "annotations": annotations },
                "spec": { "controller": controller },
            }))
            .unwrap(),
        )
    }

    fn ingress(class_name: Option<&str>, legacy: Option<&str>) -> Ingress {
        let mut value = json!({ "metadata": { "name": "web", "namespace": "ns" }, "spec": {} });
        if let Some(name) = class_name {
            value["spec"]["ingressClassName"] = json!(name);
        }
        if let Some(name) = legacy {
            value["metadata"]["annotations"] = json!({ LEGACY_CLASS_ANNOTATION: name });
        }
        serde_json::from_value(value).unwrap()
    }

    fn mine(ownership: Ownership) -> Option<String> {
        match ownership {
            Ownership::Mine(class) => class.metadata.name.clone(),
            Ownership::NotMine => None,
        }
    }

    const OURS: &str = DEFAULT_CONTROLLER_NAME;
    const OTHER: &str = "traefik.io/ingress-controller";

    #[test]
    fn class_naming_this_controller_owns_its_ingresses() {
        let classes = [class("ours", OURS, false)];
        assert_eq!(mine(ownership(&ingress(Some("ours"), None), &classes, OURS)).as_deref(), Some("ours"));
    }

    #[test]
    fn class_of_another_controller_is_not_mine() {
        let classes = [class("theirs", OTHER, false)];
        assert_eq!(mine(ownership(&ingress(Some("theirs"), None), &classes, OURS)), None);
    }

    #[test]
    fn unknown_class_name_is_not_mine() {
        let classes = [class("ours", OURS, false)];
        assert_eq!(mine(ownership(&ingress(Some("missing"), None), &classes, OURS)), None);
    }

    #[test]
    fn custom_controller_name_is_honored() {
        let classes = [class("ours", OURS, false), class("custom", "example.com/a", false)];
        assert_eq!(mine(ownership(&ingress(Some("custom"), None), &classes, "example.com/a")).as_deref(), Some("custom"));
        assert_eq!(mine(ownership(&ingress(Some("ours"), None), &classes, "example.com/a")), None);
    }

    #[test]
    fn no_class_name_uses_the_default_class_when_it_is_ours() {
        let classes = [class("ours", OURS, true)];
        assert_eq!(mine(ownership(&ingress(None, None), &classes, OURS)).as_deref(), Some("ours"));
    }

    #[test]
    fn no_class_name_is_not_mine_when_the_default_class_is_another_controllers() {
        let classes = [class("ours", OURS, false), class("theirs", OTHER, true)];
        assert_eq!(mine(ownership(&ingress(None, None), &classes, OURS)), None);
    }

    #[test]
    fn several_default_classes_of_ours_pick_the_first_by_name() {
        let classes = [class("b", OURS, true), class("a", OURS, true)];
        assert_eq!(mine(ownership(&ingress(None, None), &classes, OURS)).as_deref(), Some("a"));
    }

    #[test]
    fn legacy_annotation_names_the_class_when_the_spec_field_is_absent() {
        let classes = [class("ours", OURS, false)];
        assert_eq!(mine(ownership(&ingress(None, Some("ours")), &classes, OURS)).as_deref(), Some("ours"));
    }

    #[test]
    fn legacy_annotation_for_another_class_blocks_the_default() {
        let classes = [class("ours", OURS, true)];
        assert_eq!(mine(ownership(&ingress(None, Some("traefik")), &classes, OURS)), None);
    }

    #[test]
    fn spec_field_wins_over_the_legacy_annotation() {
        let classes = [class("ours", OURS, false), class("theirs", OTHER, false)];
        assert_eq!(mine(ownership(&ingress(Some("ours"), Some("theirs")), &classes, OURS)).as_deref(), Some("ours"));
        assert_eq!(mine(ownership(&ingress(Some("theirs"), Some("ours")), &classes, OURS)), None);
    }

    fn with_parameters(parameters: serde_json::Value) -> IngressClass {
        serde_json::from_value(json!({
            "metadata": { "name": "ours" },
            "spec": { "controller": OURS, "parameters": parameters },
        }))
        .unwrap()
    }

    #[test]
    fn backend_of_reads_a_namespaced_adcbackend_parameter() {
        let class = with_parameters(json!({
            "apiGroup": "adc.api7.ai", "kind": "ADCBackend", "name": "b", "scope": "Namespace", "namespace": "ns",
        }));
        assert_eq!(backend_of(&class).unwrap(), GroupKey { namespace: "ns".into(), backend: "b".into() });
    }

    #[test]
    fn backend_of_reports_missing_wrong_kind_and_missing_namespace() {
        let none: IngressClass =
            serde_json::from_value(json!({ "metadata": { "name": "ours" }, "spec": { "controller": OURS } })).unwrap();
        assert_eq!(backend_of(&none).unwrap_err().reason, "ParametersMissing");
        let kind = with_parameters(json!({ "apiGroup": "adc.api7.ai", "kind": "Other", "name": "b", "scope": "Namespace", "namespace": "ns" }));
        assert_eq!(backend_of(&kind).unwrap_err().reason, "ParametersInvalid");
        let namespace = with_parameters(json!({ "apiGroup": "adc.api7.ai", "kind": "ADCBackend", "name": "b", "scope": "Namespace" }));
        assert_eq!(backend_of(&namespace).unwrap_err().reason, "ParametersInvalid");
    }
}
