//! The controller loop: watch every `ADCConfig` and `ADCBackend`, group the
//! configs by backend, merge and push each group on its own, and write back
//! the status of everything.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use adc_sdk::{Backend, BackendError};
use futures::StreamExt;
use k8s_openapi::apimachinery::pkg::apis::meta::v1::Time;
use kube::api::{Patch, PatchParams};
use kube::runtime::{WatchStreamExt, reflector, watcher};
use kube::{Api, Client, ResourceExt};
use tokio::sync::Notify;

use crate::args::RunArgs;
use crate::backends::BackendProblem;
use crate::crd::{ADCBackend, ADCBackendStatus, ADCConfig, ADCConfigStatus};
use crate::error::ControllerError;
use crate::groups::{self, GroupKey, Unresolved};
use crate::leader;
use crate::merge::{self, CrRef};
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

struct GroupResult {
    statuses: Vec<(CrRef, ADCConfigStatus)>,
    pushed: bool,
    rejected: Option<String>,
}

/// Merges and pushes the configs of one backend. An `Err` is a failure that
/// no single resource is to blame for.
async fn sync_group(
    key: &GroupKey,
    target: &Target,
    crs: &[Arc<ADCConfig>],
    state: &mut PassState,
    force: bool,
    now: &Time,
) -> Result<GroupResult, BackendError> {
    let inputs = crs.iter().map(|cr| (cr_ref(cr), merge::parse(&cr.spec, &target.labels))).collect();
    let merged = merge::merge(inputs);
    tracing::debug!(
        backend = %format!("{}/{}", key.namespace, key.backend),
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

    // A new client means a changed target, so nothing counts as synced yet.
    if !state.synced_to.as_ref().is_some_and(|synced| Arc::ptr_eq(synced, &target.backend)) {
        state.last_synced = None;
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

    let mut pushed = false;
    let outcome = if status::should_skip_sync(&merged) {
        tracing::info!(backend = %format!("{}/{}", key.namespace, key.backend), "no ADCConfig was accepted, leaving the gateway untouched");
        None
    } else {
        let hash = digest(&merged.merged);
        let marker = (hash, fingerprint(&held));
        if !force && state.last_synced.as_ref() == Some(&marker) {
            tracing::debug!("the merged configuration is unchanged, nothing to push");
            Some(Outcome::Synced { quarantine: held })
        } else {
            let outcome =
                run_pass(target.backend.as_ref(), target.kind, &merged.merged, &target.selector, held).await?;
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
                forced = force,
                "sync pass finished"
            );
            Some(outcome)
        }
    };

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
    Ok(GroupResult { statuses, pushed, rejected })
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
/// which catches drift on the gateway.
pub async fn pass(
    ctx: &Ctx,
    crs: Vec<Arc<ADCConfig>>,
    backends: Vec<Arc<ADCBackend>>,
    states: &mut BTreeMap<GroupKey, PassState>,
    force: &Force,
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
        let target = match targets.get(key) {
            Some(Ok(target)) => target,
            Some(Err(problem)) => {
                for cr in members {
                    let resolution = Resolution::BackendNotReady { name: key.backend.clone(), message: problem.message.clone() };
                    statuses.extend(unresolved_status(cr, resolution));
                }
                continue;
            }
            None => continue,
        };
        let state = states.entry(key.clone()).or_default();
        match sync_group(key, target, members, state, force.applies(key), &now).await {
            Ok(result) => {
                pushed |= result.pushed;
                statuses.extend(result.statuses);
                if let Some(message) = result.rejected {
                    failed.insert(key.clone());
                    rejected.push((key.clone(), message));
                }
            }
            Err(error) => {
                tracing::warn!("sync pass of ADCBackend {}/{} failed: {error}", key.namespace, key.backend);
                failed.insert(key.clone());
                rejected.push((key.clone(), error.to_string()));
            }
        }
    }
    Ok(PassReport { statuses, backend_statuses, pushed, failed, rejected })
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
    let ctx = Ctx { targets: Arc::new(KubeTargets::new(Arc::new(KubeSecrets::new(client.clone())))) };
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
    let (config_store, config_writer) = reflector::store::<ADCConfig>();
    let config_notify = notify.clone();
    let config_api: Api<ADCConfig> = Api::all(client.clone());
    let config_task = tokio::spawn(async move {
        let stream =
            watcher(config_api, watcher::Config::default()).default_backoff().reflect(config_writer).touched_objects();
        futures::pin_mut!(stream);
        while let Some(item) = stream.next().await {
            if let Err(error) = item {
                tracing::warn!("watching ADCConfig failed: {error}");
            }
            config_notify.notify_one();
        }
    });
    let (backend_store, backend_writer) = reflector::store::<ADCBackend>();
    let backend_notify = notify.clone();
    let backend_api: Api<ADCBackend> = Api::all(client.clone());
    let backend_task = tokio::spawn(async move {
        let stream =
            watcher(backend_api, watcher::Config::default()).default_backoff().reflect(backend_writer).touched_objects();
        futures::pin_mut!(stream);
        while let Some(item) = stream.next().await {
            if let Err(error) = item {
                tracing::warn!("watching ADCBackend failed: {error}");
            }
            backend_notify.notify_one();
        }
    });
    config_store.wait_until_ready().await.map_err(|error| ControllerError::msg(error.to_string()))?;
    backend_store.wait_until_ready().await.map_err(|error| ControllerError::msg(error.to_string()))?;
    tracing::info!(
        adcconfigs = config_store.state().len(),
        adcbackends = backend_store.state().len(),
        "the ADCConfig and ADCBackend caches are synced"
    );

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
            pending = true;
            force = Force::All;
            reason = "became the leader";
            tracing::info!("acquired the lease, this replica is the leader");
        }
        if !pending {
            tokio::select! {
                _ = notify.notified() => reason = "ADCConfig or ADCBackend changed",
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

        let result = tokio::select! {
            result = pass(&ctx, config_store.state(), backend_store.state(), &mut states, &force) => Some(result),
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
        let spec = serde_yaml_ng::from_str("type: apisix\nservers: [http://gw:9180]\ntoken: {value: t}\n").unwrap();
        let mut backend = ADCBackend::new(name, spec);
        backend.metadata.namespace = Some("ns".into());
        backend.metadata.generation = Some(1);
        Arc::new(backend)
    }

    fn key(name: &str) -> GroupKey {
        GroupKey { namespace: "ns".into(), backend: name.into() }
    }

    type States = BTreeMap<GroupKey, PassState>;

    /// One scripted backend registered as the `ADCBackend` named `b`.
    fn setup(backend: Scripted, kind: BackendType) -> (Arc<Scripted>, Ctx) {
        let backend = Arc::new(backend);
        let targets = Arc::new(ScriptedTargets::default());
        targets.add("b", backend.clone(), kind);
        (backend, Ctx { targets })
    }

    /// Several scripted backends, each registered under its own name.
    fn world(names: &[&str]) -> (Ctx, Vec<Arc<Scripted>>) {
        let targets = Arc::new(ScriptedTargets::default());
        let scripted: Vec<_> = names.iter().map(|_| Arc::new(Scripted::new())).collect();
        for (name, backend) in names.iter().zip(&scripted) {
            targets.add(name, backend.clone(), BackendType::Apisix);
        }
        (Ctx { targets }, scripted)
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
        pass(ctx, arcs(crs), vec![be("b")], states, &force).await.unwrap()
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
        assert!(logs.text().contains("no ADCConfig was accepted"), "{}", logs.text());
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

    #[tokio::test]
    async fn each_group_is_synced_to_its_own_backend() {
        let (ctx, gateways) = world(&["a", "b"]);
        let crs = [make_ref("c1", 1, &service_yaml(&["x"]), Some("a")), make_ref("c2", 2, &service_yaml(&["y"]), Some("b"))];
        let report = pass(&ctx, arcs(&crs), vec![be("a"), be("b")], &mut States::new(), &Force::None).await.unwrap();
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
        let ctx = Ctx { targets: targets.clone() };
        let crs = [make_ref("c", 1, &service_yaml(&["x"]), Some("a"))];
        let mut states = States::new();
        targets.add("a", first.clone(), BackendType::Apisix);
        pass(&ctx, arcs(&crs), vec![be("a")], &mut states, &Force::None).await.unwrap();
        targets.add("a", second.clone(), BackendType::Apisix);
        pass(&ctx, arcs(&crs), vec![be("a")], &mut states, &Force::None).await.unwrap();
        assert_eq!(first.pushed_names().len(), 1);
        assert_eq!(second.pushed_names(), vec![vec!["x".to_string()]]);
    }

    #[tokio::test]
    async fn a_failing_group_does_not_stop_the_others() {
        let (ctx, gateways) = world(&["a", "b"]);
        *gateways[0].dump_error.lock().unwrap() = Some("connection refused".into());
        let crs = [make_ref("c1", 1, &service_yaml(&["x"]), Some("a")), make_ref("c2", 2, &service_yaml(&["y"]), Some("b"))];
        let report = pass(&ctx, arcs(&crs), vec![be("a"), be("b")], &mut States::new(), &Force::None).await.unwrap();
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
        pass(&ctx, arcs(&crs), vec![be("a"), be("b")], &mut states, &Force::All).await.unwrap();
        let retry = Force::Groups(HashSet::from([key("a")]));
        pass(&ctx, arcs(&crs), vec![be("a"), be("b")], &mut states, &retry).await.unwrap();
        assert_eq!(gateways[0].pushed.lock().unwrap().len(), 2);
        assert_eq!(gateways[1].pushed.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn a_config_without_a_reference_is_never_pushed_and_says_why() {
        let (ctx, gateways) = world(&["a"]);
        let crs = [make_ref("c", 1, &service_yaml(&["x"]), None)];
        let report = pass(&ctx, arcs(&crs), vec![be("a")], &mut States::new(), &Force::All).await.unwrap();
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
        let report = pass(&ctx, arcs(&crs), vec![], &mut States::new(), &Force::All).await.unwrap();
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
        let ctx = Ctx { targets };
        let crs = [make_ref("c", 1, &service_yaml(&["x"]), Some("a"))];
        let report = pass(&ctx, arcs(&crs), vec![be("a")], &mut States::new(), &Force::All).await.unwrap();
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
        let ctx = Ctx { targets };
        let yaml = service_yaml(&["good", "bad"]);
        let mut cr = make_ref("c", 1, &yaml, Some("a"));
        let mut states = States::new();
        let first = pass(&ctx, arcs(std::slice::from_ref(&cr)), vec![be("a"), be("b")], &mut states, &Force::None).await.unwrap();
        let status = status_of(&first, "c").clone();
        assert_eq!(status.quarantined.len(), 1);
        assert_eq!(status.backend_ref.as_deref(), Some("a"));

        cr.status = Some(status);
        cr.spec.backend_ref = Some(BackendRef { name: "b".into() });
        let second = pass(&ctx, arcs(&[cr]), vec![be("a"), be("b")], &mut states, &Force::None).await.unwrap();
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
        pass(&ctx, arcs(&crs), vec![be("a"), be("b")], &mut States::new(), &Force::All).await.unwrap();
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
        let ctx = Ctx { targets };
        let crs = [make_ref("c", 1, &service_yaml(&["x"]), Some("b"))];
        let report = pass(&ctx, arcs(&crs), vec![be("a"), be("b")], &mut States::new(), &Force::All).await.unwrap();
        assert!(gateway.pushed.lock().unwrap().is_empty(), "nothing may be pushed over the other backend's resource");
        assert_eq!(status_of(&report, "c").quarantined.len(), 1);
    }

    #[tokio::test]
    async fn states_of_removed_groups_are_dropped() {
        let (ctx, _gateways) = world(&["a", "b"]);
        let both = [make_ref("c1", 1, &service_yaml(&["x"]), Some("a")), make_ref("c2", 2, &service_yaml(&["y"]), Some("b"))];
        let mut states = States::new();
        pass(&ctx, arcs(&both), vec![be("a"), be("b")], &mut states, &Force::None).await.unwrap();
        assert_eq!(states.keys().cloned().collect::<Vec<_>>(), vec![key("a"), key("b")]);
        pass(&ctx, arcs(&both[..1]), vec![be("a")], &mut states, &Force::None).await.unwrap();
        assert_eq!(states.keys().cloned().collect::<Vec<_>>(), vec![key("a")]);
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
