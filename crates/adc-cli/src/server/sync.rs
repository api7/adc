//! `PUT /sync`: lint (optional) + diff against the remote backend + apply.

use std::collections::{HashMap, HashSet};

use adc_sdk::resources::Configuration;
use adc_sdk::{Backend, BackendError, BackendSyncOptions, BackendSyncResult, BackendValidateResult, BackendValidationError, Event, EventType, ResourceType};
use axum::Json;
use axum::body::Bytes;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde::Serialize;
use serde_json::{Value, json};

use super::schema::{self, SyncInput};
use super::{backend, bad_request, internal_error, sync_lock};
use crate::config;
use crate::error::CliError;
use crate::pipeline;
use crate::telemetry;

pub async fn sync_handler(body: Bytes) -> Response {
    telemetry::run_request("sync", "PUT", "/sync", handle(body)).await
}

async fn handle(body: Bytes) -> Response {
    let input: SyncInput = match serde_json::from_slice(&body) {
        Ok(input) => input,
        Err(error) => return bad_request(json!({"message": error.to_string(), "errors": []})),
    };
    let opts = input.task.opts;

    let mut issues = schema::validate_server_addr(&opts);
    issues.extend(schema::validate_tls_material(&opts));
    if !issues.is_empty() {
        return bad_request(json!({"message": "invalid request", "errors": issues}));
    }

    let label_selector = opts.label_selector_or_default();
    let mut config_value = input.task.config;
    config::fill_labels(&mut config_value, &label_selector);

    let mut configuration: Configuration = match serde_json::from_value(config_value) {
        Ok(configuration) => configuration,
        Err(error) => {
            return bad_request(
                json!({"message": format!("invalid configuration: {error}"), "errors": []}),
            );
        }
    };

    let (include, exclude) = opts.resource_type_sets();
    // Lint before filtering so group_id checks still see declared groups.
    if opts.lint {
        let issues = adc_sdk::lint::lint(&configuration);
        if !issues.is_empty() {
            return bad_request(json!({
                "message": "Lint configuration\nThe following errors were found in configuration:",
                "errors": issues.iter().map(lint_issue_json).collect::<Vec<_>>(),
            }));
        }
    }
    config::filter_resource_types(&mut configuration, &include, &exclude);

    match run(
        &opts.backend,
        &opts,
        configuration,
        &include,
        &exclude,
        &label_selector,
    )
    .await
    {
        Ok((status, output)) => (status, Json(output)).into_response(),
        Err(error) => internal_error(json!({"message": error.to_string()})),
    }
}

async fn run(
    backend_kind: &str,
    opts: &schema::Opts,
    local: Configuration,
    include: &HashSet<ResourceType>,
    exclude: &HashSet<ResourceType>,
    label_selector: &HashMap<String, String>,
) -> Result<(StatusCode, Value), CliError> {
    let is_apisix_standalone = backend_kind == "apisix-standalone";

    let _standalone_guard = if is_apisix_standalone {
        Some(sync_lock::lock(&opts.cache_key).await)
    } else {
        None
    };

    let gateway = backend::build_backend(opts)?;
    let remote = pipeline::load_remote(gateway.as_ref(), include, exclude, label_selector).await?;
    let events = pipeline::diff(gateway.as_ref(), &local, &remote).await?;
    let sync_opts = BackendSyncOptions {
        concurrent: Some(opts.request_concurrent),
        exit_on_failure: Some(false),
    };

    let events_for_output = is_apisix_standalone.then(|| events.clone());
    let results = adc_backend_core::in_sync_phase(gateway.sync(events, sync_opts)).await?;
    match events_for_output {
        Some(events) => Ok(output_for_apisix_standalone(gateway.as_ref(), &local, &events, &results).await),
        None => Ok((StatusCode::ACCEPTED, output(&results))),
    }
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
enum SyncStatus {
    Success,
    AllFailed,
    PartialFailure,
}

fn status_of(total: usize, successes: usize, failures: usize) -> SyncStatus {
    if total == successes {
        SyncStatus::Success
    } else if total == failures {
        SyncStatus::AllFailed
    } else {
        SyncStatus::PartialFailure
    }
}

/// `server` is only ever `Some` for the per-server backends (apisix-
/// standalone) — apisix/api7ee never set it (they have exactly one
/// target, not a cluster to distinguish between), and skip it entirely
/// rather than serializing an always-`null` field, so consumers see an
/// absent key instead of a `null` one.
///
/// `applied_as` is what the event's main request actually did (`create` or
/// `update`), present only when the backend could tell. `event.type` stays
/// the planned type, so a planned create that replaced an existing resource
/// has `"type": "create"` and `applied_as: "update"`.
#[derive(Serialize)]
struct SuccessEntry {
    #[serde(skip_serializing_if = "Option::is_none")]
    server: Option<String>,
    event: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    applied_as: Option<&'static str>,
    synced_at: String,
}

#[derive(Serialize)]
struct FailedEntry {
    #[serde(skip_serializing_if = "Option::is_none")]
    server: Option<String>,
    event: Option<Value>,
    failed_at: String,
    reason: String,
}

fn output(results: &[BackendSyncResult]) -> Value {
    let now = jiff::Timestamp::now().to_string();
    let (successes, failures): (Vec<_>, Vec<_>) = results.iter().partition(|r| r.success);

    json!({
        "status": status_of(results.len(), successes.len(), failures.len()),
        "total_resources": results.len(),
        "success_count": successes.len(),
        "failed_count": failures.len(),
        "success": successes.iter().map(|r| SuccessEntry {
            server: r.server.clone(),
            event: r.event.as_ref().map(simplify_event),
            applied_as: r.applied_as.map(event_type_name),
            synced_at: now.clone(),
        }).collect::<Vec<_>>(),
        "failed": failures.iter().map(|r| FailedEntry {
            server: r.server.clone(),
            event: r.event.as_ref().map(simplify_event),
            failed_at: now.clone(),
            reason: r.error.as_ref().map(|e| e.to_string()).unwrap_or_default(),
        }).collect::<Vec<_>>(),
    })
}

/// One `BackendSyncResult` per *server*, not per event — it's whether the whole document
/// landed on that server, not whether any one resource in it was valid. Status codes:
/// `422` when every server failed (content rejected, unreachable, or a mix — `400` is only
/// for a malformed request, handled before this function); `200`/`202` when every server
/// took the write, split on whether every one also confirmed it; `202` for a partial
/// failure (some server rejecting what others accepted isn't about the document).
///
/// On `422`, re-validates *every resource this cacheKey holds* — not just this sync's own
/// diff — since a resource the diff never touched can still be the one rejected. `failed[]`
/// only ever holds what the re-validate actually named: an innocent resource swept up in the
/// same rejection is left out entirely, never guessed at, so bad-resource exclusion can't
/// blacklist it for something it never did.
async fn output_for_apisix_standalone(
    gateway: &dyn Backend,
    local: &Configuration,
    events: &[Event],
    results: &[BackendSyncResult],
) -> (StatusCode, Value) {
    let now = jiff::Timestamp::now().to_string();
    let (successes, failures): (Vec<_>, Vec<_>) = results.iter().partition(|r| r.success);
    let status = status_of(results.len(), successes.len(), failures.len());

    let (http_status, success, failed) = match status {
        SyncStatus::AllFailed => {
            // Every resource as a fresh Create event, same as `/validate`'s empty-remote
            // diff. Falls back to this sync's own `events` on error, though standalone's
            // `default_value` makes no network call and shouldn't ever fail here.
            let all_events = pipeline::diff(gateway, local, &Configuration::default()).await.unwrap_or_else(|_| events.to_vec());

            let errors = match gateway.validate(&all_events).await {
                Ok(BackendValidateResult { errors, .. }) => errors,
                // This gateway version has no `/validate` endpoint at all -- `failed` comes
                // back empty not because nothing was found, but because nothing could be
                // looked for. Worth its own log line, not silently identical to any other
                // validate failure.
                Err(BackendError::Unsupported(_)) => {
                    tracing::warn!(
                        "apisix-standalone: gateway doesn't support /validate, all-failed rejection can't be attributed to a resource"
                    );
                    vec![]
                }
                Err(_) => vec![],
            };
            (StatusCode::UNPROCESSABLE_ENTITY, Vec::new(), failed_entries(&errors, &now))
        }
        SyncStatus::Success => {
            let success = events
                .iter()
                .map(|event| SuccessEntry { server: None, event: Some(simplify_event(event)), applied_as: None, synced_at: now.clone() })
                .collect::<Vec<_>>();
            let status_code = if all_confirmed(results) { StatusCode::OK } else { StatusCode::ACCEPTED };
            (status_code, success, Vec::new())
        }
        SyncStatus::PartialFailure => {
            let success = events
                .iter()
                .map(|event| SuccessEntry { server: None, event: Some(simplify_event(event)), applied_as: None, synced_at: now.clone() })
                .collect::<Vec<_>>();
            // A server outright failing isn't "done" even if the rest confirmed -- the
            // cluster is left inconsistent, `endpoint_status` names which one, and `202`
            // says as much.
            (StatusCode::ACCEPTED, success, Vec::new())
        }
    };

    let body = json!({
        "status": status,
        "total_resources": success.len() + failed.len(),
        "success_count": success.len(),
        "failed_count": failed.len(),
        "success": success,
        "failed": failed,
        "endpoint_status": results.iter().map(|r| EndpointStatusEntry {
            server: r.server.clone(),
            success: r.success,
            confirmation: confirmation_of(r),
            reason: r.error.as_ref().map(|e| e.to_string()),
            requested_at: now.clone(),
        }).collect::<Vec<_>>(),
    });
    (http_status, body)
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
enum Confirmation {
    Applied,
    Accepted,
}

#[derive(Serialize)]
struct EndpointStatusEntry {
    server: Option<String>,
    success: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    confirmation: Option<Confirmation>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<String>,
    requested_at: String,
}

/// Whether every server's write was confirmed picked up by the data plane —
/// the bar a `Success` sync clears to answer `200` rather than `202`.
/// `confirmed: Some(false)` is the only thing that fails it; `Some(true)`
/// and `None` (a cluster too old to report the distinction, collapsed to
/// "confirmed" the same as `is_confirmed` collapses a single PUT) both pass.
/// The `failed[]` of an all-failed standalone sync: only the resources the re-validate
/// actually named. An innocent resource swept up in the same rejected document must never
/// land here, or bad-resource exclusion would blacklist it for something it never did, and
/// a rejection with no per-resource cause at all (a conf_version race, say) leaves this
/// empty on purpose, since `endpoint_status` already carries that document-level reason.
///
/// Each error is attributed through the event it carries, which the backend matched by
/// where the resource sits in the request body it validated. The id the gateway reports
/// back cannot do that job: a credential travels among the consumers under an id that
/// embeds its own consumer (`<username>/credentials/<id>`, which is how the gateway tells
/// a credential from a consumer in the first place), so it never equals the credential's
/// own `resourceId`, and two resource types that happen to share an id would be confused
/// for each other.
fn failed_entries(errors: &[BackendValidationError], now: &str) -> Vec<FailedEntry> {
    errors
        .iter()
        .filter_map(|error| {
            error.event.as_ref().map(|event| FailedEntry {
                server: None,
                event: Some(simplify_event(event)),
                failed_at: now.to_string(),
                reason: error.error.clone(),
            })
        })
        .collect()
}

fn all_confirmed(results: &[BackendSyncResult]) -> bool {
    results.iter().all(|r| r.confirmed != Some(false))
}

/// `null` for a failed write (nothing was confirmed *or* accepted) or a
/// backend/cluster that never reports the distinction (`confirmed: None`)
/// — `Applied` when the write was confirmed picked up by the data plane,
/// `Accepted` when it was only accepted for later processing.
fn confirmation_of(result: &BackendSyncResult) -> Option<Confirmation> {
    if !result.success {
        return None;
    }
    match result.confirmed {
        Some(true) => Some(Confirmation::Applied),
        Some(false) => Some(Confirmation::Accepted),
        None => None,
    }
}

/// The same spelling as the `type` of a serialized event.
fn event_type_name(event_type: EventType) -> &'static str {
    match event_type {
        EventType::Create => "create",
        EventType::Update => "update",
        EventType::Delete => "delete",
    }
}

fn simplify_event(event: &Event) -> Value {
    let mut value = match serde_json::to_value(event) {
        Ok(value) => value,
        // The sync itself already happened by the time this runs — a
        // response with a placeholder event beats panicking and losing the
        // result entirely.
        Err(error) => return json!({"error": format!("failed to serialize event: {error}")}),
    };
    if let Value::Object(map) = &mut value {
        map.remove("oldValue");
        map.remove("newValue");
        map.remove("diff");
    }
    value
}

fn lint_issue_json(issue: &adc_sdk::lint::LintIssue) -> Value {
    json!({
        "path": issue.path.iter().map(ToString::to_string).collect::<Vec<_>>(),
        "message": issue.message,
    })
}

#[cfg(test)]
mod tests {
    use adc_sdk::EventKind;

    use super::*;

    fn result(success: bool, confirmed: Option<bool>) -> BackendSyncResult {
        BackendSyncResult { success, event: None, error: None, server: Some("s1".to_string()), confirmed, applied_as: None }
    }

    fn validation_error(reported_id: &str, error: &str, event: Option<Event>) -> BackendValidationError {
        BackendValidationError {
            resource_type: "consumers".to_string(),
            resource_id: Some(reported_id.to_string()),
            resource_name: None,
            index: 0,
            error: error.to_string(),
            event,
        }
    }

    /// A credential is validated among the consumers under an id that embeds its own
    /// consumer, so the id the gateway reports back never equals the credential's own
    /// `resourceId`. What the error is attributed to has to come from the event the
    /// backend matched it to.
    #[test]
    fn a_rejected_credential_is_attributed_to_its_own_event() {
        let mut event = Event::new(ResourceType::ConsumerCredential, EventKind::Create { new_value: json!({}) }, "cred1", "key-auth");
        event.parent_id = Some("alice".to_string());

        let entries = failed_entries(&[validation_error("alice/credentials/cred1", "wrong type", Some(event))], "now");

        assert_eq!(entries.len(), 1);
        let reported = entries[0].event.as_ref().expect("the entry carries its event");
        assert_eq!(reported["resourceId"], json!("cred1"));
        assert_eq!(reported["resourceType"], json!("consumer_credential"));
        assert_eq!(reported["parentId"], json!("alice"));
        assert_eq!(entries[0].reason, "wrong type");
    }

    /// A rejection the backend could not match to a resource (a document-level error, say)
    /// is left out rather than guessed at.
    #[test]
    fn an_unattributed_error_is_left_out() {
        assert!(failed_entries(&[validation_error("", "invalid request body", None)], "now").is_empty());
    }

    /// `resourceType`/`resourceId`/`resourceName`/`parentId`: the wire field names every
    /// `/sync` consumer (AIC included) expects. `Event`/`EventKind` carry `#[serde(rename_all = ...)]` for this;
    /// asserting on the actual serialized keys here, rather than just trusting the
    /// attribute is still there, is what catches it if that attribute is ever lost.
    #[test]
    fn simplify_event_serializes_the_envelope_in_camel_case() {
        let mut event = Event::new(
            ResourceType::Route,
            EventKind::Update { old_value: json!({"id": "r1"}), new_value: json!({"id": "r1", "uri": "/foo"}), diff: None },
            "r1",
            "test-route",
        );
        event.parent_id = Some("svc1".to_string());

        let value = simplify_event(&event);
        let object = value.as_object().expect("event serializes to an object");

        for key in ["resourceType", "type", "resourceId", "resourceName", "parentId"] {
            assert!(object.contains_key(key), "missing {key:?} in {value}");
        }
        for key in ["resource_type", "resource_id", "resource_name", "parent_id"] {
            assert!(!object.contains_key(key), "unexpected snake_case key {key:?} in {value}");
        }
        assert_eq!(object["resourceType"], json!("route"));
        assert_eq!(object["type"], json!("update"));
        assert_eq!(object["resourceId"], json!("r1"));
        assert_eq!(object["resourceName"], json!("test-route"));
        assert_eq!(object["parentId"], json!("svc1"));

        // old_value/new_value are stripped by simplify_event, under either casing.
        for key in ["oldValue", "newValue", "old_value", "new_value"] {
            assert!(!object.contains_key(key), "unexpected {key:?} in {value}");
        }
    }

    /// A `Create` event has no `parentId` at all, and its casing shouldn't depend on
    /// which `EventKind` variant produced it.
    #[test]
    fn simplify_event_omits_parent_id_rather_than_nulling_it_when_absent() {
        let event = Event::new(ResourceType::Service, EventKind::Create { new_value: json!({}) }, "svc1", "test-service");

        let value = simplify_event(&event);
        let object = value.as_object().unwrap();
        assert!(!object.contains_key("parentId"), "{value}");
        assert!(!object.contains_key("parent_id"), "{value}");
        assert_eq!(object["type"], json!("create"));
    }

    /// The full `/sync` response body embeds the same camelCase envelope in both
    /// `success[]` and `failed[]` entries: this is the actual shape a caller like AIC
    /// parses `event.resourceType`/`event.resourceId` out of.
    #[test]
    fn output_embeds_the_camel_case_event_envelope_in_success_and_failed_entries() {
        let success_event = Event::new(ResourceType::Service, EventKind::Create { new_value: json!({}) }, "svc1", "test-service");
        let failed_event = Event::new(ResourceType::Route, EventKind::Create { new_value: json!({}) }, "r1", "test-route");

        let results = vec![
            BackendSyncResult { success: true, event: Some(success_event), error: None, server: Some("s1".into()), confirmed: Some(true), applied_as: None },
            BackendSyncResult {
                success: false,
                event: Some(failed_event),
                error: Some(BackendError::Api { status: 400, message: "bad config".into() }),
                server: Some("s1".into()),
                confirmed: None,
                applied_as: None,
            },
        ];

        let body = output(&results);
        let success_event = &body["success"][0]["event"];
        let failed_event = &body["failed"][0]["event"];

        assert_eq!(success_event["resourceType"], json!("service"));
        assert_eq!(success_event["resourceId"], json!("svc1"));
        assert_eq!(failed_event["resourceType"], json!("route"));
        assert_eq!(failed_event["resourceId"], json!("r1"));
        for event in [success_event, failed_event] {
            let object = event.as_object().unwrap();
            assert!(!object.contains_key("resource_type"), "{body}");
            assert!(!object.contains_key("resource_id"), "{body}");
        }
    }

    /// `event.type` keeps the planned type for existing consumers, and
    /// `applied_as` is added only where the backend reported an outcome.
    #[test]
    fn a_success_entry_carries_the_reported_outcome_only_when_there_is_one() {
        let created = |id: &str| Event::new(ResourceType::Consumer, EventKind::Create { new_value: json!({}) }, id, id);
        let success = |id: &str, applied_as| BackendSyncResult {
            success: true,
            event: Some(created(id)),
            error: None,
            server: None,
            confirmed: None,
            applied_as,
        };

        let body = output(&[
            success("replaced", Some(EventType::Update)),
            success("created", Some(EventType::Create)),
            success("unknown", None),
        ]);

        let entries = body["success"].as_array().unwrap();
        for entry in entries {
            assert_eq!(entry["event"]["type"], json!("create"), "{body}");
        }
        assert_eq!(entries[0]["applied_as"], json!("update"), "{body}");
        assert_eq!(entries[1]["applied_as"], json!("create"), "{body}");
        assert!(!entries[2].as_object().unwrap().contains_key("applied_as"), "{body}");
        assert_eq!(body["success_count"], json!(3), "{body}");
    }

    #[test]
    fn a_none_server_is_an_absent_key_not_a_null_value() {
        let entry = SuccessEntry { server: None, event: None, applied_as: None, synced_at: "t".to_string() };
        let value = serde_json::to_value(entry).unwrap();
        assert!(!value.as_object().unwrap().contains_key("server"), "{value}");

        let entry = FailedEntry { server: None, event: None, failed_at: "t".to_string(), reason: "x".to_string() };
        let value = serde_json::to_value(entry).unwrap();
        assert!(!value.as_object().unwrap().contains_key("server"), "{value}");
    }

    #[test]
    fn a_some_server_still_serializes_normally() {
        let entry = SuccessEntry { server: Some("s1".to_string()), event: None, applied_as: None, synced_at: "t".to_string() };
        let value = serde_json::to_value(entry).unwrap();
        assert_eq!(value["server"], json!("s1"));
    }

    #[test]
    fn endpoint_status_omits_confirmation_and_reason_when_absent_rather_than_nulling_them() {
        let entry = EndpointStatusEntry { server: Some("s1".to_string()), success: true, confirmation: None, reason: None, requested_at: "t".to_string() };
        let value = serde_json::to_value(entry).unwrap();
        let object = value.as_object().unwrap();
        assert!(!object.contains_key("confirmation"), "{value}");
        assert!(!object.contains_key("reason"), "{value}");
    }

    #[test]
    fn a_failed_write_has_no_confirmation_regardless_of_what_confirmed_says() {
        assert!(confirmation_of(&result(false, Some(true))).is_none());
        assert!(confirmation_of(&result(false, None)).is_none());
    }

    #[test]
    fn a_backend_that_never_reports_the_distinction_has_no_confirmation() {
        assert!(confirmation_of(&result(true, None)).is_none());
    }

    #[test]
    fn all_confirmed_requires_every_result_to_have_confirmed() {
        assert!(all_confirmed(&[result(true, Some(true)), result(true, Some(true))]));
    }

    #[test]
    fn all_confirmed_fails_on_a_single_merely_accepted_result() {
        assert!(!all_confirmed(&[result(true, Some(true)), result(true, Some(false))]));
    }

    #[test]
    fn all_confirmed_treats_an_unreported_distinction_as_confirmed() {
        // A cluster too old to tell 200 from 202 apart never sets `confirmed` at all --
        // collapsing that to "confirmed" is what keeps such a cluster's successful syncs at
        // 200, not permanently stuck at 202.
        assert!(all_confirmed(&[result(true, None)]));
    }

    #[test]
    fn all_confirmed_of_an_empty_slice_is_vacuously_true() {
        assert!(all_confirmed(&[]));
    }

    #[test]
    fn a_confirmed_write_serializes_to_applied() {
        let confirmation = confirmation_of(&result(true, Some(true))).unwrap();
        assert_eq!(serde_json::to_value(confirmation).unwrap(), json!("applied"));
    }

    #[test]
    fn a_merely_accepted_write_serializes_to_accepted() {
        let confirmation = confirmation_of(&result(true, Some(false))).unwrap();
        assert_eq!(serde_json::to_value(confirmation).unwrap(), json!("accepted"));
    }

    #[test]
    fn status_of_serializes_to_the_three_snake_case_values() {
        assert_eq!(serde_json::to_value(status_of(2, 2, 0)).unwrap(), json!("success"));
        assert_eq!(serde_json::to_value(status_of(2, 0, 2)).unwrap(), json!("all_failed"));
        assert_eq!(serde_json::to_value(status_of(2, 1, 1)).unwrap(), json!("partial_failure"));
    }

}
