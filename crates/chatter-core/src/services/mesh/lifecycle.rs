use super::*;
use crate::error::StorageError;

/// Owns the mesh across account switches and keeps UI subscriptions attached
/// while the identity, router, and transport runtimes are replaced.
pub(crate) struct SharedMesh {
    current: parking_lot::RwLock<Arc<MeshService>>,
    events: broadcast::Sender<MeshEvent>,
    build:
        Box<dyn Fn(broadcast::Sender<MeshEvent>) -> Result<MeshService, MeshError> + Send + Sync>,
    lifecycle: tokio::sync::Mutex<()>,
}

impl SharedMesh {
    pub(crate) fn new(
        build: impl Fn(broadcast::Sender<MeshEvent>) -> Result<MeshService, MeshError>
        + Send
        + Sync
        + 'static,
    ) -> Result<Self, MeshError> {
        let (events, _) = broadcast::channel(EVENT_CAPACITY);
        let current = Arc::new(build(events.clone())?);
        Ok(Self {
            current: parking_lot::RwLock::new(current),
            events,
            build: Box::new(build),
            lifecycle: tokio::sync::Mutex::new(()),
        })
    }

    pub(crate) fn get(&self) -> Arc<MeshService> {
        self.current.read().clone()
    }

    pub(crate) async fn lock_lifecycle(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.lifecycle.lock().await
    }

    pub(crate) async fn wipe_for_account_switch(
        &self,
        wipe: impl FnOnce() -> Result<(), StorageError>,
    ) -> Result<(), StorageError> {
        let _lifecycle = self.lock_lifecycle().await;
        let old = self.get();
        // shutdown retains its join handles if this future is cancelled. Mark
        // the old identity retired only once we've joined the transports and
        // can finish the wipe without another await.
        old.shutdown().await;
        old.identity_wiped.store(true, Ordering::SeqCst);
        old.retire_for_account_switch();
        let result = wipe();
        // Rebuild even on a storage error. The old runtime is retired and
        // must never resume, even if the database still has the old owner.
        let replacement = (self.build)(self.events.clone())
            .map_err(|error| StorageError::InvalidData(format!("could not rebuild mesh: {error}")));
        match replacement {
            Ok(replacement) => {
                *self.current.write() = Arc::new(replacement);
                let _ = self.events.send(MeshEvent::Status(MeshStatus::default()));
                let _ = self.events.send(MeshEvent::Peers(Vec::new()));
                let _ = self.events.send(MeshEvent::PrivateChannelChanged);
                result
            }
            Err(error) => result.and(Err(error)),
        }
    }
}

impl MeshService {
    /// Wire the stack while mesh is disabled. An enable creates the first identity.
    #[cfg(test)]
    pub fn new(deps: MeshDeps, config: MeshConfig) -> Result<Self, MeshError> {
        let (events, _) = broadcast::channel(EVENT_CAPACITY);
        Self::with_events(deps, config, events)
    }

    pub(crate) fn with_events(
        deps: MeshDeps,
        config: MeshConfig,
        sender: broadcast::Sender<MeshEvent>,
    ) -> Result<Self, MeshError> {
        let identity_store = Arc::clone(&deps.identity_store);
        let config = Arc::new(config);
        let state = Arc::new(MeshState::new());
        let nostr_state = Arc::new(NostrState::new());
        let timeline = Arc::new(MeshTimeline::new(
            deps.messages,
            deps.conversations,
            deps.deliveries,
            deps.attachments,
        ));
        if config.public_chat_enabled() {
            timeline.open_public_room();
        }
        let events = MeshEvents::with_sender(sender, Arc::clone(&timeline));

        // The receivers for the first channel are dropped: nothing runs until
        // `start`, and `start` rebinds. A command sent before then goes nowhere,
        // which is what "not running" means.
        let (ble_bus, _) = CommandBus::new();
        let (nostr_bus, _) = CommandBus::new();

        let active_identity = Arc::new(parking_lot::RwLock::new(None));
        let router = Arc::new(RouterHandle::spawn(RouterDeps {
            state: Arc::clone(&state),
            nostr_state: Arc::clone(&nostr_state),
            identity: Arc::clone(&active_identity),
            storage: Arc::clone(&deps.storage),
            sealer: Arc::clone(&deps.sealer),
            ble: Arc::clone(&ble_bus),
            nostr: Arc::clone(&nostr_bus),
            events: events.clone(),
            bridge_enabled: config.bridge_enabled,
        }));

        state.with(|inner| inner.duty_enabled = config.scan_duty_cycle);

        // Probed once, here, by sealing a byte. `Sealer` is a trait object so it
        // cannot be asked directly, and a probe covers every way a sealer can be
        // unable to hold a key rather than only the one this crate knows about.
        // Doing it at construction keeps `start()` cheap and means the reason is
        // available before the radio is ever touched.
        let sealer_unavailable = match deps.sealer.seal(b"probe") {
            Ok(_) => None,
            Err(error) => {
                tracing::warn!(
                    target: "mesh",
                    %error,
                    "the mesh cannot seal what it retains; it will not start"
                );
                Some(error.to_string())
            }
        };

        Ok(Self {
            key_store: deps.key_store,
            binding_store: deps.binding_store,
            private_channels: deps.private_channels,
            signal_lock: Arc::new(Mutex::new(())),
            identity: active_identity,
            local_epochs: Default::default(),
            private_group_identity: Default::default(),
            config,
            state,
            nostr_state,
            identity_store,
            storage: deps.storage,
            sealer: deps.sealer,
            router,
            ble: Arc::clone(&ble_bus),
            nostr: Arc::clone(&nostr_bus),
            events,
            timeline,
            has_radio: deps.radio_factory.is_some() || radio::platform_radio().is_some(),
            radio_factory: deps.radio_factory,
            relay_connector: deps.relay_connector,
            tasks: tokio::sync::Mutex::new(Vec::new()),
            running: Arc::new(AtomicBool::new(false)),
            identity_wiped: Arc::new(AtomicBool::new(false)),
            sealer_unavailable,
        })
    }

    /// Why the mesh cannot seal what it retains, if it cannot.
    pub(super) fn sealer_unavailable_reason(&self) -> Option<String> {
        self.sealer_unavailable.clone()
    }

    /// Self-asserted name. No identity or account verification is implied.
    pub fn nickname(&self) -> String {
        self.config.nickname()
    }

    pub fn set_nickname(&self, nickname: String) {
        self.config.set_nickname(nickname);
        if self.is_running() {
            let _ = self.ble.send(BleCommand::Announce);
        }
    }

    /// Start the radio and the relay pool.
    ///
    /// Both halves are optional and independent: a build with no radio still
    /// carries geohash channels, and a client with no relay connector still
    /// carries the BLE mesh. Neither absence is an error.
    pub async fn start(&self) -> Result<(), MeshError> {
        let mut previous = self.tasks.lock().await;
        // Checked before the radio is touched. A mesh whose sealer has no key
        // would advertise, connect, and then fail every retained write — a peer
        // list that looks healthy over a store that cannot keep anything. Better
        // to stay off and say which key is missing.
        if let Some(reason) = self.sealer_unavailable_reason() {
            self.running.store(false, Ordering::SeqCst);
            return Err(MeshError::SealerUnavailable(reason));
        }
        if self.identity_wiped.load(Ordering::SeqCst) {
            return Err(MeshError::IdentityWiped);
        }
        if self.running.load(Ordering::SeqCst) {
            return Ok(());
        }
        // A cancelled shutdown may have left stopped runtimes to join.
        while let Some(task) = previous.last_mut() {
            let _ = task.await;
            previous.pop();
        }
        let channels = self.private_channels.list()?;
        let (epoch, group_identity) = {
            let _signal_guard = self.signal_lock.lock();
            if self.identity_wiped.load(Ordering::SeqCst) {
                return Err(MeshError::IdentityWiped);
            }
            let epoch = self.identity_store.advance(now_secs(), true)?;
            let group_identity = self.identity_store.private_group_identity()?;
            *self.private_group_identity.write() = Some(group_identity.clone());
            identity::activate_broadcast_epoch(
                &self.identity,
                &self.local_epochs,
                Arc::clone(&epoch.identity),
            );
            (epoch, group_identity)
        };
        let peer = epoch.identity.peer_id();
        self.state.begin_beacon_epoch(&peer, epoch.started_at);
        for channel in channels {
            if channel.member_key(&group_identity.peer_id()).is_some() {
                self.timeline
                    .open_private_channel(&channel.id, &channel.name);
            }
        }
        self.running.store(true, Ordering::SeqCst);
        // Fresh channels for fresh runtimes. Every holder — this service and the
        // router — sends through the bus, so none of them has to be told.
        let ble_rx = self.ble.rebind();
        let nostr_rx = self.nostr.rebind();

        let mut tasks = Vec::new();

        // Fresh per start, never reused: see `radio_override`.
        let factory = self.radio_factory.clone();
        let build_radio = Arc::new(move || match factory.as_ref() {
            Some(build) => Some(build()),
            None => radio::platform_radio(),
        });
        if let Some(radio) = build_radio() {
            let runtime = BleRuntime::new(
                radio,
                Arc::clone(&self.state),
                Arc::clone(&self.nostr_state),
                Arc::clone(&epoch.identity),
                Arc::clone(&self.config),
                self.events.clone(),
                Arc::clone(&self.router),
                self.storage.clone(),
                Arc::clone(&self.sealer),
                Arc::clone(&self.binding_store),
                Arc::clone(&self.private_channels),
                Arc::clone(&self.key_store),
                Arc::clone(&self.signal_lock),
            )
            .with_private_group_identity(group_identity)
            .with_rotation(ble::RadioRotation {
                store: self.identity_store.clone(),
                active: self.identity.clone(),
                epochs: self.local_epochs.clone(),
                build_radio,
                wiped: self.identity_wiped.clone(),
                running: self.running.clone(),
                started_at: epoch.started_at,
                nostr: self.nostr.clone(),
            });
            tasks.push(tokio::spawn(runtime.run(ble_rx)));
        } else {
            tracing::info!(
                target: "mesh",
                "no radio on this platform; the mesh runs over nostr only"
            );
        }

        if let Some(connector) = self.relay_connector.clone() {
            // The pool spawns its dispatcher, so it has to be built
            // inside the runtime rather than at construction time.
            let (pool, relay_events) = RelayPool::with_config(
                connector,
                chatter_mesh_nostr::relay::RelayPoolConfig {
                    verifier: Some(Arc::new(chatter_mesh_nostr::event::verify_event)),
                    ..Default::default()
                },
            );
            let runtime = NostrRuntime::new(
                pool,
                Arc::clone(&self.nostr_state),
                Arc::clone(&self.state),
                NostrIdentities::from_mesh(&epoch.identity),
                Arc::clone(&self.config),
                self.events.clone(),
                Arc::clone(&self.router),
            );
            tasks.push(tokio::spawn(runtime.run(nostr_rx, relay_events)));
        } else {
            tracing::info!(
                target: "mesh",
                "no relay connector configured; geohash channels and gift-wrapped DMs are off"
            );
        }

        *previous = tasks;
        Ok(())
    }

    /// Stop and join both transport runtimes; the router lives until service drop.
    pub async fn shutdown(&self) {
        self.set_pairing(false);
        let mut tasks = self.tasks.lock().await;
        if self.running.swap(false, Ordering::SeqCst) {
            let _ = self.ble.send(BleCommand::Stop);
            let _ = self.nostr.send(NostrCommand::Stop);
        }
        while let Some(task) = tasks.last_mut() {
            let _ = task.await;
            tasks.pop();
        }
        self.identity.write().take();
        self.private_group_identity.write().take();
        // The router's channel is permanent. Keep its retained outbox actor
        // alive across a radio restart; RouterHandle::drop joins it at teardown.
    }

    pub(super) fn identity(&self) -> Result<Arc<MeshIdentity>, MeshError> {
        self.identity.read().clone().ok_or(MeshError::NotRunning)
    }

    pub(super) fn private_group_identity(&self) -> Result<Arc<MeshIdentity>, MeshError> {
        self.private_group_identity
            .read()
            .clone()
            .ok_or(MeshError::NotRunning)
    }

    fn retire_for_account_switch(&self) {
        self.router.shutdown();
        let _signal_guard = self.signal_lock.lock();
        self.local_epochs.write().clear();
        self.events.retire();
        self.state.with(|state| *state = Default::default());
        self.nostr_state.with(|state| *state = Default::default());
        self.config.set_nickname("anon".to_owned());
        self.events.clear_moderation();
        self.timeline.clear_open_conversations();
    }

    // -------------------------------------------------------------- read paths

    /// Subscribe to everything the mesh reports.
    #[must_use]
    pub fn subscribe(&self) -> broadcast::Receiver<MeshEvent> {
        self.events.subscribe()
    }

    /// This device's mesh peer ID — `SHA256(static key)[..8]` as hex.
    #[must_use]
    pub fn local_peer(&self) -> PeerId {
        self.identity()
            .map(|identity| identity.peer_id())
            .unwrap_or_default()
    }

    /// This device's derived sender `UserId` for `conversation`, resolved
    /// dynamically per scope. Returns `None` when the mesh identity is unset
    /// (disabled or wiped) instead of hashing an empty `PeerId`.
    #[must_use]
    pub fn local_user_id_for(&self, conversation: &MeshConversation) -> Option<UserId> {
        match conversation {
            MeshConversation::PrivateChannel(_) => self
                .private_group_identity()
                .ok()
                .map(|id| mapping::peer_user_id(&id.peer_id())),
            MeshConversation::Geohash(cell) => self
                .identity()
                .ok()
                .and_then(|id| identity::geohash_user_id(&id, cell)),
            MeshConversation::Room | MeshConversation::Channel(_) | MeshConversation::Dm(_) => self
                .identity()
                .ok()
                .map(|id| mapping::peer_user_id(&id.peer_id())),
        }
    }

    /// Whether `sender` is this device in `conversation`, matching both the
    /// active scope identity and previously activated local broadcast epochs.
    #[must_use]
    pub fn is_local_sender(&self, conversation: &MeshConversation, sender: &UserId) -> bool {
        if self.local_user_id_for(conversation).as_ref() == Some(sender) {
            return true;
        }
        identity::matches_local_epoch(&self.local_epochs, conversation, sender)
    }

    /// This device's mesh fingerprint, for out-of-band verification.
    #[must_use]
    pub fn fingerprint(&self) -> String {
        self.identity()
            .map(|identity| identity.fingerprint())
            .unwrap_or_default()
    }

    /// Whether an in-person pairing authorizes this contact's current keys.
    pub fn is_paired(&self, peer: &PeerId) -> bool {
        self.state.has_paired_pin(peer)
    }

    /// Every peer the mesh currently knows, shaped for display.
    #[must_use]
    pub fn peers(&self) -> Vec<MeshPeer> {
        self.state
            .visible_peers(self.public_chat_enabled() || self.pairing_active())
    }

    /// Peers still in radio range, shaped and ordered by the core peer registry.
    #[must_use]
    pub fn nearby_peers(&self) -> Vec<MeshPeer> {
        if !self.status().radio_running {
            return Vec::new();
        }
        self.peers()
            .into_iter()
            .filter(|peer| peer.reachable || peer.connected)
            .collect()
    }

    /// Resolve a message's local mesh sender id without consulting the server.
    #[must_use]
    pub fn peer_for_sender(&self, sender: &UserId) -> Option<MeshPeer> {
        self.state
            .peers()
            .into_iter()
            .find(|peer| mapping::peer_user_id(&peer.peer) == *sender)
    }
}
