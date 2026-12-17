//! Fetching a standalone cluster's current config: which server has the
//! most recently accepted write (`probe_reachable`), then pulling that
//! server's full config document (`dump`).

use adc_backend_core::{Method, concurrent_map, in_fetch};
use adc_sdk::BackendError;
use adc_sdk::resources::Configuration;
use semver::Version;

use crate::backend::StandaloneServer;
use crate::transformer;
use crate::typing::ApisixStandalone;

const ENDPOINT_CONFIG: &str = "/apisix/admin/configs";
const HEADER_LAST_MODIFIED: &str = "x-last-modified";

/// APISIX standalone versions above 3.13.0 accept `HEAD` on the config
/// endpoint (a cheaper way to read just the `X-Last-Modified` header);
/// older ones don't implement `HEAD` for it at all, so `probe_reachable`
/// falls back to a full `GET` there.
const HEAD_SUPPORTED_SINCE: (u64, u64, u64) = (3, 13, 0);

pub struct Fetcher {
    servers: Vec<StandaloneServer>,
    version: Version,
}

impl Fetcher {
    pub fn new(servers: Vec<StandaloneServer>, version: Version) -> Self {
        Self { servers, version }
    }

    /// Pulls the full config document from whichever server holds the
    /// most recently accepted write, going by each one's `X-Last-Modified`
    /// response header (a timestamp the server stamps on every config it
    /// stores) — or an arbitrary reachable server, if every reachable one
    /// reports timestamp `0` (a fresh cluster no server has ever accepted
    /// a write on) — and converts it into ADC's model.
    pub async fn dump(&self) -> Result<(Configuration, ApisixStandalone), BackendError> {
        let reachable = in_fetch("Probe servers", self.probe_reachable()).await?;
        // `reachable` is never empty here — `probe_reachable` already
        // turned that case into the `Err` propagated above. Indices into
        // `self.servers`, not URLs — two entries can share the same
        // `server` URL (paired with different tokens), so re-selecting by
        // URL could silently pick a different `StandaloneServer` than the
        // one that actually answered the probe.
        let target = pick_latest(reachable.clone()).unwrap_or(reachable[0].0);
        let client = &self.servers[target].client;

        let raw_config: ApisixStandalone = in_fetch("Fetch configuration", async {
            let request = client.request(Method::GET, ENDPOINT_CONFIG)?;
            client.send_json(request).await
        })
        .await?;
        let config = transformer::to_adc(&raw_config);
        Ok((config, raw_config))
    }

    /// Probes every configured server for its `X-Last-Modified` header,
    /// tolerating some being unreachable: a real cluster can have a subset
    /// of instances down (a rolling restart, a network blip) without that
    /// blocking `dump()` entirely, as long as at least one instance
    /// answers. An unreachable server is logged and simply excluded from
    /// the returned set — not retried here, nor recorded anywhere past
    /// this one call; the next `dump()` probes every server again from
    /// scratch, including ones excluded this time. Fails only when *none*
    /// of them could be reached (propagating whichever probe's error
    /// happened to be seen last — with every server down, which one's
    /// error surfaces isn't meaningful).
    async fn probe_reachable(&self) -> Result<Vec<(usize, i64)>, BackendError> {
        let method = if version_supports_head(&self.version) { Method::HEAD } else { Method::GET };

        // Carries each server's index in `self.servers` through the probe
        // instead of its URL — `concurrent_map` completes in whatever
        // order the responses actually arrive, not input order, so this is
        // the only way `dump()` can later go straight back to the exact
        // `StandaloneServer` that answered (see its own comment for why
        // that matters).
        let probe = |(index, server): (usize, StandaloneServer)| {
            let method = method.clone();
            async move {
                let request = server.client.request(method, ENDPOINT_CONFIG)?;
                let response = server.client.send(request).await?;
                let timestamp = response
                    .headers()
                    .get(HEADER_LAST_MODIFIED)
                    .and_then(|value| value.to_str().ok())
                    .and_then(|value| value.parse::<i64>().ok())
                    .unwrap_or(0);
                Ok::<_, BackendError>((index, timestamp))
            }
        };
        let indexed = self.servers.iter().cloned().enumerate().collect();
        let results = concurrent_map(indexed, None, probe).await;

        let mut reachable = Vec::with_capacity(results.len());
        let mut last_error = None;
        for result in results {
            match result {
                Ok(pair) => reachable.push(pair),
                Err(error) => {
                    tracing::warn!("apisix-standalone: server unreachable while probing for the latest config: {error}");
                    last_error = Some(error);
                }
            }
        }
        if reachable.is_empty() {
            return Err(last_error.unwrap_or_else(no_servers_configured));
        }
        Ok(reachable)
    }
}

/// Picks whichever `(server, timestamp)` pair has the highest timestamp.
/// `>=` means a later entry in `results` overtakes an earlier one on an
/// exact tie — deterministic given a fixed input order, but `results`
/// itself comes from `concurrent_map`'s unordered completion order, so
/// which *real* server wins a genuine tie is still not a documented,
/// wall-clock-meaningful rule. `None` iff every entry is `0` (a fresh
/// cluster no server has ever accepted a write on) or `results` is empty.
/// Generic over what identifies a server (a URL in this file's own tests,
/// an index into `self.servers` in `dump`'s real use) — the tie-break and
/// zero-filtering logic doesn't care which.
fn pick_latest<T>(results: Vec<(T, i64)>) -> Option<T> {
    let mut latest: Option<(T, i64)> = None;
    for (server, timestamp) in results {
        if latest.as_ref().is_none_or(|(_, best)| timestamp >= *best) {
            latest = Some((server, timestamp));
        }
    }
    latest.filter(|(_, timestamp)| *timestamp > 0).map(|(server, _)| server)
}

fn version_supports_head(version: &Version) -> bool {
    let (major, minor, patch) = HEAD_SUPPORTED_SINCE;
    *version > Version::new(major, minor, patch)
}

fn no_servers_configured() -> BackendError {
    BackendError::Other("apisix-standalone backend has no servers configured".into())
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use adc_backend_core::{HttpClient, HttpClientConfig, TlsConfig};

    use super::*;

    #[test]
    fn head_is_only_used_strictly_above_the_version_cutoff() {
        assert!(!version_supports_head(&Version::new(3, 13, 0)));
        assert!(version_supports_head(&Version::new(3, 13, 1)));
        assert!(!version_supports_head(&Version::new(3, 12, 9)));
    }

    #[test]
    fn a_tie_is_broken_by_whichever_entry_comes_later_in_the_results_list() {
        assert_eq!(pick_latest(vec![("a".to_string(), 100), ("b".to_string(), 100)]), Some("b".to_string()));
        assert_eq!(pick_latest(vec![("b".to_string(), 100), ("a".to_string(), 100)]), Some("a".to_string()));
    }

    #[test]
    fn a_fresh_cluster_where_every_server_reports_zero_has_no_latest() {
        assert_eq!(pick_latest(vec![("a".to_string(), 0), ("b".to_string(), 0), ("c".to_string(), 0)]), None);
    }

    #[test]
    fn no_probes_at_all_has_no_latest() {
        assert_eq!(pick_latest::<String>(vec![]), None);
    }

    #[test]
    fn the_single_highest_timestamp_wins_regardless_of_position() {
        assert_eq!(
            pick_latest(vec![("a".to_string(), 50), ("b".to_string(), 100), ("c".to_string(), 30)]),
            Some("b".to_string())
        );
    }

    fn unreachable_server() -> StandaloneServer {
        let client = HttpClient::new(HttpClientConfig {
            server: "http://127.0.0.1:1".to_string(),
            token: "x".to_string(),
            timeout: Some(Duration::from_secs(2)),
            tls: TlsConfig::default(),
        })
        .unwrap();
        StandaloneServer { server: "http://127.0.0.1:1".to_string(), client }
    }

    /// The tolerant case (some servers unreachable, at least one isn't) is
    /// `e2e_cache.rs`'s `a_dump_tolerates_one_unreachable_server_among_
    /// several`, which needs a real cluster to have something to succeed
    /// against; this one needs no live cluster at all, since with only one
    /// server configured and it unreachable, zero servers are reachable —
    /// still a hard failure, by design (see `probe_reachable`'s doc
    /// comment).
    #[tokio::test]
    async fn a_single_unreachable_server_fails_the_whole_dump() {
        let fetcher = Fetcher::new(vec![unreachable_server()], Version::new(999, 999, 999));
        assert!(fetcher.dump().await.is_err());
    }

    /// A global default subscriber keeps every span callsite enabled. Without
    /// it a callsite first hit by a parallel test with no subscriber is cached
    /// as disabled, and the thread local subscriber below would miss its spans.
    fn ensure_global_default() {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| {
            let _ = tracing::subscriber::set_global_default(tracing_subscriber::registry());
        });
    }

    /// Collects the `otel.name` of every span created while it is installed.
    #[derive(Clone, Default)]
    struct SpanTitles(std::sync::Arc<std::sync::Mutex<Vec<String>>>);

    impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for SpanTitles {
        fn on_new_span(
            &self,
            attrs: &tracing::span::Attributes<'_>,
            _id: &tracing::span::Id,
            _ctx: tracing_subscriber::layer::Context<'_, S>,
        ) {
            struct Title(Option<String>);
            impl tracing::field::Visit for Title {
                fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
                    if field.name() == "otel.name" {
                        self.0 = Some(format!("{value:?}"));
                    }
                }
            }
            let mut title = Title(None);
            attrs.record(&mut title);
            if let Some(title) = title.0 {
                self.0.lock().unwrap().push(title);
            }
        }
    }

    #[tokio::test]
    async fn dump_opens_a_fetch_group_for_probing_the_servers() {
        use tracing_subscriber::layer::SubscriberExt;
        let fetcher = Fetcher::new(vec![unreachable_server()], Version::new(999, 999, 999));
        ensure_global_default();
        let titles = SpanTitles::default();
        let _guard = tracing::subscriber::set_default(tracing_subscriber::registry().with(titles.clone()));

        assert!(fetcher.dump().await.is_err());

        assert_eq!(*titles.0.lock().unwrap(), ["Probe servers", "HEAD"]);
    }
}
