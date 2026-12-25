use super::*;

impl GrpcClientPool {
    /// Disconnect from the server.
    ///
    /// Drops every cached channel. Safe to call multiple times.
    pub fn disconnect(&self) {
        tracing::event!(target: "network_transport::channels_disconnected", tracing::Level::INFO, {});
        *self.channel.write() = None;
        *self.unidentified_channel.write() = None;
        self.private_channels.lock().clear();
        *self.secret_channel.write() = None;
        #[cfg(feature = "onion")]
        {
            *self.unidentified_health.write() = None;
            *self.secret_health.write() = None;
        }
    }

    /// Demote a cached `Working` QUIC verdict to `Failed` after a real RPC
    /// over it has actually failed.
    ///
    /// `dial()` never re-probes once QUIC is cached `Working` — see the
    /// comment there — which means nothing ever demoted it either: probe
    /// succeeds on a network where UDP works, phone roams to one that
    /// blocks it, every subsequent RPC fails, and `dial()` keeps handing
    /// out a QUIC channel forever (`build_quic()` is pure local
    /// construction, no I/O, so it never itself errors). A transport
    /// failure on the channel actually in use is proof enough to stop
    /// trying QUIC until the network changes or the app returns to the
    /// screen ([`Self::reprobe_quic`]) — deliberately `Failed`, not
    /// `Untried`: `Untried` would re-probe on every
    /// reconnect and reintroduce the handshake-storm shape 96a77c45
    /// already fixed once. Only demotes from `Working`; leaves `Untried`
    /// (never got a chance yet) and `Failed` (already terminal) alone.
    #[cfg(feature = "quic")]
    pub(super) fn note_transport_error(&self) {
        Self::demote_quic(&self.quic_probe);
    }

    #[cfg(feature = "quic")]
    fn demote_quic(probe: &RwLock<QuicProbeState>) {
        let mut probe = probe.write();
        if *probe == QuicProbeState::Working {
            tracing::info!("QUIC failed in use — using TCP until the next probe");
            *probe = QuicProbeState::Failed;
            tracing::event!(target: "network_transport::quic_demoted", tracing::Level::INFO, {});
        }
    }
    #[cfg(not(feature = "quic"))]
    pub(super) fn note_transport_error(&self) {}

    /// Whether QUIC works is a fact about the network, so a new default network
    /// gets a new probe. Live connections stay: QUIC migrates to the new
    /// address by itself where the path allows it.
    pub(crate) fn reprobe_quic(&self) {
        #[cfg(feature = "quic")]
        {
            // `swap_endpoint` holds this lock while it changes the route.
            let _route = self.channel.read();
            let uri = self.direct_url.read().parse::<http::Uri>().ok();
            let Some(uri) = uri.filter(|uri| {
                uri.scheme_str() == Some("https") && self.transport_mode() == TransportMode::Direct
            }) else {
                return;
            };
            self.reset_quic_probe();
            *self.quic_probe.write() = QuicProbeState::Probing;
            let generation = self
                .quic_probe_generation
                .load(std::sync::atomic::Ordering::Acquire);
            self.spawn_quic_probe(uri, generation);
        }
    }

    /// Doze blocks an app's network without a default-network change, so a
    /// QUIC failure from that time says nothing once the app is back on screen.
    pub(crate) fn reprobe_failed_quic(&self) {
        #[cfg(feature = "quic")]
        if *self.quic_probe.read() == QuicProbeState::Failed {
            self.reprobe_quic();
        }
    }

    #[cfg(feature = "quic")]
    pub(super) fn reset_quic_probe(&self) {
        let mut probe = self.quic_probe.write();
        self.quic_probe_generation
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        if let Some(task) = self.quic_probe_task.lock().take() {
            task.abort();
        }
        *probe = QuicProbeState::Untried;
    }

    /// Keep a newly created pool on TCP for transport comparisons.
    #[cfg(all(feature = "quic", feature = "testing"))]
    #[doc(hidden)]
    pub fn disable_quic_for_testing(&self) {
        *self.quic_probe.write() = QuicProbeState::Failed;
    }

    #[cfg(all(test, feature = "quic"))]
    pub(crate) fn set_quic_probe_state_for_test(&self, state: QuicProbeState) {
        *self.quic_probe.write() = state;
    }

    #[cfg(all(test, feature = "quic"))]
    pub(crate) fn set_quic_endpoint_for_test(&self, endpoint: quinn::Endpoint) {
        *self.quic_endpoint.lock() = Some(endpoint);
    }

    /// Lazily bind and reuse one shared [`quinn::Endpoint`] for a transport class
    /// (authenticated clearnet vs anonymous/private routes).
    #[cfg(feature = "quic")]
    pub(super) fn shared_quic_endpoint(
        slot: &parking_lot::Mutex<Option<quinn::Endpoint>>,
    ) -> Result<quinn::Endpoint, super::super::transport::BoxError> {
        let mut guard = slot.lock();
        if let Some(ep) = guard.as_ref() {
            return Ok(ep.clone());
        }
        let ep = super::super::transport::new_client_endpoint()?;
        *guard = Some(ep.clone());
        Ok(ep)
    }

    /// A failed connection attempt sent no request, so it is safe to move to
    /// TCP at once. Without this, streams (which reconnect outside
    /// `call_with_retry`) would retry QUIC forever on a network that blocks UDP.
    #[cfg(feature = "quic")]
    fn build_quic(
        &self,
        uri: http::Uri,
        slot: &parking_lot::Mutex<Option<quinn::Endpoint>>,
    ) -> Result<GrpcTransport, super::super::transport::BoxError> {
        let endpoint = Self::shared_quic_endpoint(slot)?;
        let probe = self.quic_probe.clone();
        super::super::transport::build_quic_with_endpoint(uri, endpoint, move || {
            Self::demote_quic(&probe);
        })
    }

    #[cfg(feature = "quic")]
    pub(super) fn build_direct_quic(
        &self,
        uri: http::Uri,
    ) -> Result<GrpcTransport, super::super::transport::BoxError> {
        self.build_quic(uri, &self.quic_endpoint)
    }

    #[cfg(feature = "quic")]
    pub(super) fn build_unidentified_quic(
        &self,
        uri: http::Uri,
    ) -> Result<GrpcTransport, super::super::transport::BoxError> {
        self.build_quic(uri, &self.unidentified_quic_endpoint)
    }

    /// Check if currently connected.
    pub fn is_connected(&self) -> bool {
        self.channel.read().is_some()
    }

    /// Get the shared channel for creating service clients.
    ///
    /// If the pool has not been connected yet (or a previous `connect()` failed),
    /// a **lazy channel** is created automatically. The lazy channel defers the
    /// real TCP handshake to the first gRPC call, so callers get a proper
    /// transport error instead of a panic when the server is unreachable.
    pub fn channel(&self) -> GrpcTransport {
        // Fast path: already connected.
        if let Some(ch) = self.channel.read().clone() {
            if !self.quic_route_changed(&ch) {
                return ch;
            }
        }

        // Slow path: create a lazy channel so callers never panic.
        let mut guard = self.channel.write();
        // Double-check after acquiring write lock.
        if let Some(ch) = guard.clone() {
            if !self.quic_route_changed(&ch) {
                return ch;
            }
        }
        let endpoint = self.endpoint.read().clone();

        // A prior dial() already proved QUIC reachable — build a lazy QUIC
        // channel (no I/O until the first RPC, same cost profile as
        // connect_lazy()) instead of re-probing synchronously, which this
        // path must never do: callers rely on channel() never blocking.
        #[cfg(feature = "quic")]
        {
            if *self.transport_mode.read() == TransportMode::Direct {
                let mut state = self.quic_probe.write();
                let uri = self.direct_url.read().parse::<http::Uri>().ok();
                if let Some(uri) = uri.filter(|uri| uri.scheme_str() == Some("https")) {
                    if *state == QuicProbeState::Untried
                        && tokio::runtime::Handle::try_current().is_ok()
                    {
                        *state = QuicProbeState::Probing;
                        let generation = self
                            .quic_probe_generation
                            .load(std::sync::atomic::Ordering::Acquire);
                        self.spawn_quic_probe(uri, generation);
                    }
                }
            }
            let quic_ready = *self.transport_mode.read() == TransportMode::Direct
                && *self.quic_probe.read() == QuicProbeState::Working;
            if quic_ready {
                let server_url = self.direct_url.read().clone();
                if let Ok(uri) = server_url.parse::<http::Uri>() {
                    match self.build_direct_quic(uri) {
                        Ok(channel) => {
                            let channel = channel
                                .for_pool(self.transport_mode.clone(), TransportMode::Direct);
                            let channel =
                                channel.in_generation(self.transport_token.read().clone());
                            tracing::event!(target: "network_transport::quic_promoted", tracing::Level::INFO, {});
                            *guard = Some(channel.clone());
                            return channel;
                        }
                        Err(e) => {
                            tracing::warn!(error = %e, "lazy QUIC channel build failed — falling back to TCP");
                            // Retry local construction only after the route is reset,
                            // rather than rebuilding on every RPC after a bind failure.
                            *self.quic_probe.write() = QuicProbeState::Failed;
                            if let Some(channel) = guard.clone() {
                                return channel;
                            }
                        }
                    }
                }
            }
        }

        #[cfg(feature = "onion")]
        let channel: GrpcTransport = if *self.transport_mode.read() == TransportMode::Onion {
            GrpcTransport::from_onion(
                endpoint.connect_with_connector_lazy(self.onion_connector()),
                self.transport_mode.clone(),
            )
        } else {
            GrpcTransport::from(
                endpoint
                    .connect_with_connector_lazy(crate::network::pq_tls::grpc_connector(&endpoint)),
            )
            .for_pool(self.transport_mode.clone(), TransportMode::Direct)
        };
        #[cfg(not(feature = "onion"))]
        let channel: GrpcTransport = endpoint
            .connect_with_connector_lazy(crate::network::pq_tls::grpc_connector(&endpoint))
            .into();
        let channel = channel.in_generation(self.transport_token.read().clone());
        tracing::warn!(
            "GrpcClientPool: no active connection — created lazy channel (RPCs will attempt on-demand connect)"
        );
        *guard = Some(channel.clone());
        channel
    }

    /// A late successful probe upgrades future calls, rather than remaining
    /// HTTP/2 until a disconnect, and a failed QUIC route moves them back to
    /// HTTP/2. Existing streams keep their own channel.
    fn quic_route_changed(&self, channel: &GrpcTransport) -> bool {
        #[cfg(feature = "quic")]
        {
            let outdated = if channel.is_http3() {
                QuicProbeState::Failed
            } else {
                QuicProbeState::Working
            };
            *self.transport_mode.read() == TransportMode::Direct
                && *self.quic_probe.read() == outdated
        }
        #[cfg(not(feature = "quic"))]
        {
            let _ = channel;
            false
        }
    }

    /// Try to get the channel, returning None if not connected.
    pub fn try_channel(&self) -> Option<GrpcTransport> {
        self.channel.read().clone()
    }

    /// Get the authentication interceptor for setting credentials.
    ///
    /// Use this to configure authentication before making requests:
    ///
    /// ```ignore
    /// pool.auth().set_bearer("my-token".to_string());
    /// // or
    /// pool.auth().set_basic("user.1".to_string(), "password".to_string());
    /// ```
    pub fn auth(&self) -> &AuthInterceptor {
        &self.auth
    }

    /// Get a clone of the auth interceptor for use with service clients.
    ///
    /// Service clients need their own interceptor instance.
    pub fn auth_clone(&self) -> AuthInterceptor {
        self.auth.clone()
    }

    /// Get the configured server URL.
    pub fn server_url(&self) -> String {
        self.endpoint
            .read()
            .uri()
            .host()
            .unwrap_or("unknown")
            .to_string()
    }

    /// Get the full endpoint URL string.
    ///
    /// Returns the complete URL including scheme and port.
    pub fn endpoint(&self) -> String {
        self.endpoint.read().uri().to_string()
    }

    /// The configured HTTPS origin, even while the RPC endpoint is an onion.
    /// Update HTTP travels to this hostname through Tor with the pinned CA.
    pub fn update_origin(&self) -> String {
        self.direct_url.read().clone()
    }
}
