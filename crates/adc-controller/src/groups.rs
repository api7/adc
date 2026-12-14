//! Which `ADCBackend` each `ADCConfig` is pushed to.

use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;

use kube::ResourceExt;

use crate::crd::{ADCBackend, ADCConfig};

/// One `ADCBackend`, which is also one group of configs.
#[derive(Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Debug)]
pub struct GroupKey {
    pub namespace: String,
    pub backend: String,
}

/// Why a config has no backend to be pushed to.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Unresolved {
    NoBackendRef,
    /// The referenced `ADCBackend` does not exist in the config's namespace.
    NotFound,
}

pub struct Plan {
    /// Configs whose `ADCBackend` exists, by backend.
    pub groups: BTreeMap<GroupKey, Vec<Arc<ADCConfig>>>,
    pub unresolved: Vec<(Arc<ADCConfig>, Unresolved)>,
}

/// Every backend is a group. A config only sees the backends of its own namespace.
pub fn plan(crs: &[Arc<ADCConfig>], backends: &[Arc<ADCBackend>]) -> Plan {
    let existing: HashSet<(String, String)> =
        backends.iter().map(|backend| (backend.namespace().unwrap_or_default(), backend.name_any())).collect();
    let mut plan = Plan { groups: BTreeMap::new(), unresolved: Vec::new() };
    // A backend without sources still counts: the last source going away empties its gateway.
    for backend in backends {
        plan.groups.entry(GroupKey { namespace: backend.namespace().unwrap_or_default(), backend: backend.name_any() }).or_default();
    }
    for cr in crs {
        let namespace = cr.namespace().unwrap_or_default();
        match &cr.spec.backend_ref {
            None => plan.unresolved.push((cr.clone(), Unresolved::NoBackendRef)),
            Some(reference) if existing.contains(&(namespace.clone(), reference.name.clone())) => {
                plan.groups.entry(GroupKey { namespace, backend: reference.name.clone() }).or_default().push(cr.clone());
            }
            Some(_) => plan.unresolved.push((cr.clone(), Unresolved::NotFound)),
        }
    }
    plan
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::crd::{ADCBackend, ADCConfig, ADCConfigSpec, BackendRef};

    fn config(namespace: &str, name: &str, backend: Option<&str>) -> Arc<ADCConfig> {
        let mut cr = ADCConfig::new(
            name,
            ADCConfigSpec {
                config: Some("{}".into()),
                config_object: None,
                backend_ref: backend.map(|name| BackendRef { name: name.into() }),
            },
        );
        cr.metadata.namespace = Some(namespace.into());
        Arc::new(cr)
    }

    fn backend(namespace: &str, name: &str) -> Arc<ADCBackend> {
        let spec = adc_sdk::yaml::from_str("type: apisix\nservers: [http://gw:9180]\ntoken: {value: t}\n").unwrap();
        let mut backend = ADCBackend::new(name, spec);
        backend.metadata.namespace = Some(namespace.into());
        Arc::new(backend)
    }

    fn key(namespace: &str, name: &str) -> GroupKey {
        GroupKey { namespace: namespace.into(), backend: name.into() }
    }

    #[test]
    fn plan_groups_configs_by_their_backend() {
        let crs = [config("ns", "a", Some("one")), config("ns", "b", Some("two")), config("ns", "c", Some("one"))];
        let plan = plan(&crs, &[backend("ns", "one"), backend("ns", "two")]);
        assert_eq!(plan.groups[&key("ns", "one")].len(), 2);
        assert_eq!(plan.groups[&key("ns", "two")].len(), 1);
        assert!(plan.unresolved.is_empty());
    }

    #[test]
    fn plan_ignores_a_backend_in_another_namespace() {
        let crs = [config("team-a", "a", Some("shared"))];
        let plan = plan(&crs, &[backend("team-b", "shared")]);
        assert!(plan.groups.values().all(Vec::is_empty));
        assert_eq!(plan.unresolved.len(), 1);
        assert!(matches!(plan.unresolved[0].1, Unresolved::NotFound));
    }

    #[test]
    fn plan_marks_a_config_without_a_reference() {
        let crs = [config("ns", "a", None)];
        let plan = plan(&crs, &[backend("ns", "one")]);
        assert!(plan.groups.values().all(Vec::is_empty));
        assert!(matches!(plan.unresolved[0].1, Unresolved::NoBackendRef));
    }

    #[test]
    fn plan_keeps_an_empty_group_for_a_backend_nobody_references() {
        let plan = plan(&[], &[backend("ns", "idle")]);
        assert!(plan.groups[&key("ns", "idle")].is_empty());
    }
}
