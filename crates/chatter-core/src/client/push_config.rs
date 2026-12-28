//! Public push endpoint configuration and authenticated wake routing.
use super::*;

pub(super) fn configured_push_url() -> Option<String> {
    let runtime = std::env::var("CHATTER_NTFY_URL").ok();
    let baked = option_env!("CHATTER_NTFY_URL");
    if runtime.is_some() || baked.is_some() {
        return select_push_url(runtime, baked);
    }
    // Android must have wake delivery without depending on a process environment.
    // Reuse the shipped server pin; an explicit empty URL still disables push.
    #[cfg(target_os = "android")]
    {
        crate::config::PINNED_ONION_ADDR.map(|_| secret_push_url(""))
    }
    #[cfg(not(target_os = "android"))]
    {
        None
    }
}

fn select_push_url(runtime: Option<String>, baked: Option<&str>) -> Option<String> {
    runtime
        .or_else(|| baked.map(str::to_owned))
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

impl ChatterClient {
    pub(super) fn start_configured_push(self: &Arc<Self>) {
        // Release the URL lock before configure_push updates that same slot.
        let url = self.push_url.lock().clone();
        if let Some(url) = url {
            if let Err(error) = self.configure_push(&url) {
                tracing::warn!(%error, "configured push unavailable; inbox polling remains active");
            }
        }
    }

    pub(super) fn push_wakeup_allowed(&self, revision: u64) -> bool {
        self.auth_state().session_is_current(revision)
            && !self.anon_mode_enabled()
            && self.services.grpc_pool.transport_mode()
                == crate::network::grpc::client_pool::TransportMode::Direct
    }

    pub(super) async fn route_push_wakeup(
        &self,
        revision: u64,
        topic: &str,
        kind: crate::inbox::handlers::PushKind,
    ) -> bool {
        // Account teardown/login cannot cross a router's awaited inbox start.
        let phase = super::lifecycle_diagnostics::Phase::PushWakeup;
        phase.requested();
        let _lifecycle = self.auth_lifecycle_lock.lock().await;
        let _scope = phase.acquired();
        if !self.push_wakeup_allowed(revision) {
            return false;
        }
        let _ =
            self.services
                .event_bus
                .domain_sender()
                .send(crate::events::DomainEvent::PushWakeup {
                    topic: topic.to_owned(),
                    kind,
                });
        let _ = self.services.start_inbox_provider().await;
        if self.push_wakeup_allowed(revision) {
            if let Some(provider) = self.services.device_inbox_provider.get() {
                provider.wake();
            }
            // A content-free wake may be for a channel message. Backgrounded, the
            // channel stream is parked (Signal-mobile model), so nudge it to run
            // a one-shot catch-up now instead of waiting for foreground.
            self.services.channel_stream_service.request_resubscribe();
        }
        true
    }

    /// Enable UnifiedPush: register the distributor endpoint with the server
    /// (which then POSTs content-free wakes there), and only once it accepted,
    /// persist it and drop this device's own direct ntfy SSE socket. A failed
    /// registration must leave that socket as the working wake path.
    pub async fn set_unified_push_endpoint(
        &self,
        endpoint: String,
    ) -> Result<(), crate::error::NetworkError> {
        use crate::storage::repositories::settings_repo::{SettingsRepository, keys};
        let revision = self.auth_state().get().session_revision;
        let mut auth = self.services.grpc_pool.auth_client();
        auth.register_push_endpoint(endpoint.clone()).await?;
        if !self.auth_state().session_is_current(revision) {
            // Registered for an account that signed out meanwhile.
            return Err(crate::error::NetworkError::Unauthenticated);
        }
        let settings = SettingsRepository::new(self.services.database.clone());
        let _ = settings.set_string(keys::UNIFIED_PUSH_ENDPOINT, &endpoint);
        let _ = settings.set_string(keys::UNIFIED_PUSH_ENABLED, "true");
        self.unified_push_enabled.store(true, Ordering::Release);
        crate::network::connection::set_unified_push_active(true);
        if let Some(tx) = self.push_shutdown.lock().take() {
            let _ = tx.send(());
        }
        self.push_config_notify.notify_one();
        Ok(())
    }

    /// Disable UnifiedPush: clear the server registration and the stored flag, so
    /// the supervisor restores this device's own ntfy SSE socket.
    pub async fn disable_unified_push(&self) -> Result<(), crate::error::NetworkError> {
        use crate::storage::repositories::settings_repo::{SettingsRepository, keys};
        let settings = SettingsRepository::new(self.services.database.clone());
        let _ = settings.set_string(keys::UNIFIED_PUSH_ENABLED, "false");
        let _ = settings.set_string(keys::UNIFIED_PUSH_ENDPOINT, "");
        self.unified_push_enabled.store(false, Ordering::Release);
        crate::network::connection::set_unified_push_active(false);
        self.push_config_notify.notify_one();
        let mut auth = self.services.grpc_pool.auth_client();
        auth.register_push_endpoint(String::new()).await
    }

    /// Whether UnifiedPush delivery is currently enabled on this device.
    pub fn unified_push_active(&self) -> bool {
        self.unified_push_enabled.load(Ordering::Acquire)
    }

    /// Handle a wake delivered by a UnifiedPush distributor: run the same
    /// content-free catch-up as an in-process SSE wake.
    pub async fn on_unified_push_message(self: &std::sync::Arc<Self>) {
        let revision = self.auth_state().get().session_revision;
        let _ = self
            .route_push_wakeup(
                revision,
                "unifiedpush",
                crate::inbox::handlers::PushKind::ContentFree,
            )
            .await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn public_push_endpoint_can_be_baked_for_envless_mobile_startup() {
        assert_eq!(
            select_push_url(None, Some("https://push.example.invalid:8096")),
            Some("https://push.example.invalid:8096".into())
        );
        assert_eq!(
            select_push_url(
                Some("https://override.invalid".into()),
                Some("https://baked.invalid")
            ),
            Some("https://override.invalid".into())
        );
        assert_eq!(
            select_push_url(Some(" ".into()), Some("https://baked.invalid")),
            None
        );
        assert_eq!(select_push_url(None, None), None);
    }

    fn client() -> (Arc<ChatterClient>, tempfile::TempDir) {
        // Push lifecycle fixtures exercise no OS credential-store behavior.
        static TEST_KEYRING: std::sync::Once = std::sync::Once::new();
        TEST_KEYRING.call_once(|| {
            keyring::set_default_store(crate::system::keyring::test_credential_store());
        });
        let dir = tempfile::tempdir().unwrap();
        let client = ChatterClient::builder()
            .server_url("https://localhost:1")
            .data_dir(dir.path().to_str().unwrap())
            .build()
            .unwrap();
        (client, dir)
    }

    #[tokio::test]
    async fn configured_push_defers_until_topic_exists_and_while_shield_is_active() {
        let (client, _dir) = client();
        *client.push_url.lock() = Some("https://push.example.invalid:8096".into());
        client
            .auth_state()
            .set_logged_in(crate::domain::ids::UserId::new(), 1, String::new());
        client.start_configured_push();
        assert!(
            client.push_shutdown.lock().is_none(),
            "no topic must leave polling only"
        );
        crate::storage::repositories::settings_repo::SettingsRepository::new(
            client.services.database.clone(),
        )
        .set_string(
            crate::storage::repositories::settings_repo::keys::PUSH_TOPIC,
            "fixture-topic",
        )
        .unwrap();
        client.anon_mode.store(true, Ordering::Release);
        client.start_configured_push();
        assert!(
            client.push_shutdown.lock().is_none(),
            "Shield must not open direct SSE"
        );
        assert!(
            client.push_url.lock().is_some(),
            "Shield exit can restore the desired URL"
        );
    }

    #[tokio::test]
    async fn stale_account_or_shield_push_cannot_emit_a_wakeup() {
        let (client, _dir) = client();
        let owner = crate::domain::ids::UserId::new();
        client.auth_state().set_logged_in(owner, 1, String::new());
        let revision = client.auth_state().get().session_revision;
        assert!(client.push_wakeup_allowed(revision));
        client.auth_state().set_logged_out();
        client.auth_state().set_logged_in(owner, 1, String::new());
        let mut events = client.services.event_bus.subscribe_domain();
        assert!(
            !client
                .route_push_wakeup(
                    revision,
                    "old-topic",
                    crate::inbox::handlers::PushKind::ContentFree
                )
                .await
        );
        assert!(events.try_recv().is_err());
        client.anon_mode.store(true, Ordering::Release);
        let current = client.auth_state().get().session_revision;
        assert!(
            !client
                .route_push_wakeup(
                    current,
                    "new-topic",
                    crate::inbox::handlers::PushKind::ContentFree
                )
                .await
        );
        assert!(events.try_recv().is_err());
    }

    #[tokio::test]
    async fn topic_ready_push_can_start_and_explicit_disable_is_remembered() {
        let (client, _dir) = client();
        // This current-thread test disables the listener before yielding, so
        // its direct transport never opens a socket.
        *client.push_url.lock() = Some("https://localhost:1".into());
        client
            .auth_state()
            .set_logged_in(crate::domain::ids::UserId::new(), 1, String::new());
        crate::storage::repositories::settings_repo::SettingsRepository::new(
            client.services.database.clone(),
        )
        .set_string(
            crate::storage::repositories::settings_repo::keys::PUSH_TOPIC,
            "fixture-topic",
        )
        .unwrap();
        client.start_configured_push();
        assert!(client.push_shutdown.lock().is_some());
        client.configure_push("").unwrap();
        assert!(client.push_shutdown.lock().is_none());
        assert!(client.push_url.lock().is_none());
        client.start_configured_push();
        assert!(client.push_shutdown.lock().is_none());
    }

    #[tokio::test]
    async fn configure_push_honors_unified_push_enabled_and_caches_atomic_flag() {
        let (client, _dir) = client();
        client
            .auth_state()
            .set_logged_in(crate::domain::ids::UserId::new(), 1, String::new());
        crate::storage::repositories::settings_repo::SettingsRepository::new(
            client.services.database.clone(),
        )
        .set_string(
            crate::storage::repositories::settings_repo::keys::PUSH_TOPIC,
            "fixture-topic",
        )
        .unwrap();

        assert!(!client.unified_push_active());
        client.unified_push_enabled.store(true, Ordering::Release);
        assert!(client.unified_push_active());

        client.configure_push("https://localhost:1").unwrap();
        assert!(
            client.push_shutdown.lock().is_none(),
            "UnifiedPush enabled must skip direct ntfy SSE listener"
        );
        assert!(
            client.mailbox_wake_task.lock().is_some(),
            "mailbox wake supervisor must still run for Tor mailbox wakes"
        );

        // Disabling UnifiedPush lets configure_push activate the single shared direct wake listener.
        client.unified_push_enabled.store(false, Ordering::Release);
        client.configure_push("https://localhost:1").unwrap();
        assert!(client.push_shutdown.lock().is_some());
    }

    #[tokio::test]
    async fn a_refused_endpoint_keeps_the_own_push_socket() {
        use crate::storage::repositories::settings_repo::{SettingsRepository, keys};
        let (client, _dir) = client();
        client
            .auth_state()
            .set_logged_in(crate::domain::ids::UserId::new(), 1, String::new());
        let settings = SettingsRepository::new(client.services.database.clone());
        let (stop, mut stopped) = tokio::sync::broadcast::channel(1);
        *client.push_shutdown.lock() = Some(stop);

        // Nothing listens on the fixture server, so the registration fails.
        assert!(
            client
                .set_unified_push_endpoint("https://push.example.invalid/up".into())
                .await
                .is_err()
        );
        assert!(!client.unified_push_active());
        assert!(client.push_shutdown.lock().is_some());
        assert!(stopped.try_recv().is_err());
        assert_ne!(
            settings.get_string(keys::UNIFIED_PUSH_ENABLED).unwrap(),
            Some("true".into())
        );
    }

    #[test]
    fn remembered_url_does_not_deadlock_on_shield_exit() {
        // A dedicated thread makes even a synchronous mutex regression fail
        // within a bounded deadline rather than hanging the async test suite.
        // The deadline times the reconfiguration only: building the client
        // (database open, migrations) took longer than it under a loaded
        // parallel suite.
        let (built, ready) = std::sync::mpsc::channel();
        let (done, result) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            tokio::runtime::Runtime::new().unwrap().block_on(async {
                let (client, _dir) = client();
                *client.push_url.lock() = Some("https://localhost:1".into());
                built.send(()).unwrap();
                // Signed out: restoration validates auth without dialing.
                client.rebuild_transport_loops().await;
                done.send(()).unwrap();
            });
        });
        ready.recv().expect("test client built");
        result
            .recv_timeout(std::time::Duration::from_secs(3))
            .expect("Shield exit held the remembered URL mutex during reconfiguration");
    }
}

impl ChatterClient {
    /// Listener tasks are children of the authenticated session. Mailbox subscriptions
    /// use Tor independently of Shield; no mailbox capability enters UI events.
    pub(super) fn start_mailbox_wakes(self: &Arc<Self>, url: String) {
        let client = Arc::downgrade(self);
        let push_notify = self.push_config_notify.clone();
        let revision = self.auth_state().get().session_revision;
        #[cfg(feature = "onion")]
        let tor = self.services.grpc_pool.onion_tor();
        let handle = tokio::spawn(async move {
            let mut listeners =
                std::collections::HashMap::<String, tokio::task::AbortHandle>::new();
            let mut tasks = tokio::task::JoinSet::new();
            let mut refresh_at = std::time::Instant::now();
            // Cached wake topics. They are written once per session (login/register,
            // or the identity refresh below for a linked device) and never rotate
            // mid-session — this supervisor restarts on a new session revision — so
            // once known we stop re-reading them from the encrypted settings store
            // every 2 s on every logged-in device.
            let mut device_topic = String::new();
            let mut push_topic = String::new();
            loop {
                let Some(owner) = client.upgrade() else { break };
                if !owner.auth_state().session_is_current(revision) {
                    break;
                }
                drop(owner);
                use crate::network::streaming::push_listener::PushSubscription;
                let mut active: Vec<(String, bool, PushSubscription)> =
                    crate::network::streaming::mailbox_wakes::active()
                        .into_iter()
                        .map(|topic| (topic, true, PushSubscription::Mailbox))
                        .collect();
                let Some(owner) = client.upgrade() else { break };
                if owner.push_wakeup_allowed(revision) {
                    use crate::storage::repositories::settings_repo::{SettingsRepository, keys};
                    // Only touch the encrypted settings store while a topic is still
                    // unknown. A linked device may learn both capabilities after the
                    // initial account listener configuration already returned, so keep
                    // reading until each is non-empty, then rely on the cache.
                    if device_topic.is_empty() || push_topic.is_empty() {
                        let settings = SettingsRepository::new(owner.services.database.clone());
                        if device_topic.is_empty() {
                            device_topic = settings
                                .get_string(keys::DEVICE_WAKE_TOPIC)
                                .ok()
                                .flatten()
                                .unwrap_or_default();
                        }
                        if push_topic.is_empty() {
                            push_topic = settings
                                .get_string(keys::PUSH_TOPIC)
                                .ok()
                                .flatten()
                                .unwrap_or_default();
                        }
                        if device_topic.is_empty() && std::time::Instant::now() >= refresh_at {
                            // Linked devices receive no AuthResponse. Fetch their own
                            // capabilities through authenticated identity, with session fencing.
                            refresh_at =
                                std::time::Instant::now() + std::time::Duration::from_secs(60);
                            let phase = super::lifecycle_diagnostics::Phase::PushIdentityRefresh;
                            phase.requested();
                            let _guard = owner.auth_lifecycle_lock.lock().await;
                            let _scope = phase.acquired();
                            if !owner.auth_state().session_is_current(revision) {
                                break;
                            }
                            let mut auth = owner.services.grpc_pool.auth_client();
                            if let Ok(Ok(identity)) = tokio::time::timeout(
                                std::time::Duration::from_secs(15),
                                auth.get_my_identity(),
                            )
                            .await
                            {
                                let _ = settings.set_string(
                                    keys::DEVICE_WAKE_TOPIC,
                                    &identity.device_wake_topic,
                                );
                                let _ = settings.set_string(keys::PUSH_TOPIC, &identity.push_topic);
                                device_topic = identity.device_wake_topic;
                                push_topic = identity.push_topic;
                            }
                        }
                    }
                    // Carry both non-secret wake topics on ONE ntfy SSE socket
                    // (comma-joined multi-topic) rather than a socket each: the
                    // persistent connection is the cellular-radio cost, and
                    // route_push_wakeup runs the same content-free catch-up for
                    // either topic, so one socket loses nothing but a log label.
                    // Secret/mailbox topics keep their own Tor sockets below.
                    // Battery saver: when UnifiedPush is on, a distributor holds
                    // the socket and the server POSTs wakes to its registered
                    // endpoint, so this device keeps NO own ntfy SSE socket for
                    // its account/device topic. Cached in an AtomicBool so the
                    // 2 s supervisor scan performs zero SQLCipher reads;
                    // mailbox/secret Tor subscriptions are unaffected.
                    if !owner.unified_push_active() {
                        if let Some(combined) = shared_direct_wake_topic(&device_topic, &push_topic)
                        {
                            active.push((combined, false, PushSubscription::Account));
                        }
                    }
                }
                drop(owner);
                listeners.retain(|topic, task| {
                    if active.iter().any(|(active, _, _)| active == topic) && !task.is_finished() {
                        true
                    } else {
                        task.abort();
                        false
                    }
                });
                for (topic, secret, subscription) in active {
                    if listeners.contains_key(&topic) {
                        continue;
                    }
                    #[cfg(not(feature = "onion"))]
                    if secret {
                        // Secret mailbox wake-ups require Tor (fail closed); do not spin
                        // a doomed force_tor retry loop in builds compiled without `onion`.
                        continue;
                    }
                    let (direct_generation, direct_shutdown) = if secret {
                        (None, None)
                    } else {
                        let Some(owner) = client.upgrade() else { break };
                        let (mode, generation) =
                            owner.services.grpc_pool.route_generation_snapshot();
                        if mode != crate::network::grpc::client_pool::TransportMode::Direct
                            || !owner.push_wakeup_allowed(revision)
                        {
                            continue;
                        }
                        let shutdown = owner.push_shutdown.lock().as_ref().map(|tx| tx.subscribe());
                        (Some(generation), shutdown)
                    };
                    let endpoint = if secret {
                        secret_push_url(&url)
                    } else {
                        url.clone()
                    };
                    let mut config =
                        crate::network::streaming::PushListenerConfig::new(endpoint, topic.clone());
                    config.force_tor = secret;
                    config.subscription = subscription;
                    // A sleeping phone can lose its SSE socket. Retry promptly
                    // after network returns, with per-device jitter and the
                    // listener's bounded exponential backoff (including 429).
                    config.reconnect.jitter_ratio = 0.2;
                    let listener = crate::network::streaming::PushListener::new(config);
                    #[cfg(feature = "onion")]
                    let listener = {
                        let Some(owner) = client.upgrade() else { break };
                        let origin = owner.services.grpc_pool.update_origin();
                        listener.with_tor(tor.clone()).with_onion_tls_origin(origin)
                    };
                    let listener = Arc::new(listener);
                    let mut wakes = listener.subscribe();
                    let owner = client.clone();
                    let route_topic = topic.clone();
                    let task=tasks.spawn(async move {
                        let (stop,shutdown)=tokio::sync::broadcast::channel(1);
                        // Cancellation drops this future and its Tor stream together.
                        let listen=listener.listen(shutdown);
                        tokio::pin!(listen);
                        let route_retired = async {
                            match direct_generation {
                                Some(generation) => generation.cancelled().await,
                                None => std::future::pending().await,
                            }
                        };
                        tokio::pin!(route_retired);
                        let shutdown_fired = async {
                            match direct_shutdown {
                                Some(mut rx) => {
                                    let _ = rx.recv().await;
                                }
                                None => std::future::pending().await,
                            }
                        };
                        tokio::pin!(shutdown_fired);
                        loop { tokio::select! {
                            biased;
                            _=&mut shutdown_fired => break,
                            _=&mut route_retired => break,
                            _=&mut listen => break,
                            event=wakes.recv() => {
                                let Ok(event)=event else { continue };
                                if !secret {
                                    let Some(owner)=owner.upgrade() else { break };
                                    if !owner.route_push_wakeup(revision,&route_topic,event.kind()).await { break }
                                    continue;
                                }
                                let Some(owner)=owner.upgrade() else { break };
                                let _guard=owner.auth_lifecycle_lock.lock().await;
                                if !owner.auth_state().session_is_current(revision) { break }
                                if let Some(provider)=owner.services.device_inbox_provider.get() { provider.wake(); }
                            }
                        } }
                        // Keep a sender alive across every await. Otherwise
                        // recv() reports Closed and the supervisor recreates
                        // this subscription on its next two-second scan.
                        drop(stop);
                    });
                    listeners.insert(topic, task);
                }
                // Park on notifications instead of polling every 2s: wake immediately
                // when mailbox topics change, UnifiedPush toggles, or a listener exits.
                // Short 60s fallback only while a linked device is still fetching
                // missing wake topics; otherwise 300s sweep for abandoned mailbox TTL.
                let fallback = if device_topic.is_empty() || push_topic.is_empty() {
                    std::time::Duration::from_secs(60)
                } else {
                    std::time::Duration::from_secs(300)
                };
                tokio::select! {
                    _ = crate::network::streaming::mailbox_wakes::changed().notified() => {},
                    _ = push_notify.notified() => {},
                    _ = tasks.join_next(), if !tasks.is_empty() => {},
                    _ = tokio::time::sleep(fallback) => {},
                }
            }
            // JoinSet aborts every child on session teardown.
        });
        *self.mailbox_wake_task.lock() = Some(handle.abort_handle());
        self.tasks.lock().push(handle);
    }
}

fn shared_direct_wake_topic(device_topic: &str, push_topic: &str) -> Option<String> {
    let mut topics = Vec::with_capacity(2);
    if !device_topic.is_empty() {
        topics.push(device_topic);
    }
    if !push_topic.is_empty() && push_topic != device_topic {
        topics.push(push_topic);
    }
    (!topics.is_empty()).then(|| topics.join(","))
}

fn secret_push_url(fallback: &str) -> String {
    secret_push_url_with_pin(fallback, crate::config::PINNED_ONION_ADDR)
}

fn secret_push_url_with_pin(fallback: &str, pin: Option<&str>) -> String {
    let Some(onion) = pin else {
        return fallback.to_owned();
    };
    let base = if onion.contains("://") {
        onion.to_owned()
    } else {
        format!("http://{onion}")
    };
    let Ok(mut url) = url::Url::parse(&base) else {
        return fallback.to_owned();
    };
    let _ = url.set_scheme("http");
    let _ = url.set_port(Some(8095));
    url.set_path("");
    url.set_query(None);
    url.set_fragment(None);
    url.to_string()
}

#[cfg(test)]
mod mailbox_subscription_tests {
    #[test]
    fn mailbox_endpoint_uses_pinned_onion_virtual_port() {
        let host = format!("{}.onion", "a".repeat(56));
        let expected = format!("http://{host}:8095/");
        assert_eq!(
            super::secret_push_url_with_pin("http://127.0.0.1:8095", Some(&host)),
            expected
        );
        assert_eq!(
            super::secret_push_url_with_pin(
                "https://push.invalid",
                Some(&format!("http://{host}:443"))
            ),
            expected
        );
        assert_eq!(
            super::secret_push_url_with_pin("https://push.invalid", None),
            "https://push.invalid"
        );
    }

    #[test]
    fn direct_wake_topics_merge_into_one_comma_joined_subscription() {
        assert_eq!(
            super::shared_direct_wake_topic("dev_topic", "push_topic"),
            Some("dev_topic,push_topic".into())
        );
        assert_eq!(
            super::shared_direct_wake_topic("same_topic", "same_topic"),
            Some("same_topic".into())
        );
        assert_eq!(
            super::shared_direct_wake_topic("dev_topic", ""),
            Some("dev_topic".into())
        );
        assert_eq!(
            super::shared_direct_wake_topic("", "push_topic"),
            Some("push_topic".into())
        );
        assert_eq!(super::shared_direct_wake_topic("", ""), None);
    }
}
