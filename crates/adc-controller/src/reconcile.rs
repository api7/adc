//! The controller loop: watch every `ADCConfig`, merge them, push, and write
//! back the status of each one.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use adc_sdk::{Backend, BackendError};
use futures::StreamExt;
use k8s_openapi::apimachinery::pkg::apis::meta::v1::Time;
use kube::api::{Patch, PatchParams};
use kube::runtime::{WatchStreamExt, reflector, watcher};
use kube::{Api, Client};
use tokio::sync::Notify;

use crate::args::{BackendKind, RunArgs};
use crate::backend;
use crate::crd::{ADCConfig, ADCConfigStatus};
use crate::error::ControllerError;
use crate::leader;
use crate::merge::{self, CrRef};
use crate::quarantine::{Quarantine, value_hash};
use crate::status;
use crate::sync::{Outcome, run_pass};

const FIELD_MANAGER: &str = "adc-controller";
const MIN_RETRY: Duration = Duration::from_secs(5);
const MAX_RETRY: Duration = Duration::from_secs(300);

/// What a pass needs to talk to the gateway.
pub struct Ctx {
    pub backend: Arc<dyn Backend>,
    pub kind: BackendKind,
    /// Only resources with these labels are visible on the gateway.
    pub selector: HashMap<String, String>,
    /// Written onto every merged resource: the selector plus `managed-by`.
    pub labels: HashMap<String, String>,
}

/// Remembers the last merged configuration that reached the gateway.
#[derive(Default)]
pub struct PassState {
    /// Digest of the last pushed configuration and fingerprint of the
    /// quarantine it ended with.
    last_synced: Option<(String, String)>,
}

/// Changes when a quarantine entry is added, removed or altered.
fn fingerprint(quarantine: &Quarantine) -> String {
    value_hash(&serde_json::to_value(quarantine.to_status()).unwrap_or_default())
}

pub struct PassReport {
    /// Only the statuses that differ from what the CR already has.
    pub statuses: Vec<(CrRef, ADCConfigStatus)>,
    pub pushed: bool,
    /// Set when the gateway refused the update and the caller should retry.
    pub rejected: Option<String>,
}

pub fn cr_ref(cr: &ADCConfig) -> CrRef {
    CrRef {
        namespace: cr.metadata.namespace.clone().unwrap_or_default(),
        name: cr.metadata.name.clone().unwrap_or_default(),
        created: cr.metadata.creation_timestamp.clone(),
        generation: cr.metadata.generation.unwrap_or_default(),
    }
}

/// Independent of map iteration order, so equal configurations always match.
fn digest(config: &adc_sdk::resources::Configuration) -> String {
    value_hash(&serde_json::to_value(config).unwrap_or_default())
}

fn backoff_next(current: Duration) -> Duration {
    (current * 2).min(MAX_RETRY)
}

/// One full reconciliation over every CR. `force` pushes even when the
/// merged configuration is the same as the last push, which catches drift on
/// the gateway.
pub async fn pass(
    ctx: &Ctx,
    crs: Vec<Arc<ADCConfig>>,
    state: &mut PassState,
    force: bool,
) -> Result<PassReport, BackendError> {
    let inputs = crs.iter().map(|cr| (cr_ref(cr), merge::parse(&cr.spec, &ctx.labels))).collect();
    let merged = merge::merge(inputs);
    tracing::debug!(
        adcconfigs = crs.len(),
        accepted = merged.accepted.len(),
        rejected = merged.rejected.len(),
        conflicts = merged.conflicts.len(),
        "merged the ADCConfig resources"
    );
    for rejection in &merged.rejected {
        if let merge::RejectReason::InvalidConfig(message) = &rejection.reason {
            tracing::warn!("ADCConfig {}/{} not accepted: {message}", rejection.cr.namespace, rejection.cr.name);
        }
    }
    for conflict in &merged.conflicts {
        if let merge::RejectReason::Conflict { key, with } = &conflict.reason {
            tracing::warn!(
                "{:?} {} left out of ADCConfig {}/{}: its id is already owned by {}/{}",
                key.resource_type,
                key.id,
                conflict.cr.namespace,
                conflict.cr.name,
                with.namespace,
                with.name
            );
        }
    }

    let mut held = Quarantine::default();
    for cr in &crs {
        if let Some(status) = &cr.status {
            for (key, entry) in Quarantine::from_status(&status.quarantined).entries() {
                held.insert(key.clone(), entry.content_hash.clone(), entry.message.clone());
            }
        }
    }

    let mut pushed = false;
    let outcome = if status::should_skip_sync(&merged) {
        tracing::info!("no ADCConfig was accepted, leaving the gateway untouched");
        None
    } else {
        let hash = digest(&merged.merged);
        let marker = (hash, fingerprint(&held));
        if !force && state.last_synced.as_ref() == Some(&marker) {
            tracing::debug!("the merged configuration is unchanged, nothing to push");
            Some(Outcome::Synced { quarantine: held })
        } else {
            let outcome = run_pass(ctx.backend.as_ref(), ctx.kind, &merged.merged, &ctx.selector, held).await?;
            state.last_synced = match &outcome {
                Outcome::Synced { quarantine } | Outcome::Skipped { quarantine } => Some((marker.0, fingerprint(quarantine))),
                Outcome::Rejected { .. } => None,
            };
            pushed = matches!(outcome, Outcome::Synced { .. });
            let (name, held) = match &outcome {
                Outcome::Synced { quarantine } => ("synced", quarantine.entries().count()),
                Outcome::Skipped { quarantine } => ("skipped", quarantine.entries().count()),
                Outcome::Rejected { quarantine, .. } => ("rejected", quarantine.entries().count()),
            };
            tracing::info!(outcome = name, quarantined = held, forced = force, "sync pass finished");
            Some(outcome)
        }
    };

    let now = Time(k8s_openapi::jiff::Timestamp::now());
    let mut statuses = Vec::new();
    for cr in &crs {
        let reference = cr_ref(cr);
        let next = status::compute(&reference, cr.status.as_ref(), &merged, outcome.as_ref(), now.clone());
        if cr.status.as_ref() != Some(&next) {
            statuses.push((reference, next));
        }
    }
    let rejected = match &outcome {
        Some(Outcome::Rejected { message, .. }) => Some(message.clone()),
        _ => None,
    };
    Ok(PassReport { statuses, pushed, rejected })
}

async fn write_status(client: &Client, cr: &CrRef, status: &ADCConfigStatus) -> Result<(), kube::Error> {
    let api: Api<ADCConfig> = Api::namespaced(client.clone(), &cr.namespace);
    let body = serde_json::json!({
        "apiVersion": "adc.api7.ai/v1alpha1",
        "kind": "ADCConfig",
        "status": status,
    });
    api.patch_status(&cr.name, &PatchParams::apply(FIELD_MANAGER).force(), &Patch::Apply(&body)).await?;
    Ok(())
}

async fn shutdown_signal() {
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).ok();
    let terminated = async {
        match term.as_mut() {
            Some(signal) => {
                signal.recv().await;
            }
            None => std::future::pending::<()>().await,
        }
    };
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {},
        _ = terminated => {},
    }
}

pub async fn run(args: RunArgs) -> Result<(), ControllerError> {
    let lease_namespace = args.lease_namespace()?;
    let selector = backend::label_selector(&args.backend)?;
    let labels = backend::managed_labels(&selector);
    let gateway: Arc<dyn Backend> = Arc::from(backend::build_backend(&args.backend)?);
    backend::check_version(gateway.as_ref(), args.backend.backend).await?;
    tracing::info!(
        version = env!("CARGO_PKG_VERSION"),
        backend = ?args.backend.backend,
        server = %args.backend.server,
        selector = ?selector,
        lease = %format!("{}/{}", lease_namespace, args.lease_name),
        lease_duration = ?args.lease_duration,
        renew_deadline = ?args.renew_deadline,
        debounce = ?args.debounce,
        resync_interval = ?args.resync_interval,
        "starting the ADC controller"
    );
    let ctx = Ctx { backend: gateway, kind: args.backend.backend, selector, labels };

    let client = Client::try_default()
        .await
        .map_err(|error| ControllerError::msg(format!("failed to build the Kubernetes client: {error}")))?;
    let identity = std::env::var("HOSTNAME").unwrap_or_else(|_| format!("adc-controller-{}", std::process::id()));
    let elector = leader::start(
        client.clone(),
        lease_namespace,
        &args.lease_name,
        identity.clone(),
        args.lease_duration,
        args.renew_deadline,
    )
    .await?;
    let mut fence = elector.fence.clone();
    tracing::info!(identity = %identity, "joined the leader election, waiting for the lease");

    let (store, writer) = reflector::store::<ADCConfig>();
    let notify = Arc::new(Notify::new());
    let watch_notify = notify.clone();
    let api: Api<ADCConfig> = Api::all(client.clone());
    let watcher_task = tokio::spawn(async move {
        let stream = watcher(api, watcher::Config::default()).default_backoff().reflect(writer).touched_objects();
        futures::pin_mut!(stream);
        while let Some(item) = stream.next().await {
            if let Err(error) = item {
                tracing::warn!("watching ADCConfig failed: {error}");
            }
            watch_notify.notify_one();
        }
    });
    store.wait_until_ready().await.map_err(|error| ControllerError::msg(error.to_string()))?;
    tracing::info!(adcconfigs = store.state().len(), "the ADCConfig cache is synced");

    let shutdown = shutdown_signal();
    tokio::pin!(shutdown);
    let mut interval = tokio::time::interval(args.resync_interval);
    interval.tick().await;
    let mut state = PassState::default();
    let mut force = true;
    let mut pending = true;
    let mut retry_delay = MIN_RETRY;
    let mut retry_at: Option<tokio::time::Instant> = None;
    let mut was_leader = false;

    loop {
        tokio::select! {
            _ = fence.wait_for_leadership() => {}
            _ = &mut shutdown => break,
        }
        let mut reason = "pending change";
        if !was_leader {
            was_leader = true;
            pending = true;
            force = true;
            reason = "became the leader";
            tracing::info!("acquired the lease, this replica is the leader");
        }
        if !pending {
            tokio::select! {
                _ = notify.notified() => reason = "ADCConfig changed",
                _ = interval.tick() => {
                    force = true;
                    reason = "periodic resync";
                }
                _ = async {
                    match retry_at {
                        Some(deadline) => tokio::time::sleep_until(deadline).await,
                        None => std::future::pending::<()>().await,
                    }
                } => {
                    force = true;
                    reason = "retry after a failure";
                }
                _ = fence.changed() => {
                    was_leader = false;
                    continue;
                }
                _ = &mut shutdown => break,
            }
        }
        tracing::debug!(reason, force, "starting a sync pass");
        pending = false;
        tokio::time::sleep(args.debounce).await;
        if !fence.is_leader() {
            tracing::warn!("lost the lease, this replica is no longer the leader");
            was_leader = false;
            continue;
        }

        let crs = store.state();
        let result = tokio::select! {
            result = pass(&ctx, crs, &mut state, force) => Some(result),
            _ = fence.wait_for_loss() => None,
        };
        let Some(result) = result else {
            tracing::warn!("lost the lease during a pass, abandoning it");
            was_leader = false;
            continue;
        };
        force = false;

        let failed = match result {
            Ok(report) => {
                if !report.statuses.is_empty() {
                    tracing::info!(count = report.statuses.len(), "updating the status of ADCConfig resources");
                }
                for (cr, status) in &report.statuses {
                    if fence.check().is_err() {
                        break;
                    }
                    if let Err(error) = write_status(&client, cr, status).await {
                        tracing::warn!("failed to write status of {}/{}: {error}", cr.namespace, cr.name);
                    }
                }
                if let Some(message) = &report.rejected {
                    tracing::warn!("the gateway rejected the update: {message}");
                }
                report.rejected.is_some()
            }
            Err(error) => {
                tracing::warn!("sync pass failed: {error}");
                true
            }
        };
        if failed {
            tracing::warn!(retry_in = ?retry_delay, "the sync pass did not succeed, it will be retried");
            retry_at = Some(tokio::time::Instant::now() + retry_delay);
            retry_delay = backoff_next(retry_delay);
            force = true;
        } else {
            retry_at = None;
            retry_delay = MIN_RETRY;
        }
    }

    tracing::info!("shutting down, releasing the lease");
    watcher_task.abort();
    // The lease manager releases the lease once every receiver is gone.
    let leader::Elector { fence: elector_fence, task } = elector;
    drop(elector_fence);
    drop(fence);
    let _ = tokio::time::timeout(Duration::from_secs(5), task).await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use k8s_openapi::apimachinery::pkg::apis::meta::v1::Time;

    use super::*;
    use crate::args::BackendKind;
    use crate::crd::{ADCConfig, ADCConfigSpec};
    use crate::testing::*;

    fn make(name: &str, secs: i64, yaml: &str) -> ADCConfig {
        let mut cr = ADCConfig::new(name, ADCConfigSpec { config: Some(yaml.into()), config_object: None, backend_ref: None });
        cr.metadata.namespace = Some("ns".into());
        cr.metadata.generation = Some(1);
        cr.metadata.creation_timestamp = Some(Time(k8s_openapi::jiff::Timestamp::from_second(secs).unwrap()));
        cr
    }

    fn setup(backend: Scripted, kind: BackendKind) -> (Arc<Scripted>, Ctx) {
        let backend = Arc::new(backend);
        let ctx = Ctx { backend: backend.clone(), kind, selector: Default::default(), labels: Default::default() };
        (backend, ctx)
    }

    fn cond<'a>(status: &'a crate::crd::ADCConfigStatus, kind: &str) -> &'a str {
        &status.conditions.iter().find(|c| c.type_ == kind).unwrap().status
    }

    fn arcs(crs: &[ADCConfig]) -> Vec<Arc<ADCConfig>> {
        crs.iter().cloned().map(Arc::new).collect()
    }

    #[tokio::test]
    async fn pass_logs_a_config_it_did_not_accept_and_the_outcome() {
        let (logs, _guard) = capture_logs();
        let (_backend, ctx) = setup(Scripted::new(), BackendKind::Apisix);
        let crs = [make("good", 1, &service_yaml(&["a"])), make("broken", 2, "services: [")];
        pass(&ctx, arcs(&crs), &mut PassState::default(), false).await.unwrap();
        let text = logs.text();
        assert!(text.contains("not accepted") && text.contains("ns/broken"), "{text}");
        assert!(text.contains("sync pass finished") && text.contains("outcome=\"synced\""), "{text}");
    }

    #[tokio::test]
    async fn pass_logs_why_nothing_was_pushed() {
        let (logs, _guard) = capture_logs();
        let (_backend, ctx) = setup(Scripted::new(), BackendKind::Apisix);
        pass(&ctx, arcs(&[make("broken", 1, "services: [")]), &mut PassState::default(), false).await.unwrap();
        assert!(logs.text().contains("no ADCConfig was accepted"), "{}", logs.text());
    }

    #[tokio::test]
    async fn pass_logs_a_conflict_as_an_excluded_resource_not_a_rejected_config() {
        let (logs, _guard) = capture_logs();
        let (_backend, ctx) = setup(Scripted::new(), BackendKind::Apisix);
        let first = "services:\n  - name: x\n    id: x\n    upstream:\n      nodes:\n        - host: h\n          port: 80\n          weight: 1\n";
        let second = format!("{first}  - name: y\n    id: y\n    upstream:\n      nodes:\n        - host: h\n          port: 80\n          weight: 1\n");
        let crs = [make("a", 1, first), make("b", 2, &second)];
        pass(&ctx, arcs(&crs), &mut PassState::default(), false).await.unwrap();
        let text = logs.text();
        assert!(text.contains("left out of ADCConfig ns/b"), "{text}");
        assert!(!text.contains("ns/b not accepted"), "{text}");
    }

    #[test]
    fn digest_is_stable_across_label_map_orders() {
        let labels: HashMap<String, String> = (0..6).map(|i| (format!("k{i}"), format!("v{i}"))).collect();
        let build = || {
            crate::merge::parse(
                &ADCConfigSpec { config: Some(service_yaml(&["x"])), config_object: None, backend_ref: None },
                &labels,
            )
            .unwrap()
        };
        let first = digest(&build());
        for _ in 0..30 {
            assert_eq!(digest(&build()), first);
        }
    }

    #[test]
    fn backoff_next_doubles_up_to_the_cap() {
        assert_eq!(backoff_next(Duration::from_secs(5)), Duration::from_secs(10));
        assert_eq!(backoff_next(Duration::from_secs(200)), Duration::from_secs(300));
        assert_eq!(backoff_next(Duration::from_secs(300)), Duration::from_secs(300));
    }

    #[tokio::test]
    async fn pass_writes_synced_true_for_every_accepted_cr() {
        let (backend, ctx) = setup(Scripted::new(), BackendKind::Apisix);
        let crs = [make("a", 1, &service_yaml(&["x"])), make("b", 2, &service_yaml(&["y"]))];
        let report = pass(&ctx, arcs(&crs), &mut PassState::default(), false).await.unwrap();
        assert_eq!(report.statuses.len(), 2);
        assert!(report.statuses.iter().all(|(_, s)| cond(s, "Synced") == "True"));
        assert_eq!(backend.pushed_names().len(), 1);
    }

    #[tokio::test]
    async fn pass_marks_conflicting_unit_degraded_and_still_syncs_the_rest() {
        let (backend, ctx) = setup(Scripted::new(), BackendKind::Apisix);
        let crs = [make("a", 1, &service_yaml(&["x"])), make("b", 2, &service_yaml(&["x", "y"]))];
        let report = pass(&ctx, arcs(&crs), &mut PassState::default(), false).await.unwrap();
        let b = &report.statuses.iter().find(|(cr, _)| cr.name == "b").unwrap().1;
        assert_eq!(cond(b, "Degraded"), "True");
        assert_eq!(cond(b, "Synced"), "True");
        let mut names = backend.pushed_names().remove(0);
        names.sort();
        assert_eq!(names, vec!["x", "y"]);
    }

    #[tokio::test]
    async fn pass_skips_sync_when_no_cr_accepted() {
        let (backend, ctx) = setup(Scripted::new(), BackendKind::Apisix);
        let crs = [make("a", 1, "services: [1")];
        let report = pass(&ctx, arcs(&crs), &mut PassState::default(), false).await.unwrap();
        assert!(!report.pushed);
        assert!(backend.validated.lock().unwrap().is_empty());
        assert!(backend.pushed.lock().unwrap().is_empty());
        assert_eq!(cond(&report.statuses[0].1, "Accepted"), "False");
    }

    #[tokio::test]
    async fn pass_skips_push_when_merged_hash_is_unchanged() {
        let (backend, ctx) = setup(Scripted::new(), BackendKind::Apisix);
        let crs = [make("a", 1, &service_yaml(&["x"]))];
        let mut state = PassState::default();
        pass(&ctx, arcs(&crs), &mut state, false).await.unwrap();
        let second = pass(&ctx, arcs(&crs), &mut state, false).await.unwrap();
        assert!(!second.pushed);
        assert_eq!(backend.pushed.lock().unwrap().len(), 1);
        let forced = pass(&ctx, arcs(&crs), &mut state, true).await.unwrap();
        assert!(forced.pushed);
        assert_eq!(backend.pushed.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn pass_carries_quarantine_from_previous_status_and_only_returns_changes() {
        let scripted = Scripted::new();
        scripted.on_validate(|events| Ok(invalid_for(events, &["bad"])));
        let (backend, ctx) = setup(scripted, BackendKind::ApisixStandalone);
        let mut cr = make("a", 1, &service_yaml(&["good", "bad"]));
        let mut state = PassState::default();
        let first = pass(&ctx, arcs(std::slice::from_ref(&cr)), &mut state, false).await.unwrap();
        let status = first.statuses[0].1.clone();
        assert_eq!(status.quarantined.len(), 1);
        cr.status = Some(status);

        let second = pass(&ctx, arcs(std::slice::from_ref(&cr)), &mut state, true).await.unwrap();
        assert!(second.statuses.is_empty(), "nothing changed, so nothing to write");
        let batches = backend.pushed_names();
        assert!(batches.iter().all(|b| !b.contains(&"bad".to_string())));
    }

    #[tokio::test]
    async fn pass_retries_when_a_quarantine_entry_is_removed_from_the_status() {
        let scripted = Scripted::new();
        scripted.on_validate(|events| Ok(invalid_for(events, &["bad"])));
        let (backend, ctx) = setup(scripted, BackendKind::ApisixStandalone);
        let mut cr = make("a", 1, &service_yaml(&["good", "bad"]));
        let mut state = PassState::default();
        let first = pass(&ctx, arcs(std::slice::from_ref(&cr)), &mut state, false).await.unwrap();
        let mut status = first.statuses[0].1.clone();
        cr.status = Some(status.clone());
        let unchanged = pass(&ctx, arcs(std::slice::from_ref(&cr)), &mut state, false).await.unwrap();
        assert!(!unchanged.pushed);

        status.quarantined.clear();
        cr.status = Some(status);
        let before = backend.validated.lock().unwrap().len();
        pass(&ctx, arcs(&[cr]), &mut state, false).await.unwrap();
        assert!(backend.validated.lock().unwrap().len() > before, "the removed entry must be tried again");
    }

    #[tokio::test]
    async fn pass_releases_a_quarantined_resource_whose_content_changed() {
        let (backend, ctx) = setup(Scripted::new(), BackendKind::Apisix);
        let mut cr = make("a", 1, &service_yaml(&["x"]));
        let probe = pass(&ctx, arcs(std::slice::from_ref(&cr)), &mut PassState::default(), false).await.unwrap();
        let key = {
            let events = backend.pushed.lock().unwrap()[0].clone();
            (events[0].resource_type.to_string(), events[0].resource_id.clone())
        };
        let mut status = probe.statuses[0].1.clone();
        status.quarantined.push(crate::crd::QuarantinedResource {
            resource_type: key.0,
            id: key.1,
            content_hash: "stale".into(),
            message: "bad".into(),
        });
        cr.status = Some(status);
        backend.pushed.lock().unwrap().clear();
        let report = pass(&ctx, arcs(&[cr]), &mut PassState::default(), true).await.unwrap();
        assert_eq!(backend.pushed_names(), vec![vec!["x".to_string()]]);
        assert!(report.statuses.iter().all(|(_, s)| s.quarantined.is_empty()));
    }
}
