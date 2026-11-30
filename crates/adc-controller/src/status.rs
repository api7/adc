//! Turns the outcome of a pass into the status of each `ADCConfig`.

use k8s_openapi::apimachinery::pkg::apis::meta::v1::{Condition, Time};

use crate::crd::ADCConfigStatus;
use crate::merge::{CrRef, MergeResult, RejectReason};
use crate::sync::Outcome;

/// With no accepted CR the merged configuration is empty. Pushing it would
/// wipe every managed resource from the gateway, so the pass is skipped.
pub fn should_skip_sync(merge: &MergeResult) -> bool {
    merge.accepted.is_empty()
}

fn same(a: &CrRef, b: &CrRef) -> bool {
    a.namespace == b.namespace && a.name == b.name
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

    let conditions = drafts
        .into_iter()
        .map(|d| {
            let unchanged = previous
                .and_then(|p| p.conditions.iter().find(|c| c.type_ == d.kind))
                .filter(|c| c.status == d.status);
            Condition {
                type_: d.kind.to_string(),
                status: d.status.to_string(),
                reason: d.reason.to_string(),
                message: d.message,
                observed_generation: Some(cr.generation),
                last_transition_time: unchanged.map_or_else(|| now.clone(), |c| c.last_transition_time.clone()),
            }
        })
        .collect();

    ADCConfigStatus { observed_generation: Some(cr.generation), conditions, quarantined, backend_ref: None }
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
        CrRef { namespace: "ns".into(), name: name.into(), created: Some(at(1)), generation: 7 }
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
        assert!(should_skip_sync(&MergeResult::default()));
        assert!(!should_skip_sync(&accepted(&["a"])));
    }
}
