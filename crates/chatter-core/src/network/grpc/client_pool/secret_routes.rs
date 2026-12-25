use super::*;

impl GrpcClientPool {
    /// Storage transfers for secret chats share the secret channel's isolation group.
    #[cfg(feature = "onion")]
    pub async fn secret_storage_tor(
        &self,
    ) -> Result<super::super::onion_transport::SharedTorClient, NetworkError> {
        if !self.secret_route_available() {
            return Err(NetworkError::SecretChatNeedsTor(
                "no server .onion address is pinned",
            ));
        }
        let base = super::super::onion_transport::shared_bootstrap(&self.onion_tor)
            .await
            .map_err(|e| NetworkError::ConnectionFailed(e.to_string()))?;
        self.secret_onion_tor
            .get_or_init(|| async { base.isolated_client() })
            .await;
        Ok(self.secret_onion_tor.clone())
    }

    /// Isolated onion connector for the secret-chat channel (its own circuit).
    #[cfg(feature = "onion")]
    pub(super) fn secret_onion_connector(&self) -> super::super::onion_transport::OnionConnector {
        super::super::onion_transport::OnionConnector::new_isolated(
            self.onion_tor.clone(),
            self.secret_onion_tor.clone(),
            self.direct_url.clone(),
        )
    }

    /// The channel for secret chats (anonymous DMs and anonymous groups).
    ///
    /// Secret chats are device-bound and ALL their traffic goes over Tor, so
    /// this is always a lazy channel over an isolated Tor circuit to the pinned
    /// `.onion`, whatever [`Self::transport_mode`] is. It fails closed: without
    /// the `onion` feature, or with no `.onion` pinned, it returns
    /// [`NetworkError::SecretChatNeedsTor`] and never falls back to the direct
    /// transport. Cached until [`Self::disconnect`] or a new onion address.
    pub fn secret_channel(&self) -> Result<GrpcTransport, NetworkError> {
        if let Some(ch) = self
            .secret_channel
            .read()
            .clone()
            .filter(GrpcTransport::is_current)
        {
            return Ok(ch);
        }
        #[cfg(feature = "onion")]
        let mut guard = self.secret_channel.write();
        #[cfg(not(feature = "onion"))]
        let guard = self.secret_channel.write();
        if let Some(ch) = guard.clone().filter(GrpcTransport::is_current) {
            return Ok(ch);
        }
        #[cfg(feature = "onion")]
        let token = self.secret_token.read().clone();
        let onion = self
            .onion_addr
            .read()
            .clone()
            .ok_or(NetworkError::SecretChatNeedsTor(
                "no server .onion address is pinned",
            ))?;
        #[cfg(feature = "onion")]
        {
            self.validate_onion_tls()?;
            let endpoint = Self::create_endpoint(&onion, self.timeout)?;
            let ch = GrpcTransport::from_onion(
                endpoint.connect_with_connector_lazy(self.secret_onion_connector()),
                self.transport_mode.clone(),
            )
            .in_generation(token);
            *guard = Some(ch.clone());
            Ok(ch)
        }
        #[cfg(not(feature = "onion"))]
        {
            let _ = onion;
            drop(guard);
            Err(NetworkError::SecretChatNeedsTor("this build has none"))
        }
    }

    /// Establish the isolated secret-chat h2 connection before its first RPC.
    /// The cached channel retains the connection and its idle keepalives.
    #[cfg(feature = "onion")]
    pub async fn preconnect_secret(&self) -> Result<(), NetworkError> {
        let token = self.secret_token.read().clone();
        let generation = self
            .transport_gen
            .load(std::sync::atomic::Ordering::Acquire);
        let onion = self
            .onion_addr
            .read()
            .clone()
            .ok_or(NetworkError::SecretChatNeedsTor(
                "no server .onion address is pinned",
            ))?;
        self.validate_onion_tls()?;
        let endpoint = Self::create_endpoint(&onion, self.timeout)?;
        let channel = tokio::select! {
            biased;
            _ = token.cancelled() => {
                return Err(NetworkError::TransportChanged);
            }
            res = endpoint.connect_with_connector(self.secret_onion_connector()) => {
                res.map_err(|e| NetworkError::ConnectionFailed(format!("secret onion preconnect: {e}")))?
            }
        };
        let channel = GrpcTransport::from_onion(channel, self.transport_mode.clone())
            .in_generation(token.clone());
        // A completed h2 handshake does not prove the server can answer an
        // RPC after doze. Probe through this same isolated channel before it
        // becomes the cached secret route; the response is never persisted.
        let mut probe = super::super::AnonymousMailboxClient::new(channel.clone());
        tokio::time::timeout(
            Duration::from_secs(15),
            probe.get_blind_signature_public_key(),
        )
        .await
        .map_err(|_| NetworkError::Timeout)??;
        let mut guard = self.secret_channel.write();
        if !token.is_cancelled()
            && self.onion_addr.read().as_deref() == Some(onion.as_str())
            && self
                .transport_gen
                .load(std::sync::atomic::Ordering::Acquire)
                == generation
        {
            *guard = Some(channel);
            *self.secret_health.write() = Some(Instant::now());
        }
        Ok(())
    }

    /// Invalidate h2 connections after resume or a default-network change.
    /// Cancelling the generation tokens fences retained handles and open
    /// streams so they fail fast with `TransportChanged` instead of hanging on
    /// dead Tor circuits, and the generation counter prevents an in-flight
    /// preconnect from publishing a connection from the previous network.
    #[cfg(feature = "onion")]
    pub fn invalidate_onion_connections(&self) {
        let mut channel = self.channel.write();
        self.transport_gen
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        {
            let mut secret = self.secret_channel.write();
            let mut secret_token = self.secret_token.write();
            secret_token.cancel();
            *secret_token = tokio_util::sync::CancellationToken::new();
            *secret = None;
        }
        *self.secret_health.write() = None;
        if self.transport_mode() == TransportMode::Onion {
            {
                let mut token = self.transport_token.write();
                token.cancel();
                *token = tokio_util::sync::CancellationToken::new();
            }
            *channel = None;
            *self.unidentified_channel.write() = None;
            self.private_channels.lock().clear();
            *self.unidentified_health.write() = None;
        }
    }

    #[cfg(feature = "onion")]
    pub async fn prepare_secret_deposit(&self) -> Result<(), NetworkError> {
        if self.secret_channel.read().is_some()
            && self
                .secret_health
                .read()
                .is_some_and(|at| at.elapsed() < Duration::from_secs(30))
        {
            return Ok(());
        }
        let mut probe = super::super::AnonymousMailboxClient::new(self.secret_channel()?);
        if !matches!(
            tokio::time::timeout(
                Duration::from_secs(8),
                probe.get_blind_signature_public_key()
            )
            .await,
            Ok(Ok(_))
        ) {
            self.disconnect_secret();
            tracing::warn!("secret deposit route stalled; redialing before deposit");
            self.preconnect_secret().await?;
        } else {
            *self.secret_health.write() = Some(Instant::now());
        }
        Ok(())
    }

    /// Whether secret-chat traffic has a route at all (see
    /// [`Self::secret_channel`]). Cheap; builds nothing.
    pub fn secret_route_available(&self) -> bool {
        self.onion_available()
    }

    /// Drop the cached secret-chat channel so the next secret-chat RPC
    /// re-dials (still over Tor). For retry loops after a transport error.
    pub fn disconnect_secret(&self) {
        *self.secret_channel.write() = None;
        #[cfg(feature = "onion")]
        {
            *self.secret_health.write() = None;
        }
    }
}
