//! Applying a differ's `Event`s to a live API7 Enterprise gateway group:
//! `sync`.
//!
//! Unlike APISIX, a service's default upstream is embedded directly in its
//! own body (see `typing::Service`'s `From` impl's doc comment) — a
//! `SERVICE` event is always exactly one request, not up to two. Named
//! (non-default) upstreams for canary release still address their own
//! nested collection (`/apisix/admin/services/{parent}/upstreams/{id}`).
//!
//! No retry wrapping here — unlike `adc_backend_apisix::Operator`, a
//! failed request is never retried.
//!
//! Before applying, events go through preprocessing: a route/stream_route/
//! upstream/credential `DELETE` whose parent is *also* being deleted in
//! this same batch is not sent (the parent's delete cascades it already) and
//! is only reported as completed once that parent delete succeeds. Then
//! events are grouped by `(resource_type, event_type)`, preserving relative
//! order within and across groups. Events within one group run concurrently
//! (bounded by `BackendSyncOptions::concurrent`), groups run sequentially.

use std::collections::{HashMap, HashSet};

use adc_backend_core::{
    HttpClient, Method, RequestBuilder, concurrent_map, concurrent_map_until_err, deserialize_event_value,
    encode_path_segment, missing_parent, record_applied_as, record_sync_event_outcome,
    to_request_body,
};
use adc_sdk::resources::{self as adc};
use adc_sdk::{
    BackendError, BackendSyncOptions, BackendSyncResult, DEFAULT_EXIT_ON_FAILURE, Event, EventType, ResourceType,
    SYNC_EVENT_SPAN_NAME,
};
use semver::Version;
use serde_json::Value;

use crate::transformer;
use crate::typing;
use crate::utils::resource_type_to_api_name;

pub struct Operator {
    client: HttpClient,
    gateway_group_id: Option<String>,
    reports_put_outcome: bool,
}

impl Operator {
    /// `version` is the control plane's, `None` when it could not be read.
    /// It decides whether a create's `PUT` status is read as its outcome,
    /// see [`put_status_tells_create_from_replace`].
    pub fn new(client: HttpClient, gateway_group_id: Option<String>, version: Option<&Version>) -> Self {
        Self {
            client,
            gateway_group_id,
            reports_put_outcome: version.is_some_and(put_status_tells_create_from_replace),
        }
    }

    /// An actual `operate` (HTTP) failure aborts the whole call as an
    /// `Err` when `exit_on_failure` is set (the default), discarding
    /// results accumulated so far. Events already dispatched within that
    /// group still run to completion (no cheap way to cancel an in-flight
    /// request), but anything still queued behind the group's concurrency
    /// limit is dropped and never dispatched.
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
            let concurrent = group_concurrency(&group, opts.concurrent);
            if exit_on_failure {
                let group_results =
                    concurrent_map_until_err(group, concurrent, apply)
                        .await
                        .map_err(|(_, error)| error)?;
                results.extend(group_results);
            } else {
                let group_results =
                    concurrent_map(group, concurrent, apply).await;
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
        let outcome = self.operate(&event).await;

        let error_text = outcome.as_ref().err().map(ToString::to_string);
        record_sync_event_outcome(&tracing::Span::current(), error_text.as_deref());

        match outcome {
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

    /// Returns what a create event's `PUT` did, read from its status (see
    /// [`adc_backend_core::put_outcome`]), when the control plane is known
    /// to make that distinction. Updates and deletes report nothing.
    async fn operate(&self, event: &Event) -> Result<Option<EventType>, BackendError> {
        let path = build_path(event)?;
        let is_delete = event.event_type() == EventType::Delete;

        let mut builder = self.request(
            if is_delete {
                Method::DELETE
            } else {
                Method::PUT
            },
            &path,
        )?;
        if !is_delete {
            builder = builder.json(&request_body(event)?);
        }
        let response = self.client.send(builder).await?;
        let reports = self.reports_put_outcome && event.event_type() == EventType::Create;
        Ok(reports.then(|| adc_backend_core::put_outcome(response.status().as_u16())).flatten())
    }

    fn request(&self, method: Method, path: &str) -> Result<RequestBuilder, BackendError> {
        let mut builder = self.client.request(method, path)?;
        if let Some(id) = &self.gateway_group_id {
            builder = builder.query(&[("gateway_group_id", id)]);
        }
        Ok(builder)
    }
}

/// Whether a control plane of `version` answers a `PUT` with 201 when it
/// created the resource and 200 when it replaced an existing one. Older
/// control planes answer 200 for both, which says nothing about the
/// outcome. The only place that decides this from the version.
///
/// The first release carrying the change is not known yet, so the bound
/// sits above every release: only the version an unreleased build reports
/// passes.
fn put_status_tells_create_from_replace(version: &Version) -> bool {
    *version >= crate::backend::UNRELEASED_VERSION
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

/// The concurrency to run one group's events at. Normally just passes
/// `requested` (`opts.concurrent`) straight through, except for
/// `GlobalRule`: some dashboard versions store a gateway group's entire
/// global-rules collection as one shared etcd document, read-modify-written
/// on every PUT — two concurrent global-rule writes race on that document's
/// revision and one of them gets rejected outright. Capping this one
/// resource type to 1 makes syncing multiple global rules in the same
/// batch reliable regardless of dashboard version, at the cost of losing
/// any parallelism between them (a batch is typically small enough that
/// this doesn't matter in practice).
fn group_concurrency(group: &[Event], requested: Option<usize>) -> Option<usize> {
    if group.first().is_some_and(|event| event.resource_type == ResourceType::GlobalRule) {
        Some(1)
    } else {
        requested
    }
}

/// Child deletes that are not sent, keyed by the parent whose delete removes
/// them.
type Cascaded = HashMap<(ResourceType, String), Vec<Event>>;

/// Separates out a route/stream_route/upstream `DELETE` whose parent service
/// is also being deleted in this same batch, and a credential `DELETE` whose
/// parent consumer is. The parent's own delete cascades it, so applying it
/// separately would either be redundant or race the parent's delete.
fn preprocess_events(events: Vec<Event>) -> (Vec<Event>, Cascaded) {
    let deleted_parents: HashSet<(ResourceType, String)> = events
        .iter()
        .filter(|e| {
            matches!(e.resource_type, ResourceType::Service | ResourceType::Consumer)
                && e.event_type() == EventType::Delete
        })
        .map(|e| (e.resource_type, e.resource_id.clone()))
        .collect();

    let mut remaining = Vec::new();
    let mut cascaded = Cascaded::new();
    for event in events {
        let parent_type = match event.resource_type {
            ResourceType::Route | ResourceType::StreamRoute | ResourceType::Upstream => {
                Some(ResourceType::Service)
            }
            ResourceType::ConsumerCredential => Some(ResourceType::Consumer),
            _ => None,
        };
        let parent = parent_type
            .filter(|_| event.event_type() == EventType::Delete)
            .zip(event.parent_id.clone())
            .filter(|parent| deleted_parents.contains(parent));
        match parent {
            Some(parent) => cascaded.entry(parent).or_default().push(event),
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

fn build_path(event: &Event) -> Result<String, BackendError> {
    let resource_id = encode_path_segment(&event.resource_id)?;
    match event.resource_type {
        ResourceType::ConsumerCredential => {
            let parent_id = encode_path_segment(
                event
                    .parent_id
                    .as_deref()
                    .ok_or_else(|| missing_parent(event))?,
            )?;
            Ok(format!(
                "/apisix/admin/consumers/{parent_id}/credentials/{resource_id}"
            ))
        }
        ResourceType::Upstream => {
            let parent_id = encode_path_segment(
                event
                    .parent_id
                    .as_deref()
                    .ok_or_else(|| missing_parent(event))?,
            )?;
            Ok(format!(
                "/apisix/admin/services/{parent_id}/upstreams/{resource_id}"
            ))
        }
        _ => {
            let api_name = resource_type_to_api_name(event.resource_type).ok_or_else(|| {
                BackendError::Unsupported(format!(
                    "{:?} has no top-level admin API collection",
                    event.resource_type
                ))
            })?;
            Ok(format!("/apisix/admin/{api_name}/{resource_id}"))
        }
    }
}

fn request_body(event: &Event) -> Result<Value, BackendError> {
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
        ResourceType::GlobalRule => {
            Ok(serde_json::json!({ "plugins": { event.resource_id.clone(): new_value.clone() } }))
        }
        ResourceType::PluginMetadata => Ok(new_value.clone()),
        ResourceType::Service => {
            let mut service: adc::Service = deserialize_event_value(new_value)?;
            service.id = Some(event.resource_id.clone());
            to_request_body(typing::Service::from(service))
        }
        ResourceType::Route => {
            let mut route: adc::Route = deserialize_event_value(new_value)?;
            route.id = Some(event.resource_id.clone());
            let parent_id = event
                .parent_id
                .clone()
                .ok_or_else(|| missing_parent(event))?;
            to_request_body(transformer::transform_route(route, parent_id))
        }
        ResourceType::StreamRoute => {
            let mut route: adc::StreamRoute = deserialize_event_value(new_value)?;
            route.id = Some(event.resource_id.clone());
            let parent_id = event
                .parent_id
                .clone()
                .ok_or_else(|| missing_parent(event))?;
            to_request_body(transformer::transform_stream_route(route, parent_id))
        }
        ResourceType::Ssl => {
            let mut ssl: adc::SSL = deserialize_event_value(new_value)?;
            ssl.id = Some(event.resource_id.clone());
            to_request_body(typing::Ssl::try_from(ssl).map_err(BackendError::Serialization)?)
        }
        ResourceType::ConsumerCredential => {
            let mut credential: adc::ConsumerCredential = deserialize_event_value(new_value)?;
            credential.id = Some(event.resource_id.clone());
            to_request_body(typing::ConsumerCredential::from(credential))
        }
        ResourceType::Upstream => {
            let upstream: adc::Upstream = deserialize_event_value(new_value)?;
            to_request_body(typing::Upstream::from(upstream))
        }
        ResourceType::ConsumerGroup
        | ResourceType::InternalStreamService => Err(BackendError::Unsupported(format!(
            "{:?} is not directly syncable by the api7 backend",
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

    fn delete(rt: ResourceType, id: &str) -> Event {
        event(
            rt,
            EventKind::Delete {
                old_value: json!({}),
            },
            id,
        )
    }

    #[test]
    fn groups_by_resource_and_event_type_preserving_first_seen_order() {
        let route1 = create(ResourceType::Route, "r1");
        let consumer = create(ResourceType::Consumer, "c1");
        let route2 = create(ResourceType::Route, "r2");
        let ssl_delete = delete(ResourceType::Ssl, "s1");

        let groups = group_events(vec![route1, consumer, route2, ssl_delete]);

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
    fn global_rule_groups_are_forced_to_a_concurrency_of_one() {
        let group = vec![create(ResourceType::GlobalRule, "g1"), create(ResourceType::GlobalRule, "g2")];
        assert_eq!(group_concurrency(&group, None), Some(1));
        assert_eq!(group_concurrency(&group, Some(10)), Some(1));
    }

    #[test]
    fn other_resource_types_pass_the_requested_concurrency_through_unchanged() {
        let group = vec![create(ResourceType::Route, "r1"), create(ResourceType::Route, "r2")];
        assert_eq!(group_concurrency(&group, None), None);
        assert_eq!(group_concurrency(&group, Some(10)), Some(10));
    }

    #[test]
    fn an_empty_group_passes_the_requested_concurrency_through_unchanged() {
        assert_eq!(group_concurrency(&[], Some(5)), Some(5));
    }

    #[test]
    fn a_route_delete_whose_parent_service_is_also_deleted_is_dropped() {
        let mut route_delete = delete(ResourceType::Route, "r1");
        route_delete.parent_id = Some("svc1".to_string());
        let service_delete = delete(ResourceType::Service, "svc1");

        let (remaining, _) = preprocess_events(vec![route_delete, service_delete.clone()]);

        assert_eq!(remaining, vec![service_delete]);
    }

    #[test]
    fn a_credential_delete_whose_parent_consumer_is_also_deleted_is_dropped() {
        let mut credential_delete = delete(ResourceType::ConsumerCredential, "cred1");
        credential_delete.parent_id = Some("user1".to_string());
        let consumer_delete = delete(ResourceType::Consumer, "user1");

        let (remaining, _) = preprocess_events(vec![credential_delete, consumer_delete.clone()]);

        assert_eq!(remaining, vec![consumer_delete]);
    }

    #[test]
    fn a_route_delete_whose_parent_service_is_not_deleted_is_kept() {
        let mut route_delete = delete(ResourceType::Route, "r1");
        route_delete.parent_id = Some("svc1".to_string());

        let (remaining, _) = preprocess_events(vec![route_delete.clone()]);

        assert_eq!(remaining, vec![route_delete]);
    }

    #[test]
    fn a_non_delete_event_for_a_deleted_services_route_is_kept() {
        // Only a DELETE cascades; e.g. an UPDATE for a route belonging to
        // a service that's simultaneously being deleted is unusual but not
        // this preprocessing step's concern.
        let mut route_update = event(
            ResourceType::Route,
            EventKind::Update {
                old_value: json!({}),
                new_value: json!({}),
                diff: None,
            },
            "r1",
        );
        route_update.parent_id = Some("svc1".to_string());
        let service_delete = delete(ResourceType::Service, "svc1");

        let (remaining, _) = preprocess_events(vec![route_update.clone(), service_delete.clone()]);

        assert_eq!(remaining, vec![route_update, service_delete]);
    }

    #[test]
    fn resource_id_containing_a_path_separator_is_percent_encoded_not_split() {
        let mut route_event = create(ResourceType::Route, "a/../b");
        route_event.parent_id = Some("svc1".to_string());

        let path = build_path(&route_event).unwrap();

        assert!(path.starts_with("/apisix/admin/routes/"), "{path}");
        assert!(!path.contains("/../"), "{path}");
    }

    #[test]
    fn a_consumer_credential_path_nests_under_its_parent_consumer() {
        let mut credential_event = create(ResourceType::ConsumerCredential, "cred1");
        credential_event.parent_id = Some("user1".to_string());

        let path = build_path(&credential_event).unwrap();

        assert_eq!(path, "/apisix/admin/consumers/user1/credentials/cred1");
    }

    #[test]
    fn a_named_upstream_path_nests_under_its_parent_service() {
        let mut upstream_event = create(ResourceType::Upstream, "up1");
        upstream_event.parent_id = Some("svc1".to_string());

        let path = build_path(&upstream_event).unwrap();

        assert_eq!(path, "/apisix/admin/services/svc1/upstreams/up1");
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
        delete(ResourceType::Service, "svc1")
    }

    fn child_delete(id: &str) -> Event {
        let mut event = delete(ResourceType::Route, id);
        event.parent_id = Some("svc1".to_string());
        event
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
                "sync_event otel.name=Delete route \"{child}\" adc.resource.type=route adc.resource.name={child} adc.event.type=Delete adc.cascaded_by=service \"svc1\" otel.status_code=\"OK\""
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
