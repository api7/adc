//! Stamps the managed labels onto a configuration before it is parsed.

use std::collections::HashMap;

use serde_json::{Map, Value};

const TOP_LEVEL: &[&str] = &["services", "ssls", "consumers", "consumer_groups"];

/// Merges `labels` into the `labels` of every top-level resource and of the
/// routes, stream routes and consumers nested under them. `labels` wins on
/// a key conflict.
pub fn stamp(config: &mut Value, labels: &HashMap<String, String>) {
    if labels.is_empty() {
        return;
    }
    let Value::Object(root) = config else { return };
    for key in TOP_LEVEL {
        let Some(Value::Array(items)) = root.get_mut(*key) else { continue };
        for item in items {
            set(item, labels);
            let nested: &[&str] = match *key {
                "services" => &["routes", "stream_routes"],
                "consumer_groups" => &["consumers"],
                _ => &[],
            };
            for nested_key in nested {
                if let Some(Value::Array(children)) = item.get_mut(*nested_key) {
                    for child in children {
                        set(child, labels);
                    }
                }
            }
        }
    }
}

fn set(resource: &mut Value, labels: &HashMap<String, String>) {
    let Value::Object(map) = resource else { return };
    let entry = map.entry("labels").or_insert(Value::Null);
    if entry.is_null() {
        *entry = Value::Object(Map::new());
    }
    if let Value::Object(existing) = entry {
        for (key, value) in labels {
            existing.insert(key.clone(), Value::String(value.clone()));
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn stamp_applies_selector_labels_to_nested_routes() {
        let mut config = json!({
            "services": [{"name": "s", "labels": {"keep": "1"}, "routes": [{"name": "r"}]}]
        });
        let labels = HashMap::from([("team".to_string(), "a".to_string())]);
        stamp(&mut config, &labels);
        assert_eq!(config["services"][0]["labels"], json!({"keep": "1", "team": "a"}));
        assert_eq!(config["services"][0]["routes"][0]["labels"], json!({"team": "a"}));
    }

    #[test]
    fn stamp_replaces_a_null_labels_value() {
        let mut config = json!({"services": [{"name": "s", "labels": null}]});
        stamp(&mut config, &HashMap::from([("team".to_string(), "a".to_string())]));
        assert_eq!(config["services"][0]["labels"], json!({"team": "a"}));
    }

    #[test]
    fn stamp_overrides_a_conflicting_label() {
        let mut config = json!({"services": [{"name": "s", "labels": {"team": "x"}}]});
        stamp(&mut config, &HashMap::from([("team".to_string(), "a".to_string())]));
        assert_eq!(config["services"][0]["labels"]["team"], "a");
    }
}
