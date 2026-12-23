//! One sync pass: diff, filter quarantined resources, dry-run, apply, and
//! converge on the resources the gateway rejects.

use std::collections::{HashMap, HashSet};

use adc_backend_core::filter_configuration_by_labels;
use adc_differ::DifferV4;
use adc_sdk::resources::{Configuration, FlatConfiguration};
use adc_sdk::{Backend, BackendError, BackendSyncOptions, Event, EventType};

use crate::crd::BackendType;
use crate::merge::ResourceKey;
use crate::quarantine::{Quarantine, content_hash, filter_events};

/// Upper bound for both the dry-run loop and the apply loop.
const MAX_ROUNDS: usize = 3;

#[derive(Debug)]
pub enum Outcome {
    /// Everything that could be pushed was pushed. `quarantine` is the set
    /// of resources left out.
    Synced { quarantine: Quarantine },
    /// The gateway already matches the desired state.
    Skipped { quarantine: Quarantine },
    /// The pass failed and no single resource is to blame, or it did not
    /// converge. The caller retries with backoff. `quarantine` is what the
    /// pass knew when it stopped, so a failed pass does not forget it.
    Rejected { message: String, quarantine: Quarantine },
}

/// Marks a quarantine entry as a collision with a resource the selector
/// does not cover, so it is re-evaluated on every round.
const FOREIGN_PREFIX: &str = "id is used by a resource outside the label selector";

/// Keys of everything on the gateway that the selector hides.
fn foreign_keys(all: &Configuration, visible: &Configuration) -> HashSet<ResourceKey> {
    let keys = |config: &Configuration| -> HashSet<ResourceKey> {
        let empty = FlatConfiguration::from(Configuration::default());
        DifferV4::diff(&FlatConfiguration::from(config.clone()), &empty, None).iter().map(key_of).collect()
    };
    let visible = keys(visible);
    keys(all).into_iter().filter(|key| !visible.contains(key)).collect()
}

/// Quarantines a resource and says so in the log.
fn hold(quarantine: &mut Quarantine, key: ResourceKey, hash: String, message: String) {
    tracing::warn!(resource_type = ?key.resource_type, id = %key.id, %message, "quarantined resource");
    quarantine.insert(key, hash, message);
}

fn key_of(event: &Event) -> ResourceKey {
    ResourceKey { resource_type: event.resource_type, id: event.resource_id.clone() }
}

fn desired_hashes(events: &[Event]) -> HashMap<ResourceKey, String> {
    events.iter().filter_map(|e| content_hash(e).map(|hash| (key_of(e), hash))).collect()
}

pub async fn run_pass(
    backend: &dyn Backend,
    kind: BackendType,
    desired: &Configuration,
    selector: &HashMap<String, String>,
    mut quarantine: Quarantine,
) -> Result<Outcome, BackendError> {
    let default_value = backend.default_value().await?;
    let local = FlatConfiguration::from(desired.clone());
    let mut pushed_any = false;

    for round in 1..=MAX_ROUNDS {
        let remote = match adc_backend_core::in_phase("dump", backend.dump()).await {
            Ok(remote) => remote,
            Err(error) => return Ok(Outcome::Rejected { message: error.to_string(), quarantine }),
        };
        let mut visible = remote.clone();
        filter_configuration_by_labels(&mut visible, selector);
        let foreign = foreign_keys(&remote, &visible);
        let remote = FlatConfiguration::from(visible);
        let events = adc_backend_core::phase_span("diff").in_scope(|| DifferV4::diff(&local, &remote, Some(&default_value)));
        tracing::debug!(round, events = events.len(), foreign = foreign.len(), "diffed the desired state against the gateway");
        quarantine.remove_with_prefix(FOREIGN_PREFIX);
        quarantine.release_changed(&desired_hashes(&events));
        for event in events.iter().filter(|e| e.event_type() == EventType::Create) {
            let key = key_of(event);
            if let (true, Some(hash)) = (foreign.contains(&key), content_hash(event)) {
                hold(&mut quarantine, key, hash, format!("{FOREIGN_PREFIX}: {}", event.resource_id));
            }
        }

        let filtered = match dry_run(backend, &events, &mut quarantine).await? {
            Ok(filtered) => filtered,
            Err(message) => return Ok(Outcome::Rejected { message, quarantine }),
        };
        if filtered.is_empty() {
            return Ok(if pushed_any { Outcome::Synced { quarantine } } else { Outcome::Skipped { quarantine } });
        }

        tracing::info!(round, events = filtered.len(), "pushing events to the gateway");
        let opts = BackendSyncOptions { concurrent: None, exit_on_failure: Some(false) };
        let results = match adc_backend_core::in_sync_phase(backend.sync(filtered, opts)).await {
            Ok(results) => results,
            Err(error) => return Ok(Outcome::Rejected { message: error.to_string(), quarantine }),
        };
        pushed_any = true;

        let failures: Vec<_> = results.iter().filter(|r| !r.success).collect();
        tracing::debug!(round, results = results.len(), failed = failures.len(), "the gateway answered");
        if failures.is_empty() {
            return Ok(Outcome::Synced { quarantine });
        }
        let message = failures
            .iter()
            .filter_map(|f| f.error.as_ref().map(ToString::to_string))
            .collect::<Vec<_>>()
            .join("; ");
        let unattributable = kind == BackendType::ApisixStandalone
            || failures.iter().any(|f| f.event.as_ref().is_none_or(|e| e.event_type() == EventType::Delete));
        if unattributable {
            return Ok(Outcome::Rejected { message, quarantine });
        }

        let failed_parent_creates: HashSet<&str> = failures
            .iter()
            .filter_map(|f| f.event.as_ref())
            .filter(|e| e.event_type() == EventType::Create && e.parent_id.is_none())
            .map(|e| e.resource_id.as_str())
            .collect();
        let mut added = false;
        for failure in &failures {
            let (Some(event), Some(error)) = (&failure.event, &failure.error) else { continue };
            let cascaded = event.parent_id.as_deref().is_some_and(|p| failed_parent_creates.contains(p));
            if error.is_retriable() || cascaded {
                continue;
            }
            if let Some(hash) = content_hash(event) {
                hold(&mut quarantine, key_of(event), hash, error.to_string());
                added = true;
            }
        }
        if !added {
            return Ok(Outcome::Rejected { message, quarantine });
        }
    }
    Ok(Outcome::Rejected { message: "the gateway kept rejecting resources after several rounds".into(), quarantine })
}

/// Quarantines whatever `validate` reports and returns the events that are
/// left to push. `Err(message)` when the dry-run cannot attribute a failure
/// or keeps finding new ones. A backend without validate is not an error.
async fn dry_run(
    backend: &dyn Backend,
    events: &[Event],
    quarantine: &mut Quarantine,
) -> Result<Result<Vec<Event>, String>, BackendError> {
    let mut rounds = 0;
    loop {
        let filtered = filter_events(events.to_vec(), quarantine, &HashSet::new());
        if filtered.is_empty() {
            return Ok(Ok(filtered));
        }
        let result = match backend.validate(&filtered).await {
            Err(BackendError::Unsupported(_)) => return Ok(Ok(filtered)),
            Err(error) => return Ok(Err(error.to_string())),
            Ok(result) => result,
        };
        if result.success {
            return Ok(Ok(filtered));
        }
        let message = result.error_message.clone().unwrap_or_else(|| "validation failed".into());
        rounds += 1;
        if rounds > MAX_ROUNDS {
            return Ok(Err(message));
        }
        let mut added = false;
        for error in &result.errors {
            let Some(event) = &error.event else { return Ok(Err(format!("{message}: {}", error.error))) };
            if let Some(hash) = content_hash(event) {
                hold(quarantine, key_of(event), hash, error.error.clone());
                added = true;
            }
        }
        if !added {
            return Ok(Err(message));
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use adc_sdk::{BackendError, EventType, ResourceType};

    use super::*;
    use crate::crd::BackendType;
    use crate::merge::ResourceKey;
    use crate::testing::*;

    fn svc_key(backend: &Scripted, name: &str) -> ResourceKey {
        let events = backend.validated.lock().unwrap().iter().flatten().cloned().collect::<Vec<_>>();
        let e = events.iter().find(|e| e.resource_name == name && e.resource_type == ResourceType::Service).unwrap();
        ResourceKey { resource_type: e.resource_type, id: e.resource_id.clone() }
    }

    async fn run(backend: &Scripted, kind: BackendType, yaml: &str, q: Quarantine) -> Outcome {
        run_pass(backend, kind, &config(yaml), &HashMap::new(), q).await.unwrap()
    }

    #[tokio::test]
    async fn resources_without_the_selector_labels_are_never_deleted() {
        let backend = Scripted::new();
        *backend.remote.lock().unwrap() = config(&service_yaml(&["foreign"]));
        let selector = HashMap::from([("owner".to_string(), "adc".to_string())]);
        let outcome = run_pass(&backend, BackendType::Apisix, &config(&service_yaml(&["ours"])), &selector, Quarantine::default())
            .await
            .unwrap();
        assert!(matches!(outcome, Outcome::Synced { .. }), "{outcome:?}");
        let pushed = backend.pushed.lock().unwrap();
        assert!(pushed[0].iter().all(|e| e.event_type() != EventType::Delete), "{pushed:?}");
    }

    fn shared_id_yaml(name: &str, labels: &str) -> String {
        format!(
            "services:\n  - name: {name}\n    id: shared\n{labels}    upstream:\n      nodes:\n        - host: h\n          port: 80\n          weight: 1\n"
        )
    }

    #[tokio::test]
    async fn a_create_that_would_overwrite_a_foreign_resource_is_held_back() {
        let backend = Scripted::new();
        *backend.remote.lock().unwrap() = config(&shared_id_yaml("theirs", ""));
        let selector = HashMap::from([("owner".to_string(), "adc".to_string())]);
        let ours = config(&shared_id_yaml("ours", "    labels:\n      owner: adc\n"));
        let outcome = run_pass(&backend, BackendType::Apisix, &ours, &selector, Quarantine::default()).await.unwrap();
        let quarantine = match outcome {
            Outcome::Skipped { quarantine } | Outcome::Synced { quarantine } => quarantine,
            other => panic!("{other:?}"),
        };
        assert!(backend.pushed.lock().unwrap().is_empty(), "nothing may be pushed over a foreign id");
        let (key, entry) = quarantine.entries().next().expect("the collision is reported");
        assert_eq!(key.id, "shared");
        assert!(entry.message.contains("outside the label selector"), "{}", entry.message);
    }

    #[tokio::test]
    async fn a_foreign_collision_clears_once_the_foreign_resource_is_gone() {
        let backend = Scripted::new();
        *backend.remote.lock().unwrap() = config(&shared_id_yaml("theirs", ""));
        let selector = HashMap::from([("owner".to_string(), "adc".to_string())]);
        let ours = config(&shared_id_yaml("ours", "    labels:\n      owner: adc\n"));
        let first = run_pass(&backend, BackendType::Apisix, &ours, &selector, Quarantine::default()).await.unwrap();
        let (Outcome::Skipped { quarantine } | Outcome::Synced { quarantine }) = first else { panic!() };

        *backend.remote.lock().unwrap() = Configuration::default();
        let second = run_pass(&backend, BackendType::Apisix, &ours, &selector, quarantine).await.unwrap();
        let Outcome::Synced { quarantine } = second else { panic!("{second:?}") };
        assert!(quarantine.is_empty());
        assert_eq!(backend.pushed.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn quarantining_a_resource_is_logged_with_the_reason() {
        let (logs, _guard) = capture_logs();
        let backend = Scripted::new();
        backend.on_validate(|events| Ok(invalid_for(events, &["bad"])));
        run(&backend, BackendType::Apisix, &service_yaml(&["good", "bad"]), Quarantine::default()).await;
        let text = logs.text();
        assert!(text.contains("quarantined resource") && text.contains("resource_type=Service"), "{text}");
        assert!(text.contains("pushing events"), "{text}");
    }

    #[tokio::test]
    async fn a_rejected_pass_keeps_what_it_already_quarantined() {
        let backend = Scripted::new();
        backend.on_validate(|events| Ok(invalid_for(events, &["bad"])));
        backend.on_sync(|events| Ok(events.iter().map(|e| failed(e, api_error(503))).collect()));
        let outcome = run(&backend, BackendType::Apisix, &service_yaml(&["good", "bad"]), Quarantine::default()).await;
        let Outcome::Rejected { quarantine, .. } = outcome else { panic!("{outcome:?}") };
        assert_eq!(quarantine.entries().count(), 1);
    }

    #[tokio::test]
    async fn a_validate_failure_after_quarantining_keeps_the_quarantine() {
        let backend = Scripted::new();
        let calls = std::sync::atomic::AtomicUsize::new(0);
        backend.on_validate(move |events| {
            if calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                Ok(invalid_for(events, &["bad"]))
            } else {
                Err(BackendError::Transport("down".into()))
            }
        });
        let outcome = run(&backend, BackendType::Apisix, &service_yaml(&["good", "bad"]), Quarantine::default()).await;
        let Outcome::Rejected { quarantine, .. } = outcome else { panic!("{outcome:?}") };
        assert_eq!(quarantine.entries().count(), 1);
    }

    #[tokio::test]
    async fn a_dump_failure_is_a_rejection_not_an_error() {
        let backend = Scripted::new();
        *backend.dump_error.lock().unwrap() = Some("down".into());
        let outcome = run(&backend, BackendType::Apisix, &service_yaml(&["a"]), Quarantine::default()).await;
        assert!(matches!(outcome, Outcome::Rejected { .. }), "{outcome:?}");
    }

    #[tokio::test]
    async fn quarantines_resources_reported_by_validate_and_pushes_the_rest() {
        let backend = Scripted::new();
        backend.on_validate(|events| Ok(invalid_for(events, &["bad"])));
        let outcome = run(&backend, BackendType::ApisixStandalone, &service_yaml(&["good", "bad"]), Quarantine::default()).await;
        let Outcome::Synced { quarantine } = outcome else { panic!("{outcome:?}") };
        assert!(quarantine.contains(&svc_key(&backend, "bad")));
        assert_eq!(backend.pushed_names(), vec![vec!["good".to_string()]]);
    }

    #[tokio::test]
    async fn validate_unsupported_falls_back_to_sync_convergence() {
        let backend = Scripted::new();
        backend.on_validate(|_| Err(BackendError::Unsupported("validate".into())));
        backend.on_sync(|events| {
            Ok(events
                .iter()
                .map(|e| if e.resource_name == "bad" { failed(e, api_error(400)) } else { all_ok(std::slice::from_ref(e)).remove(0) })
                .collect())
        });
        let outcome = run(&backend, BackendType::Apisix, &service_yaml(&["good", "bad"]), Quarantine::default()).await;
        let Outcome::Synced { quarantine } = outcome else { panic!("{outcome:?}") };
        assert_eq!(quarantine.entries().count(), 1);
        let pushed = backend.pushed_names();
        assert_eq!(pushed.len(), 2, "the second round re-diffs and pushes again");
        assert!(!pushed[1].contains(&"bad".to_string()));
    }

    #[tokio::test]
    async fn retriable_failures_are_not_quarantined() {
        let backend = Scripted::new();
        backend.on_sync(|events| Ok(events.iter().map(|e| failed(e, api_error(503))).collect()));
        let outcome = run(&backend, BackendType::Apisix, &service_yaml(&["a"]), Quarantine::default()).await;
        assert!(matches!(outcome, Outcome::Rejected { .. }), "{outcome:?}");
    }

    #[tokio::test]
    async fn child_failure_after_parent_create_failure_is_not_quarantined() {
        let backend = Scripted::new();
        backend.on_validate(|_| Err(BackendError::Unsupported("validate".into())));
        let yaml = format!("{}    routes:\n      - name: r\n        uris: [/x]\n", service_yaml(&["s"]));
        backend.on_sync(|events| {
            Ok(events
                .iter()
                .map(|e| {
                    if e.event_type() == EventType::Create && (e.resource_type == ResourceType::Service || e.resource_type == ResourceType::Route) {
                        failed(e, api_error(400))
                    } else {
                        all_ok(std::slice::from_ref(e)).remove(0)
                    }
                })
                .collect())
        });
        let outcome = run(&backend, BackendType::Apisix, &yaml, Quarantine::default()).await;
        let Outcome::Synced { quarantine } = outcome else { panic!("{outcome:?}") };
        assert!(quarantine.entries().all(|(k, _)| k.resource_type == ResourceType::Service));
        assert_eq!(quarantine.entries().count(), 1);
    }

    #[tokio::test]
    async fn standalone_whole_document_rejection_does_not_quarantine() {
        let backend = Scripted::new();
        backend.on_sync(|_| {
            Ok(vec![adc_sdk::BackendSyncResult {
                success: false,
                event: None,
                error: Some(api_error(400)),
                server: Some("s".into()),
                confirmed: None,
                applied_as: None,
            }])
        });
        let outcome = run(&backend, BackendType::ApisixStandalone, &service_yaml(&["a"]), Quarantine::default()).await;
        let Outcome::Rejected { message, .. } = outcome else { panic!("{outcome:?}") };
        assert!(message.contains("400"));
    }

    #[tokio::test]
    async fn three_rounds_cap() {
        let backend = Scripted::new();
        backend.on_validate(|events| {
            let name = events.first().map(|e| e.resource_name.clone()).unwrap_or_default();
            Ok(invalid_for(events, &[name.as_str()]))
        });
        let outcome = run(&backend, BackendType::Apisix, &service_yaml(&["a", "b", "c", "d", "e"]), Quarantine::default()).await;
        assert!(matches!(outcome, Outcome::Rejected { .. }), "{outcome:?}");
        assert!(backend.validated.lock().unwrap().len() <= 4);
    }

    #[tokio::test]
    async fn no_events_is_skipped() {
        let backend = Scripted::new();
        let outcome = run(&backend, BackendType::Apisix, "services: []\n", Quarantine::default()).await;
        assert!(matches!(outcome, Outcome::Skipped { .. }), "{outcome:?}");
        assert!(backend.pushed.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn changed_content_releases_a_quarantined_resource() {
        let backend = Scripted::new();
        let probe = run(&backend, BackendType::Apisix, &service_yaml(&["a"]), Quarantine::default()).await;
        assert!(matches!(probe, Outcome::Synced { .. }));
        let mut q = Quarantine::default();
        q.insert(svc_key(&backend, "a"), "stale-hash".into(), "bad".into());
        backend.pushed.lock().unwrap().clear();
        let outcome = run(&backend, BackendType::Apisix, &service_yaml(&["a"]), q).await;
        let Outcome::Synced { quarantine } = outcome else { panic!("{outcome:?}") };
        assert!(quarantine.is_empty());
        assert_eq!(backend.pushed_names(), vec![vec!["a".to_string()]]);
    }
}
