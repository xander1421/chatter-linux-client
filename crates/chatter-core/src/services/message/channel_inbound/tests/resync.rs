use super::*;

#[tokio::test]
async fn resync_clock_conflict_keeps_local_history_and_allows_later_rows() {
    keyring::set_default_store(crate::system::keyring::test_credential_store());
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
    let channel = ChannelId::new();
    let id = crate::domain::ids::MessageId::new();
    let mut row = chat_v1::Message {
        id: id.to_string(),
        channel_id: channel.to_string(),
        author_id: UserId::new().to_string(),
        timestamp: 1_000,
        content: Some(chat_v1::message::Content {
            r#type: Some(chat_v1::message::content::Type::Text("retained".into())),
        }),
        ..Default::default()
    };
    assert_eq!(inbound.ingest(&row, channel, false).await, Ingested::Stored);
    let original = client.messages().get_message_local(&id).unwrap().unwrap();
    row.timestamp += 1;
    let rejected = inbound.ingest_resynced(&row, channel).await;
    assert!(
        matches!(&rejected, Err(MessageError::InvalidContent(reason))
        if reason == "resync message identity mismatch")
    );
    assert!(
        crate::services::channel_stream::resync_row_complete(
            rejected,
            &channel.to_string(),
            &row.id
        )
        .unwrap()
    );
    let retained = client.messages().get_message_local(&id).unwrap().unwrap();
    assert_eq!(retained.sent_at, original.sent_at);
    assert_eq!(retained.content, original.content);
    let next_id = crate::domain::ids::MessageId::new();
    row.id = next_id.to_string();
    assert!(
        crate::services::channel_stream::resync_row_complete(
            inbound.ingest_resynced(&row, channel).await,
            &channel.to_string(),
            &row.id
        )
        .unwrap()
    );
    assert!(
        client
            .messages()
            .get_message_local(&next_id)
            .unwrap()
            .is_some()
    );
    assert!(
        !crate::services::channel_stream::resync_row_complete(
            Err(MessageError::ResyncPending),
            &channel.to_string(),
            &row.id
        )
        .unwrap()
    );
}

const LIVE_CLOCK: u64 = 1_766_000_000_123_385_917;
const ROW_CLOCK: u64 = 1_766_000_000_123_385_000;

fn public_text(channel: ChannelId, timestamp: u64) -> chat_v1::Message {
    chat_v1::Message {
        id: crate::domain::ids::MessageId::new().to_string(),
        channel_id: channel.to_string(),
        author_id: UserId::new().to_string(),
        timestamp,
        content: Some(chat_v1::message::Content {
            r#type: Some(chat_v1::message::content::Type::Text("post".into())),
        }),
        ..Default::default()
    }
}

fn clock_fixture() -> (tempfile::TempDir, Arc<ChatterClient>, ChannelInbound) {
    keyring::set_default_store(crate::system::keyring::test_credential_store());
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
    (dir, client, inbound)
}

/// A row as builds before the fix stored it, straight from a live response.
fn store_at_live_clock(client: &ChatterClient, row: &chat_v1::Message) -> Message {
    let stored = proto_to_domain_message_with_sender(
        row,
        row.author_id.parse().ok(),
        ConversationType::Channel,
    )
    .unwrap();
    assert_eq!(stored.sent_at, LIVE_CLOCK);
    client.messages().message_repo.insert(&stored).unwrap();
    stored
}

#[tokio::test]
async fn catch_up_of_a_live_clock_row_heals_it_and_releases_the_checkpoint() {
    use crate::sync::message_sync::holds_checkpoint;
    let (_dir, client, inbound) = clock_fixture();
    let channel = ChannelId::new();
    let mut row = public_text(channel, LIVE_CLOCK);
    let stored = store_at_live_clock(&client, &row);

    row.timestamp = ROW_CLOCK;
    let outcome = inbound.ingest(&row, channel, false).await;
    assert!(!holds_checkpoint(outcome), "{outcome:?}");
    let healed = client
        .messages()
        .get_message_local(&stored.id)
        .unwrap()
        .unwrap();
    assert_eq!(healed.sent_at, ROW_CLOCK);
    assert_eq!(healed.content, stored.content);
}

#[tokio::test]
async fn resync_of_a_live_clock_row_heals_it() {
    let (_dir, client, inbound) = clock_fixture();
    let channel = ChannelId::new();
    let mut row = public_text(channel, LIVE_CLOCK);
    let stored = store_at_live_clock(&client, &row);

    row.timestamp = ROW_CLOCK;
    inbound.ingest_resynced(&row, channel).await.unwrap();
    assert_eq!(
        client
            .messages()
            .get_message_local(&stored.id)
            .unwrap()
            .unwrap()
            .sent_at,
        ROW_CLOCK
    );
}

#[tokio::test]
async fn a_live_event_is_stored_at_the_clock_later_fetches_return() {
    let (_dir, client, inbound) = clock_fixture();
    let channel = ChannelId::new();
    let row = public_text(channel, LIVE_CLOCK);
    assert_eq!(inbound.ingest(&row, channel, true).await, Ingested::Stored);
    assert_eq!(
        client
            .messages()
            .get_message_local(&row.id.parse().unwrap())
            .unwrap()
            .unwrap()
            .sent_at,
        ROW_CLOCK
    );
}

#[tokio::test]
async fn a_real_identity_conflict_keeps_the_local_row_and_releases_the_checkpoint() {
    use crate::sync::message_sync::holds_checkpoint;
    let (_dir, client, inbound) = clock_fixture();
    let channel = ChannelId::new();
    let mut row = public_text(channel, LIVE_CLOCK);
    let stored = store_at_live_clock(&client, &row);
    for off in [1_000, 1_000_000, 1_000_000_000] {
        row.timestamp = ROW_CLOCK + off;
        let outcome = inbound.ingest(&row, channel, false).await;
        assert_eq!(outcome, Ingested::Dropped, "{off}");
        assert!(!holds_checkpoint(outcome));
        let kept = client
            .messages()
            .get_message_local(&stored.id)
            .unwrap()
            .unwrap();
        assert_eq!(kept.sent_at, LIVE_CLOCK);
    }
    // A failure of the store itself stays retryable: nothing was decided.
    client
        .messages()
        .database
        .connection()
        .unwrap()
        .execute_batch(
            "CREATE TRIGGER disk_full BEFORE INSERT ON messages
             BEGIN SELECT RAISE(ABORT, 'disk full'); END;",
        )
        .unwrap();
    let next = public_text(channel, ROW_CLOCK);
    let outcome = inbound.ingest(&next, channel, false).await;
    assert_eq!(outcome, Ingested::RetryableFailure);
    assert!(holds_checkpoint(outcome));
}
