//! Tells the owner of an Ingress what happened to it, once per change.

use std::collections::HashMap;

use k8s_openapi::api::core::v1::ObjectReference;
use kube::runtime::events::{Event, EventType, Recorder};

use super::{IngressReport, Issue};

/// One Kubernetes Event to send.
#[derive(Clone, Debug, PartialEq)]
pub struct Emit {
    pub reference: ObjectReference,
    pub warning: bool,
    pub reason: String,
    pub note: String,
}

#[derive(PartialEq, Eq)]
struct State {
    issues: Vec<Issue>,
    synced: bool,
}

/// Remembers what each Ingress last reported, so an Event goes out only when it changes.
#[derive(Default)]
pub struct Tracker {
    last: HashMap<(String, String), State>,
}

impl Tracker {
    pub fn new() -> Self {
        Self::default()
    }

    /// Forgets everything, so every Ingress reports again. Used when Events may have been lost.
    pub fn reset(&mut self) {
        self.last.clear();
    }

    /// Drops what is known about the Ingress of an Event that was not delivered, so the next pass sends it again.
    pub fn forget(&mut self, emit: &Emit) {
        let key = (emit.reference.namespace.clone().unwrap_or_default(), emit.reference.name.clone().unwrap_or_default());
        self.last.remove(&key);
    }

    /// Events for what is new in `reports`. An Ingress missing from `reports` is forgotten.
    pub fn changed(&mut self, reports: &[IngressReport]) -> Vec<Emit> {
        let mut emits = Vec::new();
        let mut next = HashMap::new();
        for report in reports {
            let key = (report.source.namespace.clone(), report.source.name.clone());
            let state = State { issues: report.issues.clone(), synced: report.synced };
            let previous = self.last.get(&key);
            if previous != Some(&state) {
                for issue in state.issues.iter().filter(|issue| previous.is_none_or(|p| !p.issues.contains(issue))) {
                    emits.push(Emit {
                        reference: report.reference.clone(),
                        warning: true,
                        reason: issue.reason.to_string(),
                        note: issue.message.clone(),
                    });
                }
                if state.issues.is_empty() && state.synced {
                    emits.push(Emit {
                        reference: report.reference.clone(),
                        warning: false,
                        reason: "Synced".into(),
                        note: "the gateway holds the configuration of this Ingress".into(),
                    });
                }
            }
            next.insert(key, state);
        }
        self.last = next;
        emits
    }
}

/// Whether the Event was delivered.
pub async fn publish(recorder: &Recorder, emit: &Emit) -> bool {
    let event = Event {
        type_: if emit.warning { EventType::Warning } else { EventType::Normal },
        reason: emit.reason.clone(),
        note: Some(emit.note.clone()),
        action: "Reconcile".into(),
        secondary: None,
    };
    match recorder.publish(&event, &emit.reference).await {
        Ok(()) => true,
        Err(error) => {
            tracing::warn!(reason = %emit.reason, "failed to publish an Event for an Ingress: {error}");
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::merge::{CrRef, SourceKind};

    fn report(name: &str, issues: &[(&'static str, &str)], synced: bool) -> IngressReport {
        IngressReport {
            source: CrRef { kind: SourceKind::Ingress, namespace: "ns".into(), name: name.into(), created: None, generation: 1 },
            reference: ObjectReference { name: Some(name.into()), namespace: Some("ns".into()), ..ObjectReference::default() },
            issues: issues.iter().map(|(reason, message)| Issue::new(reason, *message)).collect(),
            synced,
        }
    }

    #[test]
    fn a_clean_first_report_emits_one_normal_synced_event() {
        let emits = Tracker::new().changed(&[report("web", &[], true)]);
        assert_eq!(emits.len(), 1);
        assert!(!emits[0].warning && emits[0].reason == "Synced");
    }

    #[test]
    fn an_unchanged_report_emits_nothing() {
        let mut tracker = Tracker::new();
        tracker.changed(&[report("web", &[("PortNotFound", "no port")], true)]);
        assert!(tracker.changed(&[report("web", &[("PortNotFound", "no port")], true)]).is_empty());
    }

    #[test]
    fn an_unchanged_clean_report_does_not_repeat_the_synced_event() {
        let mut tracker = Tracker::new();
        assert_eq!(tracker.changed(&[report("web", &[], true)]).len(), 1);
        assert!(tracker.changed(&[report("web", &[], true)]).is_empty());
    }

    #[test]
    fn a_forgotten_event_is_emitted_again_by_the_next_identical_report() {
        let mut tracker = Tracker::new();
        let reports = [report("web", &[("PortNotFound", "no port")], true), report("other", &[], true)];
        let emits = tracker.changed(&reports);
        assert_eq!(emits.len(), 2);
        tracker.forget(&emits[0]);
        let again = tracker.changed(&reports);
        assert_eq!(again.len(), 1);
        assert_eq!(again[0].reference.name.as_deref(), Some("web"));
    }

    #[test]
    fn reset_makes_every_ingress_emit_again() {
        let mut tracker = Tracker::new();
        assert_eq!(tracker.changed(&[report("web", &[("PortNotFound", "no port")], true)]).len(), 1);
        tracker.reset();
        assert_eq!(tracker.changed(&[report("web", &[("PortNotFound", "no port")], true)]).len(), 1);
    }

    #[test]
    fn a_new_issue_emits_one_warning_event() {
        let mut tracker = Tracker::new();
        tracker.changed(&[report("web", &[], true)]);
        let emits = tracker.changed(&[report("web", &[("PortNotFound", "no port")], true)]);
        assert_eq!(emits.len(), 1);
        assert!(emits[0].warning && emits[0].reason == "PortNotFound" && emits[0].note == "no port");
    }

    #[test]
    fn only_the_added_issue_is_emitted_again() {
        let mut tracker = Tracker::new();
        tracker.changed(&[report("web", &[("A", "a")], false)]);
        let emits = tracker.changed(&[report("web", &[("A", "a"), ("B", "b")], false)]);
        assert_eq!(emits.iter().map(|e| e.reason.as_str()).collect::<Vec<_>>(), vec!["B"]);
    }

    #[test]
    fn a_resolved_issue_emits_a_normal_synced_event() {
        let mut tracker = Tracker::new();
        tracker.changed(&[report("web", &[("PortNotFound", "no port")], false)]);
        let emits = tracker.changed(&[report("web", &[], true)]);
        assert_eq!(emits.len(), 1);
        assert!(!emits[0].warning && emits[0].reason == "Synced");
    }

    #[test]
    fn an_ingress_that_disappears_is_forgotten_and_a_new_one_with_its_name_emits_again() {
        let mut tracker = Tracker::new();
        tracker.changed(&[report("web", &[], true)]);
        tracker.changed(&[]);
        assert_eq!(tracker.changed(&[report("web", &[], true)]).len(), 1);
    }
}
