//! Real network calls against the live standalone cluster. See `common`'s
//! module doc for how to bring it up. Run with
//! `cargo test -p adc-backend-apisix-standalone --test e2e_ping -- --ignored --test-threads=1`.
//!
//! `ping` only reads, so these tests do not restart the cluster.

use adc_backend_apisix_standalone::Backend;
use adc_sdk::Backend as _;

mod common;
use common::{SERVER1, SERVER2, SERVER3, backend, backend_for, backend_multi, backend_options};

#[tokio::test]
#[ignore]
async fn succeeds_against_each_server() {
    for server in [SERVER1, SERVER2, SERVER3] {
        backend_for(server, "ping-each").ping().await.unwrap_or_else(|e| panic!("{server}: {e:?}"));
    }
}

#[tokio::test]
#[ignore]
async fn succeeds_against_a_multi_server_backend() {
    backend_multi("ping-multi").ping().await.unwrap();
}

#[tokio::test]
#[ignore]
async fn can_be_called_repeatedly_on_one_backend() {
    let backend = backend("ping-repeat");
    for _ in 0..3 {
        backend.ping().await.unwrap();
    }
}

#[tokio::test]
#[ignore]
async fn fails_against_an_unreachable_server() {
    let options = backend_options(vec!["http://127.0.0.1:1".to_string()], "ping-unreachable");
    let err = Backend::new(options).unwrap().ping().await.unwrap_err();
    assert!(matches!(err, adc_sdk::BackendError::Transport(_)), "got {err:?}");
}
