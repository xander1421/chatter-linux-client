/// Give `client` a usable session with `(user, device)` whose remote
/// registration id is `registration_id`, as a bundle fetch would.
async fn store_session(
    client: &crate::client::ChatterClient,
    user: UserId,
    device: u32,
    registration_id: u32,
) {
    use libsignal_protocol::{
        DeviceId, IdentityKeyPair, InMemSignalProtocolStore, KeyPair, PreKeyBundle,
        ProtocolAddress, SessionStore, initiate_session, kem,
    };
    use rand::SeedableRng;
    let mut rng =
        rand::rngs::StdRng::seed_from_u64(u64::from(registration_id) << 8 | u64::from(device));
    let mut ours = InMemSignalProtocolStore::new(IdentityKeyPair::generate(&mut rng), 1).unwrap();
    let theirs = IdentityKeyPair::generate(&mut rng);
    let signed = KeyPair::generate(&mut rng);
    let kyber = kem::KeyPair::generate(kem::KeyType::Kyber1024, &mut rng);
    let sign = |key: &[u8], rng: &mut rand::rngs::StdRng| {
        theirs
            .private_key()
            .calculate_signature(key, rng)
            .unwrap()
            .to_vec()
    };
    let device_id = DeviceId::try_from(device).unwrap();
    let bundle = PreKeyBundle::new(
        registration_id,
        device_id,
        None,
        1u32.into(),
        signed.public_key,
        sign(&signed.public_key.serialize(), &mut rng),
        1u32.into(),
        kyber.public_key.clone(),
        sign(&kyber.public_key.serialize(), &mut rng),
        *theirs.identity_key(),
    )
    .unwrap();
    let address = ProtocolAddress::new(user.to_string(), device_id);
    let local = ProtocolAddress::new("me".into(), DeviceId::try_from(1u32).unwrap());
    let mut identities = ours.clone();
    initiate_session(
        &address,
        &local,
        &mut ours,
        &mut identities,
        &bundle,
        std::time::SystemTime::now(),
        &mut rng,
    )
    .await
    .unwrap();
    let record = ours.load_session(&address).await.unwrap().unwrap();
    client
        .signal()
        .key_store
        .store_session(&format!("{user}:{device}"), &record.serialize().unwrap())
        .unwrap();
}

/// The outcome of an SKDM deposit that reached `devices`, each
/// `(device, registration id of the session that encrypted to it)`.
fn reached(devices: &[(u32, u32)]) -> super::super::server_dm::DepositOutcome {
    super::super::server_dm::DepositOutcome {
        delivered: devices.len(),
        deposits: devices.iter().map(|&(d, _)| (d, 0)).collect(),
        registration_ids: devices.iter().copied().collect(),
        ..Default::default()
    }
}

async fn record_current_holders(
    service: &MessageService,
    channel: &ChannelId,
    member: &str,
    outcome: &super::super::server_dm::DepositOutcome,
) {
    let key = service
        .create_sender_key_for_channel(channel)
        .await
        .unwrap();
    service
        .record_sender_key_holders(channel, &key, member, outcome)
        .await;
}

mod private_wire_fixture {
    use crate::domain::UserId;
    use chatter_proto::chat_v1 as pb;
    use rand::{SeedableRng, rngs::StdRng};
    use std::{
        collections::VecDeque,
        convert::Infallible,
        pin::Pin,
        task::{Context, Poll},
    };
    use tonic::body::Body;

    struct GrpcFrames(VecDeque<http_body::Frame<bytes::Bytes>>);
    impl http_body::Body for GrpcFrames {
        type Data = bytes::Bytes;
        type Error = Infallible;

        fn poll_frame(
            mut self: Pin<&mut Self>,
            _: &mut Context<'_>,
        ) -> Poll<Option<Result<http_body::Frame<Self::Data>, Self::Error>>> {
            Poll::Ready(self.0.pop_front().map(Ok))
        }
    }

    pub(super) fn grpc_reply(response: impl prost::Message) -> http::Response<Body> {
        let mut body = vec![0];
        body.extend_from_slice(&(response.encoded_len() as u32).to_be_bytes());
        response.encode(&mut body).unwrap();
        let mut trailers = http::HeaderMap::new();
        trailers.insert("grpc-status", "0".parse().unwrap());
        http::Response::builder()
            .header("content-type", "application/grpc")
            .body(Body::new(GrpcFrames(VecDeque::from([
                http_body::Frame::data(body.into()),
                http_body::Frame::trailers(trailers),
            ]))))
            .unwrap()
    }

    pub(super) async fn read_grpc_request<M: prost::Message + Default>(body: Body) -> M {
        M::decode(read_wire(body).await.as_slice()).unwrap()
    }

    pub(super) async fn read_wire(mut body: Body) -> Vec<u8> {
        use http_body::Body as _;
        let mut wire = Vec::new();
        while let Some(frame) =
            futures::future::poll_fn(|cx| Pin::new(&mut body).poll_frame(cx)).await
        {
            if let Ok(data) = frame.unwrap().into_data() {
                wire.extend_from_slice(&data);
            }
        }
        wire.split_off(5)
    }

    pub(super) fn repair_bundle(
        owner: UserId,
        registration_id: u32,
        rng: &mut StdRng,
    ) -> pb::SignalPreKeyBundle {
        use libsignal_protocol::{IdentityKeyPair, KeyPair, kem};
        use pb::signal_pre_key_bundle::{KyberPreKeyRecord, SignedPreKeyRecord};

        let identity =
            IdentityKeyPair::generate(&mut StdRng::seed_from_u64(owner.as_uuid().as_u128() as u64));
        let signed = KeyPair::generate(rng).public_key.serialize().to_vec();
        let kyber = kem::KeyPair::generate(kem::KeyType::Kyber1024, rng)
            .public_key
            .serialize()
            .to_vec();
        pb::SignalPreKeyBundle {
            identity_key: identity.identity_key().serialize().to_vec(),
            registration_id,
            device_id: 1,
            signed_prekey: Some(SignedPreKeyRecord {
                id: 17,
                signature: identity
                    .private_key()
                    .calculate_signature(&signed, rng)
                    .unwrap()
                    .to_vec(),
                public_key: signed,
                timestamp: 1,
            }),
            kyber_prekey: Some(KyberPreKeyRecord {
                id: 18,
                signature: identity
                    .private_key()
                    .calculate_signature(&kyber, rng)
                    .unwrap()
                    .to_vec(),
                public_key: kyber,
                timestamp: 1,
            }),
            ..Default::default()
        }
    }
}

#[tokio::test]
async fn private_submit_fetches_bundles_anonymously_only_when_needed() {
    private_submit_with_repair(false).await;
}

#[tokio::test]
async fn exclusion_during_device_repair_stops_the_sender_key_retry() {
    private_submit_with_repair(true).await;
}

async fn private_submit_with_repair(exclude_during_repair: bool) {
    use crate::services::message::dm_bootstrap::tests::{
        cache_device, cache_fixture_sender_certificate, open_fixture_sealed, seed_tokens,
    };
    use chatter_proto::chat_v1 as pb;
    use rand::{SeedableRng, rngs::StdRng};
    use std::{
        collections::HashMap,
        convert::Infallible,
        future::Future,
        pin::Pin,
        sync::{Arc, Mutex},
        task::{Context, Poll},
    };
    use tokio::net::TcpListener;
    use tonic::{body::Body, server::NamedService, transport::Server};

    use private_wire_fixture::{grpc_reply, read_grpc_request, repair_bundle};

    #[derive(Clone, Default)]
    struct Probe {
        calls: Arc<Mutex<Vec<(String, bool, bool)>>>,
        mismatch: Arc<Mutex<Option<(String, Vec<u32>)>>>,
        deposits: Arc<Mutex<Vec<pb::SendSealedMessageRequest>>>,
        repair: Arc<Mutex<HashMap<String, pb::SignalPreKeyBundle>>>,
        stale_deposits: Arc<Mutex<HashMap<String, Vec<u32>>>>,
        on_repair: Arc<Mutex<Option<Box<dyn Fn(&str) + Send>>>>,
        group_success: Arc<Mutex<bool>>,
    }

    #[derive(Clone)]
    struct RpcProbe<const SERVICE: u8>(Probe);
    impl<const SERVICE: u8> NamedService for RpcProbe<SERVICE> {
        const NAME: &'static str = match SERVICE {
            0 => "chat.v1.AuthService",
            1 => "chat.v1.MessageService",
            _ => "chat.v1.ChannelService",
        };
    }
    impl<const SERVICE: u8> tower::Service<http::Request<Body>> for RpcProbe<SERVICE> {
        type Response = http::Response<Body>;
        type Error = Infallible;
        type Future = Pin<Box<dyn Future<Output = Result<Self::Response, Self::Error>> + Send>>;

        fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }

        fn call(&mut self, request: http::Request<Body>) -> Self::Future {
            let probe = self.0.clone();
            Box::pin(async move {
                let path = request.uri().path().to_owned();
                probe.calls.lock().unwrap().push((
                    path.clone(),
                    request.headers().contains_key(http::header::AUTHORIZATION),
                    request.headers().contains_key("x-anonymous-credential"),
                ));
                if path.ends_with("/SendGroupMessage") {
                    if let Some((user_id, missing_devices)) = probe.mismatch.lock().unwrap().take()
                    {
                        return Ok(grpc_reply(pb::SendGroupMessageResponse {
                            mismatched: vec![pb::AccountMismatchedDevices {
                                user_id,
                                devices: Some(pb::MismatchedDevices {
                                    missing_devices,
                                    ..Default::default()
                                }),
                            }],
                            ..Default::default()
                        }));
                    }
                    if *probe.group_success.lock().unwrap() {
                        return Ok(grpc_reply(pb::SendGroupMessageResponse {
                            success: true,
                            server_timestamp: crate::util::time::TimestampNanos::now().as_u64(),
                            ..Default::default()
                        }));
                    }
                }
                if path.ends_with("/SendSealedMessage") {
                    let deposit: pb::SendSealedMessageRequest =
                        read_grpc_request(request.into_body()).await;
                    let stale_devices = probe
                        .stale_deposits
                        .lock()
                        .unwrap()
                        .remove(&deposit.destination_user_id);
                    let delivered = deposit.messages.iter().map(|m| m.device_id).collect();
                    probe.deposits.lock().unwrap().push(deposit);
                    if let Some(stale_devices) = stale_devices {
                        return Ok(grpc_reply(pb::SendSealedMessageResponse {
                            mismatched_devices: Some(pb::MismatchedDevices {
                                stale_devices,
                                ..Default::default()
                            }),
                            ..Default::default()
                        }));
                    }
                    return Ok(grpc_reply(pb::SendSealedMessageResponse {
                        success: true,
                        delivered_to_devices: delivered,
                        ..Default::default()
                    }));
                }
                if path.ends_with("/GetPreKeyBundle") {
                    let lookup: pb::GetPreKeyBundleRequest =
                        read_grpc_request(request.into_body()).await;
                    if let Some(on_repair) = probe.on_repair.lock().unwrap().as_ref() {
                        on_repair(&lookup.user_id);
                    }
                    if let Some(bundle) = probe.repair.lock().unwrap().get(&lookup.user_id) {
                        if lookup.device_id == bundle.device_id.to_string() {
                            return Ok(grpc_reply(pb::GetPreKeyBundleResponse {
                                result: Some(pb::get_pre_key_bundle_response::Result::Bundle(
                                    bundle.clone(),
                                )),
                            }));
                        }
                    }
                }
                Ok(tonic::Status::aborted("fixture reached").into_http())
            })
        }
    }

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let incoming = futures::stream::unfold(listener, |listener| async {
        Some((listener.accept().await.map(|(stream, _)| stream), listener))
    });
    let probe = Probe::default();
    let server = tokio::spawn(
        Server::builder()
            .add_service(RpcProbe::<0>(probe.clone()))
            .add_service(RpcProbe::<1>(probe.clone()))
            .add_service(RpcProbe::<2>(probe.clone()))
            .serve_with_incoming(incoming),
    );

    let t = two_members_at(&url);
    let alice = t.alice.messages();
    alice
        .grpc_pool
        .auth()
        .set_basic(format!("{}.1", t.alice_id), "fixture".into());
    let mut rng = StdRng::seed_from_u64(1844);
    let mut own_rng = StdRng::seed_from_u64(t.alice_id.as_uuid().as_u128() as u64);
    let identity = libsignal_protocol::IdentityKeyPair::generate(&mut own_rng);
    let store = &alice.signal_service.key_store;
    store.set_local_identity(42, &identity.serialize()).unwrap();
    // SSv2 includes Alice's sending device, which needs her own prekeys
    // to construct its ephemeral self-session.
    alice
        .signal_service
        .actor
        .rotate_signed_prekey()
        .await
        .unwrap();
    let mut bob_remote = cache_device(alice, &t.bob_id, 1, &mut rng).await;
    let mut linked_remote = cache_device(alice, &t.alice_id, 2, &mut rng).await;
    let protocol_address = |member: UserId, device| {
        libsignal_protocol::ProtocolAddress::new(
            member.to_string(),
            libsignal_protocol::DeviceId::new(device).unwrap(),
        )
    };
    let original = protocol_address(t.alice_id, 1);
    let linked = protocol_address(t.alice_id, 2);
    cache_fixture_sender_certificate(&t.alice, t.alice_id);
    let bob = t.bob_id.to_string();
    let gate = alice.group_gate().for_distribution(&t.channel_id).unwrap();
    let distribution = alice
        .create_sender_key_for_channel(&t.channel_id)
        .await
        .unwrap();
    let (content, _) = alice
        .prepare_encrypted_content(
            &t.channel_id,
            &chatter_proto::protovalidate::test_plaintext("group post"),
            pb::message::Content::default(),
            true,
            1,
        )
        .await
        .unwrap();
    let request = pb::SendMessageRequest {
        channel_id: t.channel_id.to_string(),
        content: Some(content),
        client_request_id: uuid::Uuid::new_v4().to_string(),
        ..Default::default()
    };

    // A cache miss waits for maintenance and never starts identified work.
    assert!(matches!(
        alice.submit_group_request(&request, &distribution).await,
        Err(MessageError::PrivateChannelEndorsementsPending)
    ));
    assert!(probe.calls.lock().unwrap().is_empty());

    // A new chain deposits to every account as AllDevices, including
    // the sender's current device. Every envelope has the same wire size.
    seed_tokens(alice, 29);
    alice
        .group_send_tokens
        .put(&t.channel_id, gate.state_hash, u64::MAX, vec![1]);
    assert!(matches!(
        alice.submit_group_request(&request, &distribution).await,
        Err(MessageError::Network(
            crate::error::NetworkError::AnonymousCredentialsUnavailable
        ))
    ));
    assert!(
        probe.calls.lock().unwrap().is_empty(),
        "no partial SKDM fan-out"
    );
    alice
        .database
        .connection()
        .unwrap()
        .execute("DELETE FROM mailbox_tokens", [])
        .unwrap();
    seed_tokens(alice, 50);
    let sealed_call = (
        "/chat.v1.MessageService/SendSealedMessage".to_owned(),
        false,
        true,
    );
    let group_call = (
        "/chat.v1.MessageService/SendGroupMessage".to_owned(),
        false,
        false,
    );
    for expected in [
        vec![sealed_call.clone(), sealed_call, group_call.clone()],
        vec![group_call],
    ] {
        let result = alice.submit_group_request(&request, &distribution).await;
        assert!(
            matches!(
                result,
                Err(MessageError::Network(crate::error::NetworkError::ServerError(ref detail)))
                    if detail.contains("fixture reached")
            ),
            "{result:?}"
        );
        assert_eq!(std::mem::take(&mut *probe.calls.lock().unwrap()), expected);
    }
    let deposits = std::mem::take(&mut *probe.deposits.lock().unwrap());
    assert_eq!(deposits.len(), 2);
    let mut envelope_lengths = Vec::new();
    for (recipient, devices) in [(t.alice_id, vec![1, 2]), (t.bob_id, vec![1])] {
        let deposit = deposits
            .iter()
            .find(|d| d.destination_user_id == recipient.to_string())
            .unwrap();
        assert_eq!(deposit.delivery, pb::SealedDelivery::AllDevices as i32);
        assert_eq!(
            deposit
                .messages
                .iter()
                .map(|m| m.device_id)
                .collect::<Vec<_>>(),
            devices
        );
        envelope_lengths.extend(
            deposit
                .messages
                .iter()
                .map(|m| m.sealed_message.as_ref().unwrap().sealed_body.len()),
        );
        let (remote, address, envelope) = if recipient == t.alice_id {
            let echo = deposit.messages[0].sealed_message.as_ref().unwrap();
            let local = crate::crypto::SignalStore::new(store.clone());
            let usmc = libsignal_protocol::sealed_sender_decrypt_to_usmc(&echo.sealed_body, &local)
                .await
                .unwrap();
            assert_eq!(
                usmc.sender().unwrap().sender_uuid().unwrap(),
                t.alice_id.to_string()
            );
            assert_eq!(
                u32::from(usmc.sender().unwrap().sender_device_id().unwrap()),
                1
            );
            (
                &mut linked_remote,
                linked.clone(),
                deposit.messages[1].sealed_message.as_ref().unwrap(),
            )
        } else {
            (
                &mut bob_remote,
                protocol_address(t.bob_id, 1),
                deposit.messages[0].sealed_message.as_ref().unwrap(),
            )
        };
        let (plain, _) =
            open_fixture_sealed(remote, &original, &address, &envelope.sealed_body).await;
        let content =
            chatter_proto::protovalidate::decode_inbound_content(&plain, "fixture SKDM").unwrap();
        assert!(matches!(
            content.content,
            Some(chatter_proto::content_v1::content::Content::SenderKey(_))
        ));
    }
    assert_eq!(envelope_lengths, vec![4190; 3]);

    // The same named-device repair makes the same RPC sequence for
    // the posting device and for another member, then reaches submit.
    // Use a new chain to make both deposits necessary.
    alice
        .signal_service
        .rotate_sender_key(&t.channel_id)
        .await
        .unwrap();
    let distribution = alice
        .create_sender_key_for_channel(&t.channel_id)
        .await
        .unwrap();
    let (content, _) = alice
        .prepare_encrypted_content(
            &t.channel_id,
            &chatter_proto::protovalidate::test_plaintext("next private post"),
            pb::message::Content::default(),
            true,
            2,
        )
        .await
        .unwrap();
    let request = pb::SendMessageRequest {
        content: Some(content),
        client_request_id: uuid::Uuid::new_v4().to_string(),
        ..request
    };
    let own_registration = store.get_local_identity().unwrap().unwrap().0;
    let bob_registration = alice
        .signal_service
        .session_registration_id(&bob, 1)
        .unwrap();
    let next_registration = |registration| registration % 16383 + 1;
    for (member, registration) in [(t.alice_id, own_registration), (t.bob_id, bob_registration)] {
        probe.repair.lock().unwrap().insert(
            member.to_string(),
            repair_bundle(member, next_registration(registration), &mut rng),
        );
        probe
            .stale_deposits
            .lock()
            .unwrap()
            .insert(member.to_string(), vec![1]);
    }
    if exclude_during_repair {
        let repo = VerifiedMembershipRepository::new(alice.database.clone());
        let channel = t.channel_id;
        let target = t.bob_id.to_string();
        *probe.on_repair.lock().unwrap() = Some(Box::new(move |peer| {
            if peer == target {
                assert!(repo.exclude(&channel, peer).unwrap());
            }
        }));
        let result = alice.submit_group_request(&request, &distribution).await;
        assert!(
            matches!(result, Err(MessageError::ChannelSendEpochChanged)),
            "{result:?}"
        );
        assert!(alice.signal_service.is_rotation_needed(&channel).unwrap());
        let sent = probe.deposits.lock().unwrap();
        assert_eq!(
            sent.iter()
                .filter(|d| d.destination_user_id == t.bob_id.to_string())
                .count(),
            1
        );
        assert!(
            !probe
                .calls
                .lock()
                .unwrap()
                .iter()
                .any(|(path, _, _)| path.ends_with("/SendGroupMessage"))
        );
        server.abort();
        return;
    }
    *probe.group_success.lock().unwrap() = true;
    alice
        .submit_group_request(&request, &distribution)
        .await
        .unwrap();
    *probe.group_success.lock().unwrap() = false;
    let sealed_call = (
        "/chat.v1.MessageService/SendSealedMessage".to_owned(),
        false,
        true,
    );
    let prekey_call = (
        "/chat.v1.AuthService/GetPreKeyBundle".to_owned(),
        false,
        true,
    );
    assert_eq!(
        std::mem::take(&mut *probe.calls.lock().unwrap()),
        [
            sealed_call.clone(),
            prekey_call.clone(),
            sealed_call.clone(),
            sealed_call.clone(),
            prekey_call,
            sealed_call,
            (
                "/chat.v1.MessageService/SendGroupMessage".into(),
                false,
                false
            )
        ],
    );
    let repaired = std::mem::take(&mut *probe.deposits.lock().unwrap());
    assert_eq!(repaired.len(), 4);
    for pair in repaired.chunks_exact(2) {
        assert_eq!(pair[0].destination_user_id, pair[1].destination_user_id);
        assert_eq!(pair[0].delivery, pair[1].delivery);
        assert_eq!(pair[0].messages.len(), pair[1].messages.len());
        assert_eq!(
            pair[1].messages[0].registration_id,
            next_registration(pair[0].messages[0].registration_id),
        );
    }
    assert_eq!(
        alice.signal_service.private_echo_registration().unwrap(),
        Some(next_registration(own_registration))
    );
    assert_eq!(
        store.get_local_identity().unwrap().unwrap().0,
        own_registration
    );
    assert!(
        store
            .load_session(&format!("{}:1", t.alice_id))
            .unwrap()
            .is_none()
    );

    let distribution = alice
        .create_sender_key_for_channel(&t.channel_id)
        .await
        .unwrap();
    let (content, _) = alice
        .prepare_encrypted_content(
            &t.channel_id,
            &chatter_proto::protovalidate::test_plaintext("warm private post"),
            pb::message::Content::default(),
            true,
            3,
        )
        .await
        .unwrap();
    let request = pb::SendMessageRequest {
        content: Some(content),
        client_request_id: uuid::Uuid::new_v4().to_string(),
        ..request
    };
    *probe.group_success.lock().unwrap() = true;
    alice
        .submit_group_request(&request, &distribution)
        .await
        .unwrap();
    *probe.group_success.lock().unwrap() = false;
    assert_eq!(
        std::mem::take(&mut *probe.calls.lock().unwrap()),
        [(
            "/chat.v1.MessageService/SendGroupMessage".into(),
            false,
            false
        )],
        "the posting device and the member both retain their repaired registration on the next post",
    );

    let mut auth = alice.auth_client();
    alice
        .sync_channel_receipt_targets(t.channel_id, 2, &mut auth)
        .await;
    assert!(
        probe.calls.lock().unwrap().is_empty(),
        "private posts must not self-sync"
    );
    let row_count: u32 = alice
        .database
        .read_connection()
        .unwrap()
        .query_row(
            "SELECT count(*) FROM settings WHERE key LIKE 'private.receipt-sync:%'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(row_count, 0);

    let channel = t.channel_id;
    let kind = crate::domain::message::ConversationType::Channel;
    let inbound = crate::domain::Message::new_text(
        channel,
        kind.clone(),
        Some(t.bob_id),
        "peer post".into(),
        4,
    );
    alice.message_repo.insert(&inbound).unwrap();
    let outbox =
        crate::storage::repositories::channel_delivery_repo::ChannelDeliveryRepository::new(
            alice.database.clone(),
        );
    assert!(outbox.due(t.alice_id, i64::MAX).unwrap().is_empty());
    for read in [false, true] {
        alice
            .send_channel_receipt(channel, &[inbound.sent_at], read)
            .await
            .unwrap();
        alice
            .send_channel_receipt_to_author(channel, t.bob_id, vec![inbound.sent_at], read)
            .await
            .unwrap();
    }
    assert!(
        probe.calls.lock().unwrap().is_empty(),
        "private posts must send neither receipt"
    );
    let mut outgoing = crate::domain::Message::new_text(
        channel,
        kind.clone(),
        Some(t.alice_id),
        "own post".into(),
        3,
    );
    outgoing.delivery_status = "sent".into();
    alice.message_repo.insert_outgoing(&outgoing).unwrap();
    for receipt in [1, 2] {
        alice
            .apply_peer_receipt(
                channel,
                kind.clone(),
                t.bob_id,
                crate::domain::ids::DeviceId(1),
                receipt,
                &[outgoing.sent_at],
            )
            .unwrap();
    }
    assert_eq!(
        alice
            .message_repo
            .get(&outgoing.id)
            .unwrap()
            .unwrap()
            .delivery_status,
        "sent"
    );
    assert!(alice.message_receipts(outgoing.id).unwrap().is_empty());
    assert!(alice.message_receipt_info(outgoing.id).is_err());

    alice
        .database
        .connection()
        .unwrap()
        .execute(
            "UPDATE peer_key_transparency SET state='unverified-inbound' WHERE account=?1",
            [&bob],
        )
        .unwrap();
    use std::sync::atomic::Ordering;
    let shield = alice.signal_service.actor.shield_mode();
    shield.store(true, Ordering::Release);
    assert!(matches!(
        alice.submit_group_request(&request, &distribution).await,
        Err(MessageError::RecipientKeyVerifying { peer_id }) if peer_id == bob
    ));
    assert!(probe.calls.lock().unwrap().is_empty());
    let route = alice.signal_service.actor.kt_route();
    let now = chrono::Utc::now().timestamp();
    assert!(store.due_kt_jobs(route, now).unwrap().is_empty());
    assert_eq!(store.due_kt_jobs(route, now + 15 * 60).unwrap().len(), 1);
    shield.store(false, Ordering::Release);

    // A mismatch on an otherwise warm post triggers anonymous discovery.
    alice
        .database
        .connection()
        .unwrap()
        .execute(
            "UPDATE peer_key_transparency SET state='verified' WHERE account=?1",
            [&bob],
        )
        .unwrap();
    alice
        .group_send_tokens
        .put(&t.channel_id, gate.state_hash, u64::MAX, vec![1]);
    *probe.mismatch.lock().unwrap() = Some((bob.clone(), (7..=15).collect()));
    assert!(matches!(
        alice.submit_group_request(&request, &distribution).await,
        Err(MessageError::Network(
            crate::error::NetworkError::InvalidRequest(_)
        ))
    ));
    assert_eq!(alice.token_manager.available_token_count().unwrap(), 42);
    assert_eq!(
        std::mem::take(&mut *probe.calls.lock().unwrap()),
        [(
            "/chat.v1.MessageService/SendGroupMessage".into(),
            false,
            false
        )]
    );

    // The server removes Bob without a signed change, stored as
    // `MembershipLog::apply_unsigned` does: the exclusion and the rotation
    // mark in one transaction. Posts still address him (the server requires
    // every signed ACTIVE member), but the key he holds is retired and the
    // new one is not deposited to him.
    assert!(
        VerifiedMembershipRepository::new(alice.database.clone())
            .exclude(&t.channel_id, &bob)
            .unwrap()
    );
    assert!(
        alice
            .signal_service
            .is_rotation_needed(&t.channel_id)
            .unwrap()
    );
    let (content, rotated) = alice
        .prepare_encrypted_content(
            &t.channel_id,
            &chatter_proto::protovalidate::test_plaintext("post after an unsigned removal"),
            pb::message::Content::default(),
            true,
            5,
        )
        .await
        .unwrap();
    let rotated = rotated.expect("the key Bob holds is retired");
    // The retained post under that key never leaves: Bob could read it.
    assert!(matches!(
        alice.submit_group_request(&request, &distribution).await,
        Err(MessageError::ChannelSendEpochChanged)
    ));
    assert!(probe.calls.lock().unwrap().is_empty());
    let request = pb::SendMessageRequest {
        content: Some(content),
        client_request_id: uuid::Uuid::new_v4().to_string(),
        ..request
    };
    let deposit_then_post = [
        (
            "/chat.v1.MessageService/SendSealedMessage".to_owned(),
            false,
            true,
        ),
        (
            "/chat.v1.MessageService/SendGroupMessage".to_owned(),
            false,
            false,
        ),
    ];
    let key_recipients = |deposits: Vec<pb::SendSealedMessageRequest>| {
        deposits
            .into_iter()
            .map(|deposit| deposit.destination_user_id)
            .collect::<Vec<_>>()
    };
    *probe.group_success.lock().unwrap() = true;
    alice
        .submit_group_request(&request, &rotated)
        .await
        .unwrap();
    assert_eq!(
        std::mem::take(&mut *probe.calls.lock().unwrap()),
        deposit_then_post
    );
    assert_eq!(
        key_recipients(std::mem::take(&mut *probe.deposits.lock().unwrap())),
        [t.alice_id.to_string()],
        "the new key reaches our own devices and not Bob's"
    );
    let receipts =
        crate::storage::repositories::message_receipt_repo::MessageReceiptRepository::new(
            alice.database.clone(),
        );
    let snapshot = |sent_at| {
        receipts
            .targets_for_send(channel, kind.clone(), t.alice_id, sent_at)
            .unwrap()
    };
    assert!(
        snapshot(5).is_empty(),
        "no pairwise retry for a ciphertext-only recipient"
    );

    // Re-admitted (directly here; the protocol needs a signed RemoveMember
    // then AddMember), Bob gets the new key with the next post.
    alice
        .database
        .connection()
        .unwrap()
        .execute("DELETE FROM verified_channel_exclusions", [])
        .unwrap();
    let distribution = alice
        .create_sender_key_for_channel(&t.channel_id)
        .await
        .unwrap();
    let (content, _) = alice
        .prepare_encrypted_content(
            &t.channel_id,
            &chatter_proto::protovalidate::test_plaintext("post after re-admission"),
            pb::message::Content::default(),
            true,
            6,
        )
        .await
        .unwrap();
    let request = pb::SendMessageRequest {
        content: Some(content),
        client_request_id: uuid::Uuid::new_v4().to_string(),
        ..request
    };
    alice
        .submit_group_request(&request, &distribution)
        .await
        .unwrap();
    *probe.group_success.lock().unwrap() = false;
    assert_eq!(
        std::mem::take(&mut *probe.calls.lock().unwrap()),
        deposit_then_post
    );
    assert_eq!(
        key_recipients(std::mem::take(&mut *probe.deposits.lock().unwrap())),
        [bob.clone()]
    );
    assert!(
        snapshot(5).is_empty(),
        "rejoining does not make an earlier post eligible"
    );
    assert_eq!(
        snapshot(6),
        vec![(t.bob_id, crate::domain::ids::DeviceId(1))]
    );
    *probe.mismatch.lock().unwrap() = Some((bob.clone(), vec![7]));
    assert!(
        alice
            .submit_group_request(&request, &distribution)
            .await
            .is_err()
    );
    assert_eq!(
        std::mem::take(&mut *probe.calls.lock().unwrap()),
        [
            (
                "/chat.v1.MessageService/SendGroupMessage".into(),
                false,
                false
            ),
            ("/chat.v1.AuthService/GetPreKeyBundle".into(), false, true),
        ]
    );

    let route = alice.signal_service.actor.kt_route();
    let pending = store.due_kt_jobs(route, i64::MAX).unwrap().len();
    for member in [t.alice_id, t.bob_id] {
        let forged = repair_bundle(UserId::new(), 15, &mut rng);
        probe
            .repair
            .lock()
            .unwrap()
            .insert(member.to_string(), forged);
        *probe.mismatch.lock().unwrap() = Some((member.to_string(), vec![1]));
        let result = alice.submit_group_request(&request, &distribution).await;
        assert!(
            matches!(result, Err(MessageError::EncryptionFailed(ref reason))
                if reason.contains("invalid key format")),
            "{result:?}"
        );
        assert_eq!(store.due_kt_jobs(route, i64::MAX).unwrap().len(), pending);
        assert!(
            store
                .get_pending_identity_change(&member.to_string())
                .unwrap()
                .is_none()
        );
        assert_eq!(
            std::mem::take(&mut *probe.calls.lock().unwrap()),
            [
                (
                    "/chat.v1.MessageService/SendGroupMessage".into(),
                    false,
                    false
                ),
                ("/chat.v1.AuthService/GetPreKeyBundle".into(), false, true),
            ],
        );
    }
    assert_eq!(
        alice.signal_service.private_echo_registration().unwrap(),
        None
    );

    // A parked session cannot be rebuilt through identified discovery,
    // either for a private post or for a mailbox bootstrap.
    assert!(
        alice
            .submit_group_request(&request, &distribution)
            .await
            .is_err()
    );
    assert!(alice.bootstrap_devices(&t.bob_id).await.is_err());
    assert_eq!(
        std::mem::take(&mut *probe.calls.lock().unwrap()),
        [
            ("/chat.v1.AuthService/GetPreKeyBundle".into(), false, true),
            ("/chat.v1.AuthService/GetPreKeyBundle".into(), false, true),
        ]
    );

    // Even when there is a credential available above the reserve, do not
    // start a cold lookup until the projected fan-out can also run.
    alice.database.connection().unwrap().execute(
            "UPDATE mailbox_tokens SET used_at='test'
             WHERE id IN (SELECT id FROM mailbox_tokens WHERE used_at IS NULL ORDER BY id LIMIT -1 OFFSET 5)",
            [],
        ).unwrap();
    assert!(matches!(
        alice.submit_group_request(&request, &distribution).await,
        Err(MessageError::Network(
            crate::error::NetworkError::AnonymousCredentialsUnavailable
        ))
    ));
    assert!(probe.calls.lock().unwrap().is_empty());
    assert_eq!(alice.token_manager.available_token_count().unwrap(), 5);
    server.abort();
}

/// The registration id comes from the session itself — the bundle's,
/// for a session we initiated — and a device with no session has none,
/// never 0 (0 would switch off the server's stale-device check).
#[tokio::test]
async fn session_registration_id_is_the_sessions_and_absent_without_one() {
    let t = two_members();
    let signal = &t.alice.messages().signal_service;
    let bob = t.bob_id.to_string();
    assert_eq!(signal.session_registration_id(&bob, 1), None);
    store_session(&t.alice, t.bob_id, 1, 4321).await;
    assert_eq!(signal.session_registration_id(&bob, 1), Some(4321));
    assert_eq!(signal.session_registration_id(&bob, 2), None);
}

/// A device whose registration id is unknown lacks our key, and an
/// SKDM deposit without one is recorded under registration zero.
#[tokio::test]
async fn device_without_registration_id_still_lacks_the_key_but_is_recorded() {
    let t = two_members();
    let alice = t.alice.messages();
    let (channel, bob) = (t.channel_id, t.bob_id.to_string());
    let holders = [(bob.clone(), 1, 101)].into();
    assert!(lacks_sender_key(&holders, &bob, &[(1, None)], false));
    assert!(!lacks_sender_key(&holders, &bob, &[(1, Some(101))], false));

    let mut outcome = reached(&[(1, 101)]);
    outcome.registration_ids.clear();
    record_current_holders(alice, &channel, &bob, &outcome).await;
    let held = alice.signal_service.sender_key_holders(&channel).unwrap();
    // Recorded for removal checks under 0, which matches no session.
    assert_eq!(held, [(bob.clone(), 1, 0)].into());
    assert!(lacks_sender_key(&held, &bob, &[(1, Some(101))], false));
}

/// Our own device list, as `own_device_ids` would have fetched it.
async fn set_own_devices(client: &crate::client::ChatterClient, ids: &[u32]) {
    *client.messages().own_devices.lock().await = Some((
        TimestampNanos::now().as_u64(),
        ids.iter().copied().collect(),
    ));
}

/// Per-device holders, Signal's `memberDevices`: a member's device that
/// does not hold our current key puts the member up for the pre-send
/// SKDM; one whose every device holds it is left alone. Our own other
/// devices are tracked the same way.
#[tokio::test]
async fn member_device_without_our_key_gets_the_skdm_and_holders_do_not() {
    let t = two_members();
    let alice = t.alice.messages();
    let (channel, bob) = (t.channel_id, t.bob_id.to_string());
    let me = t.alice_id.to_string();
    set_own_devices(&t.alice, &[1]).await;
    let lacking = || async {
        alice
            .members_lacking_sender_key(&channel, &me, 1)
            .await
            .unwrap()
    };

    // Never reached (no session): the fan-out establishes Bob's sessions.
    assert_eq!(lacking().await, vec![t.bob_id]);

    store_session(&t.alice, t.bob_id, 1, 101).await;
    store_session(&t.alice, t.bob_id, 2, 202).await;
    // The SKDM reached device 1 only: device 2 still lacks the key.
    record_current_holders(alice, &channel, &bob, &reached(&[(1, 101)])).await;
    assert_eq!(
        alice.signal_service.sender_key_holders(&channel).unwrap(),
        [(bob.clone(), 1, 101)].into()
    );
    assert_eq!(
        lacking().await,
        vec![t.bob_id],
        "Bob's device 2 gets the SKDM on the next send"
    );
    record_current_holders(alice, &channel, &bob, &reached(&[(2, 202)])).await;
    assert!(
        lacking().await.is_empty(),
        "every device of Bob's holds it: no SKDM"
    );

    // §125: an added device of Bob's whose session could not be opened
    // is retried on the next send, and reaching it clears it.
    alice.unreached_peer_devices.lock().insert((bob.clone(), 4));
    assert_eq!(lacking().await, vec![t.bob_id]);
    store_session(&t.alice, t.bob_id, 4, 404).await;
    record_current_holders(alice, &channel, &bob, &reached(&[(4, 404)])).await;
    assert!(alice.unreached_peer_devices.lock().is_empty());
    assert!(lacking().await.is_empty());

    // Our own newly linked device 3 (no session yet), then reached.
    set_own_devices(&t.alice, &[1, 3]).await;
    assert_eq!(lacking().await, vec![t.alice_id]);
    store_session(&t.alice, t.alice_id, 3, 303).await;
    record_current_holders(alice, &channel, &me, &reached(&[(3, 303)])).await;
    assert!(lacking().await.is_empty());
}

/// Signal compares devices on (id, registration id): a device that
/// re-registered under the same id is a new device and gets the SKDM;
/// its delivery replaces the old install's entry.
#[tokio::test]
async fn re_registered_device_counts_as_new() {
    let t = two_members();
    let alice = t.alice.messages();
    let (channel, bob) = (t.channel_id, t.bob_id.to_string());
    let me = t.alice_id.to_string();
    set_own_devices(&t.alice, &[1]).await;
    store_session(&t.alice, t.bob_id, 1, 101).await;
    record_current_holders(alice, &channel, &bob, &reached(&[(1, 101)])).await;
    assert!(
        alice
            .members_lacking_sender_key(&channel, &me, 1)
            .await
            .unwrap()
            .is_empty()
    );

    store_session(&t.alice, t.bob_id, 1, 909).await;
    assert_eq!(
        alice
            .members_lacking_sender_key(&channel, &me, 1)
            .await
            .unwrap(),
        vec![t.bob_id]
    );
    record_current_holders(alice, &channel, &bob, &reached(&[(1, 909)])).await;
    assert_eq!(
        alice.signal_service.sender_key_holders(&channel).unwrap(),
        [(bob, 1, 909)].into()
    );
    assert!(
        alice
            .members_lacking_sender_key(&channel, &me, 1)
            .await
            .unwrap()
            .is_empty()
    );
}

/// A device the server reports gone (revoked or unlinked) rotates every
/// channel where it holds our current key, whichever send noticed it.
#[tokio::test]
async fn a_removed_holder_device_rotates_the_channel_key() {
    let t = two_members();
    let alice = t.alice.messages();
    let (channel, bob) = (t.channel_id, t.bob_id.to_string());
    let other = ChannelId::new();
    store_session(&t.alice, t.bob_id, 2, 202).await;
    record_current_holders(alice, &channel, &bob, &reached(&[(2, 202)])).await;
    record_current_holders(alice, &other, &bob, &reached(&[(1, 101)])).await;

    // Identified (DM) and private-post reconciliation both route here.
    let mut auth = alice.auth_client();
    alice
        .signal_service
        .reconcile_devices(&mut auth, &bob, &[], &[2], &[])
        .await
        .unwrap();
    assert!(
        alice
            .signal_service
            .check_and_clear_rotation_needed(&channel)
            .unwrap()
    );
    assert!(
        !alice
            .signal_service
            .check_and_clear_rotation_needed(&other)
            .unwrap(),
        "device 2 never held this key"
    );

    // Extra devices only: nothing is fetched from the source.
    let mut source = crate::services::signal::PreKeySource::Identified(&mut auth);
    let extra = chatter_proto::chat_v1::MismatchedDevices {
        extra_devices: vec![1],
        ..Default::default()
    };
    alice
        .signal_service
        .reconcile_private_post_devices(&mut source, &bob, &extra)
        .await
        .unwrap();
    assert!(
        alice
            .signal_service
            .check_and_clear_rotation_needed(&other)
            .unwrap()
    );
}

/// A holder of our current key that a post no longer addresses rotates
/// the key: a device gone, or a device id reused by a new install (new
/// registration id). A holder recorded without a registration (0) is
/// matched by device.
#[tokio::test]
async fn a_holder_that_is_no_longer_addressed_rotates_the_key() {
    let t = two_members();
    let alice = t.alice.messages();
    let (channel, bob) = (t.channel_id, t.bob_id.to_string());
    record_current_holders(alice, &channel, &bob, &reached(&[(1, 101), (2, 202)])).await;
    let me = alice.signal_service.get_our_address().unwrap();
    let current = |devices: &[(u32, u32)]| -> std::collections::HashSet<(String, u32, u32)> {
        devices
            .iter()
            .map(|&(d, r)| (bob.clone(), d, r))
            .chain([(me.name().to_owned(), u32::from(me.device_id()), 42)])
            .collect()
    };
    let rotates = |devices: &[(u32, u32)]| {
        let marked = alice
            .signal_service
            .rotate_if_holders_gone(&channel, &current(devices))
            .unwrap();
        assert_eq!(
            marked,
            alice
                .signal_service
                .check_and_clear_rotation_needed(&channel)
                .unwrap()
        );
        marked
    };
    assert!(!rotates(&[(1, 101), (2, 202)]), "every holder addressed");
    assert!(rotates(&[(1, 101)]), "device 2 is gone");
    assert!(
        rotates(&[(1, 101), (2, 909)]),
        "device 2 is a new install under the reused id"
    );

    let mut unknown = reached(&[(3, 0)]);
    unknown.registration_ids.clear();
    record_current_holders(alice, &channel, &bob, &unknown).await;
    assert!(
        !rotates(&[(1, 101), (2, 202), (3, 555)]),
        "an unknown registration matches by device"
    );
    assert!(rotates(&[(1, 101), (2, 202)]));
}

/// A new key has reached nobody: rotation clears every holder. The old
/// per-user entries are not recognized.
#[tokio::test]
async fn rotation_clears_the_holder_set() {
    let t = two_members();
    let alice = t.alice.messages();
    let (channel, bob) = (t.channel_id, t.bob_id.to_string());
    let me = t.alice_id.to_string();
    set_own_devices(&t.alice, &[1]).await;
    store_session(&t.alice, t.bob_id, 1, 101).await;
    t.alice.signal().create_sender_key(&channel).await.unwrap();
    record_current_holders(alice, &channel, &bob, &reached(&[(1, 101)])).await;
    assert!(
        alice
            .members_lacking_sender_key(&channel, &me, 1)
            .await
            .unwrap()
            .is_empty()
    );

    t.alice.signal().rotate_sender_key(&channel).await.unwrap();
    assert!(
        alice
            .signal_service
            .sender_key_holders(&channel)
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        alice
            .members_lacking_sender_key(&channel, &me, 1)
            .await
            .unwrap(),
        vec![t.bob_id]
    );

    alice
        .settings_repo
        .set_string(
            &format!("sender_key_delivered:{channel}"),
            &format!("{bob},{me}.3"),
        )
        .unwrap();
    assert!(
        alice
            .signal_service
            .sender_key_holders(&channel)
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn peer_reregistration_excludes_and_marks_every_shared_channel_once() {
    let t = two_members();
    let alice = t.alice.messages();
    let bob = t.bob_id.to_string();
    let other = ChannelId::new();
    seed_verified(&t.alice, other, 1, &[t.alice_id, t.bob_id]);
    let marks =
        || [t.channel_id, other].map(|ch| alice.settings_repo.sender_key_rotation(&ch).unwrap());
    assert_eq!(marks(), [None, None]);
    alice
        .handle_peer_device_change(t.bob_id, 0, "reregistered")
        .await;
    let rotated = marks();
    assert!(rotated.iter().all(Option::is_some));
    for ch in [t.channel_id, other] {
        let v = alice.group_gate().for_distribution(&ch).unwrap();
        assert!(v.state.members.contains_key(&bob));
        assert!(!alice.may_hand_key(&ch, &v.state_hash, &bob).unwrap());
    }
    alice
        .handle_peer_device_change(t.bob_id, 0, "reregistered")
        .await;
    assert_eq!(marks(), rotated);
}

/// An unsigned server removal keeps the member in the signed state, so
/// posts still address them, but takes them out of the distribution set: a
/// key they hold is retired before the next post. Once it is us, we post
/// nothing, as `admits` already refuses us as the author of a new post.
#[tokio::test]
async fn an_unsigned_removal_retires_the_key_and_stops_our_posts() {
    use chatter_proto::chat_v1 as pb;
    use rand::SeedableRng;
    let t = two_members();
    let alice = t.alice.messages();
    let (channel, bob, me) = (t.channel_id, t.bob_id.to_string(), t.alice_id.to_string());
    let mut rng = rand::rngs::StdRng::seed_from_u64(7);
    let identity = libsignal_protocol::IdentityKeyPair::generate(&mut rng);
    alice
        .signal_service
        .key_store
        .set_local_identity(42, &identity.serialize())
        .unwrap();
    store_session(&t.alice, t.bob_id, 1, 101).await;
    record_current_holders(alice, &channel, &bob, &reached(&[(1, 101)])).await;

    let verified = alice.group_gate().for_distribution(&channel).unwrap();
    alice
        .rotate_if_holders_left(&channel, &verified)
        .await
        .unwrap();
    assert!(
        !alice
            .signal_service
            .check_and_clear_rotation_needed(&channel)
            .unwrap(),
        "Bob holds the key and may"
    );

    let exclusions = VerifiedMembershipRepository::new(alice.database.clone());
    assert!(exclusions.exclude(&channel, &bob).unwrap());
    assert!(
        alice
            .signal_service
            .check_and_clear_rotation_needed(&channel)
            .unwrap(),
        "the exclusion marks the rotation itself"
    );
    let verified = alice.group_gate().for_distribution(&channel).unwrap();
    assert!(verified.state.members.contains_key(&bob));
    alice
        .rotate_if_holders_left(&channel, &verified)
        .await
        .unwrap();
    assert!(
        alice
            .signal_service
            .check_and_clear_rotation_needed(&channel)
            .unwrap(),
        "the server alone removed Bob"
    );

    exclusions.exclude(&channel, &me).unwrap();
    let (content, rotated) = alice
        .prepare_encrypted_content(
            &channel,
            &chatter_proto::protovalidate::test_plaintext("post"),
            pb::message::Content::default(),
            true,
            1,
        )
        .await
        .unwrap();
    let distribution = rotated.expect("our own exclusion also rotates before encryption");
    let request = pb::SendMessageRequest {
        channel_id: channel.to_string(),
        content: Some(content),
        client_request_id: uuid::Uuid::new_v4().to_string(),
        ..Default::default()
    };
    assert!(matches!(
        alice.submit_group_request(&request, &distribution).await,
        Err(MessageError::NotAuthor)
    ));
}

/// The checks around every private post's await points. A signed change
/// since preparation fails the post; an unsigned removal leaves the member
/// without our key, and the post leaves only under a chain created after the
/// removal, at any iteration of that chain.
#[tokio::test]
async fn a_post_leaves_only_under_a_key_no_excluded_member_holds() {
    use rand::SeedableRng;
    let t = two_members();
    let alice = t.alice.messages();
    let (channel, bob, me) = (t.channel_id, t.bob_id.to_string(), t.alice_id.to_string());
    let mut rng = rand::rngs::StdRng::seed_from_u64(8);
    let identity = libsignal_protocol::IdentityKeyPair::generate(&mut rng);
    alice
        .signal_service
        .key_store
        .set_local_identity(42, &identity.serialize())
        .unwrap();
    let hash = alice
        .group_gate()
        .for_distribution(&channel)
        .unwrap()
        .state_hash;
    let old = alice.create_sender_key_for_channel(&channel).await.unwrap();
    alice
        .check_post_key(&channel, &hash, &me, &old)
        .await
        .unwrap();
    assert!(alice.may_hand_key(&channel, &hash, &bob).unwrap());
    alice.signal_service.block_channel_send(&channel).unwrap();
    assert!(matches!(
        alice.check_post_key(&channel, &hash, &me, &old).await,
        Err(MessageError::ChannelSendEpochChanged)
    ));
    alice.signal_service.unblock_channel_send(&channel).unwrap();

    // As `MembershipLog::apply_unsigned` stores it: the row and the mark.
    VerifiedMembershipRepository::new(alice.database.clone())
        .exclude(&channel, &bob)
        .unwrap();
    assert!(!alice.may_hand_key(&channel, &hash, &bob).unwrap());
    assert!(alice.may_hand_key(&channel, &hash, &me).unwrap());
    assert!(matches!(
        alice.check_post_key(&channel, &hash, &me, &old).await,
        Err(MessageError::ChannelSendEpochChanged)
    ));

    let plaintext = chatter_proto::protovalidate::test_plaintext("post");
    let (_, rotated) = alice
        .prepare_encrypted_content(&channel, &plaintext, Default::default(), true, 1)
        .await
        .unwrap();
    let fresh = rotated.expect("the pending rotation makes a new chain");
    // Force an ID collision while keeping the retired chain's signing key.
    use libsignal_protocol::SenderKeyDistributionMessage as Key;
    let retired = Key::try_from(old.distribution_message.as_slice()).unwrap();
    let live = Key::try_from(fresh.distribution_message.as_slice()).unwrap();
    let mut collision = old.clone();
    collision.distribution_message = Key::new(
        retired.message_version(),
        retired.distribution_id().unwrap(),
        live.chain_id().unwrap(),
        retired.iteration().unwrap(),
        retired.chain_key().unwrap().to_vec(),
        *retired.signing_key().unwrap(),
    )
    .unwrap()
    .serialized()
    .to_vec();
    assert!(matches!(
        alice.check_post_key(&channel, &hash, &me, &collision).await,
        Err(MessageError::ChannelSendEpochChanged)
    ));
    alice
        .check_post_key(&channel, &hash, &me, &fresh)
        .await
        .unwrap();
    alice
        .prepare_encrypted_content(&channel, &plaintext, Default::default(), true, 2)
        .await
        .unwrap();
    alice
        .check_post_key(&channel, &hash, &me, &fresh)
        .await
        .expect("an older iteration of the new chain is still unreadable to Bob");
    assert!(matches!(
        alice.check_post_key(&channel, &hash, &me, &old).await,
        Err(MessageError::ChannelSendEpochChanged)
    ));

    seed_verified(&t.alice, channel, 2, &[t.alice_id, t.bob_id]);
    assert!(matches!(
        alice.may_hand_key(&channel, &hash, &me),
        Err(MessageError::ChannelSendEpochChanged)
    ));
    assert!(matches!(
        alice.check_post_key(&channel, &hash, &me, &fresh).await,
        Err(MessageError::ChannelSendEpochChanged)
    ));

    let hash = alice
        .group_gate()
        .for_distribution(&channel)
        .unwrap()
        .state_hash;
    VerifiedMembershipRepository::new(alice.database.clone())
        .exclude(&channel, &me)
        .unwrap();
    assert!(matches!(
        alice.may_hand_key(&channel, &hash, &bob),
        Err(MessageError::NotAuthor)
    ));
    assert!(matches!(
        alice.check_post_key(&channel, &hash, &me, &fresh).await,
        Err(MessageError::NotAuthor)
    ));
}

/// A rotation clears only the mark it read before dropping the key. Here a
/// key Bob may hold is made after that read, and Bob's removal is stored
/// after both: its own mark survives the rotation's clear, so that key is
/// never taken for one made after the removal.
#[tokio::test]
async fn a_removal_during_a_rotation_keeps_its_own_mark() {
    use rand::SeedableRng;
    let t = two_members();
    let alice = t.alice.messages();
    let (channel, bob, me) = (t.channel_id, t.bob_id.to_string(), t.alice_id.to_string());
    let mut rng = rand::rngs::StdRng::seed_from_u64(9);
    let identity = libsignal_protocol::IdentityKeyPair::generate(&mut rng);
    alice
        .signal_service
        .key_store
        .set_local_identity(42, &identity.serialize())
        .unwrap();
    let hash = alice
        .group_gate()
        .for_distribution(&channel)
        .unwrap()
        .state_hash;

    alice
        .signal_service
        .mark_channel_for_rotation(&channel)
        .unwrap();
    // What a rotation reads before it drops the key.
    let read = alice
        .settings_repo
        .sender_key_rotation(&channel)
        .unwrap()
        .unwrap();
    let held = alice.create_sender_key_for_channel(&channel).await.unwrap();
    assert!(
        VerifiedMembershipRepository::new(alice.database.clone())
            .exclude(&channel, &bob)
            .unwrap()
    );
    assert!(
        !alice
            .settings_repo
            .clear_sender_key_rotation(&channel, &read)
            .unwrap(),
        "the removal replaced the mark that was read"
    );
    assert!(alice.signal_service.is_rotation_needed(&channel).unwrap());
    assert!(matches!(
        alice.check_post_key(&channel, &hash, &me, &held).await,
        Err(MessageError::ChannelSendEpochChanged)
    ));

    let plaintext = chatter_proto::protovalidate::test_plaintext("post");
    let (_, rotated) = alice
        .prepare_encrypted_content(&channel, &plaintext, Default::default(), true, 1)
        .await
        .unwrap();
    let fresh = rotated.expect("the surviving mark rotates the next send");
    assert!(!alice.signal_service.is_rotation_needed(&channel).unwrap());
    alice
        .check_post_key(&channel, &hash, &me, &fresh)
        .await
        .unwrap();
    assert!(matches!(
        alice.check_post_key(&channel, &hash, &me, &held).await,
        Err(MessageError::ChannelSendEpochChanged)
    ));
}

/// #5 + #20a: After a peer device revocation (empty `excluded` set), a queued
/// post prepared under the old chain is rejected by `check_post_key` and
/// `submit_group_request` with `ChannelSendEpochChanged` without ever
/// re-depositing the retired SKDM — both while the rotation mark is pending
/// AND after a newer post rotates the live chain and clears the mark.
#[tokio::test]
async fn queued_post_after_device_revocation_with_empty_exclusions_is_rejected_without_redepositing()
 {
    use crate::services::message::dm_bootstrap::tests::{
        cache_device, cache_fixture_sender_certificate, seed_tokens,
    };
    use chatter_proto::chat_v1 as pb;
    use rand::{SeedableRng, rngs::StdRng};
    use std::convert::Infallible;
    use std::sync::{Arc, Mutex};
    use tokio::net::TcpListener;
    use tonic::body::Body;

    let calls: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let calls_srv = calls.clone();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let incoming = futures::stream::unfold(listener, |listener| async {
        Some((listener.accept().await.map(|(s, _)| s), listener))
    });
    let svc = tower::service_fn(move |request: http::Request<Body>| {
        let calls = calls_srv.clone();
        async move {
            calls.lock().unwrap().push(request.uri().path().to_owned());
            Ok::<_, Infallible>(tonic::Status::aborted("must not be called").into_http::<Body>())
        }
    });
    let server =
        tokio::spawn(tonic::transport::Server::builder().serve_with_incoming(svc, incoming));

    let t = two_members_at(&url);
    let alice = t.alice.messages();
    let (channel, bob, me) = (t.channel_id, t.bob_id.to_string(), t.alice_id.to_string());
    let unrelated = ChannelId::new();
    seed_verified(&t.alice, unrelated, 1, &[t.alice_id, t.bob_id]);

    let mut rng = StdRng::seed_from_u64(505);
    let mut own_rng = StdRng::seed_from_u64(t.alice_id.as_uuid().as_u128() as u64);
    let identity = libsignal_protocol::IdentityKeyPair::generate(&mut own_rng);
    alice
        .signal_service
        .key_store
        .set_local_identity(42, &identity.serialize())
        .unwrap();
    alice
        .signal_service
        .actor
        .rotate_signed_prekey()
        .await
        .unwrap();
    cache_device(alice, &t.bob_id, 1, &mut rng).await;
    cache_fixture_sender_certificate(&t.alice, t.alice_id);
    seed_tokens(alice, 40);

    let gate = alice.group_gate().for_distribution(&channel).unwrap();
    assert!(gate.excluded.is_empty());
    alice
        .group_send_tokens
        .put(&channel, gate.state_hash, u64::MAX, vec![1]);

    // Prepare queued post P1 under chain K1 and record Bob's device 1 as holding K1.
    let (content1, dist1) = alice
        .prepare_encrypted_content(
            &channel,
            &chatter_proto::protovalidate::test_plaintext("queued before revoke"),
            pb::message::Content::default(),
            true,
            1,
        )
        .await
        .unwrap();
    let dist1 = dist1.expect("pre-encryption SKDM");
    let bob_reg = alice
        .signal_service
        .session_registration_id(&bob, 1)
        .unwrap();
    alice
        .record_sender_key_holders(&channel, &dist1, &bob, &reached(&[(1, bob_reg)]))
        .await;
    // Unrelated channel only held by Bob's device 2, not device 1.
    record_current_holders(alice, &unrelated, &bob, &reached(&[(2, 202)])).await;
    let req1 = pb::SendMessageRequest {
        channel_id: channel.to_string(),
        content: Some(content1),
        client_request_id: uuid::Uuid::new_v4().to_string(),
        ..Default::default()
    };

    // Bob revokes device 1: PEER_DEVICES_CHANGED("revoked") must mark rotation
    // for `channel` (not `unrelated`) and archive device 1's session.
    alice
        .handle_peer_device_change(t.bob_id, 1, "revoked")
        .await;
    assert!(alice.signal_service.is_rotation_needed(&channel).unwrap());
    assert!(!alice.signal_service.is_rotation_needed(&unrelated).unwrap());
    assert!(
        alice
            .signal_service
            .session_registration_id(&bob, 1)
            .is_none()
            || !alice
                .signal_service
                .session_device_registrations(&bob)
                .await
                .unwrap()
                .iter()
                .any(|(d, _)| *d == 1),
        "revoked device session must be archived"
    );
    assert!(
        alice
            .group_gate()
            .for_distribution(&channel)
            .unwrap()
            .excluded
            .is_empty(),
        "excluded set stays empty after single-device revocation"
    );

    // Phase 1: rotation mark is pending -> P1 rejected with zero RPCs.
    assert!(matches!(
        alice
            .check_post_key(&channel, &gate.state_hash, &me, &dist1)
            .await,
        Err(MessageError::ChannelSendEpochChanged)
    ));
    assert!(matches!(
        alice.submit_group_request(&req1, &dist1).await,
        Err(MessageError::ChannelSendEpochChanged)
    ));
    assert!(
        calls.lock().unwrap().is_empty(),
        "must not re-deposit retired SKDM or submit post: {:?}",
        *calls.lock().unwrap()
    );

    // Phase 2: a newer post rotates the key to K2 and clears the rotation mark.
    // Even with `is_rotation_needed == false` and `excluded.is_empty()`, queued
    // P1 under retired K1 must STILL be rejected with zero RPCs.
    let (_content2, dist2) = alice
        .prepare_encrypted_content(
            &channel,
            &chatter_proto::protovalidate::test_plaintext("fresh after revoke"),
            pb::message::Content::default(),
            true,
            2,
        )
        .await
        .unwrap();
    let dist2 = dist2.expect("fresh chain K2");
    assert!(!alice.signal_service.is_rotation_needed(&channel).unwrap());
    assert!(matches!(
        alice
            .check_post_key(&channel, &gate.state_hash, &me, &dist1)
            .await,
        Err(MessageError::ChannelSendEpochChanged)
    ));
    assert!(matches!(
        alice.submit_group_request(&req1, &dist1).await,
        Err(MessageError::ChannelSendEpochChanged)
    ));
    assert!(calls.lock().unwrap().is_empty());

    // Meanwhile P2 under live K2 passes `check_post_key`.
    alice
        .check_post_key(&channel, &gate.state_hash, &me, &dist2)
        .await
        .unwrap();

    // Also verify #20a: mismatched distribution vs ciphertext returns retryable
    // `ChannelSendEpochChanged` (not permanent `InvalidContent`).
    let mismatch_err = alice.submit_group_request(&req1, &dist2).await.unwrap_err();
    assert!(matches!(
        mismatch_err,
        MessageError::ChannelSendEpochChanged
    ));
    assert_eq!(mismatch_err.permanent_send_failure_reason(), None);

    server.abort();
}

/// #6: Two posts queued under the same live chain (`K1@0` and `K1@1` while the
/// live chain is `K1@2`) must still record `sender_key_holders` when P1
/// deposits `K1` to a new device so later revoking that device rotates `K1`,
/// and P2 must reuse those recorded holders without re-depositing.
#[tokio::test]
async fn queued_posts_on_same_live_chain_record_new_device_holders_and_rotate_on_revocation() {
    use crate::services::message::dm_bootstrap::tests::{
        cache_device, cache_fixture_sender_certificate, seed_tokens,
    };
    use chatter_proto::chat_v1 as pb;
    use private_wire_fixture::{grpc_reply, read_grpc_request};
    use rand::{SeedableRng, rngs::StdRng};
    use std::convert::Infallible;
    use std::sync::{Arc, Mutex};
    use tokio::net::TcpListener;
    use tonic::body::Body;

    let calls: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let calls_srv = calls.clone();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let incoming = futures::stream::unfold(listener, |listener| async {
        Some((listener.accept().await.map(|(s, _)| s), listener))
    });
    let svc = tower::service_fn(move |request: http::Request<Body>| {
        let calls = calls_srv.clone();
        async move {
            let path = request.uri().path().to_owned();
            calls.lock().unwrap().push(path.clone());
            if path.ends_with("/SendSealedMessage") {
                let deposit: pb::SendSealedMessageRequest =
                    read_grpc_request(request.into_body()).await;
                let delivered = deposit.messages.iter().map(|m| m.device_id).collect();
                return Ok::<_, Infallible>(grpc_reply(pb::SendSealedMessageResponse {
                    success: true,
                    delivered_to_devices: delivered,
                    ..Default::default()
                }));
            }
            if path.ends_with("/SendGroupMessage") {
                return Ok(grpc_reply(pb::SendGroupMessageResponse {
                    success: true,
                    server_timestamp: crate::util::time::TimestampNanos::now().as_u64(),
                    ..Default::default()
                }));
            }
            Ok(tonic::Status::unimplemented("unexpected rpc").into_http())
        }
    });
    let server =
        tokio::spawn(tonic::transport::Server::builder().serve_with_incoming(svc, incoming));

    let t = two_members_at(&url);
    let alice = t.alice.messages();
    let (channel, bob) = (t.channel_id, t.bob_id.to_string());
    let mut rng = StdRng::seed_from_u64(606);
    let mut own_rng = StdRng::seed_from_u64(t.alice_id.as_uuid().as_u128() as u64);
    let identity = libsignal_protocol::IdentityKeyPair::generate(&mut own_rng);
    alice
        .signal_service
        .key_store
        .set_local_identity(42, &identity.serialize())
        .unwrap();
    alice
        .signal_service
        .actor
        .rotate_signed_prekey()
        .await
        .unwrap();
    cache_device(alice, &t.alice_id, 2, &mut rng).await;
    cache_device(alice, &t.bob_id, 1, &mut rng).await;
    cache_fixture_sender_certificate(&t.alice, t.alice_id);
    seed_tokens(alice, 60);
    let gate = alice.group_gate().for_distribution(&channel).unwrap();
    alice
        .group_send_tokens
        .put(&channel, gate.state_hash, u64::MAX, vec![1]);

    // Queue TWO posts on the same live chain BEFORE submitting either:
    // P1 is K1@0, P2 is K1@1, live chain becomes K1@2 (0 + 1 != 2).
    let (content1, dist1) = alice
        .prepare_encrypted_content(
            &channel,
            &chatter_proto::protovalidate::test_plaintext("queued post 1"),
            pb::message::Content::default(),
            true,
            10,
        )
        .await
        .unwrap();
    let dist1 = dist1.expect("P1 SKDM at iter 0");
    let (content2, dist2) = alice
        .prepare_encrypted_content(
            &channel,
            &chatter_proto::protovalidate::test_plaintext("queued post 2"),
            pb::message::Content::default(),
            true,
            11,
        )
        .await
        .unwrap();
    let dist2 = dist2.expect("P2 SKDM at iter 1");
    assert_eq!(
        alice
            .signal_service
            .inspect_own_sender_key(&channel)
            .await
            .unwrap()
            .unwrap()
            .iteration,
        2
    );

    // Bob adds a new device D2 before P1 submits.
    cache_device(alice, &t.bob_id, 2, &mut rng).await;
    let bob_d2_reg = alice
        .signal_service
        .session_registration_id(&bob, 2)
        .unwrap();

    let req1 = pb::SendMessageRequest {
        channel_id: channel.to_string(),
        content: Some(content1),
        client_request_id: uuid::Uuid::new_v4().to_string(),
        ..Default::default()
    };
    let req2 = pb::SendMessageRequest {
        channel_id: channel.to_string(),
        content: Some(content2),
        client_request_id: uuid::Uuid::new_v4().to_string(),
        ..Default::default()
    };

    // P1 submits: deposits K1@0 to Alice & Bob (D1, D2) AND records holders.
    alice.submit_group_request(&req1, &dist1).await.unwrap();
    let holders = alice.signal_service.sender_key_holders(&channel).unwrap();
    assert!(
        holders.contains(&(bob.clone(), 2, bob_d2_reg)),
        "P1 must record Bob's new device D2 in sender_key_holders even when live iteration is 2: {holders:?}"
    );
    calls.lock().unwrap().clear();

    // P2 submits on the SAME live chain: reuses recorded holders -> zero SKDM deposits.
    alice.submit_group_request(&req2, &dist2).await.unwrap();
    assert_eq!(
        *calls.lock().unwrap(),
        vec!["/chat.v1.MessageService/SendGroupMessage".to_owned()],
        "P2 on the same live chain must reuse recorded holders without re-depositing"
    );

    // Revoking Bob's D2 now rotates K1 because D2 was recorded as a holder.
    alice
        .handle_peer_device_change(t.bob_id, 2, "revoked")
        .await;
    assert!(
        alice.signal_service.is_rotation_needed(&channel).unwrap(),
        "revoking Bob's D2 must mark K1 for rotation"
    );

    server.abort();
}

// ---------------------------------------------------- verified key gating

fn bob_gateway(t: &TwoMembers) -> crate::services::gateway::MessageGateway {
    let m = t.bob.messages();
    crate::services::gateway::MessageGateway::new(
        (*m.signal_service).clone(),
        m.message_repo.clone(),
        m.channel_repo.clone(),
        m.user_repo.clone(),
        m.settings_repo.clone(),
        m.solicited_resends.clone(),
    )
}

/// Alice's SKDM exactly as it leaves for Bob: stamped with her verified state.
async fn stamped_skdm(t: &TwoMembers) -> chatter_proto::content_v1::SenderKeyDistribution {
    use chatter_proto::content_v1;
    use prost::Message as _;
    let alice = t.alice.messages();
    let skdm = t
        .alice
        .signal()
        .create_sender_key(&t.channel_id)
        .await
        .unwrap();
    let verified = alice.group_gate().for_distribution(&t.channel_id).unwrap();
    let bytes = alice.skdm_plaintext(&t.channel_id, &verified, &skdm, &t.bob_id.to_string());
    match content_v1::Content::decode(bytes.as_slice())
        .unwrap()
        .content
    {
        Some(content_v1::content::Content::SenderKey(s)) => s,
        _ => panic!("not an SKDM"),
    }
}

/// The ghost acceptance test (Design B): a user the server lists as a
/// member, but who is not in the verified state, gets no SKDM, its
/// SenderKeyRequest is not answered, and no profile key reaches it.
#[tokio::test]
async fn server_only_member_gets_no_sender_key() {
    use crate::domain::channel::{MemberRole, Membership, NotificationPreference};
    let t = two_members();
    let alice = t.alice.messages();
    let ghost = UserId::new();
    alice
        .channel_repo
        .insert_membership(&Membership {
            channel_id: t.channel_id,
            user_id: ghost,
            role: MemberRole::Admin,
            joined_at: chrono::Utc::now(),
            last_read_message_id: None,
            is_muted: false,
            muted_until: None,
            notification_preference: NotificationPreference::default(),
        })
        .unwrap();
    assert!(
        alice
            .channel_repo
            .get_membership(&t.channel_id, &ghost)
            .unwrap()
            .is_some(),
        "the server's view has the ghost"
    );

    set_own_devices(&t.alice, &[1]).await;
    let me = t.alice_id.to_string();
    assert_eq!(
        alice
            .members_lacking_sender_key(&t.channel_id, &me, 1)
            .await
            .unwrap(),
        vec![t.bob_id],
        "the pre-send top-up names verified members only"
    );
    let mut fanout = alice
        .group_gate()
        .for_distribution(&t.channel_id)
        .unwrap()
        .members();
    fanout.sort();
    let mut expected = vec![t.alice_id.to_string(), t.bob_id.to_string()];
    expected.sort();
    assert_eq!(fanout, expected, "the SKDM fan-out set excludes the ghost");

    assert!(matches!(
        alice
            .answer_sender_key_request(&t.channel_id, &ghost, &[])
            .await,
        Ok(false)
    ));
    assert!(
        !t.alice
            .signal()
            .has_sender_key(&t.channel_id)
            .await
            .unwrap(),
        "the ghost's request must not even create our key"
    );
    let skdm = t
        .alice
        .signal()
        .create_sender_key(&t.channel_id)
        .await
        .unwrap();
    assert!(
        matches!(alice.send_skdm_to_member(&t.channel_id, &ghost, &skdm).await,
            Err(MessageError::EncryptionFailed(ref e)) if e.contains("not a verified member"))
    );
    let verified = alice.group_gate().for_distribution(&t.channel_id).unwrap();
    alice
        .settings_repo
        .set_bytes(keys::PROFILE_KEY, &[9; 32])
        .unwrap();
    assert!(
        alice
            .skdm_profile_key(&verified, &ghost.to_string())
            .is_none()
    );
    assert!(
        alice
            .skdm_profile_key(&verified, &t.bob_id.to_string())
            .is_some()
    );
}

/// No verified state yet: nothing is distributed and nothing may be sent.
#[tokio::test]
async fn channel_without_verified_state_is_send_blocked() {
    let t = two_members();
    let alice = t.alice.messages();
    let other = ChannelId::new();
    let err = alice.group_gate().for_distribution(&other).unwrap_err();
    assert!(matches!(
        err,
        MessageError::MembershipNotVerified { status: None, .. }
    ));
    assert_eq!(
        err.permanent_send_failure_reason(),
        Some("Membership not verified")
    );
    assert!(
        alice
            .members_lacking_sender_key(&other, &t.alice_id.to_string(), 1)
            .await
            .is_err()
    );
    assert!(matches!(
        alice
            .answer_sender_key_request(&other, &t.bob_id, &[])
            .await,
        Ok(false)
    ));
}

/// An SKDM from a sender outside the verified state is not stored; a
/// verified member's is.
#[tokio::test]
async fn skdm_from_a_non_member_is_not_stored() {
    use chatter_proto::content_v1;
    use prost::Message as _;
    let t = two_members();
    let skdm = stamped_skdm(&t).await;
    let ghost = UserId::new();
    let gateway = bob_gateway(&t);
    let plaintext = content_v1::Content {
        content: Some(content_v1::content::Content::DataMessage(
            content_v1::DataMessage {
                timestamp: 1,
                ..Default::default()
            },
        )),
        ..Default::default()
    }
    .encode_to_vec();
    let (ge, _) = t
        .alice
        .signal()
        .encrypt_for_group(&t.channel_id, &plaintext)
        .await
        .unwrap();

    assert_eq!(
        gateway
            .accept_skdm(&ghost, 1, &t.channel_id, &skdm)
            .await
            .unwrap(),
        None
    );
    assert!(
        t.bob
            .signal()
            .decrypt_from_group(&ghost, 1, &ge)
            .await
            .is_err(),
        "nothing stored for the ghost"
    );

    assert!(
        gateway
            .accept_skdm(&t.alice_id, 1, &t.channel_id, &skdm)
            .await
            .unwrap()
            .is_some()
    );
    assert!(
        t.bob
            .signal()
            .decrypt_from_group(&t.alice_id, 1, &ge)
            .await
            .is_ok()
    );
}

/// Same revision, different hash from a verified member: Fork. The
/// channel stops distributing and sending until acknowledged.
#[tokio::test]
async fn fork_from_a_member_blocks_distribution_and_send() {
    use crate::domain::verified_state::VerificationStatus;
    let t = two_members();
    // Alice and Bob diverge at revision 2 (the server showed them different changes).
    seed_verified(&t.alice, t.channel_id, 2, &[t.alice_id, t.bob_id]);
    seed_verified(
        &t.bob,
        t.channel_id,
        2,
        &[t.alice_id, t.bob_id, UserId::new()],
    );
    let skdm = stamped_skdm(&t).await;
    let gateway = bob_gateway(&t);
    let bob = t.bob.messages();

    // A non-member claiming a fork changes nothing.
    assert_eq!(
        gateway
            .accept_skdm(&UserId::new(), 1, &t.channel_id, &skdm)
            .await
            .unwrap(),
        None
    );
    assert!(bob.group_gate().for_distribution(&t.channel_id).is_ok());

    assert!(
        gateway
            .accept_skdm(&t.alice_id, 1, &t.channel_id, &skdm)
            .await
            .unwrap()
            .is_some(),
        "a member's key is still installed: receiving is not distributing"
    );
    assert!(matches!(
        bob.group_gate().for_distribution(&t.channel_id),
        Err(MessageError::MembershipNotVerified {
            status: Some(VerificationStatus::Fork),
            ..
        })
    ));
    assert!(matches!(
        bob.answer_sender_key_request(&t.channel_id, &t.alice_id, &[])
            .await,
        Ok(false)
    ));
    assert!(
        bob.members_lacking_sender_key(&t.channel_id, &t.bob_id.to_string(), 1)
            .await
            .is_err(),
        "the pre-send top-up (and with it the send) is refused"
    );
    let skdm = t
        .bob
        .signal()
        .create_sender_key(&t.channel_id)
        .await
        .unwrap();
    assert!(matches!(
        bob.send_skdm_to_member(&t.channel_id, &t.alice_id, &skdm)
            .await,
        Err(MessageError::MembershipNotVerified { .. })
    ));
}

struct RecordingSync(tokio::sync::mpsc::UnboundedSender<(ChannelId, u64)>);

#[async_trait::async_trait]
impl ChannelStateSync for RecordingSync {
    async fn fetch_channel_changes(&self, channel_id: ChannelId, peer_revision: u64) {
        let _ = self.0.send((channel_id, peer_revision));
    }
}

/// Stamps round-trip: an SKDM and a group DataMessage carry the sender's
/// verified (revision, state_hash); equal state is in sync, and a peer
/// ahead of us has the channel service fetch the changes.
#[tokio::test]
async fn stamps_round_trip_and_a_peer_ahead_triggers_a_fetch() {
    use crate::domain::verified_state::PeerStateCheck;
    let t = two_members();
    let alice_state = t
        .alice
        .messages()
        .group_gate()
        .for_distribution(&t.channel_id)
        .unwrap();
    let skdm = stamped_skdm(&t).await;
    assert_eq!(
        (skdm.state_revision, skdm.state_hash.clone()),
        (1, alice_state.state_hash().to_vec())
    );

    let mut dm = chatter_proto::content_v1::DataMessage::default();
    stamp_group_data_message(&mut dm, &alice_state);
    let dm = <chatter_proto::content_v1::DataMessage as prost::Message>::decode(
        prost::Message::encode_to_vec(&dm).as_slice(),
    )
    .unwrap();
    assert_eq!(
        (dm.group_state_revision, dm.group_state_hash.as_slice()),
        (1, alice_state.state_hash().as_slice())
    );

    let bob = t.bob.messages();
    let gate = bob.group_gate();
    assert_eq!(
        gate.cross_check(
            &t.channel_id,
            true,
            dm.group_state_revision,
            &dm.group_state_hash
        ),
        Some(PeerStateCheck::InSync)
    );
    assert!(gate.take_peer_ahead(&t.channel_id).is_none());

    // Alice moves to revision 3; Bob is still at 1.
    seed_verified(&t.alice, t.channel_id, 2, &[t.alice_id, t.bob_id]);
    seed_verified(&t.alice, t.channel_id, 3, &[t.alice_id, t.bob_id]);
    let skdm = stamped_skdm(&t).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    bob.set_channel_state_sync(Arc::new(RecordingSync(tx)));
    bob_gateway(&t)
        .accept_skdm(&t.alice_id, 1, &t.channel_id, &skdm)
        .await
        .unwrap();
    // The SKDM's SenderKeyReceived drains the parked queue, and the record.
    bob.retry_pending_group_decrypts(t.channel_id, t.alice_id, 1)
        .await;
    assert_eq!(rx.recv().await, Some((t.channel_id, 3)));
    assert!(
        gate.take_peer_ahead(&t.channel_id).is_none(),
        "drained once"
    );
    assert!(
        bob.group_gate().for_distribution(&t.channel_id).is_ok(),
        "ahead is not a fork"
    );

    // A peer behind with a hash we recorded for that revision: in sync
    // with its past, no alert.
    let back = t.alice.messages().group_gate();
    assert_eq!(
        back.cross_check(&t.channel_id, true, 1, &alice_state.state_hash()),
        Some(PeerStateCheck::PeerBehind)
    );
}

/// A group message from a sender outside the verified state is dropped
/// before decrypting (no SenderKeyRequest, no resend request).
#[tokio::test]
async fn group_message_from_a_non_member_is_dropped() {
    use crate::domain::ids::MessageId;
    use crate::services::message::channel_inbound::{ChannelInbound, Ingested};
    let t = two_members();
    let plaintext = &chatter_proto::protovalidate::test_plaintext("from the server's ghost");
    let (ge, _) = t
        .alice
        .signal()
        .encrypt_for_group(&t.channel_id, plaintext)
        .await
        .unwrap();
    let mut copy = server_copy(&t, &MessageId::new(), TimestampNanos::now().as_u64(), &ge);
    let ghost = UserId::new();
    copy.author_id = ghost.to_string();
    let inbound = ChannelInbound::new(
        t.bob.messages().clone(),
        t.bob.attachments().clone(),
        t.bob.users().clone(),
    );
    assert_eq!(
        inbound.ingest(&copy, t.channel_id, false).await,
        Ingested::Dropped
    );
    assert!(
        t.bob.messages().pending_group_decrypts.lock().is_empty(),
        "not parked for an SKDM"
    );
}
