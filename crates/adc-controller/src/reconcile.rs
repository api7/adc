//! The controller loop: watch the `ADCConfig`, `ADCBackend`, Ingress and related resources, group the
//! configs and Ingresses by backend, merge and push each group on its own, and write back the status
//! of the configs and backends and the Events of the Ingresses.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use adc_sdk::{Backend, BackendError};
use k8s_openapi::apimachinery::pkg::apis::meta::v1::Time;
use kube::api::{Patch, PatchParams};
use kube::runtime::events::{Recorder, Reporter};
use kube::{Api, Client, ResourceExt};
use tokio::sync::Notify;
use tracing::Instrument;

use crate::args::RunArgs;
use crate::backends::BackendProblem;
use crate::crd::{ADCBackend, ADCBackendStatus, ADCConfig, ADCConfigStatus};
use crate::error::ControllerError;
use crate::groups::{self, GroupKey, Unresolved};
use crate::ingress::plan::IngressInput;
use crate::ingress::events::Tracker;
use crate::ingress::snapshot::Snapshot;
use crate::ingress::watch;
use crate::ingress::{self, IngressReport, Issue};
use crate::leader;
use crate::merge::{self, CrRef, SourceKind};
use crate::provider::{KubeSecrets, KubeTargets, Target, TargetProvider};
use crate::quarantine::{Quarantine, value_hash};
use crate::status::{self, Resolution};
use crate::sync::{Outcome, run_pass};

const FIELD_MANAGER: &str = "adc-controller";
const MIN_RETRY: Duration = Duration::from_secs(5);
const MAX_RETRY: Duration = Duration::from_secs(300);

/// What a pass needs to reach the gateways.
pub struct Ctx {
    pub targets: Arc<dyn TargetProvider>,
    /// The controller name an `IngressClass` carries to be owned by this controller.
    pub ingress_controller: String,
}

/// Which groups push even when their merged configuration is unchanged. A
/// forced push catches drift on the gateway.
pub enum Force {
    None,
    All,
    Groups(HashSet<GroupKey>),
}

impl Force {
    fn applies(&self, key: &GroupKey) -> bool {
        match self {
            Force::None => false,
            Force::All => true,
            Force::Groups(groups) => groups.contains(key),
        }
    }
}

/// Remembers the last merged configuration that reached the gateway.
#[derive(Default)]
pub struct PassState {
    /// Digest of the last pushed configuration and fingerprint of the
    /// quarantine it ended with.
    last_synced: Option<(String, String)>,
    /// The gateway client `last_synced` was pushed through. Held so its
    /// address cannot be reused by a different client.
    synced_to: Option<Arc<dyn Backend>>,
    /// What the gateway refused of the resources Ingresses own. An Ingress has no
    /// status to keep this in, so it only lives as long as the process.
    ingress_held: Quarantine,
}

/// Changes when a quarantine entry is added, removed or altered.
fn fingerprint(quarantine: &Quarantine) -> String {
    value_hash(&serde_json::to_value(quarantine.to_status()).unwrap_or_default())
}

pub struct PassReport {
    /// Only the statuses that differ from what the CR already has.
    pub statuses: Vec<(CrRef, ADCConfigStatus)>,
    /// Only the statuses that differ from what the `ADCBackend` already has.
    pub backend_statuses: Vec<(GroupKey, ADCBackendStatus)>,
    pub pushed: bool,
    /// Groups whose pass did not succeed. The caller retries them.
    pub failed: HashSet<GroupKey>,
    /// The message the gateway refused each failed group with.
    pub rejected: Vec<(GroupKey, String)>,
    /// What every owned Ingress learned in this pass.
    pub ingress: Vec<IngressReport>,
}

pub fn cr_ref(cr: &ADCConfig) -> CrRef {
    CrRef {
        kind: SourceKind::Config,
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

struct GroupResult {
    statuses: Vec<(CrRef, ADCConfigStatus)>,
    pushed: bool,
    rejected: Option<String>,
    ingress: Vec<IngressReport>,
}

/// Why a group is being synced: `force` pushes even an unchanged
/// configuration, `reason` says what woke the pass.
#[derive(Clone, Copy)]
struct Trigger {
    force: bool,
    reason: &'static str,
}

/// Merges and pushes the configs of one backend. An `Err` is a failure that
/// no single resource is to blame for.
async fn sync_group(
    key: &GroupKey,
    target: &Target,
    crs: &[Arc<ADCConfig>],
    ingress: &[IngressInput],
    state: &mut PassState,
    trigger: Trigger,
    now: &Time,
) -> Result<GroupResult, BackendError> {
    let mut inputs: Vec<_> = crs.iter().map(|cr| (cr_ref(cr), merge::parse(&cr.spec, &target.labels))).collect();
    inputs.extend(ingress.iter().map(|input| (input.source.clone(), merge::parse_value(input.document.clone(), &target.labels))));
    let input_count = inputs.len();
    let merged = merge::merge(inputs);
    tracing::debug!(
        backend = %format!("{}/{}", key.namespace, key.backend),
        adcconfigs = crs.len(),
        ingresses = ingress.len(),
        accepted = merged.accepted.len(),
        rejected = merged.rejected.len(),
        conflicts = merged.conflicts.len(),
        "merged the sources of the backend"
    );
    for rejection in &merged.rejected {
        if let merge::RejectReason::InvalidConfig(message) = &rejection.reason {
            tracing::warn!("{} {}/{} not accepted: {message}", rejection.cr.kind.label(), rejection.cr.namespace, rejection.cr.name);
        }
    }
    for conflict in &merged.conflicts {
        if let merge::RejectReason::Conflict { key, with } = &conflict.reason {
            tracing::warn!(
                "{:?} {} left out of {} {}/{}: its id is already owned by {} {}/{}",
                key.resource_type,
                key.id,
                conflict.cr.kind.label(),
                conflict.cr.namespace,
                conflict.cr.name,
                with.kind.label(),
                with.namespace,
                with.name
            );
        }
    }

    // A new client means a changed target, so nothing counts as synced yet.
    if !state.synced_to.as_ref().is_some_and(|synced| Arc::ptr_eq(synced, &target.backend)) {
        state.last_synced = None;
        state.ingress_held = Quarantine::default();
        state.synced_to = Some(target.backend.clone());
    }

    // A quarantine only describes the backend it was computed for.
    let mut held = Quarantine::default();
    for cr in crs {
        if let Some(status) = cr.status.as_ref().filter(|s| s.backend_ref.as_deref() == Some(key.backend.as_str())) {
            for (key, entry) in Quarantine::from_status(&status.quarantined).entries() {
                held.insert(key.clone(), entry.content_hash.clone(), entry.message.clone());
            }
        }
    }

    for (key, entry) in state.ingress_held.entries() {
        held.insert(key.clone(), entry.content_hash.clone(), entry.message.clone());
    }

    let mut pushed = false;
    let outcome = if status::should_skip_sync(&merged, input_count) {
        tracing::info!(backend = %format!("{}/{}", key.namespace, key.backend), "no source was accepted, leaving the gateway untouched");
        None
    } else {
        let hash = digest(&merged.merged);
        let marker = (hash, fingerprint(&held));
        if !trigger.force && state.last_synced.as_ref() == Some(&marker) {
            tracing::debug!("the merged configuration is unchanged, nothing to push");
            Some(Outcome::Synced { quarantine: held })
        } else {
            let task = tracing::info_span!(
                adc_sdk::ADC_TASK_SPAN_NAME,
                adc.task = "sync",
                adc.mode = "controller",
                adc.backend.namespace = %key.namespace,
                adc.backend.name = %key.backend,
                adc.reason = trigger.reason,
                otel.name = "adc sync",
                otel.status_code = tracing::field::Empty,
                otel.status_description = tracing::field::Empty,
            );
            let outcome = run_pass(target.backend.as_ref(), target.kind, &merged.merged, &target.selector, held)
                .instrument(task.clone())
                .await;
            match &outcome {
                Err(error) => adc_backend_core::record_failure(&task, &error.to_string()),
                Ok(Outcome::Rejected { message, .. }) => adc_backend_core::record_failure(&task, message),
                Ok(_) => {}
            }
            let outcome = outcome?;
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
            tracing::info!(
                backend = %format!("{}/{}", key.namespace, key.backend),
                outcome = name,
                quarantined = held,
                forced = trigger.force,
                "sync pass finished"
            );
            Some(outcome)
        }
    };

    if let Some(Outcome::Synced { quarantine } | Outcome::Skipped { quarantine } | Outcome::Rejected { quarantine, .. }) = &outcome {
        state.ingress_held = Quarantine::default();
        for (key, entry) in quarantine.entries() {
            if merged.owners.get(key).is_some_and(|owner| owner.kind == SourceKind::Ingress) {
                state.ingress_held.insert(key.clone(), entry.content_hash.clone(), entry.message.clone());
            }
        }
    }

    let ingress_reports = ingress.iter().map(|input| ingress_report(input, &merged, outcome.as_ref())).collect();

    let mut statuses = Vec::new();
    for cr in crs {
        let reference = cr_ref(cr);
        let next = status::compute_for_backend(&reference, cr.status.as_ref(), &merged, outcome.as_ref(), &key.backend, now.clone());
        if cr.status.as_ref() != Some(&next) {
            statuses.push((reference, next));
        }
    }
    let rejected = match &outcome {
        Some(Outcome::Rejected { message, .. }) => Some(message.clone()),
        _ => None,
    };
    Ok(GroupResult { statuses, pushed, rejected, ingress: ingress_reports })
}

/// What happened to one Ingress in a pass.
/// What an Ingress owner may read. The gateway's own error can hold its address and response body.
const BACKEND_REJECTED: &str = "the gateway rejected the update, the controller log has the details";

fn ingress_report(input: &IngressInput, merged: &merge::MergeResult, outcome: Option<&Outcome>) -> IngressReport {
    let mut issues = input.issues.clone();
    for rejection in merged.rejected.iter().filter(|r| status::same(&r.cr, &input.source)) {
        if let merge::RejectReason::InvalidConfig(message) = &rejection.reason {
            issues.push(Issue::new("InvalidConfig", message.clone()));
        }
    }
    for conflict in merged.conflicts.iter().filter(|r| status::same(&r.cr, &input.source)) {
        if let merge::RejectReason::Conflict { key, with } = &conflict.reason {
            let why = format!("{} {} is already owned by {}/{}", key.resource_type, key.id, with.namespace, with.name);
            issues.push(Issue::new("Conflict", why));
        }
    }
    let held = match outcome {
        Some(Outcome::Synced { quarantine } | Outcome::Skipped { quarantine } | Outcome::Rejected { quarantine, .. }) => Some(quarantine),
        None => None,
    };
    for (key, _) in held.into_iter().flat_map(|q| q.entries()) {
        let owned = merged.owners.get(key).is_some_and(|owner| status::same(owner, &input.source));
        let asked = key.resource_type == adc_sdk::ResourceType::Ssl && input.ssl_ids.contains(&key.id);
        if owned || asked {
            issues.push(Issue::new("Quarantined", format!("{} {} is quarantined, the controller log has the details", key.resource_type, key.id)));
        }
    }
    if let Some(Outcome::Rejected { .. }) = outcome {
        issues.push(Issue::new("BackendRejected", BACKEND_REJECTED));
    }
    issues.sort();
    issues.dedup();
    let synced = matches!(outcome, Some(Outcome::Synced { .. } | Outcome::Skipped { .. }));
    IngressReport { source: input.source.clone(), reference: input.reference.clone(), issues, synced }
}

fn parse_error(cr: &ADCConfig) -> Option<String> {
    merge::parse(&cr.spec, &HashMap::new()).err().map(|error| error.to_string())
}

fn backend_key(backend: &ADCBackend) -> GroupKey {
    GroupKey { namespace: backend.namespace().unwrap_or_default(), backend: backend.name_any() }
}

fn ready_status(status: Option<&ADCBackendStatus>) -> Option<&str> {
    status?.conditions.iter().find(|c| c.type_ == "Ready").map(|c| c.status.as_str())
}

/// One full reconciliation over every CR and every backend. `force` pushes
/// even when a group's merged configuration is the same as the last push,
/// which catches drift on the gateway. `reason` says what woke the pass and
/// is recorded on the root span of every push it makes.
pub async fn pass(
    ctx: &Ctx,
    crs: Vec<Arc<ADCConfig>>,
    backends: Vec<Arc<ADCBackend>>,
    snapshot: &Snapshot,
    states: &mut BTreeMap<GroupKey, PassState>,
    force: &Force,
    reason: &'static str,
) -> Result<PassReport, BackendError> {
    let now = Time(k8s_openapi::jiff::Timestamp::now());

    let mut targets: HashMap<GroupKey, Result<Target, BackendProblem>> = HashMap::new();
    let mut backend_statuses = Vec::new();
    for backend in &backends {
        let key = backend_key(backend);
        let resolved = ctx.targets.target(backend).await;
        let next = status::backend_status(
            backend.status.as_ref(),
            backend.metadata.generation.unwrap_or_default(),
            resolved.as_ref().err(),
            now.clone(),
        );
        let ready = resolved.is_ok();
        if ready_status(backend.status.as_ref()) != Some(if ready { "True" } else { "False" }) {
            match &resolved {
                Ok(_) => tracing::info!("ADCBackend {}/{} is ready", key.namespace, key.backend),
                Err(problem) => tracing::warn!(
                    "ADCBackend {}/{} is not ready: {} ({})",
                    key.namespace,
                    key.backend,
                    problem.message,
                    problem.reason
                ),
            }
        }
        if backend.status.as_ref() != Some(&next) {
            backend_statuses.push((key.clone(), next));
        }
        targets.insert(key, resolved);
    }

    let plan = groups::plan(&crs, &backends);
    let ingress_plan = ingress::plan::plan(snapshot, &backends, &ctx.ingress_controller);
    let mut ingress_reports = ingress_plan.unresolved;
    states.retain(|key, _| plan.groups.contains_key(key));

    let mut statuses = Vec::new();
    let unresolved_status = |cr: &Arc<ADCConfig>, resolution: Resolution| {
        let reference = cr_ref(cr);
        let next = status::unresolved(&reference, cr.status.as_ref(), parse_error(cr), &resolution, now.clone());
        (cr.status.as_ref() != Some(&next)).then_some((reference, next))
    };
    let referenced = |cr: &Arc<ADCConfig>| cr.spec.backend_ref.as_ref().map(|r| r.name.clone()).unwrap_or_default();
    for (cr, why) in &plan.unresolved {
        match why {
            Unresolved::NoBackendRef => {
                tracing::info!("ADCConfig {}/{} has no backendRef, it is not pushed", cr.namespace().unwrap_or_default(), cr.name_any());
                statuses.extend(unresolved_status(cr, Resolution::NoBackendRef));
            }
            Unresolved::NotFound => statuses.extend(unresolved_status(cr, Resolution::BackendNotFound(referenced(cr)))),
        }
    }

    let mut pushed = false;
    let mut failed = HashSet::new();
    let mut rejected = Vec::new();
    for (key, members) in &plan.groups {
        let inputs = ingress_plan.groups.get(key).map(Vec::as_slice).unwrap_or_default();
        let unsynced = |issue: Issue| {
            inputs
                .iter()
                .map(|input| IngressReport {
                    source: input.source.clone(),
                    reference: input.reference.clone(),
                    issues: vec![issue.clone()],
                    synced: false,
                })
                .collect::<Vec<_>>()
        };
        let target = match targets.get(key) {
            Some(Ok(target)) => target,
            Some(Err(problem)) => {
                for cr in members {
                    let resolution = Resolution::BackendNotReady { name: key.backend.clone(), message: problem.message.clone() };
                    statuses.extend(unresolved_status(cr, resolution));
                }
                ingress_reports.extend(unsynced(Issue::new("BackendNotReady", problem.message.clone())));
                continue;
            }
            None => continue,
        };
        let state = states.entry(key.clone()).or_default();
        match sync_group(key, target, members, inputs, state, Trigger { force: force.applies(key), reason }, &now).await {
            Ok(result) => {
                pushed |= result.pushed;
                statuses.extend(result.statuses);
                ingress_reports.extend(result.ingress);
                if let Some(message) = result.rejected {
                    failed.insert(key.clone());
                    rejected.push((key.clone(), message));
                }
            }
            Err(error) => {
                tracing::warn!("sync pass of ADCBackend {}/{} failed: {error}", key.namespace, key.backend);
                failed.insert(key.clone());
                rejected.push((key.clone(), error.to_string()));
                ingress_reports.extend(unsynced(Issue::new("BackendRejected", BACKEND_REJECTED)));
            }
        }
    }
    Ok(PassReport { statuses, backend_statuses, pushed, failed, rejected, ingress: ingress_reports })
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

async fn write_backend_status(client: &Client, key: &GroupKey, status: &ADCBackendStatus) -> Result<(), kube::Error> {
    let api: Api<ADCBackend> = Api::namespaced(client.clone(), &key.namespace);
    let body = serde_json::json!({
        "apiVersion": "adc.api7.ai/v1alpha1",
        "kind": "ADCBackend",
        "status": status,
    });
    api.patch_status(&key.backend, &PatchParams::apply(FIELD_MANAGER).force(), &Patch::Apply(&body)).await?;
    Ok(())
}

/// Resolves on SIGTERM. Windows has no SIGTERM, so only Ctrl+C stops the controller there.
#[cfg(unix)]
async fn terminated() {
    match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
        Ok(mut signal) => {
            signal.recv().await;
        }
        Err(error) => {
            tracing::warn!(%error, "cannot listen for SIGTERM, only Ctrl+C will stop the controller");
            std::future::pending::<()>().await
        }
    }
}

#[cfg(not(unix))]
async fn terminated() {
    std::future::pending::<()>().await
}

async fn shutdown_signal() {
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {},
        _ = terminated() => {},
    }
}

pub async fn run(args: RunArgs) -> Result<(), ControllerError> {
    let lease_namespace = args.lease_namespace()?;
    tracing::info!(
        version = env!("CARGO_PKG_VERSION"),
        lease = %format!("{}/{}", lease_namespace, args.lease_name),
        lease_duration = ?args.lease_duration,
        renew_deadline = ?args.renew_deadline,
        debounce = ?args.debounce,
        resync_interval = ?args.resync_interval,
        "starting the ADC controller"
    );

    let client = Client::try_default()
        .await
        .map_err(|error| ControllerError::msg(format!("failed to build the Kubernetes client: {error}")))?;
    let ctx = Ctx {
        targets: Arc::new(KubeTargets::new(Arc::new(KubeSecrets::new(client.clone())))),
        ingress_controller: args.ingress_controller_name.clone(),
    };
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

    let notify = Arc::new(Notify::new());
    let (config_store, config_task) = watch::spawn(Api::<ADCConfig>::all(client.clone()), notify.clone(), "ADCConfig", watch::keep, watch::always());
    let (backend_store, backend_task) = watch::spawn(Api::<ADCBackend>::all(client.clone()), notify.clone(), "ADCBackend", watch::keep, watch::always());
    let (ingress_stores, ingress_tasks) = watch::start(&client, &notify).await?;
    config_store.wait_until_ready().await.map_err(|error| ControllerError::msg(error.to_string()))?;
    backend_store.wait_until_ready().await.map_err(|error| ControllerError::msg(error.to_string()))?;
    tracing::info!(
        adcconfigs = config_store.state().len(),
        adcbackends = backend_store.state().len(),
        ingresses = ingress_stores.ingresses.state().len(),
        ingressclasses = ingress_stores.classes.state().len(),
        "the resource caches are synced"
    );
    let recorder = Recorder::new(client.clone(), Reporter { controller: "adc-controller".into(), instance: Some(identity.clone()) });
    let mut tracker = Tracker::new();

    let shutdown = shutdown_signal();
    tokio::pin!(shutdown);
    let mut interval = tokio::time::interval(args.resync_interval);
    interval.tick().await;
    let mut states: BTreeMap<GroupKey, PassState> = BTreeMap::new();
    let mut force = Force::All;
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
            tracker.reset();
            pending = true;
            force = Force::All;
            reason = "became the leader";
            tracing::info!("acquired the lease, this replica is the leader");
        }
        if !pending {
            tokio::select! {
                _ = notify.notified() => reason = "a watched resource changed",
                _ = interval.tick() => {
                    force = Force::All;
                    reason = "periodic resync";
                }
                _ = async {
                    match retry_at {
                        Some(deadline) => tokio::time::sleep_until(deadline).await,
                        None => std::future::pending::<()>().await,
                    }
                } => {
                    reason = "retry after a failure";
                }
                _ = fence.changed() => {
                    was_leader = false;
                    continue;
                }
                _ = &mut shutdown => break,
            }
        }
        tracing::debug!(reason, "starting a sync pass");
        pending = false;
        tokio::time::sleep(args.debounce).await;
        if !fence.is_leader() {
            tracing::warn!("lost the lease, this replica is no longer the leader");
            was_leader = false;
            continue;
        }

        let snapshot = ingress_stores.snapshot();
        let result = tokio::select! {
            result = pass(&ctx, config_store.state(), backend_store.state(), &snapshot, &mut states, &force, reason) => Some(result),
            _ = fence.wait_for_loss() => None,
        };
        let Some(result) = result else {
            tracing::warn!("lost the lease during a pass, abandoning it");
            was_leader = false;
            continue;
        };
        force = Force::None;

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
                for (key, status) in &report.backend_statuses {
                    if fence.check().is_err() {
                        break;
                    }
                    if let Err(error) = write_backend_status(&client, key, status).await {
                        tracing::warn!("failed to write status of ADCBackend {}/{}: {error}", key.namespace, key.backend);
                    }
                }
                for emit in tracker.changed(&report.ingress) {
                    if fence.check().is_err() {
                        tracker.reset();
                        break;
                    }
                    if !ingress::events::publish(&recorder, &emit).await {
                        tracker.forget(&emit);
                    }
                }
                for (key, message) in &report.rejected {
                    tracing::warn!("the gateway of ADCBackend {}/{} rejected the update: {message}", key.namespace, key.backend);
                }
                if !report.failed.is_empty() {
                    force = Force::Groups(report.failed);
                    true
                } else {
                    false
                }
            }
            Err(error) => {
                tracing::warn!("sync pass failed: {error}");
                force = Force::All;
                true
            }
        };
        if failed {
            tracing::warn!(retry_in = ?retry_delay, "the sync pass did not succeed, it will be retried");
            retry_at = Some(tokio::time::Instant::now() + retry_delay);
            retry_delay = backoff_next(retry_delay);
        } else {
            retry_at = None;
            retry_delay = MIN_RETRY;
        }
    }

    tracing::info!("shutting down, releasing the lease");
    config_task.abort();
    backend_task.abort();
    ingress_tasks.iter().for_each(|task| task.abort());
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

    use adc_sdk::EventType;
    use k8s_openapi::apimachinery::pkg::apis::meta::v1::Time;

    use super::*;
    use crate::backends::BackendProblem;
    use crate::crd::{ADCConfig, ADCConfigSpec, BackendRef, BackendType};
    use crate::testing::*;

    fn make_ref(name: &str, secs: i64, yaml: &str, backend: Option<&str>) -> ADCConfig {
        let mut cr = ADCConfig::new(
            name,
            ADCConfigSpec {
                config: Some(yaml.into()),
                config_object: None,
                backend_ref: backend.map(|name| BackendRef { name: name.into() }),
            },
        );
        cr.metadata.namespace = Some("ns".into());
        cr.metadata.generation = Some(1);
        cr.metadata.creation_timestamp = Some(Time(k8s_openapi::jiff::Timestamp::from_second(secs).unwrap()));
        cr
    }

    fn make(name: &str, secs: i64, yaml: &str) -> ADCConfig {
        make_ref(name, secs, yaml, Some("b"))
    }

    fn be(name: &str) -> Arc<ADCBackend> {
        let spec = adc_sdk::yaml::from_str("type: apisix\nservers: [http://gw:9180]\ntoken: {value: t}\n").unwrap();
        let mut backend = ADCBackend::new(name, spec);
        backend.metadata.namespace = Some("ns".into());
        backend.metadata.generation = Some(1);
        Arc::new(backend)
    }

    fn key(name: &str) -> GroupKey {
        GroupKey { namespace: "ns".into(), backend: name.into() }
    }

    type States = BTreeMap<GroupKey, PassState>;

    fn test_ctx(targets: Arc<ScriptedTargets>) -> Ctx {
        crate::testing::ensure_global_subscriber();
        Ctx { targets, ingress_controller: crate::ingress::DEFAULT_CONTROLLER_NAME.into() }
    }

    /// One scripted backend registered as the `ADCBackend` named `b`.
    fn setup(backend: Scripted, kind: BackendType) -> (Arc<Scripted>, Ctx) {
        let backend = Arc::new(backend);
        let targets = Arc::new(ScriptedTargets::default());
        targets.add("b", backend.clone(), kind);
        (backend, test_ctx(targets))
    }

    /// Several scripted backends, each registered under its own name.
    fn world(names: &[&str]) -> (Ctx, Vec<Arc<Scripted>>) {
        let targets = Arc::new(ScriptedTargets::default());
        let scripted: Vec<_> = names.iter().map(|_| Arc::new(Scripted::new())).collect();
        for (name, backend) in names.iter().zip(&scripted) {
            targets.add(name, backend.clone(), BackendType::Apisix);
        }
        (test_ctx(targets), scripted)
    }

    fn cond<'a>(status: &'a crate::crd::ADCConfigStatus, kind: &str) -> &'a str {
        &status.conditions.iter().find(|c| c.type_ == kind).unwrap().status
    }

    fn reason<'a>(status: &'a crate::crd::ADCConfigStatus, kind: &str) -> &'a str {
        &status.conditions.iter().find(|c| c.type_ == kind).unwrap().reason
    }

    fn arcs(crs: &[ADCConfig]) -> Vec<Arc<ADCConfig>> {
        crs.iter().cloned().map(Arc::new).collect()
    }

    async fn run_b(ctx: &Ctx, crs: &[ADCConfig], states: &mut States, force: Force) -> PassReport {
        pass(ctx, arcs(crs), vec![be("b")], &Snapshot::empty(), states, &force, "test").await.unwrap()
    }

    fn status_of<'a>(report: &'a PassReport, name: &str) -> &'a crate::crd::ADCConfigStatus {
        &report.statuses.iter().find(|(cr, _)| cr.name == name).unwrap().1
    }

    #[tokio::test]
    async fn pass_logs_a_config_it_did_not_accept_and_the_outcome() {
        let (logs, _guard) = capture_logs();
        let (_backend, ctx) = setup(Scripted::new(), BackendType::Apisix);
        let crs = [make("good", 1, &service_yaml(&["a"])), make("broken", 2, "services: [")];
        run_b(&ctx, &crs, &mut States::new(), Force::None).await;
        let text = logs.text();
        assert!(text.contains("not accepted") && text.contains("ns/broken"), "{text}");
        assert!(text.contains("sync pass finished") && text.contains("outcome=\"synced\""), "{text}");
    }

    #[tokio::test]
    async fn pass_logs_why_nothing_was_pushed() {
        let (logs, _guard) = capture_logs();
        let (_backend, ctx) = setup(Scripted::new(), BackendType::Apisix);
        run_b(&ctx, &[make("broken", 1, "services: [")], &mut States::new(), Force::None).await;
        assert!(logs.text().contains("no source was accepted"), "{}", logs.text());
    }

    #[tokio::test]
    async fn pass_logs_a_conflict_as_an_excluded_resource_not_a_rejected_config() {
        let (logs, _guard) = capture_logs();
        let (_backend, ctx) = setup(Scripted::new(), BackendType::Apisix);
        let first = "services:\n  - name: x\n    id: x\n    upstream:\n      nodes:\n        - host: h\n          port: 80\n          weight: 1\n";
        let second = format!("{first}  - name: y\n    id: y\n    upstream:\n      nodes:\n        - host: h\n          port: 80\n          weight: 1\n");
        let crs = [make("a", 1, first), make("b", 2, &second)];
        run_b(&ctx, &crs, &mut States::new(), Force::None).await;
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
        let (backend, ctx) = setup(Scripted::new(), BackendType::Apisix);
        let crs = [make("a", 1, &service_yaml(&["x"])), make("b", 2, &service_yaml(&["y"]))];
        let report = run_b(&ctx, &crs, &mut States::new(), Force::None).await;
        assert_eq!(report.statuses.len(), 2);
        assert!(report.statuses.iter().all(|(_, s)| cond(s, "Synced") == "True"));
        assert_eq!(backend.pushed_names().len(), 1);
    }

    #[tokio::test]
    async fn pass_marks_conflicting_unit_degraded_and_still_syncs_the_rest() {
        let (backend, ctx) = setup(Scripted::new(), BackendType::Apisix);
        let crs = [make("a", 1, &service_yaml(&["x"])), make("b", 2, &service_yaml(&["x", "y"]))];
        let report = run_b(&ctx, &crs, &mut States::new(), Force::None).await;
        let b = status_of(&report, "b");
        assert_eq!(cond(b, "Degraded"), "True");
        assert_eq!(cond(b, "Synced"), "True");
        let mut names = backend.pushed_names().remove(0);
        names.sort();
        assert_eq!(names, vec!["x", "y"]);
    }

    #[tokio::test]
    async fn pass_skips_sync_when_no_cr_accepted() {
        let (backend, ctx) = setup(Scripted::new(), BackendType::Apisix);
        let report = run_b(&ctx, &[make("a", 1, "services: [1")], &mut States::new(), Force::None).await;
        assert!(!report.pushed);
        assert!(backend.validated.lock().unwrap().is_empty());
        assert!(backend.pushed.lock().unwrap().is_empty());
        assert_eq!(cond(&report.statuses[0].1, "Accepted"), "False");
    }

    #[tokio::test]
    async fn pass_skips_push_when_merged_hash_is_unchanged() {
        let (backend, ctx) = setup(Scripted::new(), BackendType::Apisix);
        let crs = [make("a", 1, &service_yaml(&["x"]))];
        let mut states = States::new();
        run_b(&ctx, &crs, &mut states, Force::None).await;
        let second = run_b(&ctx, &crs, &mut states, Force::None).await;
        assert!(!second.pushed);
        assert_eq!(backend.pushed.lock().unwrap().len(), 1);
        let forced = run_b(&ctx, &crs, &mut states, Force::All).await;
        assert!(forced.pushed);
        assert_eq!(backend.pushed.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn pass_carries_quarantine_from_previous_status_and_only_returns_changes() {
        let scripted = Scripted::new();
        scripted.on_validate(|events| Ok(invalid_for(events, &["bad"])));
        let (backend, ctx) = setup(scripted, BackendType::ApisixStandalone);
        let mut cr = make("a", 1, &service_yaml(&["good", "bad"]));
        let mut states = States::new();
        let first = run_b(&ctx, std::slice::from_ref(&cr), &mut states, Force::None).await;
        let status = first.statuses[0].1.clone();
        assert_eq!(status.quarantined.len(), 1);
        cr.status = Some(status);

        let second = run_b(&ctx, std::slice::from_ref(&cr), &mut states, Force::All).await;
        assert!(second.statuses.is_empty(), "nothing changed, so nothing to write");
        let batches = backend.pushed_names();
        assert!(batches.iter().all(|b| !b.contains(&"bad".to_string())));
    }

    #[tokio::test]
    async fn pass_retries_when_a_quarantine_entry_is_removed_from_the_status() {
        let scripted = Scripted::new();
        scripted.on_validate(|events| Ok(invalid_for(events, &["bad"])));
        let (backend, ctx) = setup(scripted, BackendType::ApisixStandalone);
        let mut cr = make("a", 1, &service_yaml(&["good", "bad"]));
        let mut states = States::new();
        let first = run_b(&ctx, std::slice::from_ref(&cr), &mut states, Force::None).await;
        let mut status = first.statuses[0].1.clone();
        cr.status = Some(status.clone());
        let unchanged = run_b(&ctx, std::slice::from_ref(&cr), &mut states, Force::None).await;
        assert!(!unchanged.pushed);

        status.quarantined.clear();
        cr.status = Some(status);
        let before = backend.validated.lock().unwrap().len();
        run_b(&ctx, &[cr], &mut states, Force::None).await;
        assert!(backend.validated.lock().unwrap().len() > before, "the removed entry must be tried again");
    }

    #[tokio::test]
    async fn pass_releases_a_quarantined_resource_whose_content_changed() {
        let (backend, ctx) = setup(Scripted::new(), BackendType::Apisix);
        let mut cr = make("a", 1, &service_yaml(&["x"]));
        let probe = run_b(&ctx, std::slice::from_ref(&cr), &mut States::new(), Force::None).await;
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
        let report = run_b(&ctx, &[cr], &mut States::new(), Force::All).await;
        assert_eq!(backend.pushed_names(), vec![vec!["x".to_string()]]);
        assert!(report.statuses.iter().all(|(_, s)| s.quarantined.is_empty()));
    }

    /// The fields of every task root span created while it is installed.
    #[derive(Clone, Default)]
    struct RootSpans(Arc<std::sync::Mutex<Vec<HashMap<String, String>>>>, Arc<std::sync::Mutex<HashMap<u64, usize>>>);

    struct Fields<'a>(&'a mut HashMap<String, String>);
    impl tracing::field::Visit for Fields<'_> {
        fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
            self.0.insert(field.name().to_string(), value.to_string());
        }
        fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
            self.0.entry(field.name().to_string()).or_insert_with(|| format!("{value:?}"));
        }
    }

    impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for RootSpans {
        fn on_new_span(&self, attrs: &tracing::span::Attributes<'_>, id: &tracing::span::Id, _ctx: tracing_subscriber::layer::Context<'_, S>) {
            if attrs.metadata().name() == adc_sdk::ADC_TASK_SPAN_NAME {
                let mut fields = HashMap::new();
                attrs.record(&mut Fields(&mut fields));
                let mut roots = self.0.lock().unwrap();
                self.1.lock().unwrap().insert(id.into_u64(), roots.len());
                roots.push(fields);
            }
        }

        fn on_record(&self, id: &tracing::span::Id, values: &tracing::span::Record<'_>, _ctx: tracing_subscriber::layer::Context<'_, S>) {
            if let Some(index) = self.1.lock().unwrap().get(&id.into_u64()).copied() {
                values.record(&mut Fields(&mut self.0.lock().unwrap()[index]));
            }
        }
    }

    fn capture_roots() -> (RootSpans, tracing::subscriber::DefaultGuard) {
        use tracing_subscriber::layer::SubscriberExt;
        crate::testing::ensure_global_subscriber();
        let roots = RootSpans::default();
        let guard = tracing::subscriber::set_default(tracing_subscriber::registry().with(roots.clone()));
        (roots, guard)
    }

    #[tokio::test]
    async fn a_push_makes_one_root_span_per_group() {
        let (ctx, _gateways) = world(&["a", "b"]);
        let crs = [make_ref("c1", 1, &service_yaml(&["x"]), Some("a")), make_ref("c2", 2, &service_yaml(&["y"]), Some("b"))];
        let (roots, _guard) = capture_roots();

        pass(&ctx, arcs(&crs), vec![be("a"), be("b")], &Snapshot::empty(), &mut States::new(), &Force::None, "pending change").await.unwrap();

        let mut backends: Vec<_> = roots.0.lock().unwrap().iter().map(|fields| fields["adc.backend.name"].clone()).collect();
        backends.sort();
        assert_eq!(backends, ["a", "b"]);
        for fields in roots.0.lock().unwrap().iter() {
            assert_eq!(fields["adc.task"], "sync");
            assert_eq!(fields["adc.mode"], "controller");
            assert_eq!(fields["otel.name"], "adc sync");
        }
    }

    #[tokio::test]
    async fn a_rejected_push_marks_its_root_span_as_an_error() {
        let (backend, ctx) = setup(Scripted::new(), BackendType::Apisix);
        *backend.dump_error.lock().unwrap() = Some("gateway down".into());
        let snapshot = cluster(vec![web_ingress("web", "ours", 1)], &["10.0.0.1"]);
        let (roots, _guard) = capture_roots();

        run_with(&ctx, &[], &snapshot, &mut States::new(), Force::None).await;

        let roots = roots.0.lock().unwrap();
        assert_eq!(roots.len(), 1);
        assert_eq!(roots[0]["otel.status_code"], "ERROR");
        assert!(roots[0]["otel.status_description"].contains("gateway down"), "{:?}", roots[0]);
    }

    #[tokio::test]
    async fn an_unchanged_pass_makes_no_root_span() {
        let (_backend, ctx) = setup(Scripted::new(), BackendType::Apisix);
        let snapshot = cluster(vec![web_ingress("web", "ours", 1)], &["10.0.0.1"]);
        let mut states = States::new();
        run_with(&ctx, &[], &snapshot, &mut states, Force::None).await;
        let (roots, _guard) = capture_roots();

        run_with(&ctx, &[], &snapshot, &mut states, Force::None).await;

        assert!(roots.0.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn the_root_span_carries_the_reason_the_pass_started() {
        let (_backend, ctx) = setup(Scripted::new(), BackendType::Apisix);
        let (roots, _guard) = capture_roots();
        let cr = make("c1", 1, &service_yaml(&["x"]));

        pass(&ctx, arcs(&[cr]), vec![be("b")], &Snapshot::empty(), &mut States::new(), &Force::All, "periodic resync").await.unwrap();

        let roots = roots.0.lock().unwrap();
        assert_eq!(roots.len(), 1);
        assert_eq!(roots[0]["adc.reason"], "periodic resync");
        assert_eq!(roots[0]["adc.backend.namespace"], "ns");
    }

    #[tokio::test]
    async fn each_group_is_synced_to_its_own_backend() {
        let (ctx, gateways) = world(&["a", "b"]);
        let crs = [make_ref("c1", 1, &service_yaml(&["x"]), Some("a")), make_ref("c2", 2, &service_yaml(&["y"]), Some("b"))];
        let report = pass(&ctx, arcs(&crs), vec![be("a"), be("b")], &Snapshot::empty(), &mut States::new(), &Force::None, "test").await.unwrap();
        assert_eq!(gateways[0].pushed_names(), vec![vec!["x".to_string()]]);
        assert_eq!(gateways[1].pushed_names(), vec![vec!["y".to_string()]]);
        assert!(report.failed.is_empty());
        assert_eq!(cond(status_of(&report, "c1"), "ResolvedRefs"), "True");
        assert_eq!(status_of(&report, "c1").backend_ref.as_deref(), Some("a"));
        assert_eq!(status_of(&report, "c2").backend_ref.as_deref(), Some("b"));
    }

    #[tokio::test]
    async fn a_new_target_for_the_same_group_receives_the_configuration() {
        let first = Arc::new(Scripted::new());
        let second = Arc::new(Scripted::new());
        let targets = Arc::new(ScriptedTargets::default());
        let ctx = test_ctx(targets.clone());
        let crs = [make_ref("c", 1, &service_yaml(&["x"]), Some("a"))];
        let mut states = States::new();
        targets.add("a", first.clone(), BackendType::Apisix);
        pass(&ctx, arcs(&crs), vec![be("a")], &Snapshot::empty(), &mut states, &Force::None, "test").await.unwrap();
        targets.add("a", second.clone(), BackendType::Apisix);
        pass(&ctx, arcs(&crs), vec![be("a")], &Snapshot::empty(), &mut states, &Force::None, "test").await.unwrap();
        assert_eq!(first.pushed_names().len(), 1);
        assert_eq!(second.pushed_names(), vec![vec!["x".to_string()]]);
    }

    #[tokio::test]
    async fn a_failing_group_does_not_stop_the_others() {
        let (ctx, gateways) = world(&["a", "b"]);
        *gateways[0].dump_error.lock().unwrap() = Some("connection refused".into());
        let crs = [make_ref("c1", 1, &service_yaml(&["x"]), Some("a")), make_ref("c2", 2, &service_yaml(&["y"]), Some("b"))];
        let report = pass(&ctx, arcs(&crs), vec![be("a"), be("b")], &Snapshot::empty(), &mut States::new(), &Force::None, "test").await.unwrap();
        assert_eq!(report.failed, HashSet::from([key("a")]));
        assert_eq!(report.rejected.len(), 1);
        assert_eq!(gateways[1].pushed_names(), vec![vec!["y".to_string()]]);
        assert_eq!(cond(status_of(&report, "c2"), "Synced"), "True");
    }

    #[tokio::test]
    async fn only_failed_groups_are_forced_on_retry() {
        let (ctx, gateways) = world(&["a", "b"]);
        let crs = [make_ref("c1", 1, &service_yaml(&["x"]), Some("a")), make_ref("c2", 2, &service_yaml(&["y"]), Some("b"))];
        let mut states = States::new();
        pass(&ctx, arcs(&crs), vec![be("a"), be("b")], &Snapshot::empty(), &mut states, &Force::All, "test").await.unwrap();
        let retry = Force::Groups(HashSet::from([key("a")]));
        pass(&ctx, arcs(&crs), vec![be("a"), be("b")], &Snapshot::empty(), &mut states, &retry, "test").await.unwrap();
        assert_eq!(gateways[0].pushed.lock().unwrap().len(), 2);
        assert_eq!(gateways[1].pushed.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn a_config_without_a_reference_is_never_pushed_and_says_why() {
        let (ctx, gateways) = world(&["a"]);
        let crs = [make_ref("c", 1, &service_yaml(&["x"]), None)];
        let report = pass(&ctx, arcs(&crs), vec![be("a")], &Snapshot::empty(), &mut States::new(), &Force::All, "test").await.unwrap();
        assert!(gateways[0].pushed.lock().unwrap().is_empty());
        let status = status_of(&report, "c");
        assert_eq!(reason(status, "ResolvedRefs"), "NoBackendRef");
        assert_eq!(cond(status, "ResolvedRefs"), "False");
        assert_eq!(reason(status, "Synced"), "BackendNotResolved");
    }

    #[tokio::test]
    async fn a_deleted_backend_leaves_the_gateway_alone_and_reports_not_found() {
        let (ctx, gateways) = world(&["gone"]);
        let crs = [make_ref("c", 1, &service_yaml(&["x"]), Some("gone"))];
        let report = pass(&ctx, arcs(&crs), vec![], &Snapshot::empty(), &mut States::new(), &Force::All, "test").await.unwrap();
        assert!(gateways[0].pushed.lock().unwrap().is_empty());
        assert!(gateways[0].validated.lock().unwrap().is_empty());
        assert_eq!(reason(status_of(&report, "c"), "ResolvedRefs"), "BackendNotFound");
    }

    #[tokio::test]
    async fn a_backend_problem_marks_its_configs_not_ready_and_pushes_nothing() {
        let targets = Arc::new(ScriptedTargets::default());
        let gateway = Arc::new(Scripted::new());
        targets.add("a", gateway.clone(), BackendType::Apisix);
        targets.fail("a", BackendProblem { reason: "SecretNotFound", message: "no such secret".into() });
        let gateways = [gateway];
        let ctx = test_ctx(targets);
        let crs = [make_ref("c", 1, &service_yaml(&["x"]), Some("a"))];
        let report = pass(&ctx, arcs(&crs), vec![be("a")], &Snapshot::empty(), &mut States::new(), &Force::All, "test").await.unwrap();
        assert!(gateways[0].pushed.lock().unwrap().is_empty());
        let status = status_of(&report, "c");
        assert_eq!(reason(status, "ResolvedRefs"), "BackendNotReady");
        let message = &status.conditions.iter().find(|c| c.type_ == "ResolvedRefs").unwrap().message;
        assert!(message.contains("no such secret"), "{message}");
        let (backend_key, backend_status) = &report.backend_statuses[0];
        assert_eq!(backend_key, &key("a"));
        assert_eq!(backend_status.conditions[0].reason, "SecretNotFound");
    }

    #[tokio::test]
    async fn changing_the_backend_ref_drops_the_old_quarantine() {
        let targets = Arc::new(ScriptedTargets::default());
        let a = Arc::new(Scripted::new());
        a.on_validate(|events| Ok(invalid_for(events, &["bad"])));
        let b = Arc::new(Scripted::new());
        targets.add("a", a.clone(), BackendType::ApisixStandalone);
        targets.add("b", b.clone(), BackendType::ApisixStandalone);
        let ctx = test_ctx(targets);
        let yaml = service_yaml(&["good", "bad"]);
        let mut cr = make_ref("c", 1, &yaml, Some("a"));
        let mut states = States::new();
        let first = pass(&ctx, arcs(std::slice::from_ref(&cr)), vec![be("a"), be("b")], &Snapshot::empty(), &mut states, &Force::None, "test").await.unwrap();
        let status = status_of(&first, "c").clone();
        assert_eq!(status.quarantined.len(), 1);
        assert_eq!(status.backend_ref.as_deref(), Some("a"));

        cr.status = Some(status);
        cr.spec.backend_ref = Some(BackendRef { name: "b".into() });
        let second = pass(&ctx, arcs(&[cr]), vec![be("a"), be("b")], &Snapshot::empty(), &mut states, &Force::None, "test").await.unwrap();
        assert!(b.pushed_names().concat().contains(&"bad".to_string()), "the new backend must get every resource");
        assert!(status_of(&second, "c").quarantined.is_empty());
    }

    /// The remote state `yaml` would produce for the backend named `name`.
    fn remote_of(yaml: &str, name: &str) -> adc_sdk::resources::Configuration {
        let labels = HashMap::from([
            ("adc-backend".to_string(), format!("ns.{name}")),
            ("managed-by".to_string(), "adc".to_string()),
        ]);
        crate::merge::parse(&ADCConfigSpec { config: Some(yaml.into()), config_object: None, backend_ref: None }, &labels).unwrap()
    }

    #[tokio::test]
    async fn changing_the_backend_ref_cleans_the_old_group_when_it_still_has_configs() {
        let (ctx, gateways) = world(&["a", "b"]);
        *gateways[0].remote.lock().unwrap() = remote_of(&service_yaml(&["x", "y"]), "a");
        let crs = [make_ref("moved", 1, &service_yaml(&["x"]), Some("b")), make_ref("stays", 2, &service_yaml(&["y"]), Some("a"))];
        pass(&ctx, arcs(&crs), vec![be("a"), be("b")], &Snapshot::empty(), &mut States::new(), &Force::All, "test").await.unwrap();
        let events: Vec<_> = gateways[0].pushed.lock().unwrap().concat();
        assert!(
            events.iter().any(|e| e.resource_name == "x" && e.event_type() == EventType::Delete),
            "x must be removed from the old gateway"
        );
        assert!(events.iter().all(|e| e.resource_name != "y"));
        assert_eq!(gateways[1].pushed_names(), vec![vec!["x".to_string()]]);
    }

    #[tokio::test]
    async fn two_backends_on_one_gateway_hold_back_an_equal_id() {
        let gateway = Arc::new(Scripted::new());
        *gateway.remote.lock().unwrap() = remote_of(&service_yaml(&["x"]), "a");
        let targets = Arc::new(ScriptedTargets::default());
        targets.add("a", gateway.clone(), BackendType::Apisix);
        targets.add("b", gateway.clone(), BackendType::Apisix);
        let ctx = test_ctx(targets);
        let crs = [make_ref("owner", 1, &service_yaml(&["x"]), Some("a")), make_ref("c", 2, &service_yaml(&["x"]), Some("b"))];
        let report = pass(&ctx, arcs(&crs), vec![be("a"), be("b")], &Snapshot::empty(), &mut States::new(), &Force::All, "test").await.unwrap();
        assert!(gateway.pushed.lock().unwrap().is_empty(), "nothing may be pushed over the other backend's resource");
        assert_eq!(status_of(&report, "c").quarantined.len(), 1);
    }

    #[tokio::test]
    async fn states_of_removed_groups_are_dropped() {
        let (ctx, _gateways) = world(&["a", "b"]);
        let both = [make_ref("c1", 1, &service_yaml(&["x"]), Some("a")), make_ref("c2", 2, &service_yaml(&["y"]), Some("b"))];
        let mut states = States::new();
        pass(&ctx, arcs(&both), vec![be("a"), be("b")], &Snapshot::empty(), &mut states, &Force::None, "test").await.unwrap();
        assert_eq!(states.keys().cloned().collect::<Vec<_>>(), vec![key("a"), key("b")]);
        pass(&ctx, arcs(&both[..1]), vec![be("a")], &Snapshot::empty(), &mut states, &Force::None, "test").await.unwrap();
        assert_eq!(states.keys().cloned().collect::<Vec<_>>(), vec![key("a")]);
    }

    const WEB_SERVICE: &str = "ns_web_api_80";

    fn cluster(ingresses: Vec<Arc<k8s_openapi::api::networking::v1::Ingress>>, addresses: &[&str]) -> Snapshot {
        let classes = vec![
            ingress_class("ours", crate::ingress::DEFAULT_CONTROLLER_NAME, Some("b")),
            ingress_class("theirs", "traefik.io/ingress-controller", Some("b")),
        ];
        Snapshot::new(ingresses, classes, vec![api_service()], vec![api_slice(addresses)], vec![])
    }

    async fn run_with(ctx: &Ctx, crs: &[ADCConfig], snapshot: &Snapshot, states: &mut States, force: Force) -> PassReport {
        pass(ctx, arcs(crs), vec![be("b")], snapshot, states, &force, "test").await.unwrap()
    }

    fn deleted(backend: &Scripted, name: &str) -> bool {
        backend.pushed.lock().unwrap().concat().iter().any(|e| e.resource_name == name && e.event_type() == EventType::Delete)
    }

    fn pushed_any(backend: &Scripted, name: &str) -> bool {
        backend.pushed_names().concat().iter().any(|pushed| pushed == name)
    }

    #[tokio::test]
    async fn an_ingress_is_pushed_to_the_backend_of_its_class() {
        let (backend, ctx) = setup(Scripted::new(), BackendType::Apisix);
        let snapshot = cluster(vec![web_ingress("web", "ours", 1)], &["10.0.0.1"]);
        let report = run_with(&ctx, &[], &snapshot, &mut States::new(), Force::None).await;
        assert!(pushed_any(&backend, WEB_SERVICE), "{:?}", backend.pushed_names());
        assert_eq!(report.ingress.len(), 1);
        assert!(report.ingress[0].synced && report.ingress[0].issues.is_empty(), "{:?}", report.ingress[0]);
    }

    #[tokio::test]
    async fn a_foreign_ingress_is_never_pushed_or_reported() {
        let (backend, ctx) = setup(Scripted::new(), BackendType::Apisix);
        let snapshot = cluster(vec![web_ingress("web", "theirs", 1)], &["10.0.0.1"]);
        let report = run_with(&ctx, &[], &snapshot, &mut States::new(), Force::None).await;
        assert!(backend.pushed_names().is_empty());
        assert!(report.ingress.is_empty());
    }

    #[tokio::test]
    async fn an_ingress_and_an_adcconfig_for_one_backend_merge_into_one_push() {
        let (backend, ctx) = setup(Scripted::new(), BackendType::Apisix);
        let snapshot = cluster(vec![web_ingress("web", "ours", 2)], &["10.0.0.1"]);
        run_with(&ctx, &[make("cfg", 1, &service_yaml(&["x"]))], &snapshot, &mut States::new(), Force::None).await;
        assert_eq!(backend.pushed_names().len(), 1);
        assert!(pushed_any(&backend, "x") && pushed_any(&backend, WEB_SERVICE));
    }

    #[tokio::test]
    async fn an_adcconfig_and_an_ingress_with_the_same_name_do_not_share_status() {
        let (_backend, ctx) = setup(Scripted::new(), BackendType::Apisix);
        let snapshot = cluster(vec![web_ingress("web", "ours", 2)], &["10.0.0.1"]);
        let report = run_with(&ctx, &[make("web", 1, &service_yaml(&[WEB_SERVICE]))], &snapshot, &mut States::new(), Force::None).await;
        assert_eq!(report.statuses.len(), 1);
        assert_eq!(cond(status_of(&report, "web"), "Degraded"), "False", "the Ingress's conflict is not the ADCConfig's");
        assert_eq!(report.ingress.len(), 1);
        assert_eq!(report.ingress[0].source.kind, SourceKind::Ingress);
        assert!(report.ingress[0].issues.iter().any(|issue| issue.reason == "Conflict"));
    }

    #[tokio::test]
    async fn a_conflict_log_names_the_kind_of_each_source() {
        let (logs, _guard) = capture_logs();
        let (_backend, ctx) = setup(Scripted::new(), BackendType::Apisix);
        let snapshot = cluster(vec![web_ingress("web", "ours", 2)], &["10.0.0.1"]);
        run_with(&ctx, &[make("cfg", 1, &service_yaml(&[WEB_SERVICE]))], &snapshot, &mut States::new(), Force::None).await;
        let text = logs.text();
        assert!(text.contains("left out of Ingress ns/web") && text.contains("owned by ADCConfig ns/cfg"), "{text}");
    }

    #[tokio::test]
    async fn an_adcconfig_that_owns_the_same_service_wins_over_an_ingress() {
        let (_backend, ctx) = setup(Scripted::new(), BackendType::Apisix);
        let snapshot = cluster(vec![web_ingress("web", "ours", 2)], &["10.0.0.1"]);
        let report = run_with(&ctx, &[make("cfg", 1, &service_yaml(&[WEB_SERVICE]))], &snapshot, &mut States::new(), Force::None).await;
        assert!(report.ingress[0].issues.iter().any(|issue| issue.reason == "Conflict"), "{:?}", report.ingress[0]);
    }

    #[tokio::test]
    async fn an_unchanged_snapshot_does_not_push_twice() {
        let (backend, ctx) = setup(Scripted::new(), BackendType::Apisix);
        let snapshot = cluster(vec![web_ingress("web", "ours", 1)], &["10.0.0.1"]);
        let mut states = States::new();
        run_with(&ctx, &[], &snapshot, &mut states, Force::None).await;
        run_with(&ctx, &[], &snapshot, &mut states, Force::None).await;
        assert_eq!(backend.pushed_names().len(), 1);
    }

    #[tokio::test]
    async fn an_endpoint_change_pushes_once() {
        let (backend, ctx) = setup(Scripted::new(), BackendType::Apisix);
        let mut states = States::new();
        run_with(&ctx, &[], &cluster(vec![web_ingress("web", "ours", 1)], &["10.0.0.1"]), &mut states, Force::None).await;
        let changed = cluster(vec![web_ingress("web", "ours", 1)], &["10.0.0.2"]);
        run_with(&ctx, &[], &changed, &mut states, Force::None).await;
        run_with(&ctx, &[], &changed, &mut states, Force::None).await;
        assert_eq!(backend.pushed_names().len(), 2);
    }

    #[tokio::test]
    async fn an_ingress_that_moves_to_another_controllers_class_is_removed_from_the_gateway() {
        let (backend, ctx) = setup(Scripted::new(), BackendType::Apisix);
        let mut states = States::new();
        run_with(&ctx, &[], &cluster(vec![web_ingress("web", "ours", 1)], &["10.0.0.1"]), &mut states, Force::None).await;
        *backend.remote.lock().unwrap() = remote_of(&service_yaml(&[WEB_SERVICE]), "b");
        run_with(&ctx, &[], &cluster(vec![web_ingress("web", "theirs", 1)], &["10.0.0.1"]), &mut states, Force::None).await;
        assert!(deleted(&backend, WEB_SERVICE), "{:?}", backend.pushed_names());
    }

    #[tokio::test]
    async fn ingress_quarantine_survives_in_memory_between_passes() {
        let (backend, ctx) = setup(Scripted::new(), BackendType::Apisix);
        backend.on_validate(|events| Ok(invalid_for(events, &[WEB_SERVICE])));
        let snapshot = cluster(vec![web_ingress("web", "ours", 1)], &["10.0.0.1"]);
        let mut states = States::new();
        let first = run_with(&ctx, &[], &snapshot, &mut states, Force::None).await;
        assert!(first.ingress[0].issues.iter().any(|issue| issue.reason == "Quarantined"), "{:?}", first.ingress[0]);
        let seen = |backend: &Scripted| backend.validated.lock().unwrap().concat().iter().filter(|e| e.resource_name == WEB_SERVICE).count();
        let after_first = seen(&backend);
        let second = run_with(&ctx, &[], &snapshot, &mut states, Force::All).await;
        assert_eq!(seen(&backend), after_first, "a held resource must not be validated again");
        assert!(second.ingress[0].issues.iter().any(|issue| issue.reason == "Quarantined"));
    }

    #[tokio::test]
    async fn a_quarantined_shared_ssl_is_reported_to_every_ingress_that_asks_for_it() {
        let (backend, ctx) = setup(Scripted::new(), BackendType::Apisix);
        backend.on_validate(|events| {
            let ssls: Vec<&str> = events.iter().filter(|e| e.resource_type == adc_sdk::ResourceType::Ssl).map(|e| e.resource_name.as_str()).collect();
            Ok(invalid_for(events, &ssls))
        });
        let with_tls = |name: &str, secs: i64| {
            let mut ingress = (*web_ingress(name, "ours", secs)).clone();
            ingress.spec.as_mut().unwrap().tls = Some(serde_json::from_value(serde_json::json!([{ "hosts": ["a.example.com"], "secretName": "cert" }])).unwrap());
            Arc::new(ingress)
        };
        let mut secret: k8s_openapi::api::core::v1::Secret =
            serde_json::from_value(serde_json::json!({ "metadata": { "name": "cert", "namespace": "ns" } })).unwrap();
        secret.data = Some(
            [("tls.crt", TLS_CERT), ("tls.key", TLS_KEY)].iter().map(|(k, v)| (k.to_string(), k8s_openapi::ByteString(v.as_bytes().to_vec()))).collect(),
        );
        let classes = vec![ingress_class("ours", crate::ingress::DEFAULT_CONTROLLER_NAME, Some("b"))];
        let snapshot = Snapshot::new(vec![with_tls("early", 1), with_tls("late", 2)], classes, vec![api_service()], vec![api_slice(&["10.0.0.1"])], vec![Arc::new(secret)]);
        let report = run_with(&ctx, &[], &snapshot, &mut States::new(), Force::None).await;
        for ingress in &report.ingress {
            assert!(ingress.issues.iter().any(|issue| issue.reason == "Quarantined"), "{}: {:?}", ingress.source.name, ingress.issues);
        }
    }

    #[tokio::test]
    async fn a_new_gateway_for_the_same_backend_does_not_inherit_the_ingress_quarantine() {
        let targets = Arc::new(ScriptedTargets::default());
        let first = Arc::new(Scripted::new());
        first.on_validate(|events| Ok(invalid_for(events, &[WEB_SERVICE])));
        targets.add("b", first.clone(), BackendType::Apisix);
        let ctx = test_ctx(targets.clone());
        let snapshot = cluster(vec![web_ingress("web", "ours", 1)], &["10.0.0.1"]);
        let mut states = States::new();
        let held = run_with(&ctx, &[], &snapshot, &mut states, Force::None).await;
        assert!(held.ingress[0].issues.iter().any(|issue| issue.reason == "Quarantined"));

        let second = Arc::new(Scripted::new());
        targets.add("b", second.clone(), BackendType::Apisix);
        run_with(&ctx, &[], &snapshot, &mut states, Force::None).await;
        assert!(pushed_any(&second, WEB_SERVICE), "{:?}", second.pushed_names());
    }

    #[tokio::test]
    async fn a_rejected_push_reports_every_ingress_of_the_group_as_not_synced() {
        let (backend, ctx) = setup(Scripted::new(), BackendType::Apisix);
        *backend.dump_error.lock().unwrap() = Some("gateway down".into());
        let snapshot = cluster(vec![web_ingress("web", "ours", 1), web_ingress("other", "ours", 2)], &["10.0.0.1"]);
        let report = run_with(&ctx, &[], &snapshot, &mut States::new(), Force::None).await;
        assert_eq!(report.ingress.len(), 2);
        assert!(report.ingress.iter().all(|r| !r.synced && r.issues.iter().any(|i| i.reason == "BackendRejected")));
    }

    #[tokio::test]
    async fn gateway_validation_text_never_reaches_a_quarantine_issue() {
        let (backend, ctx) = setup(Scripted::new(), BackendType::Apisix);
        backend.on_validate(|events| {
            let mut result = invalid_for(events, &[WEB_SERVICE]);
            for error in &mut result.errors {
                error.error = "rejected by http://gw.internal:9180 with secret-body".into();
            }
            Ok(result)
        });
        let snapshot = cluster(vec![web_ingress("web", "ours", 1)], &["10.0.0.1"]);
        let report = run_with(&ctx, &[], &snapshot, &mut States::new(), Force::None).await;
        let issue = report.ingress[0].issues.iter().find(|i| i.reason == "Quarantined").expect("the resource is quarantined");
        assert!(!issue.message.contains("gw.internal") && !issue.message.contains("secret-body"), "{}", issue.message);
        assert!(issue.message.contains("is quarantined"), "{}", issue.message);
    }

    #[tokio::test]
    async fn gateway_error_text_never_reaches_an_ingress_issue() {
        let (backend, ctx) = setup(Scripted::new(), BackendType::Apisix);
        *backend.dump_error.lock().unwrap() = Some("POST http://gw.internal:9180/apisix/admin failed: secret-body".into());
        let snapshot = cluster(vec![web_ingress("web", "ours", 1)], &["10.0.0.1"]);
        let report = run_with(&ctx, &[], &snapshot, &mut States::new(), Force::None).await;
        let issue = report.ingress[0].issues.iter().find(|i| i.reason == "BackendRejected").expect("the rejection is reported");
        assert!(!issue.message.contains("gw.internal") && !issue.message.contains("secret-body"), "{}", issue.message);
        assert_eq!(report.rejected.len(), 1);
        assert!(report.rejected[0].1.contains("gw.internal"), "the full text stays for the log");
    }

    #[tokio::test]
    async fn deleting_the_last_adcconfig_removes_its_resources_from_the_gateway() {
        let (backend, ctx) = setup(Scripted::new(), BackendType::Apisix);
        *backend.remote.lock().unwrap() = remote_of(&service_yaml(&["x"]), "b");
        run_with(&ctx, &[], &Snapshot::empty(), &mut States::new(), Force::None).await;
        assert!(deleted(&backend, "x"), "{:?}", backend.pushed_names());
    }

    #[tokio::test]
    async fn deleting_the_last_ingress_removes_its_resources_from_the_gateway() {
        let (backend, ctx) = setup(Scripted::new(), BackendType::Apisix);
        let mut states = States::new();
        run_with(&ctx, &[], &cluster(vec![web_ingress("web", "ours", 1)], &["10.0.0.1"]), &mut states, Force::None).await;
        *backend.remote.lock().unwrap() = remote_of(&service_yaml(&[WEB_SERVICE]), "b");
        run_with(&ctx, &[], &cluster(vec![], &["10.0.0.1"]), &mut states, Force::None).await;
        assert!(deleted(&backend, WEB_SERVICE), "{:?}", backend.pushed_names());
    }

    #[tokio::test]
    async fn a_backend_without_sources_is_pushed_empty_once_and_then_skipped_on_an_unchanged_gateway() {
        let (backend, ctx) = setup(Scripted::new(), BackendType::Apisix);
        let mut states = States::new();
        run_with(&ctx, &[], &Snapshot::empty(), &mut states, Force::None).await;
        assert!(states[&key("b")].last_synced.is_some());
        run_with(&ctx, &[], &Snapshot::empty(), &mut states, Force::None).await;
        assert!(backend.pushed_names().is_empty());
    }

    #[tokio::test]
    async fn a_backend_whose_sources_are_all_invalid_leaves_the_gateway_untouched() {
        let (backend, ctx) = setup(Scripted::new(), BackendType::Apisix);
        *backend.remote.lock().unwrap() = remote_of(&service_yaml(&["x"]), "b");
        run_with(&ctx, &[make("broken", 1, "services: [")], &Snapshot::empty(), &mut States::new(), Force::None).await;
        assert!(backend.pushed_names().is_empty());
    }

    #[tokio::test]
    async fn a_backend_that_is_not_ready_is_left_alone_even_without_sources() {
        let targets = Arc::new(ScriptedTargets::default());
        targets.fail("b", BackendProblem { reason: "TokenMissing", message: "no token".into() });
        let ctx = test_ctx(targets);
        let report = run_with(&ctx, &[], &Snapshot::empty(), &mut States::new(), Force::None).await;
        assert!(!report.pushed && report.failed.is_empty());
        assert!(states_empty(&report));
    }

    fn states_empty(report: &PassReport) -> bool {
        report.statuses.is_empty() && report.ingress.is_empty()
    }

    /// Both signals run in one test, because a signal raised by a parallel test would reach
    /// every registered listener in the process.
    #[cfg(unix)]
    #[tokio::test]
    async fn shutdown_signal_resolves_on_sigterm_and_sigint() {
        for signal in [libc::SIGTERM, libc::SIGINT] {
            let waiting = tokio::spawn(shutdown_signal());
            // The listeners register on their first poll, so let the task run before raising.
            tokio::task::yield_now().await;
            assert!(unsafe { libc::raise(signal) } == 0);
            tokio::time::timeout(std::time::Duration::from_secs(5), waiting)
                .await
                .unwrap_or_else(|_| panic!("shutdown_signal did not resolve on signal {signal}"))
                .unwrap();
        }
    }
}
