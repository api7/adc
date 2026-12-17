//! Consumer-group resource tests. Real network calls against a live APISIX.
//! Requires `docker compose up -d` in `e2e/apisix` (see `e2e_apisix.rs`).
//!
//! Ignored by default; run with
//! `cargo test -p adc-backend-apisix --test e2e_resource_consumer_group -- --ignored --test-threads=1`.

use adc_sdk::Backend as _;
use adc_sdk::{BackendSyncOptions, Event, EventKind, ResourceType};
use serde_json::json;

mod common;
use common::backend;

fn create(rt: ResourceType, id: &str, new_value: serde_json::Value) -> Event {
    Event::new(rt, EventKind::Create { new_value }, id, id)
}

fn update(rt: ResourceType, id: &str, new_value: serde_json::Value) -> Event {
    Event::new(
        rt,
        EventKind::Update {
            old_value: json!({}),
            new_value,
            diff: None,
        },
        id,
        id,
    )
}

fn delete(rt: ResourceType, id: &str) -> Event {
    Event::new(
        rt,
        EventKind::Delete {
            old_value: json!({}),
        },
        id,
        id,
    )
}

#[tokio::test]
#[ignore]
async fn syncs_and_dumps_a_consumer_group_with_flat_group_id_membership() {
    let group_id = "engineers";
    let consumer_username = "jdoe";
    let backend = backend();

    let results = backend
        .sync(
            vec![
                create(
                    ResourceType::ConsumerGroup,
                    group_id,
                    json!({
                        "id": group_id,
                        "name": group_id,
                        "plugins": {
                            "limit-count": {
                                "count": 200,
                                "time_window": 60,
                                "rejected_code": 503,
                                "group": "grp_engineers"
                            }
                        }
                    }),
                ),
                create(
                    ResourceType::Consumer,
                    consumer_username,
                    json!({
                        "username": consumer_username,
                        "group_id": group_id,
                    }),
                ),
            ],
            BackendSyncOptions::default(),
        )
        .await
        .unwrap();
    for result in &results {
        assert!(result.success, "{:?}", result.error);
    }

    let config = backend.dump().await.unwrap();
    let groups = config.consumer_groups.expect("consumer_groups in dump");
    let group = groups
        .iter()
        .find(|g| g.id.as_deref() == Some(group_id))
        .expect("engineers group should be dumped");
    assert_eq!(group.name, group_id);

    let consumers = config.consumers.expect("consumers in dump");
    let consumer = consumers
        .iter()
        .find(|c| c.username == consumer_username)
        .expect("jdoe should be dumped");
    assert_eq!(consumer.group_id.as_deref(), Some(group_id));

    let results = backend
        .sync(
            vec![update(
                ResourceType::Consumer,
                consumer_username,
                json!({ "username": consumer_username }),
            )],
            BackendSyncOptions::default(),
        )
        .await
        .unwrap();
    assert!(results[0].success, "{:?}", results[0].error);

    let config = backend.dump().await.unwrap();
    let consumer = config
        .consumers
        .unwrap()
        .into_iter()
        .find(|c| c.username == consumer_username)
        .unwrap();
    assert!(
        consumer.group_id.is_none(),
        "clearing group_id should dump without membership"
    );

    let results = backend
        .sync(
            vec![
                delete(ResourceType::Consumer, consumer_username),
                delete(ResourceType::ConsumerGroup, group_id),
            ],
            BackendSyncOptions::default(),
        )
        .await
        .unwrap();
    for result in &results {
        assert!(result.success, "{:?}", result.error);
    }

    let config = backend.dump().await.unwrap();
    assert!(
        config
            .consumer_groups
            .as_ref()
            .map(|g| g.iter().all(|g| g.id.as_deref() != Some(group_id)))
            .unwrap_or(true)
    );
    assert!(
        config
            .consumers
            .as_ref()
            .map(|c| c.iter().all(|c| c.username != consumer_username))
            .unwrap_or(true)
    );
}
