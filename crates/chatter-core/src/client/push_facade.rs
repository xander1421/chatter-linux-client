use super::*;

impl ChatterClient {
    // ── Ntfy push wake-ups ──────────────────────────────────────────────
    //
    // Android's messaging foreground service retains the existing inbox loop
    // and in-process SSE listeners while backgrounded. Inbox ntfy wakes are
    // always content-free; account notifications retain their configured mode.
    // `configure_push` starts a background
    // task that subscribes to that SSE feed and, for each event, (1) emits
    // a `DomainEvent::PushWakeup` on the event bus so the UI + listeners can
    // react, and (2) pokes the inbox poller so any freshly delivered mailbox
    // messages are pulled immediately rather than waiting for the next
    // scheduled tick.

    /// Start (or replace) the self-hosted ntfy push listener for this client.
    ///
    /// * `ntfy_url` — base URL of the ntfy instance (e.g.
    ///   `https://push.example.com`). An empty string tears down any
    ///   previously-configured listener (graceful no-op if none was
    ///   running).
    ///
    /// The caller must be logged in. Server-issued account/device capabilities
    /// and independent random anonymous-mailbox capabilities select topics.
    ///
    /// Idempotent: calling twice with the same URL cancels the first task
    /// and starts a fresh one (the wake broadcast channel itself is recreated
    /// so there's no stale subscriber to drain).
    pub fn configure_push(self: &Arc<Self>, ntfy_url: &str) -> Result<(), ClientError> {
        // Always shut down the previous listener first — this is the
        // "disable push" path when `ntfy_url` is empty, and also ensures
        // a reconfigure doesn't leak tasks.
        let mut push_slot = self.push_shutdown.lock();
        if let Some(tx) = push_slot.take() {
            let _ = tx.send(());
        }

        if let Some(task) = self.mailbox_wake_task.lock().take() {
            task.abort();
        }
        let ntfy_url = ntfy_url.trim();
        if ntfy_url.is_empty() {
            // Explicit disable — forget the remembered URL so anon-mode exit
            // doesn't resurrect a listener the caller intentionally stopped.
            *self.push_url.lock() = None;
            tracing::info!("Push listener disabled (empty URL)");
            return Ok(());
        }
        // Remember the desired push URL so anon mode can suspend push on enter
        // and restore this exact config on exit.
        *self.push_url.lock() = Some(ntfy_url.to_string());

        let auth = self.services.auth_state.get();

        // ntfy SSE is direct private-CA HTTPS. In Shield — including a
        // session that signed in with Shield on — only remember the URL and
        // run the Tor-only mailbox wake supervisor; `rebuild_transport_loops`
        // starts direct wakes when Shield goes off.
        if self.anon_mode_enabled()
            || self.services.grpc_pool.transport_mode()
                == crate::network::grpc::client_pool::TransportMode::Onion
        {
            drop(push_slot);
            if auth.current_user_id.is_some() {
                self.start_mailbox_wakes(ntfy_url.to_string());
            }
            tracing::info!("Push listener deferred: Shield is on (poll-only delivery)");
            return Ok(());
        }

        if auth.current_user_id.is_none() {
            return Err(ClientError::Validation(
                "configure_push requires an authenticated user".into(),
            ));
        }

        // When UnifiedPush is enabled, a system distributor holds the push
        // connection; do not open a direct `:8096` ntfy SSE socket. Still run
        // the wake supervisor for secret Tor mailbox subscriptions.
        if self.unified_push_active() {
            drop(push_slot);
            self.start_mailbox_wakes(ntfy_url.to_string());
            tracing::info!("Direct ntfy push listener skipped: UnifiedPush is enabled");
            return Ok(());
        }

        // Use the opaque server-issued topics persisted at login. `start_mailbox_wakes`
        // owns the single shared comma-joined `device_topic,push_topic` SSE socket
        // (and linked-device topic refresh) rather than spawning a second socket here.
        let has_direct_topic = {
            use crate::storage::repositories::settings_repo::{SettingsRepository, keys};
            let settings = SettingsRepository::new(self.services.database.clone());
            let push_topic = settings
                .get_string(keys::PUSH_TOPIC)
                .ok()
                .flatten()
                .unwrap_or_default();
            let device_topic = settings
                .get_string(keys::DEVICE_WAKE_TOPIC)
                .ok()
                .flatten()
                .unwrap_or_default();
            !push_topic.is_empty() || !device_topic.is_empty()
        };

        if has_direct_topic {
            let (shutdown_tx, _shutdown_rx) = tokio::sync::broadcast::channel::<()>(1);
            *push_slot = Some(shutdown_tx);
        } else {
            tracing::info!("Direct ntfy push listener deferred: no server-issued wake topic yet");
        }
        drop(push_slot);

        self.start_mailbox_wakes(ntfy_url.to_string());
        tracing::info!("Ntfy push listener configured (shared direct/mailbox supervisor)");
        Ok(())
    }
}
