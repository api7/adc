//! Differ v4 consumer-group cases (flat `group_id` membership).

use adc_differ::DifferV4;
use adc_sdk::{EventKind, EventType, ResourceType, utils::generate_id};
use serde_json::json;

mod common;
use common::{config, ev};

#[test]
fn creates_updates_and_deletes_a_consumer_group() {
    let local = config(json!({
        "consumer_groups": [{
            "id": "engineers",
            "name": "engineers",
            "plugins": { "limit-count": { "count": 200, "time_window": 60 } },
        }]
    }));
    let remote = config(json!({
        "consumer_groups": [{
            "id": "engineers",
            "name": "engineers",
            "plugins": { "limit-count": { "count": 100, "time_window": 60 } },
        }, {
            "id": "obsolete",
            "name": "obsolete",
        }]
    }));

    let events = DifferV4::diff(&local, &remote, None);
    assert!(
        events.iter().any(|e| {
            e.resource_type == ResourceType::ConsumerGroup
                && e.event_type() == EventType::Delete
                && e.resource_id == "obsolete"
        }),
        "{events:?}"
    );
    assert!(
        events.iter().any(|e| {
            e.resource_type == ResourceType::ConsumerGroup
                && e.event_type() == EventType::Update
                && e.resource_id == "engineers"
        }),
        "{events:?}"
    );
}

#[test]
fn creates_a_consumer_group_before_a_consumer_that_references_it() {
    let local = config(json!({
        "consumer_groups": [{ "id": "engineers", "name": "engineers" }],
        "consumers": [{ "username": "jdoe", "group_id": "engineers" }],
    }));
    let remote = config(json!({}));

    let events = DifferV4::diff(&local, &remote, None);
    let group_idx = events
        .iter()
        .position(|e| {
            e.resource_type == ResourceType::ConsumerGroup && e.event_type() == EventType::Create
        })
        .expect("expected consumer group create");
    let consumer_idx = events
        .iter()
        .position(|e| e.resource_type == ResourceType::Consumer && e.event_type() == EventType::Create)
        .expect("expected consumer create");
    assert!(
        group_idx < consumer_idx,
        "group create at {group_idx} should precede consumer create at {consumer_idx}: {events:?}"
    );
}

#[test]
fn derives_consumer_group_id_from_name_when_id_is_absent() {
    let local = config(json!({
        "consumer_groups": [{ "name": "my-group" }],
    }));
    let remote = config(json!({}));

    let expected = ev(
        ResourceType::ConsumerGroup,
        EventKind::Create {
            new_value: json!({ "name": "my-group" }),
        },
        &generate_id("my-group"),
        "my-group",
    );
    assert_eq!(DifferV4::diff(&local, &remote, None), vec![expected]);
}

#[test]
fn diffs_consumer_group_id_membership_on_a_consumer() {
    let local = config(json!({
        "consumer_groups": [{ "id": "engineers", "name": "engineers" }],
        "consumers": [{ "username": "jdoe", "group_id": "engineers" }],
    }));
    let remote = config(json!({
        "consumer_groups": [{ "id": "engineers", "name": "engineers" }],
        "consumers": [{ "username": "jdoe" }],
    }));

    let events = DifferV4::diff(&local, &remote, None);
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].resource_type, ResourceType::Consumer);
    assert_eq!(events[0].event_type(), EventType::Update);
    assert_eq!(events[0].resource_id, "jdoe");
}

#[test]
fn creates_a_consumer_group_before_a_consumer_update_that_attaches_to_it() {
    let local = config(json!({
        "consumer_groups": [{ "id": "engineers", "name": "engineers" }],
        "consumers": [{ "username": "jdoe", "group_id": "engineers" }],
    }));
    let remote = config(json!({
        "consumers": [{ "username": "jdoe" }],
    }));

    let events = DifferV4::diff(&local, &remote, None);
    let group_idx = events
        .iter()
        .position(|e| {
            e.resource_type == ResourceType::ConsumerGroup && e.event_type() == EventType::Create
        })
        .expect("expected consumer group create");
    let update_idx = events
        .iter()
        .position(|e| {
            e.resource_type == ResourceType::Consumer && e.event_type() == EventType::Update
        })
        .expect("expected consumer update");
    assert!(
        group_idx < update_idx,
        "group create at {group_idx} should precede consumer update at {update_idx}: {events:?}"
    );
}

#[test]
fn updates_a_consumer_before_deleting_its_former_group() {
    let local = config(json!({
        "consumers": [{ "username": "jdoe" }],
    }));
    let remote = config(json!({
        "consumer_groups": [{ "id": "engineers", "name": "engineers" }],
        "consumers": [{ "username": "jdoe", "group_id": "engineers" }],
    }));

    let events = DifferV4::diff(&local, &remote, None);
    let update_idx = events
        .iter()
        .position(|e| {
            e.resource_type == ResourceType::Consumer && e.event_type() == EventType::Update
        })
        .expect("expected consumer update");
    let delete_idx = events
        .iter()
        .position(|e| {
            e.resource_type == ResourceType::ConsumerGroup && e.event_type() == EventType::Delete
        })
        .expect("expected consumer group delete");
    assert!(
        update_idx < delete_idx,
        "consumer update at {update_idx} should precede group delete at {delete_idx}: {events:?}"
    );
}
