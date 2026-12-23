//! Applying a differ's `Event`s to a live APISIX instance: `sync`.
//!
//! Two pieces of behavior are worth calling out because they're
//! APISIX-specific rather than generic "call the admin API" plumbing:
//!
//! - A service's default upstream is a *separate* admin-API resource
//!   (`/apisix/admin/upstreams/{id}`, same id as the service), so a single
//!   `SERVICE` event can turn into up to two requests, and their order
//!   matters: creating/gaining an upstream writes it first (the service's
//!   own request references it by `upstream_id`, which APISIX validates
//!   exists), losing/deleting one removes the service (or the service's own
//!   update, which clears `upstream_id`) first — nothing should reference
//!   the upstream by the time it's removed. An update whose new value still
//!   has an upstream always (re)writes the upstream sub-resource, even when
//!   the diff shows no change to it: remote data written before adc split
//!   upstreams out of services can still have the upstream inlined rather
//!   than stored as this separate resource, and the diff alone can't tell
//!   inline apart from already-split, so only an unconditional write
//!   reliably converts it. The service's own request is likewise never
//!   skipped on an update.
//! - Requests within one event are applied *sequentially* (a service's
//!   upstream write must complete before its own write starts); events are
//!   grouped by `(resource_type, event_type)` and applied *sequentially
//!   across groups* but *concurrently within a group* (bounded by
//!   `BackendSyncOptions::concurrent`), then retried individually on
//!   failure. Grouping preserves each resource type's relative event order
//!   while still letting e.g. all SSL creates happen before any upstream
//!   creates, matching the differ's own topological ordering.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicUsize, Ordering};

use adc_backend_core::{
    HttpClient, Method, RetryPolicy, concurrent_map, concurrent_map_until_err,
    deserialize_event_value, encode_path_segment, missing_parent, record_applied_as,
    record_sync_event_outcome, to_request_body,
};
use adc_sdk::resources::{self as adc};
use adc_sdk::{
    BackendError, BackendSyncOptions, BackendSyncResult, DEFAULT_EXIT_ON_FAILURE, Event, EventType,
    PathSegment, ResourceType, SYNC_EVENT_SPAN_NAME, ValueDiff,
};
use semver::Version;
use serde_json::Value;

use crate::transformer;
use crate::typing;
use crate::utils::resource_type_to_api_name;

pub struct Operator {
    client: HttpClient,
    version: Version,
    retry_policy: RetryPolicy,
}

impl Operator {
    pub fn new(client: HttpClient, version: Version) -> Self {
        Self {
            client,
            version,
            retry_policy: RetryPolicy::default(),
        }
    }

    /// Applies `events`. A version-gate rejection (`check_version_support`)
    /// is always a normal `success: false` result, never an abort, since
    /// it's produced before `operate` (the HTTP call) ever runs. An actual
    /// `operate` failure, on the other hand, aborts the whole call as an
    /// `Err` when `exit_on_failure` is set (the default): events already
    /// dispatched within that group still run to completion (there's no
    /// cheap way to cancel an in-flight request), but any event still
    /// queued behind `opts.concurrent`'s limit is dropped and never
    /// dispatched at all, and every result — from this group and any
    /// accumulated from earlier ones — is discarded in favor of the single
    /// `Err`.
    pub async fn sync(
        &self,
        events: Vec<Event>,
        opts: BackendSyncOptions,
    ) -> Result<Vec<BackendSyncResult>, BackendError> {
        let exit_on_failure = opts.exit_on_failure.unwrap_or(DEFAULT_EXIT_ON_FAILURE);

        let mut results = Vec::new();
        let (events, cascaded) = preprocess_events(events);
        let cascaded = &cascaded;
        let apply = |event| async move {
            let outcome = self.apply(event).await;
            report_cascaded(&outcome, cascaded);
            outcome
        };
        for group in group_events(events) {
            if exit_on_failure {
                let group_results =
                    concurrent_map_until_err(group, opts.concurrent, apply)
                        .await
                        .map_err(|(_, error)| error)?;
                results.extend(group_results);
            } else {
                let group_results =
                    concurrent_map(group, opts.concurrent, apply).await;
                for outcome in group_results {
                    match outcome {
                        Ok(result) => results.push(result),
                        Err((event, error)) => results.push(BackendSyncResult {
                            success: false,
                            event: Some(event),
                            error: Some(error),
                            server: None,
                            confirmed: None,
                            applied_as: None,
                        }),
                    }
                }
            }
        }
        Ok(results)
    }

    /// `Ok` is always a normal outcome (including a version-gate
    /// rejection); `Err` is specifically an `operate` (HTTP) failure, which
    /// `sync` treats differently depending on `exit_on_failure`.
    ///
    /// Wrapped in a real `SYNC_EVENT_SPAN_NAME` span for the event's whole
    /// lifetime, not a synthetic start/finish pair. The OTel status fields are
    /// recorded just before it closes.
    #[tracing::instrument(
        name = SYNC_EVENT_SPAN_NAME,
        skip_all,
        fields(
            otel.name = %adc_backend_core::sync_event_name(event.event_type(), event.resource_type, &event.resource_name),
            adc.resource.type = %event.resource_type,
            adc.resource.name = %event.resource_name,
            adc.event.type = ?event.event_type(),
            adc.event.applied_as = tracing::field::Empty,
            otel.status_code = tracing::field::Empty,
            otel.status_description = tracing::field::Empty,
        )
    )]
    // `Event` carries a resource's full JSON body (`EventKind::Update` alone
    // holds two `serde_json::Value`s), so the `Err` side is inherently
    // sizable — boxing it wouldn't help, since `BackendSyncResult` (the `Ok`
    // side) carries an `Option<Event>` of its own and is already comparably
    // large.
    #[allow(clippy::result_large_err)]
    async fn apply(&self, event: Event) -> Result<BackendSyncResult, (Event, BackendError)> {
        adc_backend_core::record_event_value(&event);
        let outcome = self.apply_inner(event).await;

        let error_text = match &outcome {
            Ok(result) if !result.success => result.error.as_ref().map(BackendError::to_string),
            Err((_, error)) => Some(error.to_string()),
            _ => None,
        };
        record_sync_event_outcome(&tracing::Span::current(), error_text.as_deref());
        outcome
    }

    // See the `#[allow(...)]` on `apply` above — same reasoning.
    #[allow(clippy::result_large_err)]
    async fn apply_inner(&self, event: Event) -> Result<BackendSyncResult, (Event, BackendError)> {
        if let Err(error) = self.check_version_support(&event) {
            log::warn!(
                "skipping {:?} {:?} \"{}\": {error}",
                event.event_type(),
                event.resource_type,
                event.resource_name
            );
            return Ok(BackendSyncResult {
                success: false,
                event: Some(event),
                error: Some(error),
                server: None,
                confirmed: None,
                applied_as: None,
            });
        }

        match self.operate(&event).await {
            Ok(applied_as) => {
                if let Some(applied) = applied_as {
                    record_applied_as(&event, applied);
                }
                Ok(BackendSyncResult {
                    success: true,
                    event: Some(event),
                    error: None,
                    server: None,
                    confirmed: None,
                    applied_as,
                })
            }
            Err(error) => Err((event, error)),
        }
    }

    fn check_version_support(&self, event: &Event) -> Result<(), BackendError> {
        if event.resource_type == ResourceType::StreamRoute && self.version < Version::new(3, 7, 0)
        {
            return Err(BackendError::Unsupported(
                "stream routes are not supported on apisix versions below 3.7.0".to_string(),
            ));
        }
        if event.resource_type == ResourceType::ConsumerCredential
            && self.version < Version::new(3, 11, 0)
        {
            return Err(BackendError::Unsupported(
                "consumer credentials are not supported on apisix versions below 3.11.0"
                    .to_string(),
            ));
        }
        Ok(())
    }

    /// Runs one event's requests sequentially, each with a retry policy.
    ///
    /// A `DELETE` on the upstream sub-resource specifically tolerates a
    /// 404: a service's default upstream only exists when the service was
    /// actually created with one (see `build_requests`'s `Create` branch),
    /// so deleting a service that never had one would otherwise fail this
    /// whole event on a request for a resource that was never there to
    /// begin with. Depending on `event.kind.old_value()` accurately
    /// recording that instead would work for the differ's own real Delete
    /// events (which do carry the full prior state) but not for a
    /// hand-built one with an incomplete `old_value` — treating "already
    /// gone" as success here doesn't depend on that being reliable.
    ///
    /// Returns what a create event's main `PUT` did, read from its status
    /// (see [`adc_backend_core::put_outcome`]). Only a first attempt
    /// counts: a retry after a lost response can find the resource the
    /// first attempt created and answer 200, so a retried request reports
    /// nothing. Updates and deletes report nothing either.
    async fn operate(&self, event: &Event) -> Result<Option<EventType>, BackendError> {
        let mut applied_as = None;
        for (method, path, body, kind) in build_requests(event, &self.version)? {
            let tolerate_missing = method == Method::DELETE && kind == RequestKind::Upstream;
            let attempts = AtomicUsize::new(0);
            let status = self
                .retry_policy
                .run(is_retriable, || async {
                    attempts.fetch_add(1, Ordering::Relaxed);
                    let mut builder = self.client.request(method.clone(), &path)?;
                    if let Some(body) = &body {
                        builder = builder.json(body);
                    }
                    let response = self.client.execute(builder).await?;
                    let status = response.status().as_u16();
                    if tolerate_missing && status == 404 {
                        return Ok(status);
                    }
                    HttpClient::require_success(response).await.map(|_| status)
                })
                .await?;
            if kind == RequestKind::Main
                && event.event_type() == EventType::Create
                && attempts.load(Ordering::Relaxed) == 1
            {
                applied_as = adc_backend_core::put_outcome(status);
            }
        }
        Ok(applied_as)
    }
}

/// [`BackendError::is_retriable`] plus APISIX's own retriable case: deleting
/// a resource that's still referenced by another (e.g. an upstream a service
/// still points at) is rejected with a 400 and a message like "can not
/// delete this upstream, service [id] is still using it now". During a
/// sync, the referencing resource is often deleted moments later by a
/// concurrent or later request, so this settles once ordering catches up —
/// unlike other 4xx errors, it isn't final.
fn is_retriable(err: &BackendError) -> bool {
    err.is_retriable()
        || matches!(
            err,
            BackendError::Api { status: 400, message } if message.contains("is still using it now")
        )
}

#[cfg(test)]
mod retry_tests {
    use super::*;

    #[test]
    fn a_dependency_conflict_4xx_is_retriable() {
        let err = BackendError::Api {
            status: 400,
            message: "can not delete this upstream, service [34195131] is still using it now"
                .into(),
        };
        assert!(is_retriable(&err));
    }

    #[test]
    fn a_plain_4xx_api_error_is_not_retriable() {
        let err = BackendError::Api {
            status: 400,
            message: "bad config".into(),
        };
        assert!(!is_retriable(&err));
    }

    #[test]
    fn a_5xx_api_error_is_still_retriable() {
        let err = BackendError::Api {
            status: 502,
            message: "bad gateway".into(),
        };
        assert!(is_retriable(&err));
    }

    #[test]
    fn a_dependency_conflict_message_on_a_non_400_status_is_not_retriable() {
        let err = BackendError::Api {
            status: 409,
            message: "can not delete this upstream, service [34195131] is still using it now"
                .into(),
        };
        assert!(!is_retriable(&err));
    }
}

/// Child deletes that are not sent, keyed by the parent whose delete removes
/// them.
type Cascaded = HashMap<(ResourceType, String), Vec<Event>>;

/// Separates out a credential `DELETE` whose parent consumer is also deleted
/// in this batch. APISIX deletes a consumer's credentials together with the
/// consumer, so a separate delete would be redundant.
fn preprocess_events(events: Vec<Event>) -> (Vec<Event>, Cascaded) {
    let deleted_consumer_ids: HashSet<String> = events
        .iter()
        .filter(|e| {
            e.resource_type == ResourceType::Consumer && e.event_type() == EventType::Delete
        })
        .map(|e| e.resource_id.clone())
        .collect();

    let mut remaining = Vec::new();
    let mut cascaded = Cascaded::new();
    for event in events {
        let consumer_id = event.parent_id.clone().filter(|id| {
            event.resource_type == ResourceType::ConsumerCredential
                && event.event_type() == EventType::Delete
                && deleted_consumer_ids.contains(id)
        });
        match consumer_id {
            Some(id) => cascaded.entry((ResourceType::Consumer, id)).or_default().push(event),
            None => remaining.push(event),
        }
    }
    (remaining, cascaded)
}

/// Reports the children of a successfully deleted parent as completed, one
/// `SYNC_EVENT_SPAN_NAME` span each, so that progress accounts for every
/// event. They get no `BackendSyncResult` because no request was sent.
fn report_cascaded(
    outcome: &Result<BackendSyncResult, (Event, BackendError)>,
    cascaded: &Cascaded,
) {
    let Ok(BackendSyncResult { success: true, event: Some(parent), .. }) = outcome else {
        return;
    };
    if parent.event_type() != EventType::Delete {
        return;
    }
    let Some(children) = cascaded.get(&(parent.resource_type, parent.resource_id.clone())) else {
        return;
    };
    let cascaded_by = format!("{} \"{}\"", parent.resource_type, parent.resource_name);
    for child in children {
        let _span = tracing::info_span!(
            SYNC_EVENT_SPAN_NAME,
            otel.name = %adc_backend_core::sync_event_name(child.event_type(), child.resource_type, &child.resource_name),
            adc.resource.type = %child.resource_type,
            adc.resource.name = %child.resource_name,
            adc.event.type = ?child.event_type(),
            adc.cascaded_by = %cascaded_by,
            otel.status_code = "OK",
        );
    }
}

/// Buckets events by `(resource_type, event_type)`, preserving each
/// bucket's internal relative order and ordering buckets themselves by
/// first appearance — grouping, not just chunking consecutive runs, so an
/// event can join an earlier bucket even if later events of a different
/// type came between it and its match.
fn group_events(events: Vec<Event>) -> Vec<Vec<Event>> {
    let mut groups: Vec<(ResourceType, EventType, Vec<Event>)> = Vec::new();
    'events: for event in events {
        let key = (event.resource_type, event.event_type());
        for group in &mut groups {
            if (group.0, group.1) == key {
                group.2.push(event);
                continue 'events;
            }
        }
        groups.push((key.0, key.1, vec![event]));
    }
    groups.into_iter().map(|(_, _, events)| events).collect()
}

fn main_path(event: &Event) -> Result<String, BackendError> {
    let resource_id = encode_path_segment(&event.resource_id)?;
    if event.resource_type == ResourceType::ConsumerCredential {
        let parent_id = event
            .parent_id
            .as_deref()
            .ok_or_else(|| missing_parent(event))?;
        let parent_id = encode_path_segment(parent_id)?;
        return Ok(format!(
            "/apisix/admin/consumers/{parent_id}/credentials/{resource_id}"
        ));
    }
    let api_name = resource_type_to_api_name(event.resource_type).expect(
        "ConsumerCredential is the only resource type with no api name, and it's handled above",
    );
    Ok(format!("/apisix/admin/{api_name}/{resource_id}"))
}

fn diff_path_is_upstream(diff: &ValueDiff) -> bool {
    let path = match diff {
        ValueDiff::New { path, .. }
        | ValueDiff::Deleted { path, .. }
        | ValueDiff::Edit { path, .. }
        | ValueDiff::Array { path, .. } => path,
    };
    matches!(path.first(), Some(PathSegment::Key(key)) if key == "upstream")
}

/// Which of a `SERVICE` event's (up to two) request paths a given
/// (method, path, body) triple is for — replaces sniffing the path string
/// for `"/upstreams/"` with an explicit tag threaded alongside it.
#[derive(Clone, Copy, PartialEq, Eq)]
enum RequestKind {
    Main,
    Upstream,
}

/// One request `build_requests` produced: method, path, body (`None` for a
/// `DELETE`), and which of a `SERVICE` event's (up to two) requests it is.
type BuiltRequest = (Method, String, Option<Value>, RequestKind);

/// Builds the ordered requests for one event. A non-`SERVICE` event always
/// produces exactly one; a `SERVICE` event produces one or two (see the
/// module doc comment). The `RequestKind` on each is carried through to
/// [`Operator::operate`], which needs it to know whether a `DELETE` is for
/// the upstream sub-resource specifically (see its doc comment for why
/// that one tolerates a 404).
/// Whether a `SERVICE` event's new value still has an `upstream` field —
/// `transform_service` returns `None` when it doesn't, which the upstream
/// sub-request must turn into a DELETE (nothing to PUT) rather than an error.
fn service_has_upstream(event: &Event) -> bool {
    event
        .kind
        .new_value()
        .and_then(|v| v.get("upstream"))
        .is_some_and(|v| !v.is_null())
}

fn build_requests(event: &Event, version: &Version) -> Result<Vec<BuiltRequest>, BackendError> {
    let is_delete = event.event_type() == EventType::Delete;
    let main_method = if is_delete {
        Method::DELETE
    } else {
        Method::PUT
    };
    let mut paths = vec![(main_path(event)?, RequestKind::Main, main_method)];

    if event.resource_type == ResourceType::Service {
        let upstream_path = format!(
            "/apisix/admin/upstreams/{}",
            encode_path_segment(&event.resource_id)?
        );
        match event.event_type() {
            EventType::Delete => paths.push((upstream_path, RequestKind::Upstream, Method::DELETE)),
            EventType::Create => {
                if service_has_upstream(event) {
                    paths.insert(0, (upstream_path, RequestKind::Upstream, Method::PUT));
                }
            }
            EventType::Update => {
                let diff = event.kind.diff().filter(|d| !d.is_empty()).ok_or_else(|| {
                    BackendError::Other(
                        format!(
                            "service {:?} update event is missing diff info",
                            event.resource_id
                        )
                        .into(),
                    )
                })?;
                let touches_upstream = diff.iter().any(diff_path_is_upstream);
                if service_has_upstream(event) {
                    // Always create/update it before the service request
                    // (re)points `upstream_id` at it, regardless of whether
                    // the diff shows its content changed — APISIX rejects a
                    // service pointing at a nonexistent upstream, and remote
                    // data can have the upstream inlined into the service
                    // rather than already split into this resource, which
                    // the diff has no way to distinguish from "unchanged".
                    paths.insert(0, (upstream_path, RequestKind::Upstream, Method::PUT));
                } else if touches_upstream {
                    // Lost it entirely: the service request must detach the
                    // `upstream_id` reference *before* the upstream is
                    // deleted, or APISIX rejects the DELETE with "still
                    // using it" — `operate` already tolerates a 404 here
                    // for the "never had one" case, but a rejected
                    // DELETE would just retry against the same
                    // still-referencing service and exhaust its
                    // retries, since nothing else in this event would
                    // ever run that service request afterward.
                    paths.push((upstream_path, RequestKind::Upstream, Method::DELETE));
                }
            }
        }
    }

    paths
        .into_iter()
        .map(|(path, kind, method)| {
            let body = if method == Method::DELETE {
                None
            } else {
                Some(request_body(event, kind, version)?)
            };
            Ok((method, path, body, kind))
        })
        .collect()
}

/// Builds the JSON body for one request. For a `SERVICE` event this is
/// called once per request path, and `kind` says which of the (up to two)
/// it's building for.
fn request_body(
    event: &Event,
    kind: RequestKind,
    version: &Version,
) -> Result<Value, BackendError> {
    let new_value = event
        .kind
        .new_value()
        .ok_or_else(|| BackendError::Other("create/update event is missing new_value".into()))?;

    match event.resource_type {
        ResourceType::Consumer => {
            to_request_body(typing::Consumer::from(deserialize_event_value::<
                adc::Consumer,
            >(new_value)?))
        }
        ResourceType::ConsumerGroup => {
            let group: adc::ConsumerGroup = deserialize_event_value(new_value)?;
            let (mut wire, _consumers) = transformer::transform_consumer_group(group);
            // `transform_consumer_group` derives its id from the group's
            // name, but `main_path` builds the request URL from
            // `event.resource_id` — APISIX rejects a PUT whose body id
            // doesn't match the URL, so they must match exactly, including
            // when the differ assigned an explicit id independent of the
            // name (`ConsumerGroup` supports a user-specified `id`).
            wire.id = event.resource_id.clone();
            to_request_body(wire)
        }
        ResourceType::ConsumerCredential => {
            let mut credential: adc::ConsumerCredential = deserialize_event_value(new_value)?;
            credential.id = Some(event.resource_id.clone());
            to_request_body(typing::ConsumerCredential::from(credential))
        }
        ResourceType::GlobalRule => {
            Ok(serde_json::json!({ "plugins": { event.resource_id.clone(): new_value.clone() } }))
        }
        ResourceType::PluginMetadata => Ok(new_value.clone()),
        ResourceType::Route => {
            // The differ's event carries the authoritative id
            // (`event.resource_id`); `new_value` itself was never required
            // to have one, so it must be stamped on before transforming —
            // APISIX's admin API rejects a PUT whose body id doesn't match
            // the URL, including when the body's id is empty.
            let mut route: adc::Route = deserialize_event_value(new_value)?;
            route.id = Some(event.resource_id.clone());
            let parent_id = event
                .parent_id
                .clone()
                .ok_or_else(|| missing_parent(event))?;
            to_request_body(transformer::transform_route(route, parent_id))
        }
        ResourceType::Service => {
            let mut service: adc::Service = deserialize_event_value(new_value)?;
            service.id = Some(event.resource_id.clone());
            let (wire_service, wire_upstream) = transformer::transform_service(service);
            match kind {
                RequestKind::Upstream => {
                    let upstream = wire_upstream.ok_or_else(|| {
                        BackendError::Other(
                            format!(
                                "service {:?} has no default upstream to write",
                                event.resource_id
                            )
                            .into(),
                        )
                    })?;
                    to_request_body(upstream)
                }
                RequestKind::Main => to_request_body(wire_service),
            }
        }
        ResourceType::Ssl => {
            let mut ssl: adc::SSL = deserialize_event_value(new_value)?;
            ssl.id = Some(event.resource_id.clone());
            to_request_body(typing::Ssl::from(ssl))
        }
        ResourceType::StreamRoute => {
            let route: adc::StreamRoute = deserialize_event_value(new_value)?;
            let parent_id = event
                .parent_id
                .clone()
                .ok_or_else(|| missing_parent(event))?;
            let name_mode = transformer::StreamRouteNameMode::for_version(version);
            to_request_body(transformer::transform_stream_route(
                route, parent_id, name_mode,
            ))
        }
        ResourceType::Upstream => {
            let upstream: adc::Upstream = deserialize_event_value(new_value)?;
            let mut wire = typing::Upstream::from(upstream);
            if let Some(parent_id) = &event.parent_id {
                let mut labels = wire.labels.unwrap_or_default();
                labels.insert(
                    typing::ADC_UPSTREAM_SERVICE_ID_LABEL.to_string(),
                    adc::LabelValue::Single(parent_id.clone()),
                );
                wire.labels = Some(labels);
            }
            to_request_body(wire)
        }
        ResourceType::InternalStreamService => Err(BackendError::Unsupported(format!(
            "{:?} is not directly syncable by the apisix backend",
            event.resource_type
        ))),
    }
}

#[cfg(test)]
mod tests {
    use adc_sdk::EventKind;
    use serde_json::json;

    use super::*;

    fn event(rt: ResourceType, kind: EventKind, id: &str) -> Event {
        Event::new(rt, kind, id, id)
    }

    fn create(rt: ResourceType, id: &str) -> Event {
        event(
            rt,
            EventKind::Create {
                new_value: json!({}),
            },
            id,
        )
    }

    #[test]
    fn groups_by_resource_and_event_type_preserving_first_seen_order() {
        let route1 = create(ResourceType::Route, "r1");
        let consumer = create(ResourceType::Consumer, "c1");
        let route2 = create(ResourceType::Route, "r2");
        let ssl_delete = event(
            ResourceType::Ssl,
            EventKind::Delete {
                old_value: json!({}),
            },
            "s1",
        );

        let groups = group_events(vec![route1, consumer, route2, ssl_delete]);

        // Buckets ordered by first appearance: (Route, Create) seen first,
        // then (Consumer, Create), then (Ssl, Delete) — even though the
        // second Route event arrives later in the input, it joins the
        // first bucket rather than starting a new one.
        assert_eq!(groups.len(), 3);
        assert_eq!(groups[0].len(), 2);
        assert_eq!(groups[0][0].resource_id, "r1");
        assert_eq!(groups[0][1].resource_id, "r2");
        assert_eq!(groups[1].len(), 1);
        assert_eq!(groups[1][0].resource_type, ResourceType::Consumer);
        assert_eq!(groups[2].len(), 1);
        assert_eq!(groups[2][0].event_type(), EventType::Delete);
    }

    #[test]
    fn same_resource_type_but_different_event_type_gets_its_own_group() {
        let create_route = create(ResourceType::Route, "r1");
        let delete_route = event(
            ResourceType::Route,
            EventKind::Delete {
                old_value: json!({}),
            },
            "r2",
        );

        let groups = group_events(vec![create_route, delete_route]);

        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0][0].event_type(), EventType::Create);
        assert_eq!(groups[1][0].event_type(), EventType::Delete);
    }

    #[test]
    fn empty_input_produces_no_groups() {
        assert!(group_events(vec![]).is_empty());
    }

    fn delete(rt: ResourceType, id: &str, parent: Option<&str>) -> Event {
        let mut e = event(
            rt,
            EventKind::Delete {
                old_value: json!({}),
            },
            id,
        );
        e.parent_id = parent.map(str::to_string);
        e
    }

    #[test]
    fn a_credential_delete_whose_parent_consumer_is_also_deleted_is_dropped() {
        let (events, _) = preprocess_events(vec![
            delete(ResourceType::ConsumerCredential, "cred-1", Some("c1")),
            delete(ResourceType::Consumer, "c1", None),
        ]);

        let ids: Vec<&str> = events.iter().map(|e| e.resource_id.as_str()).collect();
        assert_eq!(ids, ["c1"]);
    }

    #[test]
    fn a_credential_delete_whose_parent_consumer_is_kept_survives_preprocessing() {
        let (events, _) = preprocess_events(vec![
            delete(ResourceType::Consumer, "c1", None),
            delete(ResourceType::ConsumerCredential, "cred-2", Some("c2")),
            create(ResourceType::ConsumerCredential, "cred-3"),
        ]);

        let ids: Vec<&str> = events.iter().map(|e| e.resource_id.as_str()).collect();
        assert_eq!(ids, ["c1", "cred-2", "cred-3"]);
    }

    #[test]
    fn consumer_group_request_body_id_matches_the_event_resource_id_not_the_name() {
        // The differ can assign a ConsumerGroup an explicit, stable id
        // independent of its name; `transform_consumer_group` derives its
        // own id from the name alone, so the request body must be
        // overridden back to the event's id or it'll mismatch the URL
        // path (built from `event.resource_id`) and APISIX will reject it.
        let group_event = Event::new(
            ResourceType::ConsumerGroup,
            EventKind::Create {
                new_value: json!({ "name": "renamed-group" }),
            },
            "stable-id",
            "renamed-group",
        );
        let requests = build_requests(&group_event, &Version::new(3, 17, 0)).unwrap();
        assert_eq!(requests.len(), 1);
        let (_, path, body, _) = &requests[0];
        assert!(path.ends_with("/stable-id"), "{path}");
        assert_eq!(body.as_ref().unwrap()["id"], "stable-id");
    }

    #[test]
    fn service_create_without_an_upstream_produces_only_the_main_request() {
        let service_event = event(
            ResourceType::Service,
            EventKind::Create {
                new_value: json!({ "name": "svc-no-upstream" }),
            },
            "svc-no-upstream",
        );
        let requests = build_requests(&service_event, &Version::new(3, 17, 0)).unwrap();
        assert_eq!(
            requests.len(),
            1,
            "no upstream request should be generated for a service with no upstream"
        );
        assert!(
            requests[0].1.ends_with("/services/svc-no-upstream"),
            "{}",
            requests[0].1
        );
    }

    /// Losing the upstream clears `upstream_id` in the service's own wire
    /// body, and that request must come *before* the upstream DELETE:
    /// APISIX rejects deleting an upstream a service still references, and
    /// nothing later in this same event would ever run the service request
    /// to fix that up.
    #[test]
    fn service_update_removing_its_upstream_detaches_the_reference_before_deleting_it() {
        let old_value = json!({ "name": "svc1", "upstream": { "nodes": [] } });
        let new_value = json!({ "name": "svc1" });
        let diff = vec![ValueDiff::Deleted {
            path: vec![PathSegment::Key("upstream".to_string())],
            lhs: old_value["upstream"].clone(),
        }];
        let service_event = Event::new(
            ResourceType::Service,
            EventKind::Update {
                old_value,
                new_value,
                diff: Some(diff),
            },
            "svc1",
            "svc1",
        );

        let requests = build_requests(&service_event, &Version::new(3, 17, 0)).unwrap();
        assert_eq!(requests.len(), 2);

        let (method, path, body, kind) = &requests[0];
        assert!(
            matches!(kind, RequestKind::Main),
            "service request must come first"
        );
        assert_eq!(*method, Method::PUT);
        assert_eq!(body.as_ref().unwrap()["upstream_id"], Value::Null);
        assert!(path.ends_with("/services/svc1"), "{path}");

        let (method, path, body, kind) = &requests[1];
        assert!(
            matches!(kind, RequestKind::Upstream),
            "upstream DELETE must come after"
        );
        assert_eq!(*method, Method::DELETE);
        assert!(body.is_none());
        assert!(path.ends_with("/upstreams/svc1"), "{path}");
    }

    /// A service update that both changes another field *and* removes its
    /// upstream still puts the service request that detaches `upstream_id`
    /// *before* the upstream DELETE.
    #[test]
    fn service_update_changing_another_field_and_removing_its_upstream_still_detaches_before_deleting()
     {
        let old_value =
            json!({ "name": "svc1", "description": "old", "upstream": { "nodes": [] } });
        let new_value = json!({ "name": "svc1", "description": "new" });
        let diff = vec![
            ValueDiff::Edit {
                path: vec![PathSegment::Key("description".to_string())],
                lhs: json!("old"),
                rhs: json!("new"),
            },
            ValueDiff::Deleted {
                path: vec![PathSegment::Key("upstream".to_string())],
                lhs: old_value["upstream"].clone(),
            },
        ];
        let service_event = Event::new(
            ResourceType::Service,
            EventKind::Update {
                old_value,
                new_value,
                diff: Some(diff),
            },
            "svc1",
            "svc1",
        );

        let requests = build_requests(&service_event, &Version::new(3, 17, 0)).unwrap();
        assert_eq!(requests.len(), 2);
        assert!(
            matches!(requests[0].3, RequestKind::Main),
            "service request must come first"
        );
        assert!(
            matches!(requests[1].3, RequestKind::Upstream),
            "upstream DELETE must come after"
        );
        assert_eq!(requests[1].0, Method::DELETE);
    }

    /// The mirror case: gaining an upstream (presence change) also needs
    /// the service request, and it must come *after* the upstream PUT —
    /// APISIX rejects a service pointing at a not-yet-existing upstream.
    #[test]
    fn service_update_gaining_an_upstream_creates_it_before_pointing_the_service_at_it() {
        let old_value = json!({ "name": "svc1" });
        let new_value = json!({ "name": "svc1", "upstream": { "nodes": [{"host":"1.1.1.1","port":80,"weight":1}] } });
        let diff = vec![ValueDiff::New {
            path: vec![PathSegment::Key("upstream".to_string())],
            rhs: new_value["upstream"].clone(),
        }];
        let service_event = Event::new(
            ResourceType::Service,
            EventKind::Update {
                old_value,
                new_value,
                diff: Some(diff),
            },
            "svc1",
            "svc1",
        );

        let requests = build_requests(&service_event, &Version::new(3, 17, 0)).unwrap();
        assert_eq!(requests.len(), 2);

        let (method, path, _, kind) = &requests[0];
        assert!(
            matches!(kind, RequestKind::Upstream),
            "upstream PUT must come first"
        );
        assert_eq!(*method, Method::PUT);
        assert!(path.ends_with("/upstreams/svc1"), "{path}");

        let (method, path, body, kind) = &requests[1];
        assert!(
            matches!(kind, RequestKind::Main),
            "service request must come after"
        );
        assert_eq!(*method, Method::PUT);
        assert_eq!(body.as_ref().unwrap()["upstream_id"], "svc1");
        assert!(path.ends_with("/services/svc1"), "{path}");
    }

    /// Regression: an upstream-content-only change (its presence is
    /// unchanged, only e.g. a node's IP differs) must still rewrite the
    /// upstream sub-resource *and* the service. Remote data written before
    /// adc split upstreams out of services can have the upstream inlined
    /// rather than already split into this separate resource — a diff that
    /// only shows the content changing looks identical either way, so the
    /// service request can't be skipped on the assumption that
    /// `upstream_id` already points at an existing object.
    #[test]
    fn service_update_with_only_upstream_content_changed_still_rewrites_both() {
        let old_value =
            json!({ "name": "svc1", "upstream": { "nodes": [{"host":"1.1.1.1","port":80,"weight":1}] } });
        let new_value =
            json!({ "name": "svc1", "upstream": { "nodes": [{"host":"2.2.2.2","port":80,"weight":1}] } });
        let diff = vec![ValueDiff::Edit {
            path: vec![
                PathSegment::Key("upstream".to_string()),
                PathSegment::Key("nodes".to_string()),
            ],
            lhs: old_value["upstream"]["nodes"].clone(),
            rhs: new_value["upstream"]["nodes"].clone(),
        }];
        let service_event = Event::new(
            ResourceType::Service,
            EventKind::Update {
                old_value,
                new_value,
                diff: Some(diff),
            },
            "svc1",
            "svc1",
        );

        let requests = build_requests(&service_event, &Version::new(3, 17, 0)).unwrap();
        assert_eq!(requests.len(), 2);

        let (method, path, _, kind) = &requests[0];
        assert!(
            matches!(kind, RequestKind::Upstream),
            "upstream PUT must come first"
        );
        assert_eq!(*method, Method::PUT);
        assert!(path.ends_with("/upstreams/svc1"), "{path}");

        let (method, path, body, kind) = &requests[1];
        assert!(matches!(kind, RequestKind::Main), "service request too");
        assert_eq!(*method, Method::PUT);
        assert_eq!(body.as_ref().unwrap()["upstream_id"], "svc1");
        assert!(path.ends_with("/services/svc1"), "{path}");
    }

    /// Regression: a service update that doesn't touch `upstream` in the
    /// diff at all (only some unrelated field changed) must still write the
    /// upstream sub-resource when the service has one, for the same reason
    /// as above — the diff can't tell an already-split upstream apart from
    /// one that's still inlined in old remote data, so writing it can't be
    /// conditioned on the diff mentioning it.
    #[test]
    fn service_update_touching_only_another_field_still_writes_its_existing_upstream() {
        let old_value = json!({ "name": "svc1", "description": "old", "upstream": { "nodes": [{"host":"1.1.1.1","port":80,"weight":1}] } });
        let new_value = json!({ "name": "svc1", "description": "new", "upstream": { "nodes": [{"host":"1.1.1.1","port":80,"weight":1}] } });
        let diff = vec![ValueDiff::Edit {
            path: vec![PathSegment::Key("description".to_string())],
            lhs: json!("old"),
            rhs: json!("new"),
        }];
        let service_event = Event::new(
            ResourceType::Service,
            EventKind::Update {
                old_value,
                new_value,
                diff: Some(diff),
            },
            "svc1",
            "svc1",
        );

        let requests = build_requests(&service_event, &Version::new(3, 17, 0)).unwrap();
        assert_eq!(requests.len(), 2);
        assert!(
            matches!(requests[0].3, RequestKind::Upstream),
            "upstream PUT must come first"
        );
        assert_eq!(requests[0].0, Method::PUT);
        assert!(
            matches!(requests[1].3, RequestKind::Main),
            "service request too"
        );
    }

    #[test]
    fn service_update_with_no_diff_is_rejected_instead_of_silently_sending_nothing() {
        let service_event = Event::new(
            ResourceType::Service,
            EventKind::Update {
                old_value: json!({}),
                new_value: json!({}),
                diff: None,
            },
            "svc1",
            "svc1",
        );
        assert!(build_requests(&service_event, &Version::new(3, 17, 0)).is_err());
    }

    #[test]
    fn resource_id_containing_a_path_separator_is_percent_encoded_not_split() {
        let route_event = {
            let mut e = event(
                ResourceType::Route,
                EventKind::Create {
                    new_value: json!({ "name": "r1", "uris": ["/x"] }),
                },
                "a/../b",
            );
            e.parent_id = Some("svc1".to_string());
            e
        };
        let requests = build_requests(&route_event, &Version::new(3, 17, 0)).unwrap();
        assert_eq!(requests.len(), 1);
        assert!(
            requests[0].1.starts_with("/apisix/admin/routes/"),
            "{}",
            requests[0].1
        );
        assert!(!requests[0].1.contains("/../"), "{}", requests[0].1);
    }

    /// Records the fields of every span created while it is installed.
    #[derive(Clone, Default)]
    struct SpanCapture(std::sync::Arc<std::sync::Mutex<Vec<String>>>);

    impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for SpanCapture {
        fn on_new_span(
            &self,
            attrs: &tracing::span::Attributes<'_>,
            _id: &tracing::span::Id,
            _ctx: tracing_subscriber::layer::Context<'_, S>,
        ) {
            struct Fields(Vec<String>);
            impl tracing::field::Visit for Fields {
                fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
                    self.0.push(format!("{}={value:?}", field.name()));
                }
            }
            let mut fields = Fields(Vec::new());
            attrs.record(&mut fields);
            let line = format!("{} {}", attrs.metadata().name(), fields.0.join(" "));
            self.0.lock().unwrap().push(line);
        }
    }

    fn captured_spans(run: impl FnOnce()) -> Vec<String> {
        use tracing_subscriber::layer::SubscriberExt;
        let capture = SpanCapture::default();
        let subscriber = tracing_subscriber::registry().with(capture.clone());
        tracing::subscriber::with_default(subscriber, run);
        capture.0.lock().unwrap().clone()
    }

    #[allow(clippy::result_large_err)]
    fn succeeded(event: Event) -> Result<BackendSyncResult, (Event, BackendError)> {
        Ok(BackendSyncResult { success: true, event: Some(event), error: None, server: None, confirmed: None, applied_as: None })
    }

    fn parent_delete() -> Event {
        delete(ResourceType::Consumer, "c1", None)
    }

    fn child_delete(id: &str) -> Event {
        delete(ResourceType::ConsumerCredential, id, Some("c1"))
    }

    #[test]
    fn a_successful_parent_delete_reports_each_cascaded_child() {
        let (events, cascaded) = preprocess_events(vec![
            child_delete("child-1"),
            child_delete("child-2"),
            parent_delete(),
        ]);

        let spans = captured_spans(|| report_cascaded(&succeeded(events[0].clone()), &cascaded));

        assert_eq!(
            spans,
            ["child-1", "child-2"].map(|child| format!(
                "sync_event otel.name=Delete consumer_credential \"{child}\" adc.resource.type=consumer_credential adc.resource.name={child} adc.event.type=Delete adc.cascaded_by=consumer \"c1\" otel.status_code=\"OK\""
            ))
        );
    }

    #[test]
    fn a_failed_parent_delete_reports_no_cascaded_child() {
        let (events, cascaded) = preprocess_events(vec![child_delete("child-1"), parent_delete()]);
        let failed = Err((events[0].clone(), BackendError::Other("boom".into())));

        let spans = captured_spans(|| report_cascaded(&failed, &cascaded));

        assert!(spans.is_empty(), "{spans:?}");
    }
}
