//! Turns the outcome of a pass into the status of each `ADCConfig`.

use k8s_openapi::apimachinery::pkg::apis::meta::v1::{Condition, Time};

use crate::backends::BackendProblem;
use crate::crd::{ADCBackendStatus, ADCConfigStatus};
use crate::merge::{CrRef, MergeResult, RejectReason};
#[cfg(test)]
use crate::merge::SourceKind;
use crate::sync::Outcome;

/// With no accepted CR the merged configuration is empty. Pushing it would
/// wipe every managed resource from the gateway, so the pass is skipped.
pub fn should_skip_sync(merge: &MergeResult, inputs: usize) -> bool {
    inputs > 0 && merge.accepted.is_empty()
}

pub(crate) fn same(a: &CrRef, b: &CrRef) -> bool {
    a.kind == b.kind && a.namespace == b.namespace && a.name == b.name
}

struct Draft {
    kind: &'static str,
    status: &'static str,
    reason: &'static str,
    message: String,
}

fn draft(kind: &'static str, status: &'static str, reason: &'static str, message: impl Into<String>) -> Draft {
    Draft { kind, status, reason, message: message.into() }
}

/// Turns drafts into conditions. A condition keeps its transition time
/// unless its `status` value flips.
fn build_conditions(drafts: Vec<Draft>, previous: &[Condition], generation: i64, now: &Time) -> Vec<Condition> {
    drafts
        .into_iter()
        .map(|d| {
            let unchanged = previous.iter().find(|c| c.type_ == d.kind).filter(|c| c.status == d.status);
            Condition {
                type_: d.kind.to_string(),
                status: d.status.to_string(),
                reason: d.reason.to_string(),
                message: d.message,
                observed_generation: Some(generation),
                last_transition_time: unchanged.map_or_else(|| now.clone(), |c| c.last_transition_time.clone()),
            }
        })
        .collect()
}

/// The status `cr` should have after a pass. `outcome` is `None` when no
/// sync ran for it. A condition keeps its transition time unless its
/// `status` value flips.
pub fn compute(
    cr: &CrRef,
    previous: Option<&ADCConfigStatus>,
    merge: &MergeResult,
    outcome: Option<&Outcome>,
    now: Time,
) -> ADCConfigStatus {
    let mut drafts = Vec::new();
    let mut quarantined = Vec::new();

    if let Some(rejection) = merge.rejected.iter().find(|r| same(&r.cr, cr)) {
        let message = match &rejection.reason {
            RejectReason::InvalidConfig(message) => message.clone(),
            RejectReason::Conflict { .. } => String::new(),
        };
        drafts.push(draft("Accepted", "False", "InvalidConfig", message));
        drafts.push(draft("Synced", "False", "NotAccepted", "the configuration was not accepted"));
    } else {
        drafts.push(draft("Accepted", "True", "Accepted", "the configuration was accepted"));

        let conflicts: Vec<String> = merge
            .conflicts
            .iter()
            .filter(|r| same(&r.cr, cr))
            .filter_map(|r| match &r.reason {
                RejectReason::Conflict { key, with } => Some(format!(
                    "{} {} is already owned by {}/{}",
                    key.resource_type, key.id, with.namespace, with.name
                )),
                RejectReason::InvalidConfig(_) => None,
            })
            .collect();

        let held = match outcome {
            Some(Outcome::Synced { quarantine } | Outcome::Skipped { quarantine } | Outcome::Rejected { quarantine, .. }) => Some(quarantine),
            _ => None,
        };
        let mut messages = conflicts.clone();
        if let Some(quarantine) = held {
            for (key, entry) in quarantine.entries() {
                if merge.owners.get(key).is_some_and(|owner| same(owner, cr)) {
                    messages.push(format!("{} {} is quarantined: {}", key.resource_type, key.id, entry.message));
                    quarantined.push(crate::crd::QuarantinedResource {
                        resource_type: key.resource_type.to_string(),
                        id: key.id.clone(),
                        content_hash: entry.content_hash.clone(),
                        message: entry.message.clone(),
                    });
                }
            }
        }
        if messages.is_empty() {
            drafts.push(draft("Degraded", "False", "AsExpected", "every resource is in sync"));
        } else {
            let reason = if quarantined.is_empty() { "Conflict" } else { "Quarantined" };
            drafts.push(draft("Degraded", "True", reason, messages.join("; ")));
        }

        drafts.push(match outcome {
            Some(Outcome::Synced { .. } | Outcome::Skipped { .. }) => draft("Synced", "True", "Synced", "pushed to the gateway"),
            Some(Outcome::Rejected { message, .. }) => draft(
                "Synced",
                "False",
                "BackendRejected",
                format!("the gateway rejected the update and the resource at fault could not be identified: {message}"),
            ),
            None => draft("Synced", "Unknown", "Pending", "waiting for the next sync"),
        });
    }

    let previous_conditions = previous.map(|p| p.conditions.as_slice()).unwrap_or_default();
    let conditions = build_conditions(drafts, previous_conditions, cr.generation, &now);

    ADCConfigStatus { observed_generation: Some(cr.generation), conditions, quarantined, backend_ref: None }
}

/// `compute` for a config whose backend resolved: adds `ResolvedRefs=True`
/// and records which backend the status is about.
pub fn compute_for_backend(
    cr: &CrRef,
    previous: Option<&ADCConfigStatus>,
    merge: &MergeResult,
    outcome: Option<&Outcome>,
    backend: &str,
    now: Time,
) -> ADCConfigStatus {
    let mut status = compute(cr, previous, merge, outcome, now.clone());
    let previous_conditions = previous.map(|p| p.conditions.as_slice()).unwrap_or_default();
    let resolved = draft("ResolvedRefs", "True", "Resolved", format!("the backend {backend} is ready"));
    status.conditions.extend(build_conditions(vec![resolved], previous_conditions, cr.generation, &now));
    status.backend_ref = Some(backend.to_string());
    status
}

/// Why a config has no backend to push to.
pub enum Resolution {
    NoBackendRef,
    BackendNotFound(String),
    BackendNotReady { name: String, message: String },
}

/// The status of a config that is not pushed because its backend did not
/// resolve. The config itself is still judged: `parse_error` is its parse
/// failure, if any.
pub fn unresolved(
    cr: &CrRef,
    previous: Option<&ADCConfigStatus>,
    parse_error: Option<String>,
    resolution: &Resolution,
    now: Time,
) -> ADCConfigStatus {
    let accepted = match parse_error {
        Some(message) => draft("Accepted", "False", "InvalidConfig", message),
        None => draft("Accepted", "True", "Accepted", "the configuration was accepted"),
    };
    let resolved = match resolution {
        Resolution::NoBackendRef => draft("ResolvedRefs", "False", "NoBackendRef", "spec.backendRef is not set"),
        Resolution::BackendNotFound(name) => {
            draft("ResolvedRefs", "False", "BackendNotFound", format!("the ADCBackend {name} does not exist in this namespace"))
        }
        Resolution::BackendNotReady { name, message } => {
            draft("ResolvedRefs", "False", "BackendNotReady", format!("the ADCBackend {name} is not ready: {message}"))
        }
    };
    let drafts = vec![
        accepted,
        resolved,
        draft("Synced", "False", "BackendNotResolved", "the configuration is not pushed because its backend did not resolve"),
        draft("Degraded", "False", "AsExpected", "nothing to report"),
    ];
    let previous_conditions = previous.map(|p| p.conditions.as_slice()).unwrap_or_default();
    ADCConfigStatus {
        observed_generation: Some(cr.generation),
        conditions: build_conditions(drafts, previous_conditions, cr.generation, &now),
        quarantined: Vec::new(),
        backend_ref: None,
    }
}

/// The status of an `ADCBackend`: `Ready` unless `problem` says otherwise.
pub fn backend_status(
    previous: Option<&ADCBackendStatus>,
    generation: i64,
    problem: Option<&BackendProblem>,
    now: Time,
) -> ADCBackendStatus {
    let ready = match problem {
        None => draft("Ready", "True", "Ready", "the backend can be used"),
        Some(problem) => draft("Ready", "False", problem.reason, problem.message.clone()),
    };
    let previous_conditions = previous.map(|p| p.conditions.as_slice()).unwrap_or_default();
    ADCBackendStatus {
        observed_generation: Some(generation),
        conditions: build_conditions(vec![ready], previous_conditions, generation, &now),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use adc_sdk::ResourceType;
    use k8s_openapi::apimachinery::pkg::apis::meta::v1::Time;

    use super::*;
    use crate::crd::ADCConfigStatus;
    use crate::merge::{CrRef, MergeResult, RejectReason, Rejection, ResourceKey};
    use crate::quarantine::Quarantine;
    use crate::sync::Outcome;

    fn at(secs: i64) -> Time {
        Time(k8s_openapi::jiff::Timestamp::from_second(secs).unwrap())
    }

    fn cr(name: &str) -> CrRef {
        CrRef { kind: SourceKind::Config, namespace: "ns".into(), name: name.into(), created: Some(at(1)), generation: 7 }
    }

    fn key(id: &str) -> ResourceKey {
        ResourceKey { resource_type: ResourceType::Service, id: id.into() }
    }

    fn cond<'a>(status: &'a ADCConfigStatus, kind: &str) -> Option<&'a k8s_openapi::apimachinery::pkg::apis::meta::v1::Condition> {
        status.conditions.iter().find(|c| c.type_ == kind)
    }

    fn accepted(names: &[&str]) -> MergeResult {
        MergeResult { accepted: names.iter().map(|n| cr(n)).collect(), ..Default::default() }
    }

    fn synced() -> Outcome {
        Outcome::Synced { quarantine: Quarantine::default() }
    }

    #[test]
    fn invalid_config_sets_accepted_false() {
        let mut merge = MergeResult::default();
        merge.rejected.push(Rejection { cr: cr("a"), reason: RejectReason::InvalidConfig("bad yaml".into()) });
        let status = compute(&cr("a"), None, &merge, Some(&synced()), at(10));
        let accepted = cond(&status, "Accepted").unwrap();
        assert_eq!((accepted.status.as_str(), accepted.reason.as_str()), ("False", "InvalidConfig"));
        assert!(accepted.message.contains("bad yaml"));
        assert_eq!(cond(&status, "Synced").unwrap().status, "False");
        assert!(cond(&status, "Degraded").is_none());
    }

    #[test]
    fn conflict_sets_degraded_and_stays_accepted() {
        let mut merge = accepted(&["a", "b"]);
        merge.conflicts.push(Rejection { cr: cr("b"), reason: RejectReason::Conflict { key: key("x"), with: cr("a") } });
        let status = compute(&cr("b"), None, &merge, Some(&synced()), at(10));
        assert_eq!(cond(&status, "Accepted").unwrap().status, "True");
        let degraded = cond(&status, "Degraded").unwrap();
        assert_eq!((degraded.status.as_str(), degraded.reason.as_str()), ("True", "Conflict"));
        assert!(degraded.message.contains("ns/a"));
        let other = compute(&cr("a"), None, &merge, Some(&synced()), at(10));
        assert_eq!(cond(&other, "Degraded").unwrap().status, "False");
    }

    #[test]
    fn quarantine_is_reported_on_the_owning_cr_only() {
        let mut merge = accepted(&["a", "b"]);
        merge.owners = HashMap::from([(key("x"), cr("a")), (key("y"), cr("b"))]);
        let mut quarantine = Quarantine::default();
        quarantine.insert(key("x"), "h".into(), "plugin error".into());
        let outcome = Outcome::Synced { quarantine };
        let a = compute(&cr("a"), None, &merge, Some(&outcome), at(10));
        let b = compute(&cr("b"), None, &merge, Some(&outcome), at(10));
        assert_eq!(a.quarantined.len(), 1);
        assert_eq!(cond(&a, "Degraded").unwrap().reason, "Quarantined");
        assert_eq!(cond(&a, "Synced").unwrap().status, "True");
        assert!(b.quarantined.is_empty());
        assert_eq!(cond(&b, "Degraded").unwrap().status, "False");
    }

    #[test]
    fn synced_outcome_sets_synced_true_and_generation() {
        let status = compute(&cr("a"), None, &accepted(&["a"]), Some(&synced()), at(10));
        let synced = cond(&status, "Synced").unwrap();
        assert_eq!((synced.status.as_str(), synced.reason.as_str()), ("True", "Synced"));
        assert_eq!(status.observed_generation, Some(7));
        assert_eq!(synced.observed_generation, Some(7));
    }

    #[test]
    fn backend_rejection_marks_every_accepted_cr_synced_false() {
        let mut merge = accepted(&["a"]);
        merge.rejected.push(Rejection { cr: cr("bad"), reason: RejectReason::InvalidConfig("x".into()) });
        let outcome = Outcome::Rejected { message: "gateway said no".into(), quarantine: Quarantine::default() };
        let a = compute(&cr("a"), None, &merge, Some(&outcome), at(10));
        let synced = cond(&a, "Synced").unwrap();
        assert_eq!((synced.status.as_str(), synced.reason.as_str()), ("False", "BackendRejected"));
        assert!(synced.message.contains("gateway said no"));
        let bad = compute(&cr("bad"), None, &merge, Some(&outcome), at(10));
        assert_eq!(cond(&bad, "Accepted").unwrap().reason, "InvalidConfig");
        assert_eq!(cond(&bad, "Synced").unwrap().reason, "NotAccepted");
    }

    #[test]
    fn a_rejected_outcome_still_lists_the_quarantine() {
        let mut merge = accepted(&["a"]);
        merge.owners = HashMap::from([(key("x"), cr("a"))]);
        let mut quarantine = Quarantine::default();
        quarantine.insert(key("x"), "h".into(), "plugin error".into());
        let outcome = Outcome::Rejected { message: "503".into(), quarantine };
        let status = compute(&cr("a"), None, &merge, Some(&outcome), at(10));
        assert_eq!(status.quarantined.len(), 1);
        assert_eq!(cond(&status, "Degraded").unwrap().reason, "Quarantined");
    }

    #[test]
    fn last_transition_time_is_stable_when_nothing_changed() {
        let merge = accepted(&["a"]);
        let first = compute(&cr("a"), None, &merge, Some(&synced()), at(10));
        let second = compute(&cr("a"), Some(&first), &merge, Some(&synced()), at(99));
        assert_eq!(cond(&second, "Synced").unwrap().last_transition_time, at(10));
        let flipped = compute(&cr("a"), Some(&second), &merge, Some(&Outcome::Rejected { message: "x".into(), quarantine: Quarantine::default() }), at(200));
        assert_eq!(cond(&flipped, "Synced").unwrap().last_transition_time, at(200));
        assert_eq!(cond(&flipped, "Accepted").unwrap().last_transition_time, at(10));
    }

    #[test]
    fn empty_accepted_set_skips_sync() {
        assert!(should_skip_sync(&MergeResult::default(), 1));
        assert!(!should_skip_sync(&accepted(&["a"]), 1));
    }

    #[test]
    fn no_inputs_at_all_is_an_empty_desired_state_and_is_pushed() {
        assert!(!should_skip_sync(&MergeResult::default(), 0));
    }

    #[test]
    fn compute_for_backend_adds_resolved_refs_true_and_records_the_backend() {
        let status = compute_for_backend(&cr("a"), None, &accepted(&["a"]), Some(&synced()), "prod", at(10));
        let resolved = cond(&status, "ResolvedRefs").unwrap();
        assert_eq!((resolved.status.as_str(), resolved.reason.as_str()), ("True", "Resolved"));
        assert_eq!(status.backend_ref.as_deref(), Some("prod"));
        assert_eq!(cond(&status, "Synced").unwrap().status, "True");
    }

    #[test]
    fn unresolved_status_says_why_and_still_reports_a_parse_error() {
        let status = unresolved(&cr("a"), None, Some("bad yaml".into()), &Resolution::NoBackendRef, at(10));
        let accepted = cond(&status, "Accepted").unwrap();
        assert_eq!((accepted.status.as_str(), accepted.reason.as_str()), ("False", "InvalidConfig"));
        let resolved = cond(&status, "ResolvedRefs").unwrap();
        assert_eq!((resolved.status.as_str(), resolved.reason.as_str()), ("False", "NoBackendRef"));
        let synced = cond(&status, "Synced").unwrap();
        assert_eq!((synced.status.as_str(), synced.reason.as_str()), ("False", "BackendNotResolved"));
        assert_eq!(cond(&status, "Degraded").unwrap().status, "False");
        assert!(status.quarantined.is_empty());
        assert_eq!(status.backend_ref, None);
    }

    #[test]
    fn unresolved_reasons_name_the_backend_and_the_problem() {
        let missing = unresolved(&cr("a"), None, None, &Resolution::BackendNotFound("prod".into()), at(10));
        let resolved = cond(&missing, "ResolvedRefs").unwrap();
        assert_eq!(resolved.reason, "BackendNotFound");
        assert!(resolved.message.contains("prod"), "{}", resolved.message);
        assert_eq!(cond(&missing, "Accepted").unwrap().status, "True");

        let not_ready = Resolution::BackendNotReady { name: "prod".into(), message: "the Secret t does not exist".into() };
        let status = unresolved(&cr("a"), None, None, &not_ready, at(10));
        let resolved = cond(&status, "ResolvedRefs").unwrap();
        assert_eq!(resolved.reason, "BackendNotReady");
        assert!(resolved.message.contains("the Secret t does not exist"), "{}", resolved.message);
    }

    #[test]
    fn backend_status_ready_true_and_false_with_reason() {
        let ready = backend_status(None, 3, None, at(10));
        let condition = &ready.conditions[0];
        assert_eq!((condition.type_.as_str(), condition.status.as_str(), condition.reason.as_str()), ("Ready", "True", "Ready"));
        assert_eq!(ready.observed_generation, Some(3));

        let problem = BackendProblem { reason: "SecretNotFound", message: "no such secret".into() };
        let broken = backend_status(None, 3, Some(&problem), at(10));
        let condition = &broken.conditions[0];
        assert_eq!((condition.status.as_str(), condition.reason.as_str()), ("False", "SecretNotFound"));
        assert_eq!(condition.message, "no such secret");
    }

    #[test]
    fn backend_status_keeps_the_transition_time_until_the_status_flips() {
        let first = backend_status(None, 1, None, at(10));
        let same = backend_status(Some(&first), 2, None, at(20));
        assert_eq!(same.conditions[0].last_transition_time, at(10));
        let problem = BackendProblem { reason: "InvalidSpec", message: "x".into() };
        let flipped = backend_status(Some(&same), 2, Some(&problem), at(30));
        assert_eq!(flipped.conditions[0].last_transition_time, at(30));
    }
}
