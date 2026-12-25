//! `GrpcTransport`: TCP/HTTP2 ([`tonic::transport::Channel`]) or QUIC/HTTP3
//! ([`tonic-h3`](https://docs.rs/tonic-h3)'s `H3Channel`), unified behind one
//! type so the generated client wrappers in this module don't need a
//! per-transport variant.
//!
//! All generated clients use the recording service below, including lazy
//! Direct channels and both authenticated and isolated Onion channels.
//! [`GrpcClientPool::dial`](super::client_pool::GrpcClientPool) owns
//! the probe/fallback policy; this module only knows how to build one QUIC
//! connection and how to present both transports as one `tower::Service`.

mod diagnostics;
#[cfg(feature = "quic")]
mod quic_lifecycle;

use diagnostics::{Family, Phase, Route};

pub type BoxError = Box<dyn std::error::Error + Send + Sync>;

#[cfg(feature = "quic")]
use quic_enabled::RawTransport;
#[cfg(feature = "quic")]
pub(crate) use quic_enabled::{
    build_quic_with_endpoint, new_client_endpoint, probe_quic_with_endpoint,
};
#[cfg(all(test, feature = "quic"))]
pub(crate) use quic_enabled::client_endpoint;

#[cfg(not(feature = "quic"))]
type RawTransport = tonic::transport::Channel;

use crate::network::connection::{ServerStatus, set_server_status};
use http::{Request, Response};
use std::pin::Pin;
use std::task::{Context, Poll};
use tokio_util::sync::CancellationToken;
use tonic::body::Body;

/// Records only evidence from an actual request; construction performs no I/O.
#[derive(Clone)]
pub struct RecordingTransport<S, R = fn(ServerStatus)> {
    inner: Connection<S, R>,
    record: R,
    route: Route,
    failure_scope: FailureScope,
    generation: Option<GenerationGuard>,
}

#[derive(Clone)]
enum Connection<S, R> {
    Fixed(S),
    PrivateChannel(std::sync::Arc<dyn Fn() -> RecordingTransport<S, R> + Send + Sync>),
}

struct GenerationGuard {
    token: CancellationToken,
    cancellation: parking_lot::Mutex<Pin<Box<dyn std::future::Future<Output = ()> + Send>>>,
}

impl GenerationGuard {
    fn new(token: CancellationToken) -> Self {
        Self {
            cancellation: parking_lot::Mutex::new(Box::pin(token.clone().cancelled_owned())),
            token,
        }
    }
}

impl Clone for GenerationGuard {
    fn clone(&self) -> Self {
        Self::new(self.token.clone())
    }
}

#[derive(Clone)]
enum FailureScope {
    Unrestricted,
    Pool {
        current_mode: std::sync::Arc<parking_lot::RwLock<super::client_pool::TransportMode>>,
        route_mode: super::client_pool::TransportMode,
    },
}

impl FailureScope {
    fn record(&self, record: impl FnOnce(ServerStatus)) {
        match self {
            Self::Unrestricted => record(ServerStatus::Unreachable),
            Self::Pool {
                current_mode,
                route_mode,
            } => {
                // The handle can survive a route switch. Use the pool's
                // current mode at publication, not the mode when it was built.
                let mode = current_mode.read();
                if *mode == *route_mode {
                    record(ServerStatus::Unreachable);
                }
            }
        }
    }
}

pub type GrpcTransport = RecordingTransport<RawTransport>;

impl GrpcTransport {
    #[cfg(feature = "onion")]
    pub(crate) fn from_onion(
        channel: tonic::transport::Channel,
        pool_mode: std::sync::Arc<parking_lot::RwLock<super::client_pool::TransportMode>>,
    ) -> Self {
        Self {
            route: Route::Tor,
            ..channel.into()
        }
        .for_pool(pool_mode, super::client_pool::TransportMode::Onion)
    }

    pub(crate) fn for_pool(
        mut self,
        current_mode: std::sync::Arc<parking_lot::RwLock<super::client_pool::TransportMode>>,
        route_mode: super::client_pool::TransportMode,
    ) -> Self {
        self.failure_scope = FailureScope::Pool {
            current_mode,
            route_mode,
        };
        self
    }

    pub(crate) fn in_generation(mut self, generation: CancellationToken) -> Self {
        self.generation = Some(GenerationGuard::new(generation));
        self
    }

    pub(crate) fn is_current(&self) -> bool {
        !self
            .generation
            .as_ref()
            .is_some_and(|guard| guard.token.is_cancelled())
    }

    /// Resolve the channel connection per request so a retained client cannot pin
    /// a retired route. It stays bound to the transport generation it came from.
    pub(crate) fn private_channel(
        select: impl Fn() -> Self + Send + Sync + 'static,
        generation: CancellationToken,
    ) -> Self {
        Self {
            inner: Connection::PrivateChannel(std::sync::Arc::new(select)),
            record: set_server_status,
            route: Route::H2,
            failure_scope: FailureScope::Unrestricted,
            generation: Some(GenerationGuard::new(generation)),
        }
    }

    /// The transport selected for this channel, not a reachability verdict.
    pub fn is_http3(&self) -> bool {
        #[cfg(feature = "quic")]
        {
            matches!(self.inner, Connection::Fixed(RawTransport::Quic(_)))
        }
        #[cfg(not(feature = "quic"))]
        {
            false
        }
    }
}

impl From<tonic::transport::Channel> for GrpcTransport {
    fn from(channel: tonic::transport::Channel) -> Self {
        tracing::event!(target: "network_transport::tcp_channel_created", tracing::Level::INFO, {});
        Self {
            inner: Connection::Fixed(channel.into()),
            record: set_server_status,
            route: Route::H2,
            failure_scope: FailureScope::Unrestricted,
            generation: None,
        }
    }
}

impl<S, R> tower::Service<Request<Body>> for RecordingTransport<S, R>
where
    S: tower::Service<Request<Body>, Response = Response<Body>> + Send + 'static,
    S::Error: Into<BoxError>,
    S::Future: Send + 'static,
    R: Fn(ServerStatus) + Clone + Send + Unpin + 'static,
{
    type Response = Response<Body>;
    type Error = BoxError;
    type Future =
        Pin<Box<dyn std::future::Future<Output = Result<Self::Response, BoxError>> + Send>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), BoxError>> {
        if self.generation.as_mut().is_some_and(|guard| {
            guard.token.is_cancelled() || guard.cancellation.get_mut().as_mut().poll(cx).is_ready()
        }) {
            // The generated tonic client stringifies readiness errors. Let
            // `call` return the typed local status without contacting the inner
            // transport or consuming a reservation on it.
            return Poll::Ready(Ok(()));
        }
        let Connection::Fixed(inner) = &mut self.inner else {
            return Poll::Ready(Ok(()));
        };
        inner.poll_ready(cx).map_err(|error| {
            let error = error.into();
            self.failure_scope.record(&self.record);
            // Tower readiness runs before a request exists.
            diagnostics::failure(self.route, Phase::Ready, Family::Other, error.as_ref());
            error
        })
    }

    fn call(&mut self, request: Request<Body>) -> Self::Future {
        let device_auth = if requires_device_auth(request.uri().path()) {
            request
                .extensions()
                .get::<super::interceptors::DeviceAuthRequest>()
                .cloned()
        } else {
            None
        };
        let family = Family::from_path(request.uri().path());
        let route = self.route;
        let failure_scope = self.failure_scope.clone();
        let generation = self.generation.as_ref().map(|guard| guard.token.clone());
        if generation
            .as_ref()
            .is_some_and(CancellationToken::is_cancelled)
        {
            return Box::pin(async { Err(transport_changed().into()) });
        }
        let inner = match &mut self.inner {
            Connection::Fixed(inner) => inner,
            Connection::PrivateChannel(select) => {
                if !permits_private_channel_request(&request) {
                    return Box::pin(async {
                        Err(tonic::Status::permission_denied(
                            "request is not anonymous channel traffic",
                        )
                        .into())
                    });
                }
                let transport = select();
                if generation
                    .as_ref()
                    .is_some_and(CancellationToken::is_cancelled)
                {
                    return Box::pin(async { Err(transport_changed().into()) });
                }
                return Box::pin(tower::ServiceExt::oneshot(transport, request));
            }
        };
        let request = request.map(|body| fence_body(body, generation.clone()));
        let future = inner.call(request);
        let record = self.record.clone();
        Box::pin(async move {
            let response = if let Some(generation) = generation.as_ref() {
                tokio::select! {
                    biased;
                    _ = generation.cancelled() => return Err(transport_changed().into()),
                    response = future => response,
                }
            } else {
                future.await
            };
            match response {
                Ok(response) => {
                    // One confirmation per protocol/process, from a real reply.
                    // Never log headers, credentials, paths or message bodies.
                    static SEEN_PROTOCOLS: std::sync::atomic::AtomicU8 =
                        std::sync::atomic::AtomicU8::new(0);
                    let (bit, protocol) = match response.version() {
                        http::Version::HTTP_3 => (1, "h3"),
                        http::Version::HTTP_2 => (2, "h2"),
                        http::Version::HTTP_10 | http::Version::HTTP_11 => (4, "h1"),
                        _ => (0, "other"),
                    };
                    if bit != 0
                        && SEEN_PROTOCOLS.fetch_or(bit, std::sync::atomic::Ordering::Relaxed) & bit
                            == 0
                    {
                        match protocol {
                            "h3" => {
                                tracing::info!(target: "network_transport::h3_response", "RPC transport confirmed by server response")
                            }
                            "h2" => {
                                tracing::info!(target: "network_transport::h2_response", "RPC transport confirmed by server response")
                            }
                            "h1" => {
                                tracing::info!(target: "network_transport::h1_response", "RPC transport confirmed by server response")
                            }
                            _ => {}
                        }
                    }
                    // An HTTP response, including grpc-status in headers or
                    // trailers, proves contact. Unavailable/DeadlineExceeded
                    // sent by the server are application replies, not outages.
                    record(ServerStatus::Reachable);
                    if let Some(auth) = &device_auth {
                        auth.observe(response.headers());
                    }
                    Ok(response.map(|inner| {
                        fence_body(
                            Body::new(RecordingBody {
                                inner,
                                record,
                                device_auth,
                                family,
                                route,
                                failure_scope,
                            }),
                            generation,
                        )
                    }))
                }
                Err(error) => {
                    let error = error.into();
                    failure_scope.record(record);
                    diagnostics::failure(route, Phase::Call, family, error.as_ref());
                    Err(error)
                }
            }
        })
    }
}

fn transport_changed() -> tonic::Status {
    let mut status = tonic::Status::unavailable("transport changed");
    status.set_source(std::sync::Arc::new(
        crate::error::NetworkError::TransportChanged,
    ));
    status
}

fn fence_body(inner: Body, generation: Option<CancellationToken>) -> Body {
    let Some(generation) = generation else {
        return inner;
    };
    Body::new(GenerationBody {
        inner,
        cancelled: Box::pin(generation.cancelled_owned()),
        ended: false,
    })
}

struct GenerationBody {
    inner: Body,
    cancelled: Pin<Box<dyn std::future::Future<Output = ()> + Send>>,
    ended: bool,
}

impl http_body::Body for GenerationBody {
    type Data = bytes::Bytes;
    type Error = tonic::Status;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<http_body::Frame<Self::Data>, Self::Error>>> {
        let this = self.get_mut();
        if this.ended {
            return Poll::Ready(None);
        }
        if this.cancelled.as_mut().poll(cx).is_ready() {
            this.ended = true;
            this.inner = Body::empty();
            return Poll::Ready(Some(Err(transport_changed())));
        }
        Pin::new(&mut this.inner).poll_frame(cx)
    }

    fn is_end_stream(&self) -> bool {
        self.ended || self.inner.is_end_stream()
    }

    fn size_hint(&self) -> http_body::SizeHint {
        self.inner.size_hint()
    }
}

// Mirror ProductionPublicMethods: rejecting a public credential/proof is not
// evidence that the current device session ended, even if Basic was attached.
fn permits_private_channel_request(request: &Request<Body>) -> bool {
    const IDENTIFYING_HEADERS: &[&str] = &[
        "authorization",
        "cookie",
        "x-client-device-id",
        "x-device-fingerprint",
        "x-device-info",
        "x-internal-api-key",
    ];
    matches!(
        request.uri().path(),
        "/chat.v1.AuthService/GetPreKeyBundle"
            | "/chat.v1.MessageService/SendSealedMessage"
            | "/chat.v1.MessageService/SendGroupMessage"
            | "/chat.v1.FileService/GetPrivateAttachmentUploadUrl"
            | "/chat.v1.FileService/GetPrivateAttachmentDownloadUrl"
            | "/chat.v1.FileService/CreatePrivateAttachmentMultipartUpload"
            | "/chat.v1.FileService/ConfirmAttachmentUpload"
            | "/chat.v1.FileService/CompleteAttachmentMultipartUpload"
            | "/chat.v1.FileService/AbortAttachmentMultipartUpload"
    ) && !IDENTIFYING_HEADERS
        .iter()
        .any(|header| request.headers().contains_key(*header))
}

fn requires_device_auth(path: &str) -> bool {
    !matches!(
        path,
        "/chat.v1.AuthService/RequestRegistrationChallenge"
            | "/chat.v1.AuthService/LoginStart"
            | "/chat.v1.AuthService/LoginFinish"
            | "/chat.v1.AuthService/Register"
            | "/chat.v1.AuthService/UseRecoveryCodeStart"
            | "/chat.v1.AuthService/UseRecoveryCodeFinish"
            | "/chat.v1.mailbox.EphemeralMailboxService/CreateEphemeralMailbox"
            | "/chat.v1.mailbox.EphemeralMailboxService/GetMailboxChallenge"
            | "/chat.v1.mailbox.EphemeralMailboxService/PollEphemeralMailbox"
            | "/chat.v1.mailbox.EphemeralMailboxService/SendToEphemeralMailbox"
            | "/chat.v1.mailbox.EphemeralMailboxService/AcknowledgeMessages"
            | "/chat.v1.mailbox.EphemeralMailboxService/GetBlindSignaturePublicKey"
            | "/chat.v1.FileService/GetAttachmentUploadUrl"
            | "/chat.v1.FileService/ConfirmAttachmentUpload"
            | "/chat.v1.FileService/GetAttachmentDownloadUrl"
            | "/chat.v1.FileService/CreateAttachmentMultipartUpload"
            | "/chat.v1.FileService/CompleteAttachmentMultipartUpload"
            | "/chat.v1.FileService/AbortAttachmentMultipartUpload"
            | "/chat.v1.provisioning.DeviceProvisioningService/StartProvisioning"
            | "/chat.v1.provisioning.DeviceProvisioningService/GetProvisioningMessage"
            | "/chat.v1.provisioning.DeviceProvisioningService/CompleteDeviceLinking"
            | "/chat.v1.provisioning.DeviceProvisioningService/GetTransferArchive"
            | "/chat.v1.KeyTransparencyService/Search"
            | "/chat.v1.KeyTransparencyService/Monitor"
    )
}

struct RecordingBody<R> {
    inner: Body,
    record: R,
    device_auth: Option<super::interceptors::DeviceAuthRequest>,
    family: Family,
    route: Route,
    failure_scope: FailureScope,
}

impl<R: Fn(ServerStatus) + Unpin> http_body::Body for RecordingBody<R> {
    type Data = bytes::Bytes;
    type Error = tonic::Status;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<http_body::Frame<Self::Data>, Self::Error>>> {
        let this = self.get_mut();
        let frame = Pin::new(&mut this.inner).poll_frame(cx);
        if let Poll::Ready(Some(Ok(frame))) = &frame {
            if let (Some(auth), Some(trailers)) = (&this.device_auth, frame.trailers_ref()) {
                auth.observe(trailers);
            }
        }
        // A failed response stream is local transport evidence. A gRPC error
        // trailer is a successful frame and retains Reachable, regardless of
        // its status code or message. Never inspect/log auth or payload data.
        if let Poll::Ready(Some(Err(error))) = &frame {
            this.failure_scope.record(&this.record);
            diagnostics::failure(this.route, Phase::Body, this.family, error);
        } else if matches!(&frame, Poll::Ready(Some(Ok(_)))) {
            (this.record)(ServerStatus::Reachable);
        }
        frame
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }
    fn size_hint(&self) -> http_body::SizeHint {
        self.inner.size_hint()
    }
}

#[cfg(feature = "quic")]
mod quic_enabled {
    use std::pin::Pin;
    use std::sync::Arc;
    use std::task::{Context, Poll};
    use std::time::Duration;

    use http::{Request, Response};
    use tonic::body::Body;

    use super::BoxError;

    use super::quic_lifecycle::TrackedConnector;

    pub(super) const MAX_IDLE_TIMEOUT: Duration = Duration::from_secs(60);
    pub(super) const KEEP_ALIVE_INTERVAL: Duration = Duration::from_secs(25);

    pub type QuicChannel = tonic_h3::H3Channel<TrackedConnector>;

    /// Unified gRPC transport: plain TCP/HTTP2 or QUIC/HTTP3.
    #[derive(Clone)]
    pub enum RawTransport {
        Tcp(tonic::transport::Channel),
        Quic(QuicChannel),
    }

    impl From<tonic::transport::Channel> for RawTransport {
        fn from(channel: tonic::transport::Channel) -> Self {
            RawTransport::Tcp(channel)
        }
    }

    impl tower::Service<Request<Body>> for RawTransport {
        type Response = Response<Body>;
        type Error = BoxError;
        type Future =
            Pin<Box<dyn std::future::Future<Output = Result<Self::Response, Self::Error>> + Send>>;

        fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
            match self {
                RawTransport::Tcp(ch) => tower::Service::poll_ready(ch, cx).map_err(BoxError::from),
                RawTransport::Quic(ch) => {
                    tower::Service::poll_ready(ch, cx).map_err(BoxError::from)
                }
            }
        }

        fn call(&mut self, req: Request<Body>) -> Self::Future {
            match self {
                RawTransport::Tcp(ch) => {
                    let fut = tower::Service::call(ch, req);
                    Box::pin(async move { fut.await.map_err(BoxError::from) })
                }
                RawTransport::Quic(ch) => {
                    let fut = tower::Service::call(ch, req);
                    Box::pin(async move {
                        // H3Channel's Error is already BoxError (tonic_h3::Error).
                        let resp = fut.await?;
                        // H3Channel's response body (H3IncomingClient) is a
                        // different concrete type than Channel's; box both
                        // into the same tonic::body::Body so callers see one
                        // Response type regardless of which arm ran.
                        Ok(resp.map(Body::new))
                    })
                }
            }
        }
    }

    /// Build a quinn client config trusting ONLY the pinned chatter CA, with
    /// post-quantum key exchange only — the same `network::pq_tls` config as
    /// the TCP gRPC connector, storage HTTP and the Tor-tunnelled TLS.
    fn quic_client_config(
        mut tls_config: rustls::ClientConfig,
    ) -> Result<quinn::ClientConfig, BoxError> {
        // Required for QUIC/h3 protocol negotiation — without it the peer has
        // nothing to select and the handshake fails.
        tls_config.alpn_protocols = vec![b"h3".to_vec()];

        let quic_crypto = quinn::crypto::rustls::QuicClientConfig::try_from(tls_config)
            .map_err(|e| BoxError::from(e.to_string()))?;
        let mut config = quinn::ClientConfig::new(Arc::new(quic_crypto));

        // quinn defaults to a 30s idle timeout and no keepalive. The server
        // (`newHTTP3Server`) sets the same 60s and 25s; QUIC uses the smaller
        // idle timeout of the two. 60s carries a connection through the CPU
        // suspends of a phone with its screen off; 25s stays under the 30s
        // after which common NATs forget a UDP mapping. A dead connection is
        // noticed sooner than 60s, by `quic_lifecycle::Liveness`.
        let mut transport = quinn::TransportConfig::default();
        transport.max_idle_timeout(Some(MAX_IDLE_TIMEOUT.try_into()?));
        transport.keep_alive_interval(Some(KEEP_ALIVE_INTERVAL));
        config.transport_config(Arc::new(transport));

        Ok(config)
    }

    /// tonic-h3's connector also resolves the literal authority, so normalize
    /// the URI for both the probe and actual RPCs. A normal HTTPS URL omits
    /// :443; lookup_host("chat.offai.app") otherwise fails before sending UDP.
    fn quic_uri(uri: http::Uri) -> Result<http::Uri, BoxError> {
        if uri.scheme_str() != Some("https") || uri.host().is_none() {
            return Err("QUIC requires an HTTPS origin".into());
        }
        if uri.port_u16().is_some() {
            return Ok(uri);
        }
        let authority = format!("{}:443", uri.authority().ok_or("missing authority")?);
        let mut parts = uri.into_parts();
        parts.authority = Some(authority.parse()?);
        Ok(http::Uri::from_parts(parts)?)
    }

    // URI authorities retain IPv6 brackets, but TLS server names must not.
    fn quic_server_name(uri: &http::Uri) -> Result<&str, BoxError> {
        let host = uri.host().ok_or("QUIC endpoint URI has no host")?;
        Ok(host
            .strip_prefix('[')
            .and_then(|h| h.strip_suffix(']'))
            .unwrap_or(host))
    }

    /// Happy Eyeballs connection attempt delay (RFC 8305 §5) between launching
    /// successive probe attempts when the previous address is still pending.
    const PROBE_STAGGER: Duration = Duration::from_millis(250);

    /// Resolve all socket addresses for the normalized host:port, preserving an
    /// explicit port.
    async fn resolve_all(uri: &http::Uri) -> Result<Vec<std::net::SocketAddr>, BoxError> {
        let normalized = quic_uri(uri.clone())?;
        let authority = normalized
            .authority()
            .ok_or("QUIC endpoint URI has no host")?
            .as_str();
        if let Ok(addr) = authority.parse() {
            return Ok(vec![addr]);
        }
        let addrs: Vec<std::net::SocketAddr> = tokio::net::lookup_host(authority).await?.collect();
        if addrs.is_empty() {
            return Err(BoxError::from(format!(
                "no addresses resolved for {authority}"
            )));
        }
        Ok(addrs)
    }

    /// Interleave IPv6 and IPv4 addresses (RFC 8305 §4) while preserving
    /// resolver order within each family, so an unreachable AAAA record set
    /// cannot starve an IPv4 A record during bounded QUIC probing.
    fn interleave_address_families(
        addrs: Vec<std::net::SocketAddr>,
    ) -> Vec<std::net::SocketAddr> {
        let Some(first) = addrs.first() else {
            return addrs;
        };
        let first_is_v6 = first.is_ipv6();
        let mut primary = std::collections::VecDeque::new();
        let mut secondary = std::collections::VecDeque::new();
        for addr in addrs {
            if addr.is_ipv6() == first_is_v6 {
                primary.push_back(addr);
            } else {
                secondary.push_back(addr);
            }
        }
        let mut ordered = Vec::with_capacity(primary.len() + secondary.len());
        while !primary.is_empty() || !secondary.is_empty() {
            if let Some(addr) = primary.pop_front() {
                ordered.push(addr);
            }
            if let Some(addr) = secondary.pop_front() {
                ordered.push(addr);
            }
        }
        ordered
    }

    /// Bind a dual-stack IPv6 UDP endpoint (`[::]:0`, where `quinn::Endpoint::client`
    /// explicitly sets `IPV6_V6ONLY = false` to support `bindv6only=1` Linux hosts),
    /// falling back cleanly to IPv4 (`0.0.0.0:0`) on IPv6-disabled hosts
    /// (`EAFNOSUPPORT` / `EADDRNOTAVAIL`).
    fn bind_client_endpoint_with<E>(
        mut bind: impl FnMut(std::net::SocketAddr) -> Result<E, std::io::Error>,
    ) -> Result<E, std::io::Error> {
        let v6 = std::net::SocketAddr::from((std::net::Ipv6Addr::UNSPECIFIED, 0));
        match bind(v6) {
            Ok(endpoint) => Ok(endpoint),
            Err(error) => {
                tracing::debug!(
                    %error,
                    "IPv6 dual-stack QUIC bind failed; falling back to IPv4"
                );
                let v4 = std::net::SocketAddr::from((std::net::Ipv4Addr::UNSPECIFIED, 0));
                bind(v4)
            }
        }
    }

    #[cfg(test)]
    mod endpoint_tests {
        use super::*;

        #[tokio::test]
        async fn https_without_explicit_port_uses_443() {
            let addresses = resolve_all(&"https://127.0.0.1".parse().unwrap())
                .await
                .expect("a normal HTTPS origin must be probeable over QUIC");
            assert_eq!(addresses, vec!["127.0.0.1:443".parse().unwrap()]);
        }

        #[tokio::test]
        async fn explicit_https_port_is_preserved() {
            let addresses = resolve_all(&"https://127.0.0.1:9443".parse().unwrap())
                .await
                .unwrap();
            assert_eq!(addresses, vec!["127.0.0.1:9443".parse().unwrap()]);
        }

        #[tokio::test]
        async fn ipv6_https_without_port_uses_443() {
            let addresses = resolve_all(&"https://[::1]".parse().unwrap()).await.unwrap();
            assert_eq!(addresses, vec!["[::1]:443".parse().unwrap()]);
        }

        #[tokio::test]
        async fn hostname_https_defaults_to_443() {
            let addresses = resolve_all(&"https://localhost".parse().unwrap())
                .await
                .unwrap();
            assert!(!addresses.is_empty());
            for address in addresses {
                assert_eq!(address.port(), 443);
                assert!(address.ip().is_loopback());
            }
        }

        #[tokio::test]
        async fn client_sets_its_own_idle_timeout_and_keepalive() {
            let tls = crate::network::pq_tls::pinned_client_config().unwrap();
            let config = format!("{:?}", quic_client_config(tls).unwrap());
            assert!(config.contains("max_idle_timeout: Some(60000)"), "{config}");
            assert!(
                config.contains("keep_alive_interval: Some(25s)"),
                "{config}"
            );
        }

        #[test]
        fn ipv6_tls_name_does_not_include_uri_brackets() {
            let uri = quic_uri("https://[::1]".parse().unwrap()).unwrap();
            assert_eq!(quic_server_name(&uri).unwrap(), "::1");
        }

        #[test]
        fn rpc_connector_gets_the_same_explicit_port_as_the_probe() {
            let uri = quic_uri("https://chat.offai.app/rpc?x=1".parse().unwrap()).unwrap();
            assert_eq!(uri.authority().unwrap().as_str(), "chat.offai.app:443");
            assert_eq!(uri.path_and_query().unwrap().as_str(), "/rpc?x=1");
            assert!(quic_uri("http://chat.offai.app".parse().unwrap()).is_err());
        }

        #[test]
        fn interleave_address_families_alternates_v6_and_v4() {
            let v6_a: std::net::SocketAddr = "[2001:db8::1]:443".parse().unwrap();
            let v6_b: std::net::SocketAddr = "[2001:db8::2]:443".parse().unwrap();
            let v4_a: std::net::SocketAddr = "198.51.100.1:443".parse().unwrap();
            assert_eq!(
                interleave_address_families(vec![v6_a, v6_b, v4_a]),
                vec![v6_a, v4_a, v6_b]
            );
        }

        /// TR-9 regression: on IPv6-disabled Linux hosts where binding `[::]:0`
        /// fails with `EAFNOSUPPORT`, endpoint creation must fall back to
        /// `0.0.0.0:0` and bind a working IPv4 QUIC endpoint.
        #[tokio::test]
        async fn client_endpoint_falls_back_to_ipv4_when_ipv6_bind_fails() {
            let mut attempted = Vec::new();
            let endpoint = bind_client_endpoint_with(|addr| {
                attempted.push(addr);
                if addr.is_ipv6() {
                    Err(std::io::Error::from_raw_os_error(libc::EAFNOSUPPORT))
                } else {
                    quinn::Endpoint::client(addr)
                }
            })
            .expect("IPv4 fallback must bind when IPv6 returns EAFNOSUPPORT");

            assert_eq!(
                attempted,
                vec![
                    std::net::SocketAddr::from((std::net::Ipv6Addr::UNSPECIFIED, 0)),
                    std::net::SocketAddr::from((std::net::Ipv4Addr::UNSPECIFIED, 0)),
                ]
            );
            assert!(endpoint.local_addr().unwrap().is_ipv4());
        }

        fn spawn_local_quic_server(
            pki: &crate::network::pq_tls::test_pki::Pki,
        ) -> (std::net::SocketAddr, tokio::task::JoinHandle<()>) {
            use rustls::crypto::aws_lc_rs::kx_group::X25519MLKEM768;
            let tls = crate::network::pq_tls::test_pki::server_config(
                pki,
                vec![X25519MLKEM768],
                &[b"h3"],
            );
            let quic_tls = quinn::crypto::rustls::QuicServerConfig::try_from(tls).unwrap();
            let server = quinn::Endpoint::server(
                quinn::ServerConfig::with_crypto(Arc::new(quic_tls)),
                "127.0.0.1:0".parse().unwrap(),
            )
            .unwrap();
            let addr = server.local_addr().unwrap();
            let handle = tokio::spawn(async move {
                while let Some(incoming) = server.accept().await {
                    tokio::spawn(async move {
                        let _ = incoming.await;
                    });
                }
            });
            (addr, handle)
        }

        /// TR-9 regression: an IPv4-only endpoint probing a dual-stack target
        /// (`[::1]` + `127.0.0.1`) must continue past the IPv6 address failure
        /// and succeed on IPv4 instead of stopping after `.next()`.
        #[tokio::test]
        async fn probe_quic_falls_back_from_ipv6_to_ipv4_on_ipv4_only_endpoint() {
            let pki = crate::network::pq_tls::test_pki::for_domain("localhost");
            let (v4_addr, server) = spawn_local_quic_server(&pki);

            let tls = crate::network::pq_tls::client_config(
                crate::network::pq_tls::roots_from_pem(&pki.ca_pem).unwrap(),
            );
            let mut v4_endpoint = quinn::Endpoint::client(std::net::SocketAddr::from((
                std::net::Ipv4Addr::UNSPECIFIED,
                0,
            )))
            .unwrap();
            v4_endpoint.set_default_client_config(quic_client_config(tls).unwrap());

            let dead_v6: std::net::SocketAddr = format!("[::1]:{}", v4_addr.port()).parse().unwrap();
            tokio::time::timeout(
                Duration::from_secs(3),
                probe_quic_addresses(vec![dead_v6, v4_addr], "localhost", v4_endpoint, PROBE_STAGGER),
            )
            .await
            .expect("probe must not time out")
            .expect("probe must fall back past unreachable IPv6 to working IPv4");

            server.abort();
            let _ = server.await;
        }

        /// TR-9 regression: when the first resolved address silently drops UDP
        /// packets (blackholed AAAA on a broken IPv6 path), the probe must
        /// stagger onto the next address and succeed within the probe timeout.
        #[tokio::test]
        async fn probe_quic_falls_back_past_blackholed_address_to_working_address() {
            let pki = crate::network::pq_tls::test_pki::for_domain("localhost");
            let (working_addr, server) = spawn_local_quic_server(&pki);
            let blackhole = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
            let blackhole_addr = blackhole.local_addr().unwrap();

            let tls = crate::network::pq_tls::client_config(
                crate::network::pq_tls::roots_from_pem(&pki.ca_pem).unwrap(),
            );
            let endpoint = client_endpoint(tls).unwrap();

            tokio::time::timeout(
                Duration::from_secs(3),
                probe_quic_addresses(
                    vec![blackhole_addr, working_addr],
                    "localhost",
                    endpoint,
                    Duration::from_millis(50),
                ),
            )
            .await
            .expect("probe must fall back past blackholed address within timeout")
            .expect("working address must succeed after stagger");

            server.abort();
            let _ = server.await;
        }
    }

    /// Bind a local QUIC client endpoint trusting only the pinned chatter CA.
    pub(crate) fn new_client_endpoint() -> Result<quinn::Endpoint, BoxError> {
        client_endpoint(crate::network::pq_tls::pinned_client_config()?)
    }

    pub(crate) fn client_endpoint(
        tls_config: rustls::ClientConfig,
    ) -> Result<quinn::Endpoint, BoxError> {
        let client_config = quic_client_config(tls_config)?;
        let mut endpoint = bind_client_endpoint_with(quinn::Endpoint::client)?;
        endpoint.set_default_client_config(client_config);
        Ok(endpoint)
    }

    /// Build a QUIC transport for `uri` reusing a caller-owned shared
    /// [`quinn::Endpoint`], so channels in the same transport class multiplex
    /// over one UDP socket + endpoint driver instead of binding a fresh socket
    /// per channel. `on_connect_failure` runs when a connection attempt fails.
    pub(crate) fn build_quic_with_endpoint(
        uri: http::Uri,
        endpoint: quinn::Endpoint,
        on_connect_failure: impl Fn() + Send + Sync + 'static,
    ) -> Result<super::GrpcTransport, BoxError> {
        let uri = quic_uri(uri)?;
        let host = quic_server_name(&uri)?.to_string();
        transport_over(TrackedConnector::new(
            uri,
            host,
            endpoint,
            Arc::new(on_connect_failure),
        ))
    }

    pub(super) fn transport_over(
        connector: TrackedConnector,
    ) -> Result<super::GrpcTransport, BoxError> {
        let uri = connector.uri.clone();
        Ok(super::RecordingTransport {
            inner: super::Connection::Fixed(RawTransport::Quic(tonic_h3::H3Channel::new(
                connector, uri, None,
            ))),
            record: crate::network::connection::set_server_status as fn(super::ServerStatus),
            route: super::Route::H3,
            failure_scope: super::FailureScope::Unrestricted,
            generation: None,
        })
    }

    /// Probe whether `uri` is reachable over QUIC/HTTP3 using an existing
    /// shared [`quinn::Endpoint`]: resolves all addresses, iterates across
    /// address families with Happy-Eyeballs staggering so an unreachable AAAA
    /// record does not block an IPv4 fallback, performs a real handshake, then
    /// explicitly closes the probe connection so it does not linger on the
    /// shared endpoint.
    pub(crate) async fn probe_quic_with_endpoint(
        uri: &http::Uri,
        endpoint: quinn::Endpoint,
    ) -> Result<(), BoxError> {
        let host = quic_server_name(uri)?.to_string();
        let addrs = resolve_all(uri).await?;
        probe_quic_addresses(addrs, &host, endpoint, PROBE_STAGGER).await
    }

    async fn probe_quic_addresses(
        addrs: Vec<std::net::SocketAddr>,
        host: &str,
        endpoint: quinn::Endpoint,
        stagger: Duration,
    ) -> Result<(), BoxError> {
        use futures::stream::{FuturesUnordered, StreamExt};

        let mut remaining = interleave_address_families(addrs).into_iter();
        let mut in_flight: FuturesUnordered<_> = FuturesUnordered::new();
        let mut last_error: Option<BoxError> = None;

        let start_next = |remaining: &mut std::vec::IntoIter<std::net::SocketAddr>,
                          in_flight: &mut FuturesUnordered<_>,
                          last_error: &mut Option<BoxError>|
         -> bool {
            for addr in remaining.by_ref() {
                match endpoint.connect(addr, host) {
                    Ok(connecting) => {
                        in_flight.push(async move { connecting.await.map_err(BoxError::from) });
                        return true;
                    }
                    Err(err) => {
                        *last_error = Some(err.into());
                    }
                }
            }
            false
        };

        start_next(&mut remaining, &mut in_flight, &mut last_error);

        loop {
            if in_flight.is_empty()
                && !start_next(&mut remaining, &mut in_flight, &mut last_error)
            {
                return Err(last_error
                    .unwrap_or_else(|| BoxError::from("no addresses resolved for QUIC probe")));
            }
            let has_more = remaining.len() > 0;
            let next_outcome = if has_more {
                tokio::select! {
                    outcome = in_flight.next() => Some(outcome),
                    () = tokio::time::sleep(stagger) => None,
                }
            } else {
                Some(in_flight.next().await)
            };

            match next_outcome {
                Some(Some(Ok(conn))) => {
                    conn.close(0u32.into(), b"probe");
                    return Ok(());
                }
                Some(Some(Err(err))) => {
                    last_error = Some(err);
                    start_next(&mut remaining, &mut in_flight, &mut last_error);
                }
                Some(None) => {}
                None => {
                    start_next(&mut remaining, &mut in_flight, &mut last_error);
                }
            }
        }
    }
}

#[cfg(test)]
pub(crate) mod outcome_tests {
    use super::*;

    #[tokio::test]
    async fn private_channel_rejects_identified_requests_before_selecting_a_connection() {
        let transport = GrpcTransport::private_channel(
            || panic!("an identified request reached the route selector"),
            CancellationToken::new(),
        );
        for (endpoint, header) in [
            ("/chat.v1.ChannelService/GetChannelMembers", None),
            ("/chat.v1.GifService/SearchPrivateGifs", None),
            (
                "/chat.v1.MessageService/SendGroupMessage",
                Some("authorization"),
            ),
            (
                "/chat.v1.FileService/GetPrivateAttachmentDownloadUrl",
                Some("x-client-device-id"),
            ),
        ] {
            let mut request = Request::builder().uri(endpoint);
            if let Some(header) = header {
                request = request.header(header, "fixture");
            }
            let result =
                tower::ServiceExt::oneshot(transport.clone(), request.body(Body::empty()).unwrap())
                    .await;
            let error = result.unwrap_err().downcast::<tonic::Status>().unwrap();
            assert_eq!(error.code(), tonic::Code::PermissionDenied);
        }
    }

    #[tokio::test]
    async fn auditclient2_transport_generation_cancels_body_and_refuses_handle() {
        use http_body::Body as _;
        use tower::Service as _;

        let generation = CancellationToken::new();
        let mut handle = GrpcTransport::from(
            tonic::transport::Endpoint::from_static("http://127.0.0.1:1").connect_lazy(),
        )
        .in_generation(generation.clone());
        let frames = Frames(VecDeque::from([Ok(Frame::data(
            bytes::Bytes::from_static(b"old"),
        ))]));
        let mut body = fence_body(Body::new(frames), Some(generation.clone()));
        generation.cancel();

        assert!(!handle.is_current());
        let ready = std::future::poll_fn(|cx| handle.poll_ready(cx)).await;
        assert!(ready.is_ok());
        let err = handle.call(Request::new(Body::empty())).await.unwrap_err();
        assert!(err.to_string().contains("transport changed"));
        let mut kt = KeyTransparencyServiceClient::new(handle);
        let status = kt.search(KtSearchRequest::default()).await.unwrap_err();
        assert!(matches!(
            crate::error::NetworkError::from_status(&status),
            crate::error::NetworkError::TransportChanged
        ));
        let frame = std::future::poll_fn(|cx| Pin::new(&mut body).poll_frame(cx)).await;
        let status = frame.unwrap().unwrap_err();
        assert!(matches!(
            crate::error::NetworkError::from_status(&status),
            crate::error::NetworkError::TransportChanged
        ));
    }

    use crate::network::grpc::interceptors::AuthInterceptor;
    use chatter_proto::chat_v1::{
        GetDeviceMessagesRequest, KtSearchRequest,
        key_transparency_service_client::KeyTransparencyServiceClient,
        message_service_client::MessageServiceClient,
    };
    use http_body::Frame;
    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex};

    struct Frames(VecDeque<Result<Frame<bytes::Bytes>, tonic::Status>>);
    impl http_body::Body for Frames {
        type Data = bytes::Bytes;
        type Error = tonic::Status;
        fn poll_frame(
            mut self: Pin<&mut Self>,
            _: &mut Context<'_>,
        ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
            Poll::Ready(self.0.pop_front())
        }
    }

    #[derive(Clone)]
    struct Reply {
        code: Option<tonic::Code>,
        transport_failure: bool,
        body_failure: bool,
    }
    impl tower::Service<Request<Body>> for Reply {
        type Response = Response<Body>;
        type Error = BoxError;
        type Future = std::future::Ready<Result<Self::Response, BoxError>>;
        fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<Result<(), BoxError>> {
            Poll::Ready(Ok(()))
        }
        fn call(&mut self, req: Request<Body>) -> Self::Future {
            assert!(req.uri().path().ends_with("/GetDeviceMessages"));
            if self.transport_failure {
                return std::future::ready(Err(std::io::Error::from(
                    std::io::ErrorKind::ConnectionReset,
                )
                .into()));
            }
            let mut frames = VecDeque::new();
            if self.body_failure {
                frames.push_back(Err(tonic::Status::unavailable("response stream reset")));
            } else if self.code.is_none() {
                // Empty protobuf GetDeviceMessagesResponse with a gRPC frame.
                frames.push_back(Ok(Frame::data(bytes::Bytes::from_static(&[0, 0, 0, 0, 0]))));
            }
            let mut trailers = http::HeaderMap::new();
            trailers.insert(
                "grpc-status",
                http::HeaderValue::from_str(
                    &(self.code.unwrap_or(tonic::Code::Ok) as i32).to_string(),
                )
                .unwrap(),
            );
            frames.push_back(Ok(Frame::trailers(trailers)));
            std::future::ready(Ok(Response::builder()
                .header("content-type", "application/grpc")
                .body(Body::new(Frames(frames)))
                .unwrap()))
        }
    }

    // Runs the generated inbox RPC with the same interceptor/recording boundary
    // used by MessageClient, without dialing or starting a server/Tor service.
    async fn inbox(
        reply: Reply,
    ) -> (
        Result<tonic::Response<chatter_proto::chat_v1::GetDeviceMessagesResponse>, tonic::Status>,
        Vec<ServerStatus>,
    ) {
        let evidence = Arc::new(Mutex::new(vec![ServerStatus::Unreachable]));
        let captured = evidence.clone();
        let transport = RecordingTransport {
            inner: Connection::Fixed(reply),
            route: Route::H2,
            failure_scope: FailureScope::Unrestricted,
            generation: None,
            record: move |status| captured.lock().unwrap().push(status),
        };
        let mut client = MessageServiceClient::with_interceptor(transport, AuthInterceptor::new());
        let result = client
            .get_device_messages(GetDeviceMessagesRequest {
                after_id: 0,
                limit: 1,
            })
            .await;
        let observed = evidence.lock().unwrap().clone();
        (result, observed)
    }

    #[cfg(feature = "onion")]
    #[tokio::test]
    async fn transport_route_outage_failure_uses_current_pool_mode() {
        use super::super::client_pool::TransportMode;

        let mode = Arc::new(parking_lot::RwLock::new(TransportMode::Direct));
        for (route, route_mode) in [
            (Route::H2, TransportMode::Direct),
            #[cfg(feature = "quic")]
            (Route::H3, TransportMode::Direct),
            (Route::Tor, TransportMode::Onion),
        ] {
            let scope = FailureScope::Pool {
                current_mode: mode.clone(),
                route_mode,
            };
            for active_mode in [TransportMode::Direct, TransportMode::Onion] {
                // Reuse the scope across switches, as cached clients and response
                // bodies hold onto clones after borrowing their channel.
                *mode.write() = active_mode;
                for transport_failure in [true, false] {
                    let observed = Arc::new(Mutex::new(Vec::new()));
                    let captured = observed.clone();
                    let transport = RecordingTransport {
                        inner: Connection::Fixed(Reply {
                            code: None,
                            transport_failure,
                            body_failure: !transport_failure,
                        }),
                        record: move |status| captured.lock().unwrap().push(status),
                        route,
                        failure_scope: scope.clone(),
                        generation: None,
                    };
                    let mut client = MessageServiceClient::new(transport);
                    assert!(
                        client
                            .get_device_messages(GetDeviceMessagesRequest {
                                after_id: 0,
                                limit: 1
                            })
                            .await
                            .is_err()
                    );
                    let saw_unreachable = observed
                        .lock()
                        .unwrap()
                        .contains(&ServerStatus::Unreachable);
                    assert_eq!(saw_unreachable, active_mode == route_mode);
                }
            }
        }
    }

    /// Controlled peer used by authority regressions: generated production RPC,
    /// interceptor and recording service, with only the wire reply substituted.
    pub(crate) async fn authoritative_inbox(
        code: Option<tonic::Code>,
        transport_failure: bool,
    ) -> Result<(), tonic::Status> {
        let transport = RecordingTransport {
            inner: Connection::Fixed(Reply {
                code,
                transport_failure,
                body_failure: false,
            }),
            route: Route::H2,
            failure_scope: FailureScope::Unrestricted,
            generation: None,
            record: set_server_status as fn(ServerStatus),
        };
        let mut client = MessageServiceClient::with_interceptor(transport, AuthInterceptor::new());
        client
            .get_device_messages(GetDeviceMessagesRequest {
                after_id: 0,
                limit: 1,
            })
            .await
            .map(|_| ())
    }

    #[tokio::test]
    async fn direct_pool_factories_install_the_production_recorder_without_dialing() {
        let pool = crate::network::grpc::GrpcClientPool::new("https://127.0.0.1:9").unwrap();
        for channel in [pool.channel(), pool.unidentified_channel()] {
            assert!(std::ptr::fn_addr_eq(
                channel.record,
                set_server_status as fn(ServerStatus)
            ));
        }
    }

    #[cfg(feature = "onion")]
    #[tokio::test]
    async fn onion_and_isolated_anonymous_factories_install_the_same_recorder_without_dialing() {
        let pool = crate::network::grpc::GrpcClientPool::new("https://127.0.0.1:9").unwrap();
        pool.set_onion_address(Some(format!("http://{}.onion:443", "a".repeat(56))));
        pool.set_transport_mode(crate::network::grpc::client_pool::TransportMode::Onion)
            .unwrap();
        for channel in [pool.channel(), pool.unidentified_channel()] {
            assert!(std::ptr::fn_addr_eq(
                channel.record,
                set_server_status as fn(ServerStatus)
            ));
        }
    }

    #[tokio::test]
    async fn actual_inbox_boundary_success_heals_stale_outage() {
        let (result, observed) = inbox(Reply {
            code: None,
            transport_failure: false,
            body_failure: false,
        })
        .await;
        assert!(result.is_ok());
        assert_eq!(observed.last(), Some(&ServerStatus::Reachable));
    }

    #[tokio::test]
    async fn actual_inbox_boundary_application_status_proves_contact() {
        for code in [
            tonic::Code::Unauthenticated,
            tonic::Code::PermissionDenied,
            tonic::Code::NotFound,
            tonic::Code::Unavailable,
            tonic::Code::DeadlineExceeded,
        ] {
            let (result, observed) = inbox(Reply {
                code: Some(code),
                transport_failure: false,
                body_failure: false,
            })
            .await;
            assert_eq!(result.unwrap_err().code(), code);
            assert_eq!(observed.last(), Some(&ServerStatus::Reachable));
            assert!(!observed[1..].contains(&ServerStatus::Unreachable));
        }
    }

    #[tokio::test]
    async fn actual_inbox_boundary_transport_and_body_failure_report_outage() {
        for (transport_failure, body_failure) in [(true, false), (false, true)] {
            let (result, observed) = inbox(Reply {
                code: None,
                transport_failure,
                body_failure,
            })
            .await;
            assert!(result.is_err());
            assert_eq!(observed.last(), Some(&ServerStatus::Unreachable));
        }
    }

    #[tokio::test]
    async fn local_interceptor_rejection_does_not_claim_server_contact() {
        let evidence = Arc::new(Mutex::new(Vec::new()));
        let captured = evidence.clone();
        let transport = RecordingTransport {
            inner: Connection::Fixed(Reply {
                code: None,
                transport_failure: false,
                body_failure: false,
            }),
            route: Route::H2,
            failure_scope: FailureScope::Unrestricted,
            generation: None,
            record: move |status| captured.lock().unwrap().push(status),
        };
        let mut client =
            MessageServiceClient::with_interceptor(transport, |_: tonic::Request<()>| {
                Err(tonic::Status::unauthenticated("local rejection"))
            });
        let result = client
            .get_device_messages(GetDeviceMessagesRequest {
                after_id: 0,
                limit: 1,
            })
            .await;
        assert_eq!(result.unwrap_err().code(), tonic::Code::Unauthenticated);
        assert!(evidence.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn readiness_failure_reports_outage_without_a_call() {
        struct NotReady;
        impl tower::Service<Request<Body>> for NotReady {
            type Response = Response<Body>;
            type Error = BoxError;
            type Future = std::future::Ready<Result<Self::Response, BoxError>>;
            fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<Result<(), BoxError>> {
                Poll::Ready(Err(
                    std::io::Error::from(std::io::ErrorKind::NotConnected).into()
                ))
            }
            fn call(&mut self, _: Request<Body>) -> Self::Future {
                panic!("must not call an unready transport")
            }
        }
        let evidence = Arc::new(Mutex::new(Vec::new()));
        let captured = evidence.clone();
        let mut transport = RecordingTransport {
            inner: Connection::Fixed(NotReady),
            route: Route::H2,
            failure_scope: FailureScope::Unrestricted,
            generation: None,
            record: move |status| captured.lock().unwrap().push(status),
        };
        let result =
            futures::future::poll_fn(|cx| tower::Service::poll_ready(&mut transport, cx)).await;
        assert!(result.is_err());
        assert_eq!(*evidence.lock().unwrap(), vec![ServerStatus::Unreachable]);
    }
}
