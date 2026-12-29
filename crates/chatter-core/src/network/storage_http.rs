//! Shared HTTP policy for presigned attachment, backup and link-archive storage.
//!
//! Trust only the configured Chatter CA, require HTTPS and never redirect
//! capability URLs or upload bodies. Cache construction failures as well as the
//! connection pool. Connect and read-idle deadlines bound unreachable/stalled
//! storage without imposing a whole-transfer deadline on large, progressing blobs.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock, Weak};

type CachedClient = Result<reqwest::Client, String>;

#[cfg(all(test, feature = "dev-trust-root", feature = "onion"))]
tokio::task_local! {
    pub(crate) static STORAGE_FIXTURE_ROOTS: rustls::RootCertStore;
}

fn storage_tls() -> Result<rustls::ClientConfig, String> {
    #[cfg(all(test, feature = "dev-trust-root", feature = "onion"))]
    if let Ok(roots) = STORAGE_FIXTURE_ROOTS.try_with(Clone::clone) {
        return Ok(crate::network::pq_tls::client_config(roots));
    }
    crate::network::pq_tls::pinned_client_config()
}

fn cached_client(
    cache: &OnceLock<Mutex<HashMap<tokio::runtime::Id, Weak<CachedClient>>>>,
    read_timeout: std::time::Duration,
) -> CachedClient {
    let runtime = tokio::runtime::Handle::try_current()
        .map_err(|_| "storage HTTP requires a running async runtime".to_string())?;
    let route = runtime.id();
    let mut clients = cache
        .get_or_init(Default::default)
        .lock()
        .map_err(|_| "storage HTTP client cache lock poisoned".to_string())?;
    clients.retain(|_, client| client.strong_count() > 0);
    if let Some(client) = clients.get(&route).and_then(Weak::upgrade) {
        return (*client).clone();
    }

    // Pooled sockets are driven by the runtime that opened them. Sharing the
    // pool across runtimes can stall a transfer or cancel it when another
    // client/test runtime shuts down. Keep one pool per runtime, including a
    // cached construction failure, and release it when that runtime stops.
    let client = Arc::new(build_client_with_read_timeout(read_timeout));
    clients.insert(route, Arc::downgrade(&client));
    drop(clients);
    let retained = Arc::clone(&client);
    runtime.spawn(async move {
        std::future::pending::<()>().await;
        drop(retained);
    });
    (*client).clone()
}

pub(crate) const STORAGE_READ_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);
pub(crate) const SSE_READ_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(360);

pub(crate) fn storage_client() -> CachedClient {
    static CLIENTS: OnceLock<Mutex<HashMap<tokio::runtime::Id, Weak<CachedClient>>>> =
        OnceLock::new();
    cached_client(&CLIENTS, STORAGE_READ_TIMEOUT)
}

/// Long-lived pinned-TLS client for ntfy SSE wake streams.
///
/// Uses the same pinned Chatter CA and PQ-only TLS policy as `storage_client()`,
/// but with a 360s read-idle ceiling so `push_listener`'s 300s stream timeout
/// governs idle disconnects instead of `storage_client()`'s 60s blob timeout.
pub(crate) fn sse_client() -> CachedClient {
    static SSE_CLIENTS: OnceLock<Mutex<HashMap<tokio::runtime::Id, Weak<CachedClient>>>> =
        OnceLock::new();
    cached_client(&SSE_CLIENTS, SSE_READ_TIMEOUT)
}

pub(crate) fn build_client() -> CachedClient {
    build_client_with_read_timeout(STORAGE_READ_TIMEOUT)
}

fn build_client_with_read_timeout(read_timeout: std::time::Duration) -> CachedClient {
    // Explicit config: no process-global provider, no platform/WebPKI roots
    // beside the pinned Chatter CA, post-quantum key exchange only.
    let tls = storage_tls().map_err(|e| format!("storage TLS: {e}"))?;
    reqwest::Client::builder()
        .tls_backend_preconfigured(tls)
        .https_only(true)
        // Presigned URLs are already final destinations. Never forward their
        // capability query or upload body to a redirect target.
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(std::time::Duration::from_secs(15))
        .read_timeout(read_timeout)
        .build()
        .map_err(|e| format!("could not build pinned storage client: {}", e.without_url()))
}

/// Drop a transfer as soon as its route is retired, including while dialing or
/// reading the body. A retired generation cannot start a new request.
pub(crate) async fn fence_cdn_transfer<T, E>(
    generation: tokio_util::sync::CancellationToken,
    transport_changed: E,
    transfer: impl std::future::Future<Output = Result<T, E>>,
) -> Result<T, E> {
    tokio::select! {
        biased;
        _ = generation.cancelled() => Err(transport_changed),
        result = transfer => {
            if generation.is_cancelled() {
                Err(transport_changed)
            } else {
                result
            }
        },
    }
}

#[cfg(test)]
mod tests {
    #[tokio::test]
    async fn retired_route_cancels_a_cdn_transfer_and_refuses_to_start_another() {
        use tokio_util::sync::CancellationToken;

        let generation = CancellationToken::new();
        let old = generation.clone();
        let cancelled = super::fence_cdn_transfer(generation.clone(), "transport changed", async {
            old.cancel();
            std::future::pending::<Result<(), &str>>().await
        })
        .await;
        assert_eq!(cancelled, Err("transport changed"));
        assert_eq!(
            super::fence_cdn_transfer::<(), _>(generation, "transport changed", async {
                panic!("retired CDN route started")
            })
            .await,
            Err("transport changed")
        );
    }

    #[tokio::test]
    async fn sse_client_exceeds_sse_stream_timeout_and_caches_per_runtime() {
        assert!(
            super::SSE_READ_TIMEOUT > std::time::Duration::from_secs(300),
            "SSE client read_timeout must exceed push_listener's 300s stream timeout"
        );
        assert!(super::SSE_READ_TIMEOUT > super::STORAGE_READ_TIMEOUT);
        let a = super::sse_client();
        let b = super::sse_client();
        assert_eq!(a.is_ok(), b.is_ok());
        assert_eq!(super::storage_client().is_ok(), a.is_ok());
    }

    #[test]
    #[ignore = "requires live private-CA storage health endpoint"]
    fn storage_client_survives_runtime_restart() {
        let url = std::env::var("CHATTER_TEST_STORAGE_HEALTH_URL")
            .expect("set CHATTER_TEST_STORAGE_HEALTH_URL to the storage HTTPS health endpoint");
        for _ in 0..3 {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            runtime.block_on(async {
                let response = super::storage_client()
                    .unwrap()
                    .get(&url)
                    .send()
                    .await
                    .unwrap_or_else(|error| {
                        panic!("storage request failed: {:?}", error.without_url())
                    });
                assert!(response.status().is_success());
                response.bytes().await.unwrap_or_else(|error| {
                    panic!("storage body failed: {:?}", error.without_url())
                });
            });
        }
    }

    #[test]
    #[ignore = "requires live private-CA storage health endpoint"]
    fn storage_client_does_not_depend_on_another_runtime() {
        let url = std::env::var("CHATTER_TEST_STORAGE_HEALTH_URL")
            .expect("set CHATTER_TEST_STORAGE_HEALTH_URL to the storage HTTPS health endpoint");
        let runtimes: Vec<_> = (0..2)
            .map(|_| {
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap()
            })
            .collect();
        // Keep the first reactor alive but idle while the second runs. A
        // process-global pool must not hand it a socket driven by the first.
        for runtime in &runtimes {
            runtime.block_on(async {
                let response = super::storage_client()
                    .unwrap()
                    .get(&url)
                    .timeout(std::time::Duration::from_secs(3))
                    .send()
                    .await
                    .unwrap_or_else(|error| {
                        panic!("storage request failed: {:?}", error.without_url())
                    });
                assert!(response.status().is_success());
                response.bytes().await.unwrap_or_else(|error| {
                    panic!("storage body failed: {:?}", error.without_url())
                });
            });
        }
    }
}
