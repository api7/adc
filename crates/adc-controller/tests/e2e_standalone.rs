//! Quarantine behavior against a real apisix-standalone 3.17.0 or newer.
//!
//! Start a gateway and run serially:
//!   BACKEND_APISIX_IMAGE=3.17.0-debian docker compose -f e2e/apisix-standalone/docker-compose.yaml up -d apisix_1
//!   cargo test -p adc-controller --test e2e_standalone -- --ignored --test-threads=1

use adc_controller::crd::BackendType;
use adc_controller::quarantine::Quarantine;
use adc_controller::sync::Outcome;

mod common;
use common::*;

const KIND: BackendType = BackendType::ApisixStandalone;
const SERVER: &str = "http://127.0.0.1:19180";

#[tokio::test]
#[ignore]
async fn validate_isolates_a_bad_plugin_and_pushes_the_rest() {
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
async fn a_quarantined_update_keeps_the_old_version_and_removal_deletes_it() {
    let backend = backend(KIND, SERVER);
    reset(backend.as_ref(), KIND).await;

    pass(backend.as_ref(), KIND, &services(&[service("svc", false, &[])]), Quarantine::default()).await;
    assert_eq!(service_names(backend.as_ref()).await, vec!["svc"]);

    let quarantine = quarantine_of(pass(backend.as_ref(), KIND, &services(&[service("svc", true, &[])]), Quarantine::default()).await);
    assert_eq!(quarantine.entries().count(), 1);
    let kept = backend.dump().await.unwrap().services.unwrap();
    assert_eq!(kept.len(), 1);
    assert!(kept[0].plugins.as_ref().is_none_or(|p| !p.contains_key("limit-count")), "the old version must stay");

    pass(backend.as_ref(), KIND, "services: []\n", quarantine).await;
    assert!(service_names(backend.as_ref()).await.is_empty(), "removing the resource must delete the old version");
}

#[tokio::test]
#[ignore]
async fn an_unchanged_configuration_is_skipped() {
    let backend = backend(KIND, SERVER);
    reset(backend.as_ref(), KIND).await;
    let yaml = services(&[service("same", false, &[])]);
    pass(backend.as_ref(), KIND, &yaml, Quarantine::default()).await;
    let again = pass(backend.as_ref(), KIND, &yaml, Quarantine::default()).await;
    assert!(matches!(again, Outcome::Skipped { .. }), "{again:?}");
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
