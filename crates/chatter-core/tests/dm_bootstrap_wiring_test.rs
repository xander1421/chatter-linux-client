//! Integration tests for DM bootstrap wiring.
//!
//! Tests that the full DM bootstrap flow works:
//! 1. KeyExchange messages in sealed sender are detected
//! 2. DomainEvent::KeyExchangeReceived is emitted
//! 3. DM bootstrap handler receives and processes the event

use std::time::Duration;

use prost::Message as ProstMessage;

use chatter_core::crypto::envelope_crypto::{
    MAILBOX_ENC_PUBLIC_LEN, generate_mailbox_encryption_key,
};
use chatter_core::domain::{ChannelId, UserId};
use chatter_core::events::EventBus;
use chatter_core::mailbox::dm::bootstrap::{DmBootstrap, MailboxAnnouncement};
use chatter_core::testing::inbox::handlers::DomainEvent;
use chatter_core::testing::services::gateway::SealedSenderResult;
use chatter_proto::content_v1::{Content, KeyExchange, content};

/// Test that SealedSenderResult::KeyExchange is returned for KeyExchange content.
#[test]
fn test_sealed_sender_result_key_exchange_variant() {
    let sender_id = UserId::new();
    let conversation_id = "test-conversation-123".to_string();
    let ephemeral_pk = vec![0xABu8; MailboxAnnouncement::LEN]; // 1280-byte hybrid bootstrap key

    let result = SealedSenderResult::KeyExchange {
        sender_id,
        sender_device_id: 1,
        conversation_id: conversation_id.clone(),
        ephemeral_public_key: ephemeral_pk.clone(),
        timestamp: 1704067200000,
    };

    // Verify we can match on the variant and extract fields
    match result {
        SealedSenderResult::KeyExchange {
            sender_id: s,
            conversation_id: c,
            ephemeral_public_key: k,
            timestamp: t,
            ..
        } => {
            assert_eq!(s, sender_id);
            assert_eq!(c, conversation_id);
            assert_eq!(k.len(), MailboxAnnouncement::LEN);
            assert_eq!(t, 1704067200000);
        }
        _ => panic!("Expected KeyExchange variant"),
    }
}

/// Test that DomainEvent::KeyExchangeReceived can carry both 32 and 64 byte keys.
#[test]
fn test_domain_event_key_exchange_received_32_bytes() {
    let sender_id = UserId::new();
    let conversation_id = ChannelId::new();
    let ephemeral_pk: Vec<u8> = (0..32).collect(); // 32-byte regular key

    let event = DomainEvent::KeyExchangeReceived {
        sender_id,
        sender_device_id: 1,
        conversation_id,
        ephemeral_public_key: ephemeral_pk.clone(),
        timestamp: 1704067200000,
    };

    if let DomainEvent::KeyExchangeReceived {
        ephemeral_public_key,
        ..
    } = event
    {
        assert_eq!(ephemeral_public_key.len(), 32);
    } else {
        panic!("Expected KeyExchangeReceived event");
    }
}

#[test]
fn test_domain_event_key_exchange_received_announcement() {
    let sender_id = UserId::new();
    let conversation_id = ChannelId::new();
    let ephemeral_pk = vec![0x5Au8; MailboxAnnouncement::LEN];

    let event = DomainEvent::KeyExchangeReceived {
        sender_id,
        sender_device_id: 1,
        conversation_id,
        ephemeral_public_key: ephemeral_pk.clone(),
        timestamp: 1704067200000,
    };

    if let DomainEvent::KeyExchangeReceived {
        ephemeral_public_key,
        ..
    } = event
    {
        assert_eq!(ephemeral_public_key.len(), MailboxAnnouncement::LEN);
        assert!(DmBootstrap::is_bootstrap_message(&ephemeral_public_key));
    } else {
        panic!("Expected KeyExchangeReceived event");
    }
}

/// Test that EventBus can transmit KeyExchangeReceived events.
#[tokio::test]
async fn test_event_bus_transmits_key_exchange_received() {
    let event_bus = EventBus::new();
    let mut rx = event_bus.subscribe_domain();

    let sender_id = UserId::new();
    let conversation_id = ChannelId::new();
    let ephemeral_pk: Vec<u8> = (0..64).collect();

    // Emit event
    let sent_count = event_bus.emit_domain(DomainEvent::KeyExchangeReceived {
        sender_id,
        sender_device_id: 1,
        conversation_id,
        ephemeral_public_key: ephemeral_pk.clone(),
        timestamp: 1704067200000,
    });

    assert_eq!(sent_count, 1, "Event should be sent to 1 subscriber");

    // Receive event
    let received = tokio::time::timeout(Duration::from_secs(1), rx.recv())
        .await
        .expect("Should receive within timeout")
        .expect("Should receive event");

    if let DomainEvent::KeyExchangeReceived {
        sender_id: s,
        sender_device_id: 1,
        conversation_id: c,
        ephemeral_public_key: k,
        timestamp: t,
    } = received
    {
        assert_eq!(s, sender_id);
        assert_eq!(c, conversation_id);
        assert_eq!(k, ephemeral_pk);
        assert_eq!(t, 1704067200000);
    } else {
        panic!("Expected KeyExchangeReceived event");
    }
}

/// Test that multiple subscribers can receive the same KeyExchangeReceived event.
#[tokio::test]
async fn test_event_bus_multiple_subscribers_key_exchange() {
    let event_bus = EventBus::new();
    let mut rx1 = event_bus.subscribe_domain();
    let mut rx2 = event_bus.subscribe_domain();

    let sender_id = UserId::new();
    let conversation_id = ChannelId::new();
    let ephemeral_pk: Vec<u8> = (0..64).collect();

    // Emit event
    let sent_count = event_bus.emit_domain(DomainEvent::KeyExchangeReceived {
        sender_id,
        sender_device_id: 1,
        conversation_id,
        ephemeral_public_key: ephemeral_pk,
        timestamp: 1704067200000,
    });

    assert_eq!(sent_count, 2, "Event should be sent to 2 subscribers");

    // Both should receive
    let event1 = rx1.recv().await.expect("Subscriber 1 should receive");
    let event2 = rx2.recv().await.expect("Subscriber 2 should receive");

    assert!(matches!(event1, DomainEvent::KeyExchangeReceived { .. }));
    assert!(matches!(event2, DomainEvent::KeyExchangeReceived { .. }));
}

/// Test Content proto encoding/decoding with hybrid 1280-byte KeyExchange.
#[test]
fn test_content_proto_key_exchange_round_trip() {
    let (_, enc_pk) = generate_mailbox_encryption_key().unwrap();
    let announcement = MailboxAnnouncement {
        mailbox_pk: [1u8; 32],
        conversation_pk: [2u8; 32],
        mailbox_encryption_pk: enc_pk,
    };
    let ephemeral_pk = announcement.encode().unwrap();
    assert_eq!(ephemeral_pk.len(), 1280);
    let conversation_id = uuid::Uuid::new_v4().to_string();

    let key_exchange = KeyExchange {
        ephemeral_pk: ephemeral_pk.clone(),
        conversation_id: conversation_id.clone(),
        timestamp: 1704067200000,
    };

    let content = Content {
        content: Some(content::Content::KeyExchange(key_exchange)),
        ephemeral_reply_to: None,
        timestamp: 1704067200000,
        padding: vec![],
        kt_head: None,
    };

    // Encode and validate against protovalidate rules
    let mut encoded = Vec::new();
    content.encode(&mut encoded).expect("Should encode");
    let decoded = chatter_proto::protovalidate::decode_validated::<Content>(&encoded)
        .expect("1280-byte KeyExchange must pass protovalidate");

    // Verify
    if let Some(content::Content::KeyExchange(kx)) = decoded.content {
        assert_eq!(kx.ephemeral_pk, ephemeral_pk);
        assert_eq!(
            MailboxAnnouncement::parse(&kx.ephemeral_pk),
            Some(announcement)
        );
        assert_eq!(kx.conversation_id, conversation_id);
        assert_eq!(kx.timestamp, 1704067200000);
    } else {
        panic!("Expected KeyExchange content");
    }
}

/// Test that only 1280-byte hybrid announcements are identified as bootstrap messages.
#[test]
fn test_bootstrap_message_detection_by_key_length() {
    for non_bootstrap_len in [0usize, 32, 64, 96, 1279, 1281] {
        let bytes = vec![0x11u8; non_bootstrap_len];
        assert!(
            !DmBootstrap::is_bootstrap_message(&bytes),
            "len {non_bootstrap_len} must not be treated as a bootstrap announcement"
        );
        assert!(MailboxAnnouncement::parse(&bytes).is_none());
    }

    let bootstrap_key = vec![0x22u8; MailboxAnnouncement::LEN];
    assert_eq!(bootstrap_key.len(), 1280);
    assert!(DmBootstrap::is_bootstrap_message(&bootstrap_key));
}

/// Test hybrid bootstrap key structure:
/// 32 mailbox_pk || 32 conversation_pk || 1216 mailbox_encryption_pk.
#[test]
fn test_bootstrap_key_structure() {
    let mailbox_pk: [u8; 32] = [1u8; 32];
    let conversation_pk: [u8; 32] = [2u8; 32];
    let (_, enc_pk) = generate_mailbox_encryption_key().unwrap();
    assert_eq!(enc_pk.len(), MAILBOX_ENC_PUBLIC_LEN);

    let announcement = MailboxAnnouncement {
        mailbox_pk,
        conversation_pk,
        mailbox_encryption_pk: enc_pk.clone(),
    };
    let bootstrap_key = announcement.encode().unwrap();
    assert_eq!(bootstrap_key.len(), 1280);

    let parsed = MailboxAnnouncement::parse(&bootstrap_key).expect("parse 1280-byte announcement");
    assert_eq!(parsed.mailbox_pk, mailbox_pk);
    assert_eq!(parsed.conversation_pk, conversation_pk);
    assert_eq!(parsed.mailbox_encryption_pk, enc_pk);
}

/// Test that KeyExchange with 1280-byte hybrid announcement creates valid domain event.
#[tokio::test]
async fn test_key_exchange_to_domain_event_flow() {
    let event_bus = EventBus::new();
    let mut rx = event_bus.subscribe_domain();

    let mailbox_pk: [u8; 32] = [1u8; 32];
    let conversation_pk: [u8; 32] = [2u8; 32];
    let (_, enc_pk) = generate_mailbox_encryption_key().unwrap();
    let bootstrap_key = MailboxAnnouncement {
        mailbox_pk,
        conversation_pk,
        mailbox_encryption_pk: enc_pk.clone(),
    }
    .encode()
    .unwrap();

    let sender_id = UserId::new();
    let conversation_id = ChannelId::new();

    // Simulate what device polling does: emit DomainEvent::KeyExchangeReceived
    event_bus.emit_domain(DomainEvent::KeyExchangeReceived {
        sender_id,
        sender_device_id: 1,
        conversation_id,
        ephemeral_public_key: bootstrap_key.clone(),
        timestamp: 1704067200000,
    });

    // Receive and verify (simulates what dm_bootstrap_handler does)
    let event = rx.recv().await.expect("Should receive event");

    if let DomainEvent::KeyExchangeReceived {
        sender_id: s,
        sender_device_id: 1,
        conversation_id: c,
        ephemeral_public_key: k,
        timestamp: t,
    } = event
    {
        assert_eq!(s, sender_id);
        assert_eq!(c, conversation_id);
        assert_eq!(k.len(), MailboxAnnouncement::LEN);
        assert_eq!(t, 1704067200000);

        let parsed = MailboxAnnouncement::parse(&k).expect("parse announcement");
        assert_eq!(parsed.mailbox_pk, mailbox_pk);
        assert_eq!(parsed.conversation_pk, conversation_pk);
        assert_eq!(parsed.mailbox_encryption_pk, enc_pk);
    } else {
        panic!("Expected KeyExchangeReceived event");
    }
}

/// Test that dm_bootstrap_handler ignores 32/64/96-byte keys.
#[tokio::test]
async fn test_bootstrap_handler_ignores_non_announcement_keys() {
    let event_bus = EventBus::new();
    let mut rx = event_bus.subscribe_domain();

    for bad_len in [32usize, 64, 96] {
        event_bus.emit_domain(DomainEvent::KeyExchangeReceived {
            sender_id: UserId::new(),
            sender_device_id: 1,
            conversation_id: ChannelId::new(),
            ephemeral_public_key: vec![0x33u8; bad_len],
            timestamp: 1704067200000,
        });
        let event = rx.recv().await.expect("Should receive event");
        if let DomainEvent::KeyExchangeReceived {
            ephemeral_public_key,
            ..
        } = event
        {
            assert!(!DmBootstrap::is_bootstrap_message(&ephemeral_public_key));
        }
    }
}

/// Test that dm_bootstrap_handler processes 1280-byte hybrid announcements.
#[tokio::test]
async fn test_bootstrap_handler_processes_1280_byte_announcements() {
    let event_bus = EventBus::new();
    let mut rx = event_bus.subscribe_domain();

    let bootstrap_key = vec![0x44u8; MailboxAnnouncement::LEN];
    event_bus.emit_domain(DomainEvent::KeyExchangeReceived {
        sender_id: UserId::new(),
        sender_device_id: 1,
        conversation_id: ChannelId::new(),
        ephemeral_public_key: bootstrap_key,
        timestamp: 1704067200000,
    });

    let event = rx.recv().await.expect("Should receive event");

    if let DomainEvent::KeyExchangeReceived {
        ephemeral_public_key,
        ..
    } = event
    {
        assert_eq!(ephemeral_public_key.len(), MailboxAnnouncement::LEN);
        assert!(DmBootstrap::is_bootstrap_message(&ephemeral_public_key));
    }
}

/// Test broadcast channel doesn't block on slow receivers.
#[tokio::test]
async fn test_event_bus_doesnt_block_on_slow_receiver() {
    let event_bus = EventBus::new();
    let _slow_rx = event_bus.subscribe_domain(); // Subscribe but don't read
    let mut fast_rx = event_bus.subscribe_domain();

    // Emit many events
    for i in 0..10 {
        event_bus.emit_domain(DomainEvent::KeyExchangeReceived {
            sender_id: UserId::new(),
            sender_device_id: 1,
            conversation_id: ChannelId::new(),
            ephemeral_public_key: vec![i as u8; MailboxAnnouncement::LEN],
            timestamp: i as u64,
        });
    }

    // Fast receiver should still get events
    let event = fast_rx
        .recv()
        .await
        .expect("Fast receiver should get event");
    assert!(matches!(event, DomainEvent::KeyExchangeReceived { .. }));
}

/// Test the full flow: emit KeyExchange -> handler receives -> identifies bootstrap.
#[tokio::test]
async fn test_full_key_exchange_event_flow() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    let event_bus = EventBus::new();
    let bootstrap_detected = Arc::new(AtomicBool::new(false));
    let bootstrap_detected_clone = bootstrap_detected.clone();

    let mut rx = event_bus.subscribe_domain();
    let handler = tokio::spawn(async move {
        while let Ok(event) = rx.recv().await {
            if let DomainEvent::KeyExchangeReceived {
                ephemeral_public_key,
                ..
            } = event
            {
                if DmBootstrap::is_bootstrap_message(&ephemeral_public_key) {
                    bootstrap_detected_clone.store(true, Ordering::SeqCst);
                    return;
                }
            }
        }
    });

    tokio::time::sleep(Duration::from_millis(10)).await;

    let sender_id = UserId::new();
    let conversation_id = ChannelId::new();
    let bootstrap_key = vec![0x55u8; MailboxAnnouncement::LEN];

    event_bus.emit_domain(DomainEvent::KeyExchangeReceived {
        sender_id,
        sender_device_id: 1,
        conversation_id,
        ephemeral_public_key: bootstrap_key,
        timestamp: 1704067200000,
    });

    let result = tokio::time::timeout(Duration::from_secs(1), handler).await;

    assert!(result.is_ok(), "Handler should complete within timeout");
    assert!(
        bootstrap_detected.load(Ordering::SeqCst),
        "Bootstrap should be detected for 1280-byte hybrid announcement"
    );
}

/// Test that non-1280-byte keys don't trigger bootstrap detection in handler simulation.
#[tokio::test]
async fn test_non_announcement_key_does_not_trigger_bootstrap() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    let event_bus = EventBus::new();
    let bootstrap_detected = Arc::new(AtomicBool::new(false));
    let bootstrap_detected_clone = bootstrap_detected.clone();
    let event_received = Arc::new(AtomicBool::new(false));
    let event_received_clone = event_received.clone();

    let mut rx = event_bus.subscribe_domain();
    let handler = tokio::spawn(async move {
        if let Ok(event) = rx.recv().await {
            event_received_clone.store(true, Ordering::SeqCst);
            if let DomainEvent::KeyExchangeReceived {
                ephemeral_public_key,
                ..
            } = event
            {
                if DmBootstrap::is_bootstrap_message(&ephemeral_public_key) {
                    bootstrap_detected_clone.store(true, Ordering::SeqCst);
                }
            }
        }
    });

    tokio::time::sleep(Duration::from_millis(10)).await;

    // Legacy 96-byte key (not a 1280-byte hybrid announcement)
    let legacy_key = vec![0x66u8; 96];
    event_bus.emit_domain(DomainEvent::KeyExchangeReceived {
        sender_id: UserId::new(),
        sender_device_id: 1,
        conversation_id: ChannelId::new(),
        ephemeral_public_key: legacy_key,
        timestamp: 1704067200000,
    });

    let _ = tokio::time::timeout(Duration::from_secs(1), handler).await;

    assert!(
        event_received.load(Ordering::SeqCst),
        "Event should be received"
    );
    assert!(
        !bootstrap_detected.load(Ordering::SeqCst),
        "Bootstrap should NOT be detected for legacy 96-byte key"
    );
}
