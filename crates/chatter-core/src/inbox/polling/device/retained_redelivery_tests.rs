//! H14: a primary device-inbox sealed envelope decrypts, is kept on the server
//! because storing its message failed, and is then redelivered under the same
//! server GUID.
//!
//! Decryption commits the Double Ratchet before the message row is written, so
//! libsignal can only report the redelivery as a duplicate. The content must
//! come from `storage::device_receive_pending`. It is written in the same
//! transaction as the ratchet step, and is used only for the same GUID,
//! account, device, server timestamp and envelope bytes.
//!
//! Local-only fixture:
//! - one temporary database;
//! - the repository's committed development trust root;
//! - in-memory peer keys.
//!
//! No keyring, network or device is used, and no message content is printed.

#![cfg(test)]

use super::*;
use crate::crypto::signal::{PreKeyManager, SealedSenderManager, SessionManager};
use crate::domain::message::{ConversationType, MessageContent};
use crate::inbox::ack_policy::{AckDecision, RetryBudget};
use crate::mailbox::group::GroupMailboxManager;
use crate::services::message::SolicitedResends;
use crate::services::signal::SignalService;
use crate::storage::device_receive_pending;
use crate::storage::repositories::AnonGroupRepository;
use crate::storage::repositories::settings_repo::keys;
use crate::storage::{Database, KeyStore, SettingsRepository, UserRepository};
use libsignal_protocol::{
    DeviceId, IdentityKeyPair, InMemSignalProtocolStore, KeyPair, PrivateKey, ProtocolAddress,
    SenderCertificate, ServerCertificate, Timestamp,
};
use rand::SeedableRng;

struct Inbox {
    _dir: tempfile::TempDir,
    db: Arc<Database>,
    key_store: Arc<KeyStore>,
    settings: Arc<SettingsRepository>,
    signal: SignalService,
    message_repo: Arc<MessageRepository>,
    channel_repo: Arc<ChannelRepository>,
    gateway: Arc<MessageGateway>,
    pipeline: MessageValidationPipeline,
    events: broadcast::Sender<InboxEvent>,
    _received: broadcast::Receiver<InboxEvent>,
    stats: Arc<RwLock<InboxStats>>,
    anon_groups: AnonGroupRepository,
    ephemeral: Arc<EphemeralRepository>,
    coordinator: Arc<GroupCoordinator>,
    /// One budget across deliveries, as one poller keeps it.
    budget: RetryBudget,
    me: UserId,
    peer: UserId,
    sent_at: u64,
    body: String,
    /// A real sealed PreKey message from `peer` to `me`, under one server GUID.
    delivery: DeviceMessage,
}

impl Inbox {
    async fn new() -> Self {
        Self::with_data_message(|_| {}).await
    }

    async fn with_data_message(edit: impl FnOnce(&mut DataMessage)) -> Self {
        use base64::Engine as _;

        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(Database::open(&dir.path().join("inbox.db"), "h14-fixture").unwrap());
        db.run_migrations().unwrap();
        let mut rng = rand::rngs::StdRng::seed_from_u64(0x14);

        let me = UserId::new();
        let peer = UserId::new();
        let settings = Arc::new(SettingsRepository::new(db.clone()));
        settings
            .set(keys::CURRENT_USER_ID, &me.to_string())
            .unwrap();
        settings.set(keys::CURRENT_DEVICE_ID, &1u32).unwrap();
        let key_store = Arc::new(KeyStore::new(db.clone()));
        let local = IdentityKeyPair::generate(&mut rng);
        key_store
            .set_local_identity(1234, &local.serialize())
            .unwrap();
        let prekeys = PreKeyManager::new(key_store.clone());
        let one_time = prekeys.generate_prekey(&mut rng, 1).unwrap();
        let signed = prekeys.generate_signed_prekey(&mut rng, 2, &local).unwrap();
        let kyber = prekeys.generate_kyber_prekey(3, &local).unwrap();
        let bundle = prekeys
            .create_prekey_bundle(
                1234,
                1,
                Some(&one_time),
                &signed,
                &kyber,
                *local.identity_key(),
            )
            .unwrap();

        // The peer starts a session from our bundle, so its first envelope is
        // a PreKey message whose decryption consumes one-time prekey 1.
        let device = DeviceId::try_from(1u32).unwrap();
        let recipient = ProtocolAddress::new(me.to_string(), device);
        let peer_address = ProtocolAddress::new(peer.to_string(), device);
        let peer_identity = IdentityKeyPair::generate(&mut rng);
        let mut sender = InMemSignalProtocolStore::new(peer_identity, 5678).unwrap();
        SessionManager::establish_session(
            &recipient,
            &peer_address,
            &mut sender.session_store,
            &mut sender.identity_store,
            &bundle,
            &mut rng,
        )
        .await
        .unwrap();

        // Same public development root as sealed_sender_decrypt_labels_unratcheted_plaintext.
        let root = PrivateKey::deserialize(
            &base64::engine::general_purpose::STANDARD
                .decode("ELMk0o1RlhsHCk8vQ/bWbtRDeQvcC4PuN8+U1Xg90Ek=")
                .unwrap(),
        )
        .unwrap();
        let signer = KeyPair::generate(&mut rng);
        let server = ServerCertificate::new(1, signer.public_key, &root, &mut rng).unwrap();
        let server_timestamp = crate::util::time::TimestampNanos::now().as_u64();
        let cert = SenderCertificate::new(
            peer.to_string(),
            None,
            *peer_identity.public_key(),
            device,
            Timestamp::from_epoch_millis(server_timestamp / 1_000_000 + 3_600_000),
            server,
            &signer.private_key,
            &mut rng,
        )
        .unwrap();

        let sent_at = server_timestamp - 1_000_000_000;
        let body = "h14 regression fixture".to_string();
        let mut dm = DataMessage {
            body: body.clone(),
            timestamp: sent_at,
            ..Default::default()
        };
        edit(&mut dm);
        let mut wrap = Content {
            timestamp: sent_at,
            content: Some(content::Content::DataMessage(dm)),
            ..Default::default()
        };
        crate::services::message::MessageService::pad_content_to_bucket(&mut wrap);
        let envelope = SealedSenderManager::encrypt(
            &wrap.encode_to_vec(),
            &cert,
            &recipient,
            &mut sender.session_store,
            &mut sender.identity_store,
        )
        .await
        .unwrap();
        let delivery = DeviceMessage {
            message_guid: MessageId::new().to_string(),
            envelope,
            envelope_type: EnvelopeType::SealedSender as i32,
            server_timestamp,
            ..Default::default()
        };

        let signal = SignalService::new(key_store.clone(), settings.clone());
        let message_repo = Arc::new(MessageRepository::new(db.clone()));
        let channel_repo = Arc::new(ChannelRepository::new(db.clone()));
        let gateway = Arc::new(MessageGateway::new(
            signal.clone(),
            message_repo.clone(),
            channel_repo.clone(),
            Arc::new(UserRepository::new(db.clone())),
            settings.clone(),
            SolicitedResends::load(settings.clone()),
        ));
        let (events, _received) = broadcast::channel::<InboxEvent>(64);
        Self {
            _dir: dir,
            key_store,
            settings,
            signal,
            message_repo,
            channel_repo,
            gateway,
            pipeline: MessageValidationPipeline::new(),
            events,
            _received,
            stats: Arc::new(RwLock::new(InboxStats::default())),
            anon_groups: AnonGroupRepository::new(db.clone()),
            ephemeral: Arc::new(EphemeralRepository::new(db.clone())),
            coordinator: Arc::new(GroupCoordinator::new(Arc::new(GroupMailboxManager::new(
                db.clone(),
            )))),
            db,
            budget: RetryBudget::new(),
            me,
            peer,
            sent_at,
            body,
            delivery,
        }
    }

    async fn deliver(&self, msg: &DeviceMessage) -> AckDecision {
        process_device_message(
            msg,
            &self.pipeline,
            &self.events,
            &self.stats,
            &self.gateway,
            &self.message_repo,
            &self.channel_repo,
            &self.anon_groups,
            &self.ephemeral,
            &self.coordinator,
            None,
            &self.budget,
        )
        .await
    }

    /// The peer's message, filed in its DM, if stored.
    fn stored(&self) -> Option<Message> {
        self.message_repo
            .get_by_sender_timestamp(&self.peer, self.sent_at)
            .unwrap()
            .filter(|m| {
                m.conversation_id == ChannelId::from(self.peer)
                    && m.conversation_type == ConversationType::ServerDm
            })
    }

    fn stored_rows(&self) -> i64 {
        self.count(&format!(
            "SELECT count(*) FROM messages WHERE sent_at = {}",
            self.sent_at
        ))
    }

    fn kept_rows(&self) -> i64 {
        self.count("SELECT count(*) FROM device_receive_pending")
    }

    fn count(&self, sql: &str) -> i64 {
        self.db
            .connection()
            .unwrap()
            .query_row(sql, [], |r| r.get(0))
            .unwrap()
    }

    fn ratchet_moved(&self) -> bool {
        self.key_store.get_prekey(1).unwrap().is_none()
    }

    /// A transient local write failure, scoped to this one message row. The
    /// writer connection is shared, so the TEMP trigger covers the gateway's insert.
    fn fail_message_insert(&self) {
        self.db
            .connection()
            .unwrap()
            .execute_batch(&format!(
                "CREATE TEMP TRIGGER h14_insert_fails BEFORE INSERT ON messages \
                 WHEN NEW.sent_at = {} BEGIN SELECT RAISE(ABORT, 'h14 fixture write failure'); END;",
                self.sent_at
            ))
            .unwrap();
    }

    fn heal_message_insert(&self) {
        self.db
            .connection()
            .unwrap()
            .execute_batch("DROP TRIGGER h14_insert_fails")
            .unwrap();
    }

    fn session_committed(&self) -> bool {
        self.key_store
            .load_session(&format!("{}:1", self.peer))
            .unwrap()
            .is_some()
    }

    fn stored_matches_what_was_sent(&self) -> bool {
        self.stored()
            .is_some_and(|m| matches!(&m.content, MessageContent::Text(text) if *text == self.body))
    }

    /// First delivery while storing fails: decrypted, ratchet committed,
    /// nothing stored, envelope kept on the server, content kept locally.
    async fn retain_after_decrypt(&self) {
        self.fail_message_insert();
        assert_eq!(self.deliver(&self.delivery).await, AckDecision::Retain);
        assert!(
            self.stored().is_none(),
            "the injected failure stored the row"
        );
        assert!(
            self.ratchet_moved(),
            "decryption must have consumed the one-time prekey"
        );
        assert!(
            self.session_committed(),
            "decryption must have committed the peer session"
        );
        assert_eq!(self.kept_rows(), 1, "the decrypted content must be kept");
        self.heal_message_insert();
    }
}

#[tokio::test]
async fn retained_sealed_envelope_is_stored_when_the_same_guid_is_redelivered() {
    let inbox = Inbox::new().await;
    inbox.retain_after_decrypt().await;

    // libsignal alone cannot recover it: the chain has advanced past these bytes.
    let again = inbox
        .signal
        .decrypt_message(&inbox.delivery.envelope, inbox.delivery.server_timestamp)
        .await;
    assert!(
        matches!(
            again,
            Err(ServiceError::Crypto(CryptoError::DuplicateMessage { .. }))
        ),
        "a second raw decrypt must be refused as a duplicate (ok={})",
        again.is_ok()
    );

    let second = inbox.deliver(&inbox.delivery).await;
    assert!(
        inbox.stored().is_some(),
        "the retained envelope was answered with {second:?} on redelivery, but no message was stored"
    );
    assert!(
        inbox.stored_matches_what_was_sent(),
        "the recovered message differs from what was sent"
    );
    assert_eq!(second, AckDecision::Ack);
    assert_eq!(
        inbox.kept_rows(),
        0,
        "acknowledging must drop the kept content"
    );

    // A replay of the acknowledged envelope stores nothing twice.
    assert_eq!(inbox.deliver(&inbox.delivery).await, AckDecision::Ack);
    assert_eq!(inbox.stored_rows(), 1);
    assert_eq!(inbox.kept_rows(), 0);
}

#[tokio::test]
async fn kept_content_is_replayed_only_for_its_own_guid_account_and_device() {
    let inbox = Inbox::new().await;
    inbox.retain_after_decrypt().await;

    // The same bytes under another GUID: only a duplicate, and the content
    // kept for the original GUID is neither used nor dropped.
    let mut copied = inbox.delivery.clone();
    copied.message_guid = MessageId::new().to_string();
    assert_eq!(inbox.deliver(&copied).await, AckDecision::Ack);
    assert!(inbox.stored().is_none());
    assert_eq!(inbox.kept_rows(), 1);

    // Another account signed in on this database without a wipe: does not
    // see, replay, or delete `me`'s kept row under the shared GUID.
    let other = UserId::new();
    inbox
        .settings
        .set(keys::CURRENT_USER_ID, &other.to_string())
        .unwrap();
    assert_eq!(inbox.deliver(&inbox.delivery).await, AckDecision::Ack);
    assert!(inbox.stored().is_none());
    assert_eq!(inbox.kept_rows(), 1);

    // Another device of the same account: also isolated from device 1's row.
    inbox
        .settings
        .set(keys::CURRENT_USER_ID, &inbox.me.to_string())
        .unwrap();
    inbox.settings.set(keys::CURRENT_DEVICE_ID, &2u32).unwrap();
    assert_eq!(inbox.deliver(&inbox.delivery).await, AckDecision::Ack);
    assert!(inbox.stored().is_none());
    assert_eq!(inbox.kept_rows(), 1);
    inbox.settings.set(keys::CURRENT_DEVICE_ID, &1u32).unwrap();

    // Signed out: kept back before anything is read.
    inbox.settings.delete(keys::CURRENT_USER_ID).unwrap();
    assert_eq!(inbox.deliver(&inbox.delivery).await, AckDecision::Retain);
    assert!(inbox.stored().is_none());
    assert_eq!(inbox.kept_rows(), 1);

    // The same account and device again: the original envelope recovers.
    inbox
        .settings
        .set(keys::CURRENT_USER_ID, &inbox.me.to_string())
        .unwrap();
    assert_eq!(inbox.deliver(&inbox.delivery).await, AckDecision::Ack);
    assert!(inbox.stored_matches_what_was_sent());
    assert_eq!(inbox.kept_rows(), 0);
}

#[tokio::test]
async fn a_full_journal_keeps_the_envelope_before_the_ratchet_moves() {
    let inbox = Inbox::new().await;
    inbox
        .db
        .connection()
        .unwrap()
        .execute(
            "WITH RECURSIVE n(x) AS (SELECT 1 UNION ALL SELECT x+1 FROM n WHERE x<?4)
             INSERT INTO device_receive_pending
             SELECT 'filler-'||x,?1,1,1,zeroblob(32),?2,1,3,X'07',?3 FROM n",
            rusqlite::params![
                inbox.me.to_string(),
                UserId::new().to_string(),
                chrono::Utc::now().timestamp_millis(),
                device_receive_pending::MAX_PENDING
            ],
        )
        .unwrap();
    assert_eq!(inbox.deliver(&inbox.delivery).await, AckDecision::Retain);
    assert!(
        !inbox.ratchet_moved(),
        "a refused envelope must not take its ratchet step"
    );
    assert!(inbox.stored().is_none());

    inbox
        .db
        .connection()
        .unwrap()
        .execute_batch("DELETE FROM device_receive_pending")
        .unwrap();
    assert_eq!(inbox.deliver(&inbox.delivery).await, AckDecision::Ack);
    assert!(inbox.stored_matches_what_was_sent());
}

#[tokio::test]
async fn a_failed_journal_insert_rolls_back_the_ratchet_step() {
    let inbox = Inbox::new().await;
    inbox
        .db
        .connection()
        .unwrap()
        .execute_batch(
            "CREATE TEMP TRIGGER h14_journal_fails BEFORE INSERT ON device_receive_pending \
             BEGIN SELECT RAISE(ABORT, 'h14 fixture journal failure'); END;",
        )
        .unwrap();
    assert_eq!(inbox.deliver(&inbox.delivery).await, AckDecision::Retain);
    assert!(
        !inbox.ratchet_moved(),
        "the one-time prekey must survive a failed journal insert"
    );
    assert!(
        !inbox.session_committed(),
        "no session may commit without its kept content"
    );
    assert!(inbox.stored().is_none());
    assert_eq!(inbox.kept_rows(), 0);

    inbox
        .db
        .connection()
        .unwrap()
        .execute_batch("DROP TRIGGER h14_journal_fails")
        .unwrap();
    assert_eq!(inbox.deliver(&inbox.delivery).await, AckDecision::Ack);
    assert!(inbox.stored_matches_what_was_sent());
    assert_eq!(inbox.kept_rows(), 0);
}

/// The server queues one envelope per GUID for a device and stores its
/// timestamp when it queues it (`device_queue.go`). So a delivery under the
/// kept GUID with another server timestamp or other bytes means the kept
/// envelope has left the queue: what was kept for it (a retire that failed)
/// is dropped, and is never handed to the newcomer.
#[tokio::test]
async fn a_delivery_bound_to_anything_else_never_gets_the_kept_content() {
    for vary in [
        (|m: &mut DeviceMessage| m.server_timestamp += 1) as fn(&mut DeviceMessage),
        |m: &mut DeviceMessage| {
            let last = m.envelope.len() - 1;
            m.envelope[last] ^= 1;
        },
    ] {
        let inbox = Inbox::new().await;
        inbox.retain_after_decrypt().await;
        let mut other = inbox.delivery.clone();
        vary(&mut other);
        // Same bytes: a duplicate. Other bytes: an envelope that does not
        // open. Neither is retried, and neither stores anything.
        assert_eq!(inbox.deliver(&other).await, AckDecision::Ack);
        assert!(inbox.stored().is_none());
        assert_eq!(inbox.kept_rows(), 0, "the unclaimable row was not dropped");
    }
}

#[tokio::test]
async fn a_kept_receive_from_a_sender_blocked_since_is_dropped_on_replay() {
    let inbox = Inbox::new().await;
    inbox.retain_after_decrypt().await;
    {
        let conn = inbox.db.connection().unwrap();
        conn.execute_batch("PRAGMA foreign_keys = OFF").unwrap();
        conn.execute(
            "INSERT INTO friendships (user_id, friend_id, status, created_at) VALUES (?1, ?2, 2, 'now')",
            rusqlite::params![inbox.me.to_string(), inbox.peer.to_string()],
        )
        .unwrap();
    }
    assert_eq!(inbox.deliver(&inbox.delivery).await, AckDecision::Ack);
    assert!(inbox.stored().is_none());
    assert_eq!(inbox.kept_rows(), 0);
}

#[tokio::test]
async fn rotated_dm_profile_key_survives_transient_write_failure_without_downgrade() {
    let key_v1 = [0x11u8; 32];
    let key_v2 = [0x22u8; 32];
    let inbox = Inbox::with_data_message(|dm| dm.profile_key = Some(key_v1.to_vec())).await;
    let users = UserRepository::new(inbox.db.clone());

    // First delivery fails storing into `messages`, but commits the ratchet +
    // rotated profile key atomically so outbound DMs do not stall in
    // `WAITING_FOR_CONTACT_KEY`.
    inbox.retain_after_decrypt().await;
    assert_eq!(
        users
            .get_friend_profile_key(&inbox.me, &inbox.peer)
            .unwrap(),
        Some(key_v1)
    );

    // A newer profile key rotation arrives before redelivery: replaying the
    // kept message must NOT downgrade `key_v2` back to `key_v1`.
    assert!(
        users
            .set_friend_profile_key(&inbox.me, &inbox.peer, &key_v2)
            .unwrap()
    );
    assert_eq!(inbox.deliver(&inbox.delivery).await, AckDecision::Ack);
    assert!(inbox.stored_matches_what_was_sent());
    assert_eq!(inbox.kept_rows(), 0);
    assert_eq!(
        users
            .get_friend_profile_key(&inbox.me, &inbox.peer)
            .unwrap(),
        Some(key_v2)
    );
}

#[tokio::test]
async fn fresh_dm_profile_key_still_emits_profile_key_received_event() {
    let key_v1 = [0x33u8; 32];
    let inbox = Inbox::with_data_message(|dm| dm.profile_key = Some(key_v1.to_vec())).await;
    let mut rx = inbox.events.subscribe();

    assert_eq!(inbox.deliver(&inbox.delivery).await, AckDecision::Ack);
    assert!(inbox.stored_matches_what_was_sent());
    let mut saw_profile_key_event = false;
    while let Ok(ev) = rx.try_recv() {
        if matches!(ev, InboxEvent::ProfileKeyReceived { sender_id } if sender_id == inbox.peer) {
            saw_profile_key_event = true;
        }
    }
    assert!(
        saw_profile_key_event,
        "atomic profile_key commit must still emit InboxEvent::ProfileKeyReceived"
    );
}

#[tokio::test]
async fn solicited_group_resend_keeps_canonical_server_id_across_redelivery() {
    use crate::domain::verified_state::{
        ChannelRole, Member, MemberStatus, MembershipState, PendingChange, Policy, VerifiedChange,
    };
    use crate::storage::repositories::verified_membership_repo::VerifiedMembershipRepository;
    use chatter_proto::chat_v1 as pb;

    let channel_id = ChannelId::new();
    let canonical_id = MessageId::new();
    let inbox = Inbox::with_data_message(|dm| {
        dm.channel_id = channel_id.to_string();
        dm.message_id = canonical_id.to_string();
    })
    .await;

    // Admit peer into verified membership for `channel_id`.
    let state = MembershipState {
        channel_id: channel_id.to_string(),
        revision: 1,
        members: [inbox.me, inbox.peer]
            .into_iter()
            .map(|u| {
                (
                    u.to_string(),
                    Member {
                        role: ChannelRole::Member,
                        status: MemberStatus::Active,
                        identity_key: [5; 33],
                        muted_until: 0,
                    },
                )
            })
            .collect(),
        policy: Policy::defaults(false),
        invites: Default::default(),
        disappearing_seconds: 0,
        channel_type: pb::ChannelType::ChannelPrivate,
    };
    let hash = state.hash();
    VerifiedMembershipRepository::new(inbox.db.clone())
        .commit(
            &channel_id,
            &pb::ChannelChange {
                actions: vec![1],
                signature: vec![],
                invite_proof: vec![],
            },
            &VerifiedChange(PendingChange {
                author_user_id: inbox.me.to_string(),
                author_identity_key: [5; 33],
                timestamp: 0,
                new_state: state,
                new_state_hash: hash,
            }),
        )
        .unwrap();

    // Mark this group resend as solicited.
    let solicited_key = (channel_id, inbox.peer, inbox.sent_at / 1_000_000);
    inbox.gateway.solicited_resends.insert(solicited_key);

    // First delivery fails storing into `messages`: `solicited_resends` must
    // NOT be consumed before persistence succeeds.
    inbox.fail_message_insert();
    assert_eq!(inbox.deliver(&inbox.delivery).await, AckDecision::Retain);
    assert!(inbox.gateway.solicited_resends.contains(&solicited_key));
    assert_eq!(inbox.kept_rows(), 1);
    inbox.heal_message_insert();

    // Redelivery replays from `device_receive_pending`, stores under the
    // canonical server `message_id`, and then consumes `solicited_resends`.
    assert_eq!(inbox.deliver(&inbox.delivery).await, AckDecision::Ack);
    assert!(!inbox.gateway.solicited_resends.contains(&solicited_key));
    assert_eq!(inbox.kept_rows(), 0);
    let stored = inbox
        .message_repo
        .get(&canonical_id)
        .unwrap()
        .expect("replayed resend must keep canonical server message_id");
    assert_eq!(stored.conversation_id, channel_id);
    assert_eq!(stored.as_text(), Some(inbox.body.as_str()));
}

#[tokio::test]
async fn timestamp_zero_sealed_envelope_acks_without_touching_journal() {
    let inbox = Inbox::new().await;
    let mut bad = inbox.delivery.clone();
    bad.server_timestamp = 0;
    assert_eq!(inbox.deliver(&bad).await, AckDecision::Ack);
    assert!(!inbox.ratchet_moved());
    assert_eq!(inbox.kept_rows(), 0);
}
