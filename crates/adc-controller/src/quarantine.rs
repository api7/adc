//! Resources the controller refuses to push until their content changes.

use std::collections::{BTreeMap, HashMap, HashSet};

use adc_sdk::{Event, EventType, ResourceType};
use serde_json::Value;
use sha1::{Digest, Sha1};

use crate::crd::QuarantinedResource;
use crate::merge::ResourceKey;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub content_hash: String,
    pub message: String,
}

#[derive(Debug, Clone, Default)]
pub struct Quarantine {
    entries: BTreeMap<ResourceKey, Entry>,
}

impl Quarantine {
    pub fn insert(&mut self, key: ResourceKey, content_hash: String, message: String) {
        self.entries.insert(key, Entry { content_hash, message });
    }

    pub fn contains(&self, key: &ResourceKey) -> bool {
        self.entries.contains_key(key)
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn entries(&self) -> impl Iterator<Item = (&ResourceKey, &Entry)> {
        self.entries.iter()
    }

    /// Drops every entry whose message starts with `prefix`.
    pub fn remove_with_prefix(&mut self, prefix: &str) {
        self.entries.retain(|_, entry| !entry.message.starts_with(prefix));
    }

    /// Keeps only entries whose resource still has the same content.
    pub fn release_changed(&mut self, desired: &HashMap<ResourceKey, String>) {
        self.entries.retain(|key, entry| desired.get(key) == Some(&entry.content_hash));
    }

    pub fn from_status(items: &[QuarantinedResource]) -> Self {
        let mut quarantine = Self::default();
        for item in items {
            let Ok(resource_type) = item.resource_type.parse() else { continue };
            quarantine.insert(
                ResourceKey { resource_type, id: item.id.clone() },
                item.content_hash.clone(),
                item.message.clone(),
            );
        }
        quarantine
    }

    pub fn to_status(&self) -> Vec<QuarantinedResource> {
        self.entries
            .iter()
            .map(|(key, entry)| QuarantinedResource {
                resource_type: key.resource_type.to_string(),
                id: key.id.clone(),
                content_hash: entry.content_hash.clone(),
                message: entry.message.clone(),
            })
            .collect()
    }
}

/// Hash of what the event would write, independent of JSON key order.
/// `None` for a delete.
pub fn content_hash(event: &Event) -> Option<String> {
    event.kind.new_value().map(value_hash)
}

/// Sha1 of a JSON value with object keys sorted at every depth.
pub fn value_hash(value: &Value) -> String {
    let mut text = String::new();
    canonical(value, &mut text);
    Sha1::digest(text.as_bytes()).iter().map(|byte| format!("{byte:02x}")).collect()
}

fn canonical(value: &Value, out: &mut String) {
    match value {
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            out.push('{');
            for key in keys {
                out.push_str(&Value::String(key.clone()).to_string());
                out.push(':');
                canonical(&map[key], out);
                out.push(',');
            }
            out.push('}');
        }
        Value::Array(items) => {
            out.push('[');
            for item in items {
                canonical(item, out);
                out.push(',');
            }
            out.push(']');
        }
        other => out.push_str(&other.to_string()),
    }
}

/// The top-level type that owns a nested resource of type `child`.
fn parent_type(child: ResourceType) -> ResourceType {
    match child {
        ResourceType::ConsumerCredential => ResourceType::Consumer,
        _ => ResourceType::Service,
    }
}

/// Drops the create and update events of quarantined resources. Deletes are
/// never dropped, so removing a bad resource from a config still cleans the
/// gateway. When a top-level create is dropped, the creates nested under it
/// are dropped too, so no orphan is left behind.
pub fn filter_events(events: Vec<Event>, quarantine: &Quarantine, failed_creates: &HashSet<ResourceKey>) -> Vec<Event> {
    let blocked = |event: &Event| {
        let key = ResourceKey { resource_type: event.resource_type, id: event.resource_id.clone() };
        event.event_type() != EventType::Delete && (quarantine.contains(&key) || failed_creates.contains(&key))
    };
    let dropped_parents: HashSet<(ResourceType, String)> = events
        .iter()
        .filter(|e| e.event_type() == EventType::Create && e.parent_id.is_none() && blocked(e))
        .map(|e| (e.resource_type, e.resource_id.clone()))
        .collect();
    events
        .into_iter()
        .filter(|event| {
            if blocked(event) {
                return false;
            }
            let orphaned = event.event_type() == EventType::Create
                && event.parent_id.as_ref().is_some_and(|parent| {
                    dropped_parents.contains(&(parent_type(event.resource_type), parent.clone()))
                });
            !orphaned
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use std::collections::{HashMap, HashSet};

    use adc_sdk::{Event, EventKind, ResourceType};
    use serde_json::json;

    use super::*;
    use crate::crd::QuarantinedResource;
    use crate::merge::ResourceKey;

    fn key(t: ResourceType, id: &str) -> ResourceKey {
        ResourceKey { resource_type: t, id: id.into() }
    }

    fn create(t: ResourceType, id: &str, parent: Option<&str>) -> Event {
        let mut e = Event::new(t, EventKind::Create { new_value: json!({"id": id}) }, id, id);
        e.parent_id = parent.map(str::to_string);
        e
    }

    #[test]
    fn a_blocked_service_does_not_drop_credentials_of_a_consumer_with_the_same_id() {
        let mut q = Quarantine::default();
        q.insert(key(ResourceType::Service, "bob"), "h".into(), "bad".into());
        let events = vec![
            create(ResourceType::Service, "bob", None),
            create(ResourceType::Consumer, "bob", None),
            create(ResourceType::ConsumerCredential, "cred", Some("bob")),
            create(ResourceType::Route, "r", Some("bob")),
        ];
        let kept = filter_events(events, &q, &HashSet::new());
        let kept: Vec<_> = kept.iter().map(|e| (e.resource_type, e.resource_id.as_str())).collect();
        assert_eq!(kept, vec![(ResourceType::Consumer, "bob"), (ResourceType::ConsumerCredential, "cred")]);
    }

    fn update(t: ResourceType, id: &str) -> Event {
        Event::new(
            t,
            EventKind::Update { old_value: json!({"v": 1}), new_value: json!({"v": 2}), diff: None },
            id,
            id,
        )
    }

    fn delete(t: ResourceType, id: &str) -> Event {
        Event::new(t, EventKind::Delete { old_value: json!({}) }, id, id)
    }

    fn quarantined(keys: &[ResourceKey]) -> Quarantine {
        let mut q = Quarantine::default();
        for k in keys {
            q.insert(k.clone(), "h".into(), "bad".into());
        }
        q
    }

    #[test]
    fn delete_events_are_never_filtered() {
        let q = quarantined(&[key(ResourceType::Service, "s")]);
        let out = filter_events(vec![delete(ResourceType::Service, "s")], &q, &HashSet::new());
        assert_eq!(out.len(), 1);
    }

    #[test]
    fn update_and_create_of_a_quarantined_resource_are_dropped() {
        let q = quarantined(&[key(ResourceType::Service, "a"), key(ResourceType::Service, "b")]);
        let events = vec![update(ResourceType::Service, "a"), create(ResourceType::Service, "b", None)];
        assert!(filter_events(events, &q, &HashSet::new()).is_empty());
    }

    #[test]
    fn child_creates_of_a_quarantined_created_parent_are_dropped() {
        let q = quarantined(&[key(ResourceType::Service, "s")]);
        let events = vec![
            create(ResourceType::Service, "s", None),
            create(ResourceType::Route, "r", Some("s")),
            create(ResourceType::Upstream, "u", Some("s")),
            create(ResourceType::Service, "other", None),
        ];
        let out = filter_events(events, &q, &HashSet::new());
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].resource_id, "other");
    }

    #[test]
    fn child_updates_survive_when_parent_update_is_quarantined() {
        let q = quarantined(&[key(ResourceType::Service, "s")]);
        let events = vec![update(ResourceType::Service, "s"), update(ResourceType::Route, "r")];
        let out = filter_events(events, &q, &HashSet::new());
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].resource_id, "r");
    }

    #[test]
    fn failed_parent_create_drops_child_creates() {
        let failed = HashSet::from([key(ResourceType::Service, "s")]);
        let events = vec![create(ResourceType::Service, "s", None), create(ResourceType::Route, "r", Some("s"))];
        assert!(filter_events(events, &Quarantine::default(), &failed).is_empty());
    }

    #[test]
    fn release_changed_removes_entries_whose_hash_differs() {
        let mut q = Quarantine::default();
        q.insert(key(ResourceType::Service, "s"), "old".into(), "bad".into());
        q.release_changed(&HashMap::from([(key(ResourceType::Service, "s"), "new".to_string())]));
        assert!(!q.contains(&key(ResourceType::Service, "s")));
    }

    #[test]
    fn release_changed_keeps_entries_whose_hash_is_unchanged() {
        let mut q = Quarantine::default();
        q.insert(key(ResourceType::Service, "s"), "same".into(), "bad".into());
        q.release_changed(&HashMap::from([(key(ResourceType::Service, "s"), "same".to_string())]));
        assert!(q.contains(&key(ResourceType::Service, "s")));
    }

    #[test]
    fn release_changed_removes_entries_no_longer_desired() {
        let mut q = Quarantine::default();
        q.insert(key(ResourceType::Service, "gone"), "h".into(), "bad".into());
        q.release_changed(&HashMap::new());
        assert!(!q.contains(&key(ResourceType::Service, "gone")));
    }

    #[test]
    fn status_roundtrip() {
        let items = vec![QuarantinedResource {
            resource_type: "service".into(),
            id: "s".into(),
            content_hash: "h".into(),
            message: "bad".into(),
        }];
        let q = Quarantine::from_status(&items);
        assert!(q.contains(&key(ResourceType::Service, "s")));
        assert_eq!(q.to_status(), items);
    }

    #[test]
    fn content_hash_ignores_key_order() {
        let a = Event::new(ResourceType::Service, EventKind::Create { new_value: json!({"a": 1, "b": 2}) }, "s", "s");
        let b = Event::new(ResourceType::Service, EventKind::Create { new_value: json!({"b": 2, "a": 1}) }, "s", "s");
        assert_eq!(content_hash(&a), content_hash(&b));
        assert!(content_hash(&delete(ResourceType::Service, "s")).is_none());
    }
}
