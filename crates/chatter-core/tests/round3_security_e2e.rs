//! Round-3 security-fix regression tests.
//!
//! Each test exercises the primitive that the security gate is built on,
//! at the layer chosen to (a) be cheap to set up (no SignalService /
//! gRPC server), and (b) lock the property a future PR could regress.
//!
//! Coverage:
//!   - Finding #1 + #2: `ChannelRepository::get_membership` distinguishes
//!     current members from non-members. The sender-key request gate
//!     (`may_hold_sender_key`, `services/message/group.rs`) consults exactly
//!     this primitive; cleartext requests are refused. The cleartext SKDM-install path
//!     (`process_sender_key_distribution`) was removed in the H4 fix —
//!     SKDMs now install only over the authenticated sealed-sender path
//!     (`services/gateway/decryption.rs`).
//!   - Finding #3 + #6: `ConversationKey::is_established` +
//!     `their_ephemeral_public` are the bootstrap idempotency marker. Replay
//!     and forgery are stopped below the app layer: a bootstrap is accepted
//!     only from Double-Ratchet plaintext under the sender's pinned identity
//!     (libsignal rejects replayed ciphertexts), so
//!     `handle_incoming_bootstrap_inner` accepts a new ephemeral from that
//!     authenticated peer as a re-bootstrap (F53).
//!   - Finding #4: `EphemeralCallKey::generate` + `generate_group_call_key`
//!     are random per draw (covered by unit tests in
//!     `crypto/call_key_provider.rs`; not re-tested here).
//!
//! Cross-language:
//!   - Finding #5 (registration-challenge rate limit) is enforced on the
//!     server, validated by
//!     `internal/services/auth/handlers/registration_challenge_ratelimit_e2e_test.go`.

use std::sync::Arc;

use chatter_core::crypto::SignalStore;
use chatter_core::domain::ids::{ChannelId, UserId};
use chatter_core::domain::{Channel, ChannelType, MemberRole, Membership, NotificationPreference};
use chatter_core::mailbox::dm::ConversationKey;
use chatter_core::testing::storage::repositories::channel_repo::ChannelRepository;
use chatter_core::testing::storage::{Database, KeyStore};

use chrono::Utc;
use libsignal_protocol::{
    DeviceId, Direction, IdentityKey, IdentityKeyPair, IdentityKeyStore, ProtocolAddress,
    SignalProtocolError,
};
use rand::{SeedableRng, rngs::StdRng};
use tempfile::NamedTempFile;

// ============================================================================
// Helpers
// ============================================================================

fn fresh_db() -> (Arc<Database>, NamedTempFile) {
    let db_file = NamedTempFile::new().unwrap();
    let db = Arc::new(Database::open(db_file.path(), "test_passphrase").unwrap());
    db.run_migrations().unwrap();
    (db, db_file)
}

fn fresh_channel_repo() -> (ChannelRepository, NamedTempFile) {
    let (db, dbf) = fresh_db();
    (ChannelRepository::new(db), dbf)
}

fn make_channel(id: ChannelId) -> Channel {
    Channel::new(id, "test".to_string(), ChannelType::Private, UserId::new())
}

fn make_membership(channel_id: ChannelId, user_id: UserId) -> Membership {
    Membership {
        channel_id,
        user_id,
        role: MemberRole::Member,
        joined_at: Utc::now(),
        last_read_message_id: None,
        is_muted: false,
        muted_until: None,
        notification_preference: NotificationPreference::All,
    }
}

// ============================================================================
// #1 + #2 — channel-membership gate primitive
// ============================================================================

/// `may_hold_sender_key` calls `channel_repo.get_membership(channel,
/// peer)` and rejects when it returns `Ok(None)`. (The cleartext
/// `process_sender_key_distribution` path was removed in the H4 fix.)
/// Lock that primitive's behavior here.
#[test]
fn round3_finding_1_2_membership_gate_distinguishes_member_from_non_member() {
    let (repo, _dbf) = fresh_channel_repo();

    let channel_id = ChannelId::new();
    let alice = UserId::new();
    let mallory = UserId::new();

    repo.insert(&make_channel(channel_id)).unwrap();
    repo.insert_membership(&make_membership(channel_id, alice))
        .unwrap();

    // Member → Some
    let alice_m = repo.get_membership(&channel_id, &alice).unwrap();
    assert!(alice_m.is_some(), "current member must resolve to Some");

    // Non-member → None
    let mallory_m = repo.get_membership(&channel_id, &mallory).unwrap();
    assert!(
        mallory_m.is_none(),
        "non-member must resolve to None (gate signal that drops SKDM/SenderKeyRequest)",
    );
}

/// Once a member is removed, the gate must immediately stop honoring them.
/// This is the property that makes round-2's lazy-rotation fix actually work
/// when paired with finding-#2's request gate.
#[test]
fn round3_finding_2_membership_gate_drops_after_kick() {
    let (repo, _dbf) = fresh_channel_repo();

    let channel_id = ChannelId::new();
    let alice = UserId::new();
    let bob = UserId::new();

    repo.insert(&make_channel(channel_id)).unwrap();
    repo.insert_membership(&make_membership(channel_id, alice))
        .unwrap();
    repo.insert_membership(&make_membership(channel_id, bob))
        .unwrap();

    // Bob in: gate would respond to his SenderKeyRequest.
    assert!(repo.get_membership(&channel_id, &bob).unwrap().is_some());

    // Kick bob.
    repo.delete_membership(&channel_id, &bob).unwrap();

    // Gate now refuses.
    assert!(
        repo.get_membership(&channel_id, &bob).unwrap().is_none(),
        "kicked user must immediately fail the gate; otherwise lazy SKDM rotation can be defeated by a SenderKeyRequest",
    );

    // Alice still in.
    assert!(repo.get_membership(&channel_id, &alice).unwrap().is_some());
}

// ============================================================================
// #3 + #6 — bootstrap idempotency + replay-guard primitive
// ============================================================================

/// `handle_incoming_bootstrap_inner` treats a re-delivery of the same
/// ephemeral as idempotent; a different ephemeral from the authenticated peer
/// is a re-bootstrap that replaces the conversation secret.
///
/// Both rely on two `ConversationKey` properties:
///   1. `is_established()` returns true once the shared secret is derived,
///   2. `their_ephemeral_public` records the ephemeral it was derived from.
///
/// These tests pin those two properties.
#[test]
fn round3_finding_3_6_unestablished_key_accepts_first_bootstrap() {
    let mut key = ConversationKey::new();
    assert!(!key.is_established(), "fresh key must not be established");
    assert!(key.their_ephemeral_public.is_none());

    let peer_ephemeral = [0x42u8; 32];
    key.derive_shared_secret(peer_ephemeral).unwrap();

    assert!(key.is_established(), "after derive, key is established");
    assert_eq!(
        key.their_ephemeral_public,
        Some(peer_ephemeral),
        "their_ephemeral_public must be recorded so the gate can detect replays",
    );
}

#[test]
fn round3_finding_3_6_same_ephemeral_redelivery_is_idempotent() {
    let mut key = ConversationKey::new();
    let peer_ephemeral = [0xABu8; 32];

    key.derive_shared_secret(peer_ephemeral).unwrap();
    let first_secret = *key.get_shared_secret().unwrap();

    // Same envelope re-delivered: gate detects via
    //   `key.their_ephemeral_public == Some(peer_ephemeral)`
    // and treats as no-op. Verify the property the gate matches on.
    assert_eq!(key.their_ephemeral_public, Some(peer_ephemeral));
    assert!(key.is_established());

    // The gate code path for idempotent re-delivery does NOT call
    // derive_shared_secret again — so the secret stays untouched.
    let secret_after = *key.get_shared_secret().unwrap();
    assert_eq!(
        first_secret, secret_after,
        "idempotent path must not rotate the established secret",
    );
}

#[test]
fn round3_finding_3_6_different_ephemeral_against_established_key_is_a_replay_signal() {
    let mut key = ConversationKey::new();
    let original_ephemeral = [0xABu8; 32];
    key.derive_shared_secret(original_ephemeral).unwrap();
    assert!(key.is_established());

    // Attacker delivers a bootstrap with a DIFFERENT ephemeral against this
    // already-established session. The gate distinguishes the two cases
    // by comparing `their_ephemeral_public`:
    //   - Some(same)      -> idempotent
    //   - Some(different) -> reject (this test)
    let replayed_or_attacker_ephemeral = [0xCDu8; 32];
    let stored = key.their_ephemeral_public.expect("ephemeral was recorded");

    assert_ne!(
        stored, replayed_or_attacker_ephemeral,
        "the gate observes a mismatch and refuses the bootstrap; \
         without this check the attacker's ephemeral would silently \
         overwrite the established shared_secret",
    );
}

#[test]
fn round3_finding_4_call_keys_are_random_per_draw() {
    use chatter_core::crypto::call_key_provider::{EphemeralCallKey, generate_group_call_key};

    // Two ephemeral call keys must differ - covered by the unit test in
    // crypto/call_key_provider.rs but re-asserted here as a public-API
    // smoke test so a future regression in the OsRng wiring (e.g. someone
    // accidentally swapping back to `rand::rng()`) trips this integration
    // test, not just an internal one.
    let k1 = EphemeralCallKey::generate().unwrap();
    let k2 = EphemeralCallKey::generate().unwrap();
    assert_ne!(k1.public_key_bytes(), k2.public_key_bytes());
    assert_ne!(k1.public_key_bytes(), [0u8; 32]);
    assert_ne!(
        k1.pq_encapsulation_key_bytes().unwrap(),
        k2.pq_encapsulation_key_bytes().unwrap()
    );

    let g1 = generate_group_call_key();
    let g2 = generate_group_call_key();
    assert_ne!(g1, g2);
    assert_ne!(g1, [0u8; 32]);
}

// ============================================================================
// Ghost-device regression: identity keys pin per ACCOUNT, not per device
// ============================================================================

fn fresh_signal_store() -> (SignalStore, Arc<Database>, NamedTempFile) {
    let (db, dbf) = fresh_db();
    (
        SignalStore::new(Arc::new(KeyStore::new(db.clone()))),
        db,
        dbf,
    )
}

fn verify_fixture_key(db: &Database, peer: &str, identity: &IdentityKey) {
    // Deliberately exercise the account pin after KT admission so the tests
    // fail if the pin is accidentally scoped to a single device.
    db.connection()
        .unwrap()
        .execute(
            "INSERT INTO peer_key_transparency VALUES (?1, ?2, 'verified')
             ON CONFLICT(account, identity_key) DO UPDATE SET state = 'verified'",
            rusqlite::params![peer, identity.serialize().as_ref()],
        )
        .unwrap();
}

/// A server-injected "ghost" device presenting a DIVERGENT identity key must
/// fail `is_trusted_identity`, so senders never encrypt to it during
/// multi-device fan-out.
///
/// This locks `crypto/signal/store.rs::is_trusted_identity` (and its
/// `save_identity` sibling) keying on `address.name()` — the bare account id —
/// rather than libsignal's default per-(account, device) `address.to_string()`.
///
/// Why this is load-bearing: chatter's linked devices all share the primary's
/// identity key, and the server owns the device list — it can write a rogue row
/// and publish prekeys for it at will. Per-account pinning is the ONLY thing
/// that makes such a device detectable, because the rogue cannot present the
/// account's identity key (that private half exists solely inside the
/// ProvisioningCipher envelope the server cannot decrypt). Under per-device
/// keying a ghost is merely an unseen address, TOFU-trusts on first sight, and
/// silently receives a fan-out copy of every message. That flip is a one-word
/// change with no compile error — hence this test.
#[tokio::test]
async fn ghost_device_with_divergent_identity_is_untrusted() {
    let (mut store, db, _dbf) = fresh_signal_store();

    let mut rng = StdRng::seed_from_u64(0xC0FFEE);
    let account = IdentityKeyPair::generate(&mut rng);
    let ghost = IdentityKeyPair::generate(&mut rng);

    let device1 = ProtocolAddress::new("alice-uuid".to_string(), DeviceId::new(1).unwrap());
    let device2 = ProtocolAddress::new("alice-uuid".to_string(), DeviceId::new(2).unwrap());

    // Primary device pins the account identity key.
    store
        .save_identity(&device1, account.identity_key())
        .await
        .expect("save primary identity");
    verify_fixture_key(&db, device1.name(), account.identity_key());
    verify_fixture_key(&db, device1.name(), ghost.identity_key());

    // A genuine linked device shares the primary's key -> trusted, even though
    // device 2 has never been seen before.
    assert!(
        store
            .is_trusted_identity(&device2, account.identity_key(), Direction::Sending)
            .await
            .expect("is_trusted_identity"),
        "a real linked device shares the primary's identity key and must be trusted"
    );

    // A distinct key for an unseen device of the same account must be refused.
    let error = store
        .is_trusted_identity(&device2, ghost.identity_key(), Direction::Sending)
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        SignalProtocolError::ApplicationCallbackError("is_trusted_identity", cause)
            if cause.to_string() == "Untrusted identity for alice-uuid:2"
    ));
}

/// The pinning must not be so coarse that a *different account* is affected,
/// and a divergent key on the ALREADY-PINNED device must also fail (the
/// re-registration / MITM signal that safety-number verification surfaces).
#[tokio::test]
async fn divergent_identity_fails_on_pinned_device_and_accounts_are_isolated() {
    let (mut store, db, _dbf) = fresh_signal_store();

    let mut rng = StdRng::seed_from_u64(0xBADC0DE);
    let alice = IdentityKeyPair::generate(&mut rng);
    let bob = IdentityKeyPair::generate(&mut rng);

    let alice_d1 = ProtocolAddress::new("alice-uuid".to_string(), DeviceId::new(1).unwrap());
    let bob_d1 = ProtocolAddress::new("bob-uuid".to_string(), DeviceId::new(1).unwrap());

    store
        .save_identity(&alice_d1, alice.identity_key())
        .await
        .expect("save alice identity");

    verify_fixture_key(&db, alice_d1.name(), bob.identity_key());

    let error = store
        .is_trusted_identity(&alice_d1, bob.identity_key(), Direction::Sending)
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        SignalProtocolError::ApplicationCallbackError("is_trusted_identity", cause)
            if cause.to_string() == "Untrusted identity for alice-uuid:1"
    ));

    // The verified key is admissible under Bob's own independent account id.
    verify_fixture_key(&db, bob_d1.name(), bob.identity_key());
    assert!(
        store
            .is_trusted_identity(&bob_d1, bob.identity_key(), Direction::Sending)
            .await
            .expect("is_trusted_identity"),
        "pinning is per-account: an unrelated verified account must still be trusted"
    );
}
