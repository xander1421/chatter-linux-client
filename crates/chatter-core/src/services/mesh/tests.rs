use super::mock::{LoopbackConnector, MockLink, OfflineConnector};
use super::*;
use crate::domain::message::ConversationType;
use chatter_mesh_store::MemoryStorage;
use chatter_mesh_store::StoreError;

struct NoopSealer;

impl Sealer for NoopSealer {
    fn seal(&self, plaintext: &[u8]) -> Result<Vec<u8>, StoreError> {
        Ok(plaintext.to_vec())
    }

    fn open(&self, sealed: &[u8]) -> Result<Vec<u8>, StoreError> {
        Ok(sealed.to_vec())
    }
}

/// A service built without touching the database.
///
/// `MeshIdentityStore` needs a real `Database`, and construction tests are
/// about the wiring rather than about SQLCipher, so this assembles the same
/// parts `MeshService::new` does from an identity handed in directly.
pub(super) fn service(
    radio: Option<Arc<dyn MeshLink>>,
    connector: Option<Arc<dyn RelayConnector>>,
) -> MeshService {
    let factory = radio.map(|radio| {
        Arc::new(move || Arc::clone(&radio)) as Arc<dyn Fn() -> Arc<dyn MeshLink> + Send + Sync>
    });
    service_with_radio_factory(factory, connector)
}

/// A service that builds its radio per `start`, as production does.
fn service_with_radio_factory(
    radio_factory: Option<Arc<dyn Fn() -> Arc<dyn MeshLink> + Send + Sync>>,
    connector: Option<Arc<dyn RelayConnector>>,
) -> MeshService {
    let (events, _) = broadcast::channel(EVENT_CAPACITY);
    service_with_events(radio_factory, connector, events)
}

fn service_with_events(
    radio_factory: Option<Arc<dyn Fn() -> Arc<dyn MeshLink> + Send + Sync>>,
    connector: Option<Arc<dyn RelayConnector>>,
    sender: broadcast::Sender<MeshEvent>,
) -> MeshService {
    let config = Arc::new(MeshConfig::default());
    let state = Arc::new(MeshState::new());
    let nostr_state = Arc::new(NostrState::new());
    let timeline = timeline::temp_timeline();
    let identity_store = timeline::temp_identity_store();
    let identity_value = Arc::new(MeshIdentity::generate(&mut crate::crypto::os_rng()));
    let local_epochs = identity::LocalEpochs::default();
    identity::record_local_epoch(&local_epochs, &identity_value);
    let identity = Arc::new(parking_lot::RwLock::new(Some(identity_value)));
    let dir = tempfile::tempdir().expect("mesh stores temp dir");
    let db = Arc::new(
        crate::storage::Database::open(&dir.path().join("mesh_stores.db"), "testpass")
            .expect("mesh stores database"),
    );
    db.run_migrations().expect("mesh stores migrations");
    crate::test_tempdir::hold(dir);
    let events = MeshEvents::with_sender(sender, Arc::clone(&timeline));
    let (ble_bus, ble_rx) = CommandBus::new();
    let (nostr_bus, nostr_rx) = CommandBus::new();
    // Kept alive rather than dropped. Several tests exercise send paths on a
    // service they never start, and a channel with no receiver refuses every
    // send — so dropping these would fail those tests for a reason that has
    // nothing to do with what they assert. `start` rebinds and does not use
    // them; they exist only so the bus has somewhere to put a command.
    Box::leak(Box::new((ble_rx, nostr_rx)));
    let storage: Arc<dyn Storage> = Arc::new(MemoryStorage::new());
    let sealer: Arc<dyn Sealer> = Arc::new(NoopSealer);

    let router = Arc::new(RouterHandle::spawn(RouterDeps {
        state: Arc::clone(&state),
        nostr_state: Arc::clone(&nostr_state),
        identity: Arc::clone(&identity),
        storage: Arc::clone(&storage),
        sealer: Arc::clone(&sealer),
        ble: Arc::clone(&ble_bus),
        nostr: Arc::clone(&nostr_bus),
        events: events.clone(),
        bridge_enabled: false,
    }));

    MeshService {
        key_store: Arc::new(KeyStore::new(db.clone())),
        binding_store: Arc::new(MeshBindingStore::new(db.clone())),
        private_channels: Arc::new(PrivateChannelStore::new(db)),
        signal_lock: Arc::new(Mutex::new(())),
        // The test sealer is a no-op that always succeeds, so there is
        // nothing to report.
        sealer_unavailable: None,
        identity,
        local_epochs,
        private_group_identity: Arc::new(parking_lot::RwLock::new(Some(
            identity_store.private_group_identity().unwrap(),
        ))),
        identity_store,
        config,
        state,
        nostr_state,
        storage,
        sealer,
        router,
        ble: ble_bus,
        nostr: nostr_bus,
        events,
        timeline,
        has_radio: radio_factory.is_some(),
        radio_factory,
        relay_connector: connector,
        tasks: tokio::sync::Mutex::new(Vec::new()),
        running: Arc::new(AtomicBool::new(false)),
        identity_wiped: Arc::new(AtomicBool::new(false)),
    }
}

#[tokio::test]
async fn the_disabled_mesh_has_no_identity_until_it_is_enabled() {
    use crate::storage::{
        Database,
        repositories::{AttachmentRepository, MeshConversationRepository, MeshDeliveryRepository},
    };

    let dir = tempfile::tempdir().unwrap();
    let db = Arc::new(Database::open(&dir.path().join("mesh.db"), "testpass").unwrap());
    db.run_migrations().unwrap();
    let store = Arc::new(MeshIdentityStore::new(db.clone()));
    let radio = MockLink::shared();
    let mock = radio.clone();
    let service = MeshService::new(
        MeshDeps {
            key_store: Arc::new(KeyStore::new(db.clone())),
            binding_store: Arc::new(MeshBindingStore::new(db.clone())),
            private_channels: Arc::new(PrivateChannelStore::new(db.clone())),
            identity_store: store.clone(),
            storage: Arc::new(MemoryStorage::new()),
            messages: Arc::new(MessageRepository::new(db.clone())),
            conversations: Arc::new(MeshConversationRepository::new(db.clone())),
            deliveries: Arc::new(MeshDeliveryRepository::new(db.clone())),
            attachments: Arc::new(AttachmentRepository::new(db)),
            sealer: Arc::new(NoopSealer),
            relay_connector: None,
            radio_factory: Some(Arc::new(move || mock.clone() as Arc<dyn MeshLink>)),
        },
        MeshConfig::default(),
    )
    .unwrap();

    assert!(store.get().unwrap().is_none());
    assert!(service.local_peer().is_empty());
    assert!(service.fingerprint().is_empty());
    assert!(!radio.is_started());

    service.start().await.unwrap();
    assert_eq!(
        store.get().unwrap().unwrap().peer_id(),
        service.local_peer()
    );
    service.shutdown().await;
    assert!(service.local_peer().is_empty());
    assert!(!radio.is_started());
}

#[tokio::test]
async fn local_user_id_and_sender_attribution_track_disabled_scopes_and_rotation() {
    use crate::storage::{
        Database,
        repositories::{AttachmentRepository, MeshConversationRepository, MeshDeliveryRepository},
    };

    let dir = tempfile::tempdir().unwrap();
    let db = Arc::new(Database::open(&dir.path().join("mesh_m9.db"), "testpass").unwrap());
    db.run_migrations().unwrap();
    let store = Arc::new(MeshIdentityStore::new(db.clone()));
    let service = MeshService::new(
        MeshDeps {
            key_store: Arc::new(KeyStore::new(db.clone())),
            binding_store: Arc::new(MeshBindingStore::new(db.clone())),
            private_channels: Arc::new(PrivateChannelStore::new(db.clone())),
            identity_store: store,
            storage: Arc::new(MemoryStorage::new()),
            messages: Arc::new(MessageRepository::new(db.clone())),
            conversations: Arc::new(MeshConversationRepository::new(db.clone())),
            deliveries: Arc::new(MeshDeliveryRepository::new(db.clone())),
            attachments: Arc::new(AttachmentRepository::new(db)),
            sealer: Arc::new(NoopSealer),
            relay_connector: None,
            radio_factory: Some(Arc::new(|| MockLink::shared() as Arc<dyn MeshLink>)),
        },
        MeshConfig::default(),
    )
    .unwrap();

    let room = MeshConversation::Room;
    let dm = MeshConversation::Dm(PeerId::from_str("deadbeefdeadbeef"));
    let priv_ch = MeshConversation::PrivateChannel("grp-1".into());
    let geo_a = MeshConversation::Geohash("u4pruy".into());
    let geo_b = MeshConversation::Geohash("u4pruz".into());

    // 1. Disabled mesh: identity unset -> None for every scope (never hash empty PeerId).
    for conv in [&room, &dm, &priv_ch, &geo_a] {
        assert_eq!(service.local_user_id_for(conv), None);
    }
    let bogus_empty = mapping::peer_user_id(&PeerId::default());
    assert!(!service.is_local_sender(&room, &bogus_empty));

    // 2. Enable mesh -> Epoch 1: scopes resolve dynamically to their own identities.
    service.start().await.unwrap();
    let room_ep1 = service.local_user_id_for(&room).expect("room epoch 1");
    let dm_ep1 = service.local_user_id_for(&dm).expect("dm epoch 1");
    let priv_id = service.local_user_id_for(&priv_ch).expect("private channel");
    let geo_a_ep1 = service.local_user_id_for(&geo_a).expect("geohash a epoch 1");
    let geo_b_ep1 = service.local_user_id_for(&geo_b).expect("geohash b epoch 1");

    assert_eq!(room_ep1, dm_ep1);
    assert_ne!(priv_id, room_ep1, "private channel uses private_group_identity");
    assert_ne!(geo_a_ep1, room_ep1, "geohash uses per-cell chat_peer");
    assert_ne!(geo_a_ep1, geo_b_ep1, "distinct geohash cells derive distinct identities");

    assert!(service.is_local_sender(&room, &room_ep1));
    assert!(service.is_local_sender(&priv_ch, &priv_id));
    assert!(!service.is_local_sender(&priv_ch, &room_ep1));
    assert!(service.is_local_sender(&geo_a, &geo_a_ep1));
    assert!(!service.is_local_sender(&geo_a, &geo_b_ep1));

    // 3. Rotate to Epoch 2 via stop + restart (which advances broadcast epoch while
    // keeping private_group_identity stable).
    service.shutdown().await;
    assert_eq!(service.local_user_id_for(&room), None);
    assert_eq!(service.local_user_id_for(&priv_ch), None);
    assert_eq!(service.local_user_id_for(&geo_a), None);

    service.start().await.unwrap();
    let room_ep2 = service.local_user_id_for(&room).expect("room epoch 2");
    let priv_id_after = service.local_user_id_for(&priv_ch).expect("private after");
    let geo_a_ep2 = service.local_user_id_for(&geo_a).expect("geohash a epoch 2");

    assert_ne!(room_ep2, room_ep1, "rotation produces a new broadcast peer id");
    assert_ne!(geo_a_ep2, geo_a_ep1, "rotation derives a new geohash key");
    assert_eq!(priv_id_after, priv_id, "private_group_identity survives radio rotation");

    // Both current AND historical rotated epochs match `is_local_sender`.
    assert!(service.is_local_sender(&room, &room_ep2));
    assert!(service.is_local_sender(&room, &room_ep1));
    assert!(service.is_local_sender(&geo_a, &geo_a_ep2));
    assert!(service.is_local_sender(&geo_a, &geo_a_ep1));
    assert!(!service.is_local_sender(&geo_b, &geo_a_ep1));

    let stranger = mapping::peer_user_id(&PeerId::from_str("1111222233334444"));
    assert!(!service.is_local_sender(&room, &stranger));
    assert!(!service.is_local_sender(&geo_a, &stranger));

    // 4. Panic wipe clears both active identity and historical epochs.
    service.shutdown().await;
    service.panic_wipe().unwrap();
    assert_eq!(service.local_user_id_for(&room), None);
    assert!(!service.is_local_sender(&room, &room_ep1));
    assert!(!service.is_local_sender(&room, &room_ep2));
    assert!(!service.is_local_sender(&geo_a, &geo_a_ep1));
}

#[test]
fn sending_the_same_file_twice_allocates_different_stream_ids() {
    let service = service(Some(MockLink::shared()), None);
    service.set_public_chat(true);
    let mut commands = service.ble.rebind();
    let file = tempfile::NamedTempFile::new().unwrap();
    file.as_file()
        .set_len(MAX_SINGLE_PACKET_FILE_BYTES as u64 + 1)
        .unwrap();

    let mut send = || {
        service.send_file(file.path()).unwrap();
        let BleCommand::StreamedFile { manifest, .. } = commands.try_recv().unwrap() else {
            panic!("expected a streamed file command");
        };
        manifest
    };
    let first = send();
    let second = send();
    assert_eq!(first.sha256, second.sha256);
    assert_ne!(first.transfer_id, second.transfer_id);
}

#[tokio::test]
async fn account_switch_stops_mesh_transports_and_replaces_the_runtime() {
    let mesh = SharedMesh::new(|events| {
        Ok(service_with_events(
            Some(Arc::new(|| Arc::new(MockLink::new()))),
            None,
            events,
        ))
    })
    .unwrap();
    let old = mesh.get();
    old.start().await.unwrap();
    old.timeline.join_channel("old-channel");
    old.timeline.observe_channel("nearby-channel");
    assert_eq!(old.timeline.active_channels(), ["old-channel"]);
    assert_eq!(old.timeline.nearby_channels(), ["nearby-channel"]);
    old.nostr_state.with(|state| {
        state.joined.insert("old-cell".into());
    });
    let old_peer = old.local_peer();
    mesh.wipe_for_account_switch(|| {
        assert!(!old.is_running());
        assert!(old.router.send(RouterCommand::Wipe).is_err());
        assert!(old.nostr_state.with(|state| state.joined.is_empty()));
        assert!(old.timeline.active_channels().is_empty());
        old.events
            .send(MeshEvent::ChannelObserved("late-channel".into()));
        assert!(old.timeline.nearby_channels().is_empty());
        Ok(())
    })
    .await
    .unwrap();

    let next = mesh.get();
    assert_ne!(old_peer, next.local_peer());
    assert!(matches!(old.start().await, Err(MeshError::IdentityWiped)));
    next.start().await.unwrap();
    assert!(next.is_running());
    next.shutdown().await;
}

#[tokio::test]
async fn a_cancelled_account_switch_can_resume_its_original_mesh() {
    let mesh = SharedMesh::new(|events| {
        Ok(service_with_events(
            Some(Arc::new(|| Arc::new(MockLink::new()))),
            None,
            events,
        ))
    })
    .unwrap();
    let old = mesh.get();
    old.start().await.unwrap();
    let broadcast_peer = old.identity().unwrap().peer_id();
    let group_peer = old.private_group_identity().unwrap().peer_id();
    let (release, hold) = tokio::sync::oneshot::channel();
    old.tasks.lock().await.push(tokio::spawn(async move {
        hold.await.unwrap();
    }));

    let mut switch = Box::pin(mesh.wipe_for_account_switch(|| {
        panic!("a cancelled switch must not start wiping");
    }));
    assert!(futures::poll!(&mut switch).is_pending());
    drop(switch);
    release.send(()).unwrap();

    let resumed = mesh.get();
    assert!(Arc::ptr_eq(&old, &resumed));
    resumed.start().await.unwrap();
    assert!(resumed.is_running());
    // Re-enabling rotates the public identity while private groups keep their key.
    assert_ne!(broadcast_peer, resumed.identity().unwrap().peer_id());
    assert_eq!(
        group_peer,
        resumed.private_group_identity().unwrap().peer_id()
    );
    resumed.shutdown().await;
}

#[tokio::test]
async fn the_mesh_can_be_stopped_and_started_again() {
    // What the user's switch needs, and what neither half of this used to do.
    //
    // `start` once consumed a one-shot `Pending`, so a second call returned
    // `Ok(())` having started nothing. That was fixed with `CommandBus` — and
    // the test passed while the feature was still broken, because the service
    // kept *one radio* for its lifetime and handed the same stopped object to
    // the new runtime. A phone refused it outright: "this link layer has been
    // stopped; construct a new AndroidLink to restart".
    //
    // The mock hid that by being more permissive than production. It refuses a
    // second start now, so a service that reuses a radio fails here rather than
    // on somebody's phone — and this test supplies fresh radios, which is what
    // `start` does for real via `platform_radio`.
    let built: Arc<Mutex<Vec<Arc<MockLink>>>> = Arc::new(Mutex::new(Vec::new()));
    let radios = Arc::clone(&built);
    let factory: Arc<dyn Fn() -> Arc<dyn MeshLink> + Send + Sync> = Arc::new(move || {
        let radio = MockLink::shared();
        radios.lock().push(Arc::clone(&radio));
        radio as Arc<dyn MeshLink>
    });
    let service = service_with_radio_factory(
        Some(factory),
        Some(Arc::new(LoopbackConnector::new()) as Arc<dyn RelayConnector>),
    );
    service.set_public_chat(true);

    async fn settle() {
        tokio::task::yield_now().await;
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;
    }

    service.start().await.expect("start");
    let first = service.identity().unwrap();
    settle().await;
    assert!(service.is_running());
    assert_eq!(built.lock().len(), 1, "one radio built for the first start");
    assert!(built.lock()[0].is_started(), "and it is up");

    service.shutdown().await;
    assert!(!service.is_running());

    service.start().await.expect("restart");
    let second = service.identity().unwrap();
    assert_ne!(first.peer_id(), second.peer_id());
    assert_ne!(first.static_public(), second.static_public());
    assert_ne!(first.signing_public(), second.signing_public());
    assert_ne!(first.fingerprint(), second.fingerprint());
    settle().await;
    assert!(service.is_running(), "a stopped mesh starts again");
    assert_eq!(
        built.lock().len(),
        2,
        "a *new* radio, because stopping one is terminal on both real link layers"
    );
    assert!(
        built.lock()[1].is_started(),
        "and the radio is up again, not merely the flag"
    );

    // And a command sent after the restart reaches the new runtime rather
    // than the channel the stopped one took with it.
    service
        .send_room("still here")
        .expect("a send after a restart is routed");
    service
        .router
        .send_private(
            "after restart".into(),
            PeerId::from_str("bbbbbbbbbbbbbbbb"),
            "Bob".into(),
            "restart-router-test".into(),
        )
        .await
        .expect("the private-message router also survives restart");

    service.shutdown().await;
    assert!(!service.is_running());
}

#[tokio::test]
async fn it_starts_and_stops_with_both_transports_mocked() {
    let radio = MockLink::shared();
    let service = service(
        Some(Arc::clone(&radio) as Arc<dyn MeshLink>),
        Some(Arc::new(LoopbackConnector::new()) as Arc<dyn RelayConnector>),
    );
    service.start().await.expect("start");
    // Give the runtimes a turn so the radio actually comes up.
    tokio::task::yield_now().await;
    tokio::time::sleep(std::time::Duration::from_millis(30)).await;
    assert!(radio.is_started(), "the radio was started");
    service.shutdown().await;
}

#[tokio::test]
async fn starting_twice_is_a_no_op_rather_than_a_second_stack() {
    let radio = MockLink::shared();
    let service = service(Some(Arc::clone(&radio) as Arc<dyn MeshLink>), None);
    service.start().await.expect("first start");
    service.start().await.expect("second start");
    assert_eq!(
        service.tasks.lock().await.len(),
        1,
        "one radio task, not two"
    );
    service.shutdown().await;
}

#[tokio::test]
async fn it_constructs_and_runs_with_no_radio_at_all() {
    // The supported configuration on Windows and every other target with no
    // MeshLink implementation.
    let service = service(
        None,
        Some(Arc::new(OfflineConnector) as Arc<dyn RelayConnector>),
    );
    service.set_public_chat(true);
    service.start().await.expect("start");
    assert!(matches!(
        service.send_room("hello"),
        Err(MeshError::NoRadio)
    ));
    assert!(matches!(service.announce_now(), Err(MeshError::NoRadio)));
    // The Nostr half still works.
    service.set_bridge_mode(true);
    assert!(service.join_geohash("u4pruy").is_ok());
    service.shutdown().await;
}

#[tokio::test]
async fn relay_connections_follow_the_explicit_bridge_setting() {
    let service = service(None, Some(Arc::new(LoopbackConnector::new())));
    service.start().await.unwrap();
    assert!(matches!(
        service.join_geohash("u4pruy"),
        Err(MeshError::BridgeModeDisabled)
    ));
    tokio::time::sleep(std::time::Duration::from_millis(30)).await;
    assert_eq!(service.status().connected_relays, 0);

    let wait_for_relay_count = |connected| {
        let service = &service;
        async move {
            tokio::time::timeout(std::time::Duration::from_secs(2), async {
                while (service.status().connected_relays > 0) != connected {
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("relay status follows bridge mode");
        }
    };

    service.set_bridge_mode(true);
    wait_for_relay_count(true).await;
    service.set_bridge_mode(false);
    wait_for_relay_count(false).await;
    service.set_bridge_mode(true);
    wait_for_relay_count(true).await;
    service.panic_wipe().expect("wipe test service");
    wait_for_relay_count(false).await;
    service.shutdown().await;
}

#[tokio::test]
async fn a_restarted_mesh_rejoins_the_cells_its_sidebar_kept() {
    let connector = Arc::new(LoopbackConnector::new());
    let service = service(None, Some(connector.clone()));
    service.set_bridge_mode(true);
    let wait_until_joined = || {
        let service = &service;
        let connector = &connector;
        async move {
            tokio::time::timeout(std::time::Duration::from_secs(2), async {
                while service.joined_geohashes() != ["u4pruy"]
                    || !connector
                        .sent
                        .lock()
                        .iter()
                        .any(|frame| frame.contains("geo:u4pruy") && frame.contains("REQ"))
                {
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("the runtime subscribes to the cell");
        }
    };

    service.start().await.unwrap();
    assert!(matches!(
        service.send_geohash("u4pruy", "before joining"),
        Err(MeshError::GeohashNotJoined)
    ));
    service.join_geohash("u4pruy").unwrap();
    wait_until_joined().await;
    service.shutdown().await;
    assert!(
        service.joined_geohashes().is_empty(),
        "no subscription outlives its runtime"
    );
    assert_eq!(service.timeline.geohash_cells(), ["u4pruy"]);

    connector.sent.lock().clear();
    service.start().await.unwrap();
    wait_until_joined().await;
    service.shutdown().await;
}

#[tokio::test]
async fn leaving_a_geohash_while_stopped_or_without_relays_forgets_it_durably() {
    use crate::storage::{
        Database,
        repositories::{AttachmentRepository, MeshConversationRepository, MeshDeliveryRepository},
    };

    let dir = tempfile::tempdir().expect("temp dir");
    let db = Arc::new(Database::open(&dir.path().join("mesh.db"), "testpass").expect("open"));
    db.run_migrations().expect("migrations");

    let build_service = |connector: Option<Arc<dyn RelayConnector>>| {
        let mut config = MeshConfig::default();
        config.relays = vec!["wss://relay.example".into()];
        let service = MeshService::new(
            MeshDeps {
                key_store: Arc::new(KeyStore::new(db.clone())),
                binding_store: Arc::new(MeshBindingStore::new(db.clone())),
                private_channels: Arc::new(PrivateChannelStore::new(db.clone())),
                identity_store: Arc::new(MeshIdentityStore::new(db.clone())),
                storage: Arc::new(MemoryStorage::new()),
                messages: Arc::new(MessageRepository::new(db.clone())),
                conversations: Arc::new(MeshConversationRepository::new(db.clone())),
                deliveries: Arc::new(MeshDeliveryRepository::new(db.clone())),
                attachments: Arc::new(AttachmentRepository::new(db.clone())),
                sealer: Arc::new(NoopSealer),
                relay_connector: connector,
                radio_factory: None,
            },
            config,
        )
        .expect("build service");
        service.set_bridge_mode(true);
        service
    };

    let connector = Arc::new(LoopbackConnector::new());
    let service = build_service(Some(connector.clone()));
    service.start().await.expect("start");
    service.join_geohash("u4pruy").expect("join");
    service.join_geohash("u4pruz").expect("join");
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while service.joined_geohashes().len() != 2 {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("both cells joined");
    service.shutdown().await;
    assert_eq!(service.timeline.geohash_cells().len(), 2);

    // 1. Stopped service: leave_geohash must succeed, persist the removal, and emit GeohashLeft.
    let mut events = service.subscribe();
    service
        .leave_geohash("u4pruy")
        .expect("leave_geohash succeeds while stopped");
    assert!(matches!(
        events.try_recv(),
        Ok(MeshEvent::GeohashLeft(ref cell)) if cell == "u4pruy"
    ));
    assert_eq!(service.timeline.geohash_cells(), ["u4pruz"]);

    // 2. Running service with no relay connector (nostr_rx dropped): same durable behavior.
    let offline_service = build_service(None);
    offline_service.start().await.expect("start offline");
    let mut offline_events = offline_service.subscribe();
    offline_service
        .leave_geohash("u4pruz")
        .expect("leave_geohash succeeds without relay connector");
    assert!(matches!(
        offline_events.try_recv(),
        Ok(MeshEvent::GeohashLeft(ref cell)) if cell == "u4pruz"
    ));
    assert!(offline_service.timeline.geohash_cells().is_empty());
    offline_service.shutdown().await;

    // 3. Reopening a fresh service with bridge mode enabled must NOT rejoin either left cell.
    connector.sent.lock().clear();
    let restarted = build_service(Some(connector.clone()));
    assert!(restarted.timeline.geohash_cells().is_empty());
    restarted.start().await.expect("restart");
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    assert!(restarted.joined_geohashes().is_empty());
    assert!(
        !connector
            .sent
            .lock()
            .iter()
            .any(|frame| frame.contains("geo:u4pruy") || frame.contains("geo:u4pruz"))
    );
    restarted.shutdown().await;
}

#[tokio::test]
async fn it_constructs_and_runs_with_no_relay_connector() {
    let radio = MockLink::shared();
    let service = service(Some(Arc::clone(&radio) as Arc<dyn MeshLink>), None);
    service.set_public_chat(true);
    service.start().await.expect("start");
    assert!(matches!(
        service.join_geohash("u4pruy"),
        Err(MeshError::NoRelayConnector)
    ));
    assert!(matches!(
        service.send_geohash("u4pruy", "hi"),
        Err(MeshError::NoRelayConnector)
    ));
    assert!(service.send_room("hello").is_ok());
    service.shutdown().await;
}

#[tokio::test]
async fn empty_messages_never_reach_the_wire() {
    let radio = MockLink::shared();
    let service = service(Some(Arc::clone(&radio) as Arc<dyn MeshLink>), None);
    service.set_public_chat(true);
    assert!(matches!(
        service.send_room("   "),
        Err(MeshError::EmptyContent)
    ));
    assert!(matches!(
        service.send_room(""),
        Err(MeshError::EmptyContent)
    ));
    let peer = PeerId::from_str("bbbbbbbbbbbbbbbb");
    assert!(matches!(
        service.send_dm(&peer, "\n\t ").await,
        Err(MeshError::EmptyContent)
    ));
}

/// A file of `bytes` zero bytes, in a temp dir deleted when the test ends.
fn temp_file(name: &str, bytes: usize) -> std::path::PathBuf {
    let dir = tempfile::tempdir().expect("temp dir");
    let path = dir.path().join(name);
    std::fs::write(&path, vec![0x5A; bytes]).expect("write");
    crate::test_tempdir::hold(dir);
    path
}

/// A file of `bytes` length that occupies almost no disk.
///
/// The size refusal is made against `metadata().len()` precisely so that a
/// multi-gigabyte pick is refused without being read, which means a sparse
/// file exercises it exactly as a real one would — and a real 16 MiB temp
/// file per test run is 16 MiB of pointless IO.
fn sparse_file(name: &str, bytes: u64) -> std::path::PathBuf {
    let dir = tempfile::tempdir().expect("temp dir");
    let path = dir.path().join(name);
    std::fs::File::create(&path)
        .expect("create")
        .set_len(bytes)
        .expect("set_len");
    crate::test_tempdir::hold(dir);
    path
}

#[tokio::test]
async fn a_file_over_one_packet_is_chunked_rather_than_refused_or_truncated() {
    // The P9 size fork. A single `FileTransfer` packet above this size cannot
    // be reassembled inside `FRAGMENT_LIFETIME_SECS` at any goodput this
    // radio reaches — the assembly is evicted at 30 s measured from its first
    // fragment, whatever its progress — so sending one would spend minutes of
    // airtime on a packet that can never complete. Chunking is the only thing
    // that delivers it, and this is where that decision is made.
    let radio = MockLink::shared();
    let service = service(Some(Arc::clone(&radio) as Arc<dyn MeshLink>), None);
    service.set_public_chat(true);

    let path = temp_file("chunk-me.bin", MAX_SINGLE_PACKET_FILE_BYTES + 1);
    assert!(
        service.send_file(&path).is_ok(),
        "above one packet's worth is streamed, not refused"
    );

    // Exactly at the threshold still rides one packet, which is what keeps
    // interop with real bitchat for everything small.
    let path = temp_file("one-packet.bin", MAX_SINGLE_PACKET_FILE_BYTES);
    assert!(service.send_file(&path).is_ok());
}

#[tokio::test]
async fn a_file_over_the_time_cap_is_refused_because_nobody_would_wait_for_it() {
    // Once nothing buffers the whole file, memory stops being the ceiling and
    // *time* becomes it. The refusal is against the declared length, before a
    // byte is read.
    let radio = MockLink::shared();
    let service = service(Some(Arc::clone(&radio) as Arc<dyn MeshLink>), None);
    service.set_public_chat(true);

    let path = sparse_file("far-too-big.bin", MAX_STREAMED_FILE_BYTES as u64 + 1);
    match service.send_file(&path) {
        Err(MeshError::FileTooLarge { size, max }) => {
            assert_eq!(size, MAX_STREAMED_FILE_BYTES as u64 + 1);
            assert_eq!(max, MAX_STREAMED_FILE_BYTES);
        }
        other => panic!("expected a refusal, got {other:?}"),
    }
}

#[tokio::test]
async fn the_transfer_estimate_is_honest_about_what_a_large_file_costs() {
    // P7's rule: never offer what the radio cannot deliver. A file that takes
    // twenty minutes should be presented as taking twenty minutes, and this is
    // the number a surface would show.
    let service = service(None, None);
    let (fast, slow) = service.file_transfer_estimate_secs(8 * 1024 * 1024);
    assert!(slow > fast, "the pessimistic figure is the slower one");
    assert!(
        fast > 10 * 60,
        "8 MiB is more than ten minutes even at the optimistic rate, got {fast}s"
    );

    // And a small file is seconds, so the estimate is not uniformly alarming.
    let (fast, _) = service.file_transfer_estimate_secs(4 * 1024);
    assert!(fast < 5, "a 4 KiB file is not a commitment, got {fast}s");
}

#[tokio::test]
async fn an_empty_file_never_reaches_the_wire() {
    // `BitchatFilePacket::decode` rejects an empty content TLV outright, so an
    // empty file is airtime spent on a packet nobody can accept.
    let radio = MockLink::shared();
    let service = service(Some(Arc::clone(&radio) as Arc<dyn MeshLink>), None);
    service.set_public_chat(true);
    let path = temp_file("empty.bin", 0);
    assert!(matches!(
        service.send_file(&path),
        Err(MeshError::EmptyContent)
    ));
}

#[tokio::test]
async fn a_file_that_is_not_there_says_so_with_its_path() {
    // The two i/o failures this error covers are opposites — a send cannot
    // read what the user picked, a receive cannot write to the attachments
    // directory — and without the path the message cannot tell them apart.
    let radio = MockLink::shared();
    let service = service(Some(Arc::clone(&radio) as Arc<dyn MeshLink>), None);
    service.set_public_chat(true);
    match service.send_file(std::path::Path::new("/nonexistent/nope.bin")) {
        Err(MeshError::FileIo { path, .. }) => {
            assert_eq!(path, "/nonexistent/nope.bin");
        }
        other => panic!("expected an i/o error naming the file, got {other:?}"),
    }
}

#[tokio::test]
async fn a_sent_file_lands_in_the_room_as_a_broadcast_and_not_as_sent() {
    // Same reason as `send_room`: nobody acknowledges a room file, so there is
    // no later event to correct the state with, and a message with no recorded
    // state falls through to the converter's one-to-one word "sent" — which
    // claims an arrival from a recipient the message never had.
    let radio = MockLink::shared();
    let service = service(Some(Arc::clone(&radio) as Arc<dyn MeshLink>), None);
    service.set_public_chat(true);
    service.start().await.expect("start");
    let path = temp_file("note.bin", 32);

    service.send_file(&path).expect("queued");
    // The send is a queue submission; the runtime mirrors the row.
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;

    let history = service
        .history(&MeshConversation::Room, None, 50)
        .expect("history");
    assert_eq!(history.len(), 1, "the sender's own copy of the file");
    assert_eq!(
        history[0].delivery_status,
        MeshDelivery::Broadcast.as_str(),
        "a room file has no recipient to have been \"sent\" to"
    );
    assert_ne!(history[0].delivery_status, "sent");
    assert_eq!(
        mapping::attachments_of(&history[0]).len(),
        1,
        "the sender must be able to open what they just sent"
    );
    service.shutdown().await;
}

#[tokio::test]
async fn sending_a_file_with_no_radio_fails_instead_of_queueing_forever() {
    let service = service(None, None);
    service.set_public_chat(true);
    let path = temp_file("note.bin", 32);
    assert!(matches!(service.send_file(&path), Err(MeshError::NoRadio)));
}

#[tokio::test]
async fn a_geohash_that_is_not_a_geohash_is_refused_before_it_is_published() {
    let service = service(
        None,
        Some(Arc::new(OfflineConnector) as Arc<dyn RelayConnector>),
    );
    assert!(matches!(
        service.join_geohash("not a geohash!"),
        Err(MeshError::InvalidGeohash(_))
    ));
    assert!(matches!(
        service.send_geohash("!!!", "hi"),
        Err(MeshError::InvalidGeohash(_))
    ));
}

#[tokio::test]
async fn a_dm_to_an_unroutable_peer_fails_instead_of_queueing_forever() {
    // No radio, no relay connector: nothing can carry anything.
    let service = service(None, None);
    let peer = PeerId::from_str("bbbbbbbbbbbbbbbb");
    assert!(matches!(
        service.send_dm(&peer, "hello").await,
        Err(MeshError::Unroutable(_))
    ));
}

#[tokio::test]
async fn a_dm_is_mirrored_into_the_timeline_before_it_is_routed() {
    let radio = MockLink::shared();
    let service = service(Some(Arc::clone(&radio) as Arc<dyn MeshLink>), None);
    let mut events = service.subscribe();
    let peer = PeerId::from_str("bbbbbbbbbbbbbbbb");

    let delivery = service.send_dm(&peer, "hello").await.expect("routed");
    // Nothing is connected, so nothing can carry it — and the router says so
    // rather than pretending.
    assert_eq!(delivery, MeshDelivery::Unreachable);

    match events.try_recv() {
        Ok(MeshEvent::Message(message)) => {
            assert!(message.is_local);
            assert_eq!(message.conversation, MeshConversation::Dm(peer.clone()));
            assert_eq!(
                message.message.conversation_type,
                ConversationType::MeshDm,
                "a 1:1 mesh conversation is MeshDm, not Mesh"
            );
            assert_eq!(mapping::text_of(&message.message), Some("hello"));
        }
        other => panic!("expected the local mirror first, got {other:?}"),
    }
}

#[tokio::test]
async fn a_sent_dm_is_on_disk_by_the_time_send_returns() {
    // No server echo will ever bring this message back, so the local copy is
    // the message — and it has to survive a restart mid-delivery.
    let radio = MockLink::shared();
    let service = service(Some(Arc::clone(&radio) as Arc<dyn MeshLink>), None);
    let peer = PeerId::from_str("bbbbbbbbbbbbbbbb");

    service.send_dm(&peer, "hello").await.expect("routed");

    let conversation = MeshConversation::Dm(peer.clone());
    let history = service.history(&conversation, None, 50).expect("history");
    assert_eq!(history.len(), 1);
    assert_eq!(mapping::text_of(&history[0]), Some("hello"));
    assert_eq!(history[0].conversation_type, ConversationType::MeshDm);
    // The state is the mesh's own, and it is durable: it used to live only
    // on the event stream, so reopening the conversation brought a message
    // back as a plain server-style "sent" no matter what had really happened
    // to it. Nothing here can carry the message, so it is waiting.
    assert_eq!(
        history[0].delivery_status,
        MeshDelivery::Unreachable.as_str(),
        "mesh delivery state must survive a reload, in the mesh's vocabulary"
    );
    assert_ne!(
        history[0].delivery_status, "sent",
        "the server's \"sent\" means a server accepted it, which never happened"
    );

    // Typing the same text twice is two messages, not a duplicate: each send
    // mints its own wire ID. Dedup keys on that ID, and a resend carrying an
    // ID we already stored collapses onto the existing row instead — see
    // `timeline::tests::the_same_message_arriving_three_ways_is_stored_once`.
    service.send_dm(&peer, "hello").await.expect("routed");
    let history = service.history(&conversation, None, 50).expect("history");
    assert_eq!(history.len(), 2);
}

#[tokio::test]
async fn public_chat_is_disabled_by_default_independently_of_mesh() {
    let service = service(Some(MockLink::shared() as Arc<dyn MeshLink>), None);
    service.start().await.unwrap();
    assert!(!service.public_chat_enabled());
    assert!(service.conversations().unwrap().is_empty());
    assert!(
        service
            .timeline
            .conversation_for(&MeshConversation::Room.conversation_id())
            .is_none()
    );
    assert!(matches!(
        service.send_room("hello"),
        Err(MeshError::PublicChatDisabled)
    ));
    assert!(matches!(
        service.join_channel("local"),
        Err(MeshError::PublicChatDisabled)
    ));
    assert!(matches!(
        service.send_channel("local", "hello"),
        Err(MeshError::PublicChatDisabled)
    ));
    assert!(matches!(
        service.send_file(std::path::Path::new("example.txt")),
        Err(MeshError::PublicChatDisabled)
    ));
    service.shutdown().await;
}

#[tokio::test]
async fn the_public_room_is_a_conversation_before_anything_has_happened() {
    let service = service(None, None);
    service.set_public_chat(true);
    let conversations = service.conversations().expect("conversations");
    assert_eq!(conversations.len(), 1, "just the public room");
    assert_eq!(conversations[0].conversation_type, ConversationType::Mesh);
    assert!(
        conversations[0].owner_id.is_none(),
        "no server account owns the mesh room"
    );
    assert!(conversations[0].my_role.is_empty());
}

#[tokio::test]
async fn a_dm_shows_up_in_the_sidebar_once_it_has_been_used() {
    let radio = MockLink::shared();
    let service = service(Some(Arc::clone(&radio) as Arc<dyn MeshLink>), None);
    service.set_public_chat(true);
    let peer = PeerId::from_str("bbbbbbbbbbbbbbbb");
    service.send_dm(&peer, "hello").await.expect("routed");

    let conversations = service.conversations().expect("conversations");
    assert_eq!(conversations.len(), 2, "the room and the dm");
    let dm = conversations
        .iter()
        .find(|c| c.conversation_type == ConversationType::MeshDm)
        .expect("the dm");
    assert_eq!(
        dm.id,
        MeshConversation::Dm(peer).conversation_id().to_string()
    );
    assert_eq!(dm.unread_count, 0, "our own message is already read");
}

#[tokio::test]
async fn dm_sidebar_verification_follows_the_current_owners_binding() {
    let service = service(None, None);
    let owner = UserId::new();
    let remote = MeshIdentity::generate(&mut crate::crypto::os_rng());
    let peer = remote.peer_id();
    let announcement = chatter_mesh::tlv::announce::AnnouncementPacket::new(
        "nearby".into(),
        remote.static_public().to_vec(),
        remote.signing_public().to_vec(),
        None,
        None,
        None,
    );
    service.state.with(|state| {
        assert!(state.peers.pair_noise_identity(
            &peer,
            &remote.static_public(),
            &remote.signing_public(),
            now_millis(),
            chatter_mesh_link::registry::PairingKey::new([42; 32], true),
        ));
        state
            .peers
            .upsert_verified_announce(&peer, &announcement, true, now_millis());
    });
    let id = service.open_dm(&peer).unwrap();
    let check = |viewer, verified, label: &str| {
        let row = service.sidebar_row_for(viewer, &id).unwrap().unwrap();
        assert!(row.reachable);
        assert_eq!(row.verified, verified);
        assert_eq!(row.binding_label, label);
    };
    // A verified radio nickname alone must never grant account verification.
    assert!(service.peers()[0].verified);
    check(Some(owner), false, PeerBinding::Unverified.label());
    let now = now_secs();
    let store = &service.binding_store;
    let owner_id = owner.to_string();
    store.offer(&owner_id, &peer, now).unwrap();
    check(Some(owner), false, PeerBinding::BindingOffered.label());

    // Seed the persisted result at the same boundary used after QR verification.
    let proof = BindingV1 {
        account_id: *Uuid::new_v4().as_bytes(),
        device_id: 1,
        signal_identity: [1; 33],
        mesh_static: remote.static_public(),
        mesh_signing: remote.signing_public(),
        handshake_hash: [2; 32],
        sender_nonce: [3; 16],
        recipient_nonce: [4; 16],
        created_at: now,
        expires_at: now + PROOF_TTL_SECS,
        generation: 1,
        account_signature: [0; 64],
        mesh_signature: [0; 64],
    };
    store
        .accept(
            &owner_id,
            &peer,
            &proof,
            BindingMethod::InPersonQr,
            now,
            true,
        )
        .unwrap();
    check(Some(owner), true, "Verified Chatter contact");
    check(Some(UserId::new()), false, PeerBinding::Unverified.label());
    check(None, false, PeerBinding::Unverified.label());
    store.observe_live_key(&owner_id, &peer, &[0; 32]).unwrap();
    check(Some(owner), false, PeerBinding::KeyChanged.label());
}

#[tokio::test]
async fn a_message_is_trimmed_before_it_is_sent() {
    let radio = MockLink::shared();
    let service = service(Some(Arc::clone(&radio) as Arc<dyn MeshLink>), None);
    let mut events = service.subscribe();
    let peer = PeerId::from_str("bbbbbbbbbbbbbbbb");
    service.send_dm(&peer, "  hello  ").await.expect("routed");
    match events.try_recv() {
        Ok(MeshEvent::Message(message)) => {
            assert_eq!(mapping::text_of(&message.message), Some("hello"));
        }
        other => panic!("expected a message, got {other:?}"),
    }
}

#[tokio::test]
async fn read_receipts_refuse_a_peer_no_transport_can_reach() {
    let service = service(None, None);
    let peer = PeerId::from_str("bbbbbbbbbbbbbbbb");
    assert!(matches!(
        service.mark_read(&peer, "MSG-1"),
        Err(MeshError::Unroutable(_))
    ));
}

#[tokio::test]
async fn the_local_identity_is_stable_and_self_consistent() {
    let service = service(None, None);
    assert_eq!(service.local_peer(), service.local_peer());
    assert_eq!(service.fingerprint().len(), 64, "SHA-256 as hex");
    assert!(service.local_peer().is_hex());
}

#[tokio::test]
async fn message_ids_are_unique_and_uppercase() {
    let a = new_message_id();
    let b = new_message_id();
    assert_ne!(a, b);
    assert_eq!(a, a.to_uppercase());
}

#[tokio::test]
async fn a_fresh_service_reports_nothing_connected() {
    let service = service(None, None);
    let status = service.status();
    assert!(!status.radio_running);
    assert_eq!(status.connected_links, 0);
    assert_eq!(status.connected_relays, 0);
    assert!(service.peers().is_empty());
    assert!(service.joined_geohashes().is_empty());
}

#[tokio::test]
async fn direct_group_invite_uses_only_the_noise_pinned_roster_key() {
    let service = service(None, None);
    let channel_id = service.create_private_channel("private").unwrap();
    let owner = MeshIdentity::generate(&mut crate::crypto::os_rng());
    let competing = MeshIdentity::generate(&mut crate::crypto::os_rng());
    let peer = owner.peer_id();
    let announcement = chatter_mesh::tlv::announce::AnnouncementPacket::new(
        "unproven".into(),
        owner.static_public().to_vec(),
        competing.signing_public().to_vec(),
        None,
        None,
        None,
    );
    service.state.with(|state| {
        state
            .peers
            .upsert_verified_announce(&peer, &announcement, true, now_millis());
    });
    assert!(
        service
            .invite_private_channel_direct(&channel_id, &peer)
            .is_err()
    );
    assert!(
        service
            .private_channels
            .load(&channel_id)
            .unwrap()
            .unwrap()
            .member_key(&peer)
            .is_none()
    );
    assert!(service.state.with(|state| state.peers.pin_noise_identity(
        &peer,
        &owner.static_public(),
        &owner.signing_public(),
        now_millis(),
    )));
    assert!(
        service
            .invite_private_channel_direct(&channel_id, &peer)
            .is_err()
    );
    service.state.with(|state| {
        assert!(state.peers.pair_noise_identity(
            &peer,
            &owner.static_public(),
            &owner.signing_public(),
            now_millis(),
            chatter_mesh_link::registry::PairingKey::new([42; 32], true)
        ));
        assert!(
            state
                .peers
                .bind_private_group_keys(&peer, (owner.static_public(), owner.signing_public()))
        );
    });
    service
        .invite_private_channel_direct(&channel_id, &peer)
        .unwrap();
    let roster = service.private_channels.load(&channel_id).unwrap().unwrap();
    let member = roster
        .members
        .iter()
        .find(|member| member.peer == peer.as_str())
        .unwrap();
    assert_eq!(member.signing_key, owner.signing_public());
    assert_ne!(member.nickname, "unproven");
}
