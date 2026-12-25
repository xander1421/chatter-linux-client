use super::*;

#[tokio::test]
async fn blocked_channel_message_stays_absent_after_unblock_and_catch_up() {
    static MOCK_KEYRING: std::sync::Once = std::sync::Once::new();
    MOCK_KEYRING.call_once(|| {
        keyring::set_default_store(crate::system::keyring::test_credential_store());
    });
    let dir = tempfile::tempdir().unwrap();
    let client = ChatterClient::builder()
        .server_url("https://localhost:1")
        .data_dir(dir.path().to_str().unwrap())
        .build()
        .unwrap();
    let me = UserId::new();
    let sender = UserId::new();
    let messages = client.messages().clone();
    messages
        .settings_repo
        .set_string(
            crate::storage::repositories::settings_repo::keys::CURRENT_USER_ID,
            &me.to_string(),
        )
        .unwrap();
    let users = &messages.user_repo;
    users.ensure_user_exists(&me).unwrap();
    users.ensure_user_exists(&sender).unwrap();
    let mut friendship = crate::domain::user::Friendship {
        requester_id: me,
        addressee_id: sender,
        status: crate::domain::user::FriendshipStatus::Blocked,
        created_at: chrono::Utc::now(),
    };
    users.insert_friendship(&friendship).unwrap();
    users.start_block_interval(&me, &sender).unwrap();

    bind_test_owner(&client);
    let inbound = ChannelInbound::new(
        client.messages().clone(),
        client.attachments().clone(),
        client.users().clone(),
    );
    let channel = ChannelId::new();
    let id = crate::domain::ids::MessageId::new();
    let mut row = chat_v1::Message {
        id: id.to_string(),
        channel_id: channel.to_string(),
        author_id: sender.to_string(),
        timestamp: chrono::Utc::now().timestamp_nanos_opt().unwrap() as u64,
        content: Some(chat_v1::message::Content {
            r#type: Some(chat_v1::message::content::Type::Text("blocked".into())),
        }),
        ..Default::default()
    };
    let mut events = client.subscribe_events();
    assert_eq!(inbound.ingest(&row, channel, true).await, Ingested::Dropped);
    assert!(!client.messages().message_repo.is_tombstoned(&id).unwrap());
    assert!(client.messages().get_message_local(&id).unwrap().is_none());

    friendship.status = crate::domain::user::FriendshipStatus::Accepted;
    users.update_friendship(&friendship).unwrap();
    users.end_block_interval(&me, &sender).unwrap();
    assert_eq!(
        inbound.ingest(&row, channel, false).await,
        Ingested::Dropped
    );
    inbound.ingest_resynced(&row, channel).await.unwrap();
    assert!(client.messages().get_message_local(&id).unwrap().is_none());
    assert!(matches!(
        events.try_recv(),
        Err(tokio::sync::broadcast::error::TryRecvError::Empty)
    ));

    row.id = crate::domain::ids::MessageId::new().to_string();
    row.timestamp = chrono::Utc::now().timestamp_nanos_opt().unwrap() as u64 + 1_000_000_000;
    assert_eq!(inbound.ingest(&row, channel, true).await, Ingested::Stored);
    assert!(matches!(
        events.try_recv(),
        Ok(DomainEvent::MessageReceived { .. })
    ));
}

/// The catch-up sync re-fetches every message newer than its last run,
/// including ones that already arrived live and were read. Re-ingesting
/// one must not flip it back to unread.
#[tokio::test]
async fn reingesting_a_read_message_keeps_it_read() {
    static MOCK_KEYRING: std::sync::Once = std::sync::Once::new();
    MOCK_KEYRING.call_once(|| {
        keyring::set_default_store(crate::system::keyring::test_credential_store());
    });
    let dir = tempfile::tempdir().unwrap();
    let client = ChatterClient::builder()
        .server_url("https://localhost:1")
        .data_dir(dir.path().to_str().unwrap())
        .build()
        .expect("build client");
    bind_test_owner(&client);
    bind_test_owner(&client);
    let inbound = ChannelInbound::new(
        client.messages().clone(),
        client.attachments().clone(),
        client.users().clone(),
    );

    let channel_id = ChannelId::new();
    let proto = chat_v1::Message {
        id: crate::domain::ids::MessageId::new().to_string(),
        channel_id: channel_id.to_string(),
        author_id: UserId::new().to_string(),
        timestamp: 1_000,
        content: Some(chat_v1::message::Content {
            r#type: Some(chat_v1::message::content::Type::Text("hi".into())),
        }),
        ..Default::default()
    };
    let unread = || {
        client
            .messages()
            .message_repo
            .get_unread_count(&channel_id, &ConversationType::Channel)
            .unwrap()
    };

    assert_eq!(
        inbound.ingest(&proto, channel_id, false).await,
        Ingested::Stored
    );
    assert_eq!(
        unread(),
        1,
        "positive control: a received message starts unread"
    );

    client
        .mark_conversation_read(&channel_id, &ConversationType::Channel)
        .unwrap();
    assert_eq!(
        inbound.ingest(&proto, channel_id, false).await,
        Ingested::Stored
    );
    assert_eq!(unread(), 0);
}

/// A backfill re-ingests the ORIGINAL; it must not undo an edit already
/// applied through the edit path.
#[tokio::test]
async fn reingesting_an_original_keeps_its_applied_edit() {
    static MOCK_KEYRING: std::sync::Once = std::sync::Once::new();
    MOCK_KEYRING.call_once(|| {
        keyring::set_default_store(crate::system::keyring::test_credential_store());
    });
    let dir = tempfile::tempdir().unwrap();
    let client = ChatterClient::builder()
        .server_url("https://localhost:1")
        .data_dir(dir.path().to_str().unwrap())
        .build()
        .expect("build client");
    bind_test_owner(&client);
    bind_test_owner(&client);
    let inbound = ChannelInbound::new(
        client.messages().clone(),
        client.attachments().clone(),
        client.users().clone(),
    );

    let channel_id = ChannelId::new();
    let id = crate::domain::ids::MessageId::new();
    let proto = chat_v1::Message {
        id: id.to_string(),
        channel_id: channel_id.to_string(),
        author_id: UserId::new().to_string(),
        timestamp: 1_000,
        content: Some(chat_v1::message::Content {
            r#type: Some(chat_v1::message::content::Type::Text("original".into())),
        }),
        ..Default::default()
    };
    assert_eq!(
        inbound.ingest(&proto, channel_id, false).await,
        Ingested::Stored
    );

    let mut edited = client
        .messages()
        .get_message_local(&id)
        .unwrap()
        .expect("stored");
    edited.content = crate::domain::message::MessageContent::Text("edited".into());
    edited.is_edited = true;
    client.messages().update_message(&edited).unwrap();

    assert_eq!(
        inbound.ingest(&proto, channel_id, false).await,
        Ingested::Stored
    );
    let stored = client
        .messages()
        .get_message_local(&id)
        .unwrap()
        .expect("stored");
    assert!(
        matches!(stored.content, crate::domain::message::MessageContent::Text(ref t) if t == "edited")
    );
    assert!(stored.is_edited);
}

/// Catch-up can win while the newly subscribed live copy is buffered.
/// Announce its newly inserted row once; neither a repeated backfill nor
/// the encrypted stream duplicate may lose it or announce it again.
#[tokio::test]
async fn first_insert_announces_once_before_encrypted_stream_duplicate() {
    static MOCK_KEYRING: std::sync::Once = std::sync::Once::new();
    MOCK_KEYRING.call_once(|| {
        keyring::set_default_store(crate::system::keyring::test_credential_store());
    });
    let dir = tempfile::tempdir().unwrap();
    let client = ChatterClient::builder()
        .server_url("https://localhost:1")
        .data_dir(dir.path().to_str().unwrap())
        .build()
        .unwrap();
    bind_test_owner(&client);
    bind_test_owner(&client);
    let inbound = ChannelInbound::new(
        client.messages().clone(),
        client.attachments().clone(),
        client.users().clone(),
    );
    let channel = ChannelId::new();
    let mut events = client.subscribe_events();
    for first_live in [false, true] {
        let mut row = chat_v1::Message {
            id: crate::domain::ids::MessageId::new().to_string(),
            channel_id: channel.to_string(),
            author_id: UserId::new().to_string(),
            author_device_id: 1,
            // A whole microsecond: catch-up reads the row back from Postgres.
            timestamp: 12_000,
            content: Some(chat_v1::message::Content {
                r#type: Some(chat_v1::message::content::Type::Text(
                    "first live message".into(),
                )),
            }),
            ..Default::default()
        };
        assert_eq!(
            inbound.ingest(&row, channel, first_live).await,
            Ingested::Stored
        );
        let DomainEvent::MessageReceived { message } = events.try_recv().unwrap() else {
            panic!("first insert winner must publish the stored message");
        };
        assert_eq!(message.id.to_string(), row.id);
        assert_eq!(message.as_text(), Some("first live message"));

        // An ordinary repeated catch-up also keeps existing history silent.
        assert_eq!(inbound.ingest(&row, channel, false).await, Ingested::Stored);
        // The cached decrypted row is sufficient to reject the duplicate
        // before a second sender-key decrypt (which would consume a key twice).
        row.content = Some(chat_v1::message::Content {
            r#type: Some(chat_v1::message::content::Type::Encrypted(
                chat_v1::EncryptedData {
                    ciphertext: GroupEncrypted {
                        channel_id: channel.to_string(),
                        timestamp: 12345,
                        ciphertext: vec![1, 2, 3],
                    }
                    .encode_to_vec(),
                    ..Default::default()
                },
            )),
        });
        assert_eq!(inbound.ingest(&row, channel, true).await, Ingested::Dropped);
        assert!(
            client
                .messages()
                .get_message_local(&message.id)
                .unwrap()
                .is_some()
        );
        assert!(matches!(
            events.try_recv(),
            Err(tokio::sync::broadcast::error::TryRecvError::Empty)
        ));
    }
}

/// Our own message from another device reaches storage by paths that skip
/// `ingest` (the SKDM retry, a DM or SyncSent copy); whichever path writes
/// it, it must not count as unread.
#[tokio::test]
async fn own_message_is_stored_read_on_any_path() {
    use crate::services::message::conversion::proto_to_domain_message_with_sender;
    static MOCK_KEYRING: std::sync::Once = std::sync::Once::new();
    MOCK_KEYRING.call_once(|| {
        keyring::set_default_store(crate::system::keyring::test_credential_store());
    });
    let dir = tempfile::tempdir().unwrap();
    let client = ChatterClient::builder()
        .server_url("https://localhost:1")
        .data_dir(dir.path().to_str().unwrap())
        .build()
        .expect("build client");
    bind_test_owner(&client);
    let me = UserId::new();
    client
        .messages()
        .settings_repo
        .set_string(
            crate::storage::repositories::settings_repo::keys::CURRENT_USER_ID,
            &me.to_string(),
        )
        .unwrap();

    let channel_id = ChannelId::new();
    let store = |sender: UserId| {
        let proto = chat_v1::Message {
            id: crate::domain::ids::MessageId::new().to_string(),
            channel_id: channel_id.to_string(),
            author_id: sender.to_string(),
            timestamp: 1_000,
            content: Some(chat_v1::message::Content {
                r#type: Some(chat_v1::message::content::Type::Text("hi".into())),
            }),
            ..Default::default()
        };
        let m =
            proto_to_domain_message_with_sender(&proto, Some(sender), ConversationType::Channel)
                .unwrap();
        assert!(!m.is_read);
        client.messages().store_message_local(&m).unwrap();
    };
    let unread = || {
        client
            .messages()
            .message_repo
            .get_unread_count(&channel_id, &ConversationType::Channel)
            .unwrap()
    };

    store(UserId::new());
    assert_eq!(
        unread(),
        1,
        "positive control: someone else's message is unread"
    );
    store(me);
    assert_eq!(
        unread(),
        0,
        "our own send advances the read horizon over prior incoming rows"
    );
}

/// Delete-for-me (and a peer's delete-for-everyone) removes the local row,
/// but the server still holds the message, so the next catch-up re-fetch
/// hands it back. It must stay deleted.
#[tokio::test]
async fn reingesting_a_deleted_message_keeps_it_deleted() {
    static MOCK_KEYRING: std::sync::Once = std::sync::Once::new();
    MOCK_KEYRING.call_once(|| {
        keyring::set_default_store(crate::system::keyring::test_credential_store());
    });
    let dir = tempfile::tempdir().unwrap();
    let client = ChatterClient::builder()
        .server_url("https://localhost:1")
        .data_dir(dir.path().to_str().unwrap())
        .build()
        .expect("build client");
    bind_test_owner(&client);
    bind_test_owner(&client);
    let inbound = ChannelInbound::new(
        client.messages().clone(),
        client.attachments().clone(),
        client.users().clone(),
    );

    let channel_id = ChannelId::new();
    let message_id = crate::domain::ids::MessageId::new();
    let proto = chat_v1::Message {
        id: message_id.to_string(),
        channel_id: channel_id.to_string(),
        author_id: UserId::new().to_string(),
        timestamp: 1_000,
        content: Some(chat_v1::message::Content {
            r#type: Some(chat_v1::message::content::Type::Text("hi".into())),
        }),
        ..Default::default()
    };

    assert_eq!(
        inbound.ingest(&proto, channel_id, false).await,
        Ingested::Stored
    );
    assert!(
        client
            .messages()
            .get_message_local(&message_id)
            .unwrap()
            .is_some(),
        "positive control: the message was stored"
    );

    client.messages().delete_message_local(&message_id).unwrap();
    let mut stale_malformed = proto.clone();
    stale_malformed.author_id = "bad-author".into();
    stale_malformed.parent_id = "bad-parent".into();
    stale_malformed.content = None;
    inbound
        .ingest_resynced(&stale_malformed, channel_id)
        .await
        .unwrap();
    inbound.ingest(&proto, channel_id, false).await;
    assert!(
        client
            .messages()
            .get_message_local(&message_id)
            .unwrap()
            .is_none(),
        "a re-fetched copy resurrected a deleted message"
    );
}

#[tokio::test]
async fn public_channel_mixed_attachments_persist_and_private_refuses() {
    static MOCK_KEYRING: std::sync::Once = std::sync::Once::new();
    MOCK_KEYRING.call_once(|| {
        keyring::set_default_store(crate::system::keyring::test_credential_store());
    });
    let dir = tempfile::tempdir().unwrap();
    let client = ChatterClient::builder()
        .server_url("https://localhost:1")
        .data_dir(dir.path().to_str().unwrap())
        .build()
        .unwrap();
    bind_test_owner(&client);
    let inbound = ChannelInbound::new(
        client.messages().clone(),
        client.attachments().clone(),
        client.users().clone(),
    );

    let owner = UserId::new();
    let public_channel_id = ChannelId::new();
    let private_channel_id = ChannelId::new();
    let pub_channel = crate::domain::channel::Channel::new(
        public_channel_id,
        "public-media".into(),
        crate::domain::channel::ChannelType::Public,
        owner,
    );
    let priv_channel = crate::domain::channel::Channel::new(
        private_channel_id,
        "private-media".into(),
        crate::domain::channel::ChannelType::Private,
        owner,
    );
    client.messages().channel_repo.insert(&pub_channel).unwrap();
    client
        .messages()
        .channel_repo
        .insert(&priv_channel)
        .unwrap();
    {
        let conn = client.messages().database.connection().unwrap();
        crate::storage::repositories::channel_repo::ChannelRepository::pin_type_in(
            &conn,
            &public_channel_id,
            crate::domain::channel::ChannelType::Public,
        )
        .unwrap();
        crate::storage::repositories::channel_repo::ChannelRepository::pin_type_in(
            &conn,
            &private_channel_id,
            crate::domain::channel::ChannelType::Private,
        )
        .unwrap();
    }

    let pointer = chatter_proto::content_v1::AttachmentPointer {
        cdn_key: "FtmBjqOpHgQ4UqISm6kh9w".to_string(),
        encryption_key: vec![0x11; 64],
        digest: vec![0x22; 32],
        plaintext_size: 482_110,
        content_type: "image/png".to_string(),
        file_name: "scene.png".to_string(),
        thumbnail_cdn_key: "dw0JeZFp3gt7J9xlmTR2Cg".to_string(),
        thumbnail_key: vec![0x33; 64],
        thumbnail_digest: vec![0x44; 32],
        thumbnail_width: 320,
        thumbnail_height: 180,
        thumbnail_plaintext_size: 12_345,
        width: 1920,
        height: 1080,
        ..Default::default()
    };
    let expected_att_id = crate::domain::ids::AttachmentId::from_cdn_key(&pointer.cdn_key);

    // Public channel: captionless MixedContent with CDN pointer stores message + attachment record.
    let pub_msg_id = crate::domain::ids::MessageId::new();
    let pub_proto = chat_v1::Message {
        id: pub_msg_id.to_string(),
        channel_id: public_channel_id.to_string(),
        author_id: UserId::new().to_string(),
        timestamp: 2_000,
        content: Some(chat_v1::message::Content {
            r#type: Some(chat_v1::message::content::Type::Mixed(
                chat_v1::message::MixedContent {
                    text: String::new(),
                    files: Vec::new(),
                    attachments: vec![pointer.clone()],
                },
            )),
        }),
        ..Default::default()
    };
    assert_eq!(
        inbound.ingest(&pub_proto, public_channel_id, false).await,
        Ingested::Stored
    );
    let stored_msg = client
        .messages()
        .get_message_local(&pub_msg_id)
        .unwrap()
        .expect("public channel mixed message stored");
    assert_eq!(stored_msg.attachments, vec![expected_att_id]);
    let stored_att = client
        .attachments()
        .get(&expected_att_id)
        .unwrap()
        .expect("attachment pointer persisted locally");
    assert_eq!(
        stored_att.remote_url.as_deref(),
        Some("FtmBjqOpHgQ4UqISm6kh9w")
    );
    assert_eq!(stored_att.encryption_key.as_deref(), Some(&[0x11; 64][..]));
    assert_eq!(stored_att.encryption_iv.as_deref(), Some(&[0x22; 32][..]));
    assert_eq!(
        stored_att.metadata.thumbnail_cdn_key.as_deref(),
        Some("dw0JeZFp3gt7J9xlmTR2Cg")
    );
    assert_eq!(stored_att.metadata.name, "scene.png");

    // Captioned, and a captioned album: text and every file, in order.
    for count in [1usize, 10] {
        let album: Vec<_> = (0..count)
            .map(|n| chatter_proto::content_v1::AttachmentPointer {
                cdn_key: format!("albumOf{count:02}FileNumber{n:02}"),
                ..pointer.clone()
            })
            .collect();
        let album_ids: Vec<_> = album
            .iter()
            .map(|p| crate::domain::ids::AttachmentId::from_cdn_key(&p.cdn_key))
            .collect();
        let id = crate::domain::ids::MessageId::new();
        let mut proto = pub_proto.clone();
        proto.id = id.to_string();
        proto.timestamp += count as u64 * 1_000;
        proto.content = Some(chat_v1::message::Content {
            r#type: Some(chat_v1::message::content::Type::Mixed(
                chat_v1::message::MixedContent {
                    text: "caption".into(),
                    files: Vec::new(),
                    attachments: album,
                },
            )),
        });
        assert_eq!(
            inbound.ingest(&proto, public_channel_id, false).await,
            Ingested::Stored
        );
        let stored = client.messages().get_message_local(&id).unwrap().unwrap();
        assert_eq!(stored.as_text(), Some("caption"));
        assert_eq!(stored.attachments, album_ids);
        for id in &album_ids {
            assert!(client.attachments().get(id).unwrap().is_some());
        }
    }

    // Private channel: readable text is refused, whoever it names as author.
    let mut plain = pub_proto.clone();
    plain.id = crate::domain::ids::MessageId::new().to_string();
    plain.channel_id = private_channel_id.to_string();
    plain.content = Some(chat_v1::message::Content {
        r#type: Some(chat_v1::message::content::Type::Text("forged".into())),
    });
    assert_eq!(
        inbound.ingest(&plain, private_channel_id, false).await,
        Ingested::Dropped
    );
    assert!(
        client
            .messages()
            .get_message_local(&plain.id.parse().unwrap())
            .unwrap()
            .is_none()
    );

    // Private channel: unencrypted MixedContent with CDN pointer is refused fail-closed.
    let priv_pointer = chatter_proto::content_v1::AttachmentPointer {
        cdn_key: "ShCcRhSg-MSaCAgSMFfujA".to_string(),
        ..pointer
    };
    let priv_att_id = crate::domain::ids::AttachmentId::from_cdn_key(&priv_pointer.cdn_key);
    let priv_msg_id = crate::domain::ids::MessageId::new();
    let priv_proto = chat_v1::Message {
        id: priv_msg_id.to_string(),
        channel_id: private_channel_id.to_string(),
        author_id: UserId::new().to_string(),
        timestamp: 3_000,
        content: Some(chat_v1::message::Content {
            r#type: Some(chat_v1::message::content::Type::Mixed(
                chat_v1::message::MixedContent {
                    text: String::new(),
                    files: Vec::new(),
                    attachments: vec![priv_pointer],
                },
            )),
        }),
        ..Default::default()
    };
    assert_eq!(
        inbound.ingest(&priv_proto, private_channel_id, false).await,
        Ingested::Dropped
    );
    assert!(
        client
            .messages()
            .get_message_local(&priv_msg_id)
            .unwrap()
            .is_none()
    );
    assert!(client.attachments().get(&priv_att_id).unwrap().is_none());
}

/// Inbound public channel messages with disappearing TTL must arm local
/// ephemeral timers on live stream, catch-up sync, and resync — and a replay
/// must never reset an already-running countdown.
#[tokio::test]
async fn channel_inbound_arms_disappearing_timers_on_live_sync_and_resync() {
    static MOCK_KEYRING: std::sync::Once = std::sync::Once::new();
    MOCK_KEYRING.call_once(|| {
        keyring::set_default_store(crate::system::keyring::test_credential_store());
    });
    let dir = tempfile::tempdir().unwrap();
    let client = ChatterClient::builder()
        .server_url("https://localhost:1")
        .data_dir(dir.path().to_str().unwrap())
        .build()
        .expect("build client");
    bind_test_owner(&client);
    let inbound = ChannelInbound::new(
        client.messages().clone(),
        client.attachments().clone(),
        client.users().clone(),
    );
    let channel_id = ChannelId::new();
    let author = UserId::new();
    let make_ephemeral = |id: &crate::domain::ids::MessageId, ts: u64, ttl_secs: i64| {
        chat_v1::Message {
            id: id.to_string(),
            channel_id: channel_id.to_string(),
            author_id: author.to_string(),
            timestamp: ts,
            ephemeral: true,
            ephemeral_ttl: Some(prost_types::Duration {
                seconds: ttl_secs,
                nanos: 0,
            }),
            content: Some(chat_v1::message::Content {
                r#type: Some(chat_v1::message::content::Type::Text("vanish".into())),
            }),
            ..Default::default()
        }
    };

    // 1. Live stream (`live = true`)
    let live_id = crate::domain::ids::MessageId::new();
    let live_proto = make_ephemeral(&live_id, 10_000, 28_800);
    assert_eq!(
        inbound.ingest(&live_proto, channel_id, true).await,
        Ingested::Stored
    );
    let live_eph = client
        .messages()
        .ephemeral_service
        .get_state(&live_id)
        .unwrap()
        .expect("live inbound channel message must be armed in ephemeral_messages");
    assert_eq!(live_eph.ttl_secs(), 28_800);
    assert!(!live_eph.countdown_started, "unread received message waits to start countdown");

    // Mark read -> starts countdown; re-ingesting via sync must NOT reset expires_at.
    client
        .mark_conversation_read(&channel_id, &ConversationType::Channel)
        .unwrap();
    let armed_after_read = client
        .messages()
        .ephemeral_service
        .get_state(&live_id)
        .unwrap()
        .unwrap();
    assert!(armed_after_read.countdown_started);
    assert_eq!(
        inbound.ingest(&live_proto, channel_id, false).await,
        Ingested::Stored
    );
    let after_replay = client
        .messages()
        .ephemeral_service
        .get_state(&live_id)
        .unwrap()
        .unwrap();
    assert_eq!(
        after_replay.expires_at, armed_after_read.expires_at,
        "sync replay must not extend an active countdown"
    );

    // 2. Catch-up sync (`live = false`)
    let sync_id = crate::domain::ids::MessageId::new();
    let sync_proto = make_ephemeral(&sync_id, 20_000, 604_800);
    assert_eq!(
        inbound.ingest(&sync_proto, channel_id, false).await,
        Ingested::Stored
    );
    assert_eq!(
        client
            .messages()
            .ephemeral_service
            .get_ttl_seconds(&sync_id)
            .unwrap(),
        Some(604_800)
    );

    // 3. Resync (`ingest_resynced`)
    let resync_id = crate::domain::ids::MessageId::new();
    let resync_proto = make_ephemeral(&resync_id, 30_000, 2_419_200);
    inbound
        .ingest_resynced(&resync_proto, channel_id)
        .await
        .unwrap();
    assert_eq!(
        client
            .messages()
            .ephemeral_service
            .get_ttl_seconds(&resync_id)
            .unwrap(),
        Some(2_419_200)
    );
}
