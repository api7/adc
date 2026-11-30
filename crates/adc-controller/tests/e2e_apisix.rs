//! Convergence against a real APISIX on etcd. The image must be older than
//! 3.17.0 so `validate` is unsupported and failures only show up while
//! pushing, which is the path under test.
//!
//!   BACKEND_APISIX_IMAGE=3.14.1-debian docker compose -f e2e/apisix/docker-compose.yaml up -d apisix_http etcd
//!   cargo test -p adc-controller --test e2e_apisix -- --ignored --test-threads=1

use adc_controller::crd::BackendType;
use adc_controller::quarantine::Quarantine;
use adc_controller::sync::Outcome;

mod common;
use common::*;

const KIND: BackendType = BackendType::Apisix;
const SERVER: &str = "http://127.0.0.1:19180";

#[tokio::test]
#[ignore]
async fn a_rejected_resource_is_attributed_quarantined_and_the_rest_converges() {
    let backend = backend(KIND, SERVER);
    reset(backend.as_ref(), KIND).await;

    let yaml = services(&[service("good", false, &[]), service("bad", true, &[])]);
    let Outcome::Synced { quarantine } = pass(backend.as_ref(), KIND, &yaml, Quarantine::default()).await else {
        panic!("expected a synced outcome");
    };
    assert_eq!(quarantine.entries().count(), 1);
    assert_eq!(service_names(backend.as_ref()).await, vec!["good"]);
}

#[tokio::test]
#[ignore]
async fn a_route_failing_because_its_service_failed_is_not_quarantined() {
    let backend = backend(KIND, SERVER);
    reset(backend.as_ref(), KIND).await;

    let yaml = services(&[service("bad", true, &["r1"]), service("good", false, &["r2"])]);
    let Outcome::Synced { quarantine } = pass(backend.as_ref(), KIND, &yaml, Quarantine::default()).await else {
        panic!("expected a synced outcome");
    };
    let quarantined: Vec<_> = quarantine.entries().map(|(k, _)| k.resource_type.to_string()).collect();
    assert_eq!(quarantined, vec!["service"], "only the service is at fault");
    assert_eq!(service_names(backend.as_ref()).await, vec!["good"]);
    assert_eq!(route_names(backend.as_ref()).await, vec!["r2"], "no orphan route may remain");
}

#[tokio::test]
#[ignore]
async fn resources_without_the_selector_labels_survive_a_pass() {
    let backend = backend(KIND, SERVER);
    wipe(backend.as_ref(), KIND).await;
    push_foreign(backend.as_ref(), KIND, &services(&[service("foreign", false, &[])])).await;

    pass(backend.as_ref(), KIND, &services(&[service("ours", false, &[])]), Quarantine::default()).await;
    assert_eq!(service_names(backend.as_ref()).await, vec!["foreign", "ours"]);

    wipe(backend.as_ref(), KIND).await;
}

#[tokio::test]
#[ignore]
async fn a_foreign_resource_with_the_same_id_is_not_overwritten() {
    let backend = backend(KIND, SERVER);
    wipe(backend.as_ref(), KIND).await;
    push_foreign(backend.as_ref(), KIND, &service_with_id("theirs", "shared")).await;

    let outcome = pass(backend.as_ref(), KIND, &service_with_id("ours", "shared"), Quarantine::default()).await;
    assert_eq!(quarantine_of(outcome).entries().count(), 1);
    assert_eq!(service_names(backend.as_ref()).await, vec!["theirs"]);

    wipe(backend.as_ref(), KIND).await;
}

#[tokio::test]
#[ignore]
async fn two_backends_do_not_delete_each_other() {
    let backend = backend(KIND, SERVER);
    wipe(backend.as_ref(), KIND).await;

    pass_for(backend.as_ref(), KIND, "one", &services(&[service("one-svc", false, &[])])).await;
    pass_for(backend.as_ref(), KIND, "two", &services(&[service("two-svc", false, &[])])).await;
    assert_eq!(service_names(backend.as_ref()).await, vec!["one-svc", "two-svc"]);

    pass_for(backend.as_ref(), KIND, "one", &services(&[service("one-svc", false, &[])])).await;
    pass_for(backend.as_ref(), KIND, "two", &services(&[service("two-svc", false, &[]), service("more", false, &[])])).await;
    assert_eq!(service_names(backend.as_ref()).await, vec!["more", "one-svc", "two-svc"]);

    wipe(backend.as_ref(), KIND).await;
}
