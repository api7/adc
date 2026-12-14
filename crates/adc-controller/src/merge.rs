//! Parsing every `ADCConfig`, detecting conflicts and merging the survivors.

use std::collections::HashMap;

use adc_differ::DifferV4;
use adc_sdk::resources::{Configuration, ConsumerGroup, Consumer, FlatConfiguration, Service, SSL};
use adc_sdk::{EventType, ResourceType};
use k8s_openapi::apimachinery::pkg::apis::meta::v1::Time;
use serde_json::Value;

use crate::crd::ADCConfigSpec;
use crate::labels;

/// What a merge input was read from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum SourceKind {
    Config,
    Ingress,
}

impl SourceKind {
    pub fn label(self) -> &'static str {
        match self {
            SourceKind::Config => "ADCConfig",
            SourceKind::Ingress => "Ingress",
        }
    }
}

/// Identifies one source of configuration in the cluster, an `ADCConfig` or an Ingress.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CrRef {
    pub kind: SourceKind,
    pub namespace: String,
    pub name: String,
    pub created: Option<Time>,
    pub generation: i64,
}

impl CrRef {
    /// Earlier creation wins, then namespace and name. A missing timestamp
    /// sorts last.
    pub(crate) fn sort_key(&self) -> (bool, Option<&Time>, &str, &str, SourceKind) {
        (self.created.is_none(), self.created.as_ref(), &self.namespace, &self.name, self.kind)
    }
}

/// A resource as the gateway knows it.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ResourceKey {
    pub resource_type: ResourceType,
    pub id: String,
}

/// A top-level resource and every nested resource it owns.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unit {
    pub key: ResourceKey,
    pub descendants: Vec<ResourceKey>,
}

#[derive(Debug, thiserror::Error)]
pub enum ParseError {
    #[error("exactly one of config and configObject must be set")]
    Exclusive,
    #[error("{0}")]
    Invalid(String),
}

#[derive(Debug, Clone)]
pub enum RejectReason {
    InvalidConfig(String),
    Conflict { key: ResourceKey, with: CrRef },
}

#[derive(Debug, Clone)]
pub struct Rejection {
    pub cr: CrRef,
    pub reason: RejectReason,
}

#[derive(Debug, Default)]
pub struct MergeResult {
    pub merged: Configuration,
    /// Every CR whose configuration parsed, even if some of its units conflicted.
    pub accepted: Vec<CrRef>,
    /// CRs that could not be parsed at all.
    pub rejected: Vec<Rejection>,
    /// Units dropped because an earlier CR already owns one of their keys.
    pub conflicts: Vec<Rejection>,
    /// The CR that owns each key in `merged`.
    pub owners: HashMap<ResourceKey, CrRef>,
}

pub fn parse(spec: &ADCConfigSpec, labels: &HashMap<String, String>) -> Result<Configuration, ParseError> {
    let value = match (&spec.config, &spec.config_object) {
        (Some(text), None) => adc_sdk::yaml::from_str::<Value>(text).map_err(|e| ParseError::Invalid(e.to_string()))?,
        (None, Some(object)) => object.clone(),
        _ => return Err(ParseError::Exclusive),
    };
    parse_value(value, labels)
}

/// Stamps the selector labels onto a configuration document, then parses and lints it.
pub fn parse_value(mut value: Value, labels: &HashMap<String, String>) -> Result<Configuration, ParseError> {
    labels::stamp(&mut value, labels);
    let config: Configuration = serde_json::from_value(value).map_err(|e| ParseError::Invalid(e.to_string()))?;
    let issues = adc_sdk::lint::lint(&config);
    if !issues.is_empty() {
        let text: Vec<String> = issues.iter().map(ToString::to_string).collect();
        return Err(ParseError::Invalid(text.join("; ")));
    }
    Ok(config)
}

/// One top-level item of a configuration, kept whole so it can be merged.
#[allow(clippy::large_enum_variant)]
enum Item {
    Service(Service),
    Ssl(SSL),
    Consumer(Consumer),
    ConsumerGroup(ConsumerGroup),
    GlobalRule(String, Value),
    PluginMetadata(String, Value),
}

impl Item {
    fn alone(&self) -> Configuration {
        let mut cfg = Configuration::default();
        match self {
            Item::Service(v) => cfg.services = Some(vec![v.clone()]),
            Item::Ssl(v) => cfg.ssls = Some(vec![v.clone()]),
            Item::Consumer(v) => cfg.consumers = Some(vec![v.clone()]),
            Item::ConsumerGroup(v) => cfg.consumer_groups = Some(vec![v.clone()]),
            Item::GlobalRule(k, v) => cfg.global_rules = Some([(k.clone(), v.clone())].into_iter().collect()),
            Item::PluginMetadata(k, v) => cfg.plugin_metadata = Some([(k.clone(), v.clone())].into_iter().collect()),
        }
        cfg
    }
}

fn split(cfg: &Configuration) -> Vec<Item> {
    let mut items = Vec::new();
    items.extend(cfg.services.iter().flatten().cloned().map(Item::Service));
    items.extend(cfg.ssls.iter().flatten().cloned().map(Item::Ssl));
    items.extend(cfg.consumers.iter().flatten().cloned().map(Item::Consumer));
    items.extend(cfg.consumer_groups.iter().flatten().cloned().map(Item::ConsumerGroup));
    items.extend(cfg.global_rules.iter().flatten().map(|(k, v)| Item::GlobalRule(k.clone(), v.clone())));
    items.extend(cfg.plugin_metadata.iter().flatten().map(|(k, v)| Item::PluginMetadata(k.clone(), v.clone())));
    items
}

/// The units a configuration would create on an empty gateway. Taken from
/// the differ so the ids are exactly the ones a sync uses.
pub fn units(cfg: &Configuration) -> Vec<Unit> {
    let events = DifferV4::diff(&FlatConfiguration::from(cfg.clone()), &FlatConfiguration::default(), None);
    let mut units: Vec<Unit> = events
        .iter()
        .filter(|e| e.event_type() == EventType::Create && e.parent_id.is_none())
        .map(|e| Unit {
            key: ResourceKey { resource_type: e.resource_type, id: e.resource_id.clone() },
            descendants: Vec::new(),
        })
        .collect();
    for event in events.iter().filter(|e| e.event_type() == EventType::Create) {
        let Some(parent) = &event.parent_id else { continue };
        if let Some(unit) = units.iter_mut().find(|u| &u.key.id == parent) {
            unit.descendants.push(ResourceKey { resource_type: event.resource_type, id: event.resource_id.clone() });
        }
    }
    units
}

pub fn merge(mut inputs: Vec<(CrRef, Result<Configuration, ParseError>)>) -> MergeResult {
    inputs.sort_by(|a, b| a.0.sort_key().cmp(&b.0.sort_key()));
    let mut result = MergeResult::default();
    let mut owners: HashMap<ResourceKey, CrRef> = HashMap::new();

    for (cr, parsed) in inputs {
        let cfg = match parsed {
            Ok(cfg) => cfg,
            Err(error) => {
                result.rejected.push(Rejection { cr, reason: RejectReason::InvalidConfig(error.to_string()) });
                continue;
            }
        };
        result.accepted.push(cr.clone());
        for item in split(&cfg) {
            let item_units = units(&item.alone());
            let keys: Vec<ResourceKey> = item_units
                .iter()
                .flat_map(|u| std::iter::once(u.key.clone()).chain(u.descendants.iter().cloned()))
                .collect();
            let clash = keys.iter().find_map(|k| owners.get(k).map(|owner| (k.clone(), owner.clone())));
            if let Some((key, with)) = clash {
                result.conflicts.push(Rejection { cr: cr.clone(), reason: RejectReason::Conflict { key, with } });
                continue;
            }
            for key in keys {
                owners.insert(key, cr.clone());
            }
            push(&mut result.merged, item);
        }
    }
    result.owners = owners;
    result
}

fn push(merged: &mut Configuration, item: Item) {
    match item {
        Item::Service(v) => merged.services.get_or_insert_with(Vec::new).push(v),
        Item::Ssl(v) => merged.ssls.get_or_insert_with(Vec::new).push(v),
        Item::Consumer(v) => merged.consumers.get_or_insert_with(Vec::new).push(v),
        Item::ConsumerGroup(v) => merged.consumer_groups.get_or_insert_with(Vec::new).push(v),
        Item::GlobalRule(k, v) => {
            merged.global_rules.get_or_insert_with(Default::default).insert(k, v);
        }
        Item::PluginMetadata(k, v) => {
            merged.plugin_metadata.get_or_insert_with(Default::default).insert(k, v);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use adc_sdk::ResourceType;
    use adc_sdk::resources::Configuration;
    use adc_sdk::utils::generate_id;
    use k8s_openapi::apimachinery::pkg::apis::meta::v1::Time;
    use serde_json::json;

    use super::*;
    use crate::crd::ADCConfigSpec;

    fn cr(ns: &str, name: &str, secs: Option<i64>) -> CrRef {
        CrRef {
            kind: SourceKind::Config,
            namespace: ns.into(),
            name: name.into(),
            created: secs.map(|s| Time(k8s_openapi::jiff::Timestamp::from_second(s).unwrap())),
            generation: 1,
        }
    }

    fn spec_yaml(yaml: &str) -> ADCConfigSpec {
        ADCConfigSpec { config: Some(yaml.into()), config_object: None, backend_ref: None }
    }

    fn parsed(yaml: &str) -> Result<Configuration, ParseError> {
        parse(&spec_yaml(yaml), &HashMap::new())
    }

    fn svc(name: &str) -> String {
        format!("services:\n  - name: {name}\n    upstream:\n      nodes:\n        - host: h\n          port: 80\n          weight: 1\n")
    }

    fn svc_with_route(name: &str, route: &str) -> String {
        format!("{}    routes:\n      - name: {route}\n        uris: [/x]\n", svc(name))
    }

    #[test]
    fn parse_rejects_both_and_neither() {
        let both = ADCConfigSpec { config: Some("{}".into()), config_object: Some(json!({})), backend_ref: None };
        assert!(matches!(parse(&both, &HashMap::new()), Err(ParseError::Exclusive)));
        let neither = ADCConfigSpec { config: None, config_object: None, backend_ref: None };
        assert!(matches!(parse(&neither, &HashMap::new()), Err(ParseError::Exclusive)));
    }

    #[test]
    fn parse_accepts_config_string_and_config_object_equivalently() {
        let a = parsed(&svc("s")).unwrap();
        let object = adc_sdk::yaml::from_str::<serde_json::Value>(&svc("s")).unwrap();
        let b = parse(&ADCConfigSpec { config: None, config_object: Some(object), backend_ref: None }, &HashMap::new()).unwrap();
        assert_eq!(a, b);
    }

    #[test]
    fn parse_reports_invalid_yaml() {
        assert!(matches!(parsed("services: [1"), Err(ParseError::Invalid(_))));
        assert!(matches!(parsed("unknown_field: 1"), Err(ParseError::Invalid(_))));
    }

    #[test]
    fn parse_reports_lint_violations() {
        let yaml = "services:\n  - name: s\n    path_prefix: no-slash\n    upstream:\n      nodes:\n        - host: h\n          port: 80\n          weight: 1\n";
        assert!(matches!(parsed(yaml), Err(ParseError::Invalid(message)) if message.contains("path_prefix")));
    }

    #[test]
    fn units_use_parent_dot_name_for_nested_ids() {
        let cfg = parsed(&svc_with_route("s", "r")).unwrap();
        let units = units(&cfg);
        assert_eq!(units.len(), 1);
        assert_eq!(units[0].key, ResourceKey { resource_type: ResourceType::Service, id: generate_id("s") });
        assert!(units[0].descendants.contains(&ResourceKey {
            resource_type: ResourceType::Route,
            id: generate_id("s.r")
        }));
        let other = units_of(&svc_with_route("t", "r"));
        assert_ne!(units[0].descendants, other[0].descendants);
    }

    fn units_of(yaml: &str) -> Vec<Unit> {
        units(&parsed(yaml).unwrap())
    }

    #[test]
    fn consumer_unit_id_is_username() {
        let units = units_of("consumers:\n  - username: bob\n");
        assert_eq!(units[0].key, ResourceKey { resource_type: ResourceType::Consumer, id: "bob".into() });
    }

    #[test]
    fn later_cr_with_same_service_name_is_rejected_whole_unit() {
        let a = (cr("ns", "a", Some(1)), parsed(&svc("x")));
        let b = (cr("ns", "b", Some(2)), parsed(&format!("{}{}", svc("x"), svc("y").replace("services:\n", ""))));
        let result = merge(vec![b, a]);
        assert_eq!(result.accepted.len(), 2);
        assert_eq!(result.conflicts.len(), 1);
        assert_eq!(result.conflicts[0].cr.name, "b");
        assert!(matches!(&result.conflicts[0].reason, RejectReason::Conflict { with, .. } if with.name == "a"));
        let names: Vec<_> = result.merged.services.unwrap().into_iter().map(|s| s.name).collect();
        assert_eq!(names, vec!["x", "y"]);
    }

    #[test]
    fn owners_record_the_first_cr_per_key() {
        let a = (cr("ns", "a", Some(1)), parsed(&svc("x")));
        let b = (cr("ns", "b", Some(2)), parsed(&svc("x")));
        let result = merge(vec![b, a]);
        let key = ResourceKey { resource_type: ResourceType::Service, id: generate_id("x") };
        assert_eq!(result.owners[&key].name, "a");
    }

    #[test]
    fn explicit_id_collision_is_detected() {
        let a = (cr("ns", "a", Some(1)), parsed("services:\n  - name: one\n    id: same\n"));
        let b = (cr("ns", "b", Some(2)), parsed("services:\n  - name: two\n    id: same\n"));
        let result = merge(vec![a, b]);
        assert_eq!(result.conflicts.len(), 1);
        assert_eq!(result.merged.services.unwrap().len(), 1);
    }

    #[test]
    fn same_route_name_under_different_services_does_not_conflict() {
        let a = (cr("ns", "a", Some(1)), parsed(&svc_with_route("s1", "r")));
        let b = (cr("ns", "b", Some(2)), parsed(&svc_with_route("s2", "r")));
        assert!(merge(vec![a, b]).conflicts.is_empty());
    }

    #[test]
    fn ordering_is_creation_time_then_namespace_name() {
        let a = (cr("z", "a", Some(5)), parsed(&svc("x")));
        let b = (cr("a", "b", Some(5)), parsed(&svc("x")));
        let result = merge(vec![a, b]);
        assert_eq!(result.conflicts[0].cr.namespace, "z");
    }

    #[test]
    fn invalid_cr_does_not_block_others() {
        let bad = (cr("ns", "bad", Some(1)), parsed("services: [1"));
        let good = (cr("ns", "good", Some(2)), parsed(&svc("x")));
        let result = merge(vec![bad, good]);
        assert_eq!(result.rejected.len(), 1);
        assert!(matches!(result.rejected[0].reason, RejectReason::InvalidConfig(_)));
        assert_eq!(result.accepted.len(), 1);
        assert_eq!(result.merged.services.unwrap().len(), 1);
    }

    #[test]
    fn global_rules_conflict_on_plugin_name() {
        let a = (cr("ns", "a", Some(1)), parsed("global_rules:\n  prometheus: {}\n"));
        let b = (cr("ns", "b", Some(2)), parsed("global_rules:\n  prometheus: {}\n  cors: {}\n"));
        let result = merge(vec![a, b]);
        assert_eq!(result.conflicts.len(), 1);
        let rules = result.merged.global_rules.unwrap();
        assert!(rules.contains_key("prometheus"));
    }
}
