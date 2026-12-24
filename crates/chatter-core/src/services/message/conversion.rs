//! Proto message conversion utilities.
//!
//! Convert between proto messages and domain messages.

use chrono::Utc;

use crate::domain::ids::{AttachmentId, ChannelId, IntegrationId, MessageId};
use crate::domain::message::{
    ConversationType, Message, MessageContent, MixedContent, ReactionCount,
};
use crate::util::time::{TimestampNanos, server_row_clock};
use chatter_proto::chat_v1;

use super::MessageError;

/// Convert a proto Message to a domain Message.
///
/// `conversation_type` must be supplied by the caller — the proto does
/// not carry it, so the caller is responsible for deriving it from the
/// target channel (usually `Channel::conversation_type()` on the row
/// they're fetching into). Passing the wrong variant causes the message
/// to be written to the wrong index bucket in the sqlite `messages`
/// table (see domain/message.rs idx_messages_* indexes).
pub fn proto_to_domain_message(
    proto: &chat_v1::Message,
    sender_id: crate::domain::ids::UserId,
    conversation_type: ConversationType,
) -> Result<Message, MessageError> {
    proto_to_domain_message_with_sender(proto, Some(sender_id), conversation_type)
}

/// Materialize the accepted channel send using the same target clock as receive:
/// plaintext is identified by the accepted server row, at the precision that
/// row keeps; ciphertext by its
/// authenticated DataMessage, whose clock the sender retained before sending.
pub(crate) fn proto_to_outgoing_channel_message(
    proto: &chat_v1::Message,
    sender: crate::domain::ids::UserId,
    kind: ConversationType,
    sender_clock: u64,
    encrypted: bool,
) -> Result<Message, MessageError> {
    let mut message = proto_to_domain_message(proto, sender, kind)?;
    message.sent_at = if encrypted {
        sender_clock
    } else {
        server_row_clock(proto.timestamp)
    };
    Ok(message)
}

/// Convert a proto Message to a domain Message with optional sender.
///
/// See `proto_to_domain_message` for the `conversation_type` contract.
pub fn proto_to_domain_message_with_sender(
    proto: &chat_v1::Message,
    sender_id: Option<crate::domain::ids::UserId>,
    conversation_type: ConversationType,
) -> Result<Message, MessageError> {
    // Parse message ID
    let id: MessageId = proto
        .id
        .parse()
        .map_err(|_| MessageError::InvalidContent("invalid message ID".to_string()))?;

    // Parse channel ID
    let channel_id: ChannelId = proto
        .channel_id
        .parse()
        .map_err(|_| MessageError::InvalidContent("invalid channel ID".to_string()))?;

    // Parse thread ID (parent_id in proto)
    let thread_id: Option<MessageId> = if proto.parent_id.is_empty() {
        None
    } else {
        Some(
            proto
                .parent_id
                .parse()
                .map_err(|_| MessageError::InvalidContent("invalid parent ID".to_string()))?,
        )
    };

    // Parse mentioned integrations
    let mentioned_integrations: Vec<IntegrationId> = proto
        .mentioned_integrations
        .iter()
        .filter_map(|s| s.parse().ok())
        .collect();

    // Convert proto content to domain content
    let content = proto_content_to_domain(proto.content.as_ref())?;

    // Extract attachment IDs from content
    let attachments = extract_attachment_ids_from_content(proto.content.as_ref());

    // Convert reaction counts
    let reaction_counts: Vec<ReactionCount> = proto
        .reaction_counts
        .iter()
        .map(|rc| ReactionCount::new(rc.emoji.clone(), rc.count as u32))
        .collect();

    // Convert timestamp (proto uses nanos)
    let created_at = TimestampNanos::from_nanos(proto.timestamp)
        .to_datetime()
        .unwrap_or_else(Utc::now);
    let updated_at = if proto.updated_at > 0 {
        TimestampNanos::from_nanos(proto.updated_at)
            .to_datetime()
            .unwrap_or(created_at)
    } else {
        created_at
    };
    let edited_at = if proto.edited && proto.edited_at > 0 {
        TimestampNanos::from_nanos(proto.edited_at).to_datetime()
    } else {
        None
    };

    Ok(Message {
        id,
        conversation_id: channel_id,
        conversation_type,
        sender_id,
        device_id: if proto.author_device_id != 0 {
            Some(proto.author_device_id)
        } else {
            None
        },
        content,
        encrypted_content: None,
        thread_id,
        reply_to: None, // Not exposed in proto yet
        reply_to_author_id: None,
        reply_to_text: None,
        reply_to_thumbnail: None,
        reply_to_thumbnail_mime: None,
        attachments,
        is_pinned: proto.pinned,
        is_edited: proto.edited,
        is_deleted: false,
        is_read: false,
        sent_at: proto.timestamp,
        created_at,
        updated_at,
        edited_at,
        reaction_counts,
        current_user_reactions: proto.current_user_reactions.clone(),
        mentioned_integrations,
        targets_ai_bot: proto.targets_ai_bot,
        delivery_status: String::new(),
        failure_reason: None,
    })
}

fn mixed_attachment_ids(mixed: &chat_v1::message::MixedContent) -> Vec<AttachmentId> {
    let mut ids: Vec<AttachmentId> = mixed
        .files
        .iter()
        .filter_map(|f| f.id.parse().ok())
        .collect();
    for ptr in &mixed.attachments {
        if !ptr.cdn_key.is_empty() {
            let id = AttachmentId::from_cdn_key(&ptr.cdn_key);
            if !ids.contains(&id) {
                ids.push(id);
            }
        }
    }
    ids
}

/// Extract attachment IDs from proto message content.
fn extract_attachment_ids_from_content(
    proto_content: Option<&chat_v1::message::Content>,
) -> Vec<AttachmentId> {
    let Some(content) = proto_content else {
        return Vec::new();
    };

    let Some(ref content_type) = content.r#type else {
        return Vec::new();
    };

    match content_type {
        chat_v1::message::content::Type::File(file_meta) => {
            // Single file attachment
            if let Ok(id) = file_meta.id.parse() {
                vec![id]
            } else {
                Vec::new()
            }
        }
        chat_v1::message::content::Type::Mixed(mixed) => mixed_attachment_ids(mixed),
        _ => Vec::new(),
    }
}

/// Convert proto content to domain MessageContent.
pub fn proto_content_to_domain(
    proto_content: Option<&chat_v1::message::Content>,
) -> Result<MessageContent, MessageError> {
    let content = proto_content
        .ok_or_else(|| MessageError::InvalidContent("message has no content".to_string()))?;

    match &content.r#type {
        Some(chat_v1::message::content::Type::Text(text)) => {
            // Check for [GIF:url] markers
            if text.contains("[GIF:") {
                // We keep it as Text for now but we could potentially tag it.
                // The important part is that we handle it before word breaks.
                Ok(MessageContent::Text(text.clone()))
            } else {
                Ok(MessageContent::Text(text.clone()))
            }
        }
        Some(chat_v1::message::content::Type::Encrypted(_)) => {
            // Encrypted content - store as placeholder text for now
            Ok(MessageContent::Text("[Encrypted message]".to_string()))
        }
        Some(chat_v1::message::content::Type::File(file_meta)) => {
            // File-only message - use MixedContent with no text
            let attachment_id: AttachmentId = file_meta
                .id
                .parse()
                .map_err(|_| MessageError::InvalidContent("invalid file ID".to_string()))?;
            Ok(MessageContent::Mixed(MixedContent::attachments_only(vec![
                attachment_id,
            ])))
        }
        Some(chat_v1::message::content::Type::Mixed(mixed)) => {
            // Text + attachments (private channel decrypted messages and public
            // channel messages carrying CDN attachment pointers).
            let attachment_ids = mixed_attachment_ids(mixed);
            let text = mixed.text.clone();
            let content = match (text.is_empty(), attachment_ids.is_empty()) {
                (false, false) => MixedContent::new(text, attachment_ids),
                (false, true) => MixedContent::text_only(text),
                (true, false) => MixedContent::attachments_only(attachment_ids),
                (true, true) => MixedContent::text_only(String::new()),
            };
            Ok(MessageContent::Mixed(content))
        }
        None => {
            // No content type - default to empty text
            Ok(MessageContent::Text(String::new()))
        }
        _ => {
            // Other types (reactions, system, call, AI response) - handle as text placeholder
            Ok(MessageContent::Text("[Special message]".to_string()))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::ids::ChannelId;
    use crate::storage::repositories::channel_repo::{
        ChannelRepository, conversation_type_for_channel,
    };

    /// F13: a server channel with `require_encryption` (the default) is still a
    /// `Channel`. Filing its received messages under `AnonGroup` made them
    /// invisible to the channel view, preview, and unread badge, all of which
    /// read the `channel` bucket.
    #[test]
    fn an_encrypted_server_channels_received_message_is_filed_as_channel() {
        use crate::domain::UserId;
        use crate::domain::channel::{Channel, ChannelType};
        use crate::domain::message::Message;
        use crate::storage::{Database, MessageRepository};
        use std::sync::Arc;

        let dir = tempfile::TempDir::new().unwrap();
        let db = Arc::new(Database::open(&dir.path().join("test.db"), "test_passphrase").unwrap());
        db.run_migrations().unwrap();
        let channels = ChannelRepository::new(db.clone());
        let messages = MessageRepository::new(db);

        let channel = Channel::new(
            ChannelId::new(),
            "ux-sweep".into(),
            ChannelType::Private,
            UserId::new(),
        );
        assert!(
            channel.config.require_encryption,
            "encryption is the default"
        );
        channels.insert(&channel).unwrap();

        let conv_type = conversation_type_for_channel(&channels, &channel.id);
        assert_eq!(conv_type, ConversationType::Channel);

        let received = Message::new_text(
            channel.id,
            conv_type,
            Some(UserId::new()),
            "badge two".into(),
            1_777_000_000_000_000_000,
        );
        messages.insert(&received).unwrap();

        let listed = messages
            .list_for_conversation(&channel.id, &ConversationType::Channel, None, 50)
            .unwrap();
        assert_eq!(listed.len(), 1, "channel view lists the message");
        let row = channels.get(&channel.id).unwrap().unwrap();
        assert_eq!(row.unread_count, 1, "sidebar badge counts it");
        assert!(row.last_message_at.is_some(), "sidebar sorts by it");
    }

    #[test]
    fn test_message_error_display() {
        let err = MessageError::NotLoggedIn;
        assert!(err.to_string().contains("not logged in"));

        let err = MessageError::InvalidContent("empty".to_string());
        assert!(err.to_string().contains("empty"));

        let channel_id = ChannelId::new();
        let err = MessageError::ChannelNotFound(channel_id);
        assert!(err.to_string().contains("channel not found"));

        let message_id = MessageId::new();
        let err = MessageError::MessageNotFound(message_id);
        assert!(err.to_string().contains("message not found"));

        let err = MessageError::NotAuthor;
        assert!(err.to_string().contains("not the message author"));
    }

    #[test]
    fn test_proto_content_to_domain_text() {
        use chat_v1::message::Content;
        use chat_v1::message::content::Type;

        let proto_content = Content {
            r#type: Some(Type::Text("Hello world".to_string())),
        };

        let result = proto_content_to_domain(Some(&proto_content)).unwrap();
        match result {
            MessageContent::Text(text) => assert_eq!(text, "Hello world"),
            _ => panic!("Expected Text variant"),
        }
    }

    #[test]
    fn test_proto_content_to_domain_none() {
        let result = proto_content_to_domain(None);
        assert!(result.is_err());
    }

    #[test]
    fn test_nanos_to_datetime() {
        let nanos = 1706140800_000_000_000u64; // 2024-01-25 00:00:00 UTC in nanoseconds
        let dt = TimestampNanos::from_nanos(nanos).to_datetime().unwrap();
        assert_eq!(dt.timestamp_nanos_opt().unwrap(), nanos as i64);
    }

    #[test]
    fn test_proto_content_to_domain_encrypted() {
        use chat_v1::message::Content;
        use chat_v1::message::content::Type;

        let proto_content = Content {
            r#type: Some(Type::Encrypted(chat_v1::EncryptedData {
                version: 1,
                ciphertext: vec![1, 2, 3],
                associated_data: b"sender_key".to_vec(),
            })),
        };

        let result = proto_content_to_domain(Some(&proto_content)).unwrap();
        match result {
            MessageContent::Text(text) => assert!(text.contains("Encrypted")),
            _ => panic!("Expected Text variant"),
        }
    }

    #[test]
    fn test_proto_content_to_domain_file() {
        use chat_v1::message::Content;
        use chat_v1::message::content::Type;

        let file_id = uuid::Uuid::new_v4().to_string();
        let proto_content = Content {
            r#type: Some(Type::File(chat_v1::FileMetadata {
                id: file_id.clone(),
                name: "test.pdf".to_string(),
                size: 1024,
                mime_type: "application/pdf".to_string(),
                sha256: vec![],
                chunk_size: 0,
            })),
        };

        let result = proto_content_to_domain(Some(&proto_content)).unwrap();
        match result {
            MessageContent::Mixed(mixed) => {
                assert_eq!(mixed.attachment_ids.len(), 1);
            }
            _ => panic!("Expected Mixed variant"),
        }
    }

    #[test]
    fn test_proto_content_to_domain_empty_type() {
        use chat_v1::message::Content;

        let proto_content = Content { r#type: None };

        let result = proto_content_to_domain(Some(&proto_content)).unwrap();
        match result {
            MessageContent::Text(text) => assert!(text.is_empty()),
            _ => panic!("Expected Text variant"),
        }
    }

    #[test]
    fn test_proto_content_to_domain_reaction() {
        use chat_v1::message::Content;
        use chat_v1::message::content::Type;

        // Reaction content should return placeholder
        let proto_content = Content {
            r#type: Some(Type::Reaction(chat_v1::ReactionUpdate {
                target_author_aci: "550e8400-e29b-41d4-a716-446655440000".to_string(),
                target_sent_timestamp: 1704067200_000_000_000,
                emoji: "👍".to_string(),
                add: true,
                proof_of_work: vec![],
                reactor_id: "550e8400-e29b-41d4-a716-446655440001".to_string(),
            })),
        };

        let result = proto_content_to_domain(Some(&proto_content)).unwrap();
        match result {
            MessageContent::Text(text) => {
                assert_eq!(text, "[Special message]");
            }
            _ => panic!("Expected Text variant with placeholder"),
        }
    }

    #[test]
    fn test_file_id_parsing_error() {
        use chat_v1::message::Content;
        use chat_v1::message::content::Type;

        // Invalid file ID should return error
        let proto_content = Content {
            r#type: Some(Type::File(chat_v1::FileMetadata {
                id: "not-a-valid-uuid".to_string(),
                name: "test.pdf".to_string(),
                mime_type: "application/pdf".to_string(),
                size: 1024,
                sha256: vec![0xAB, 0xCD],
                chunk_size: 256,
            })),
        };

        let result = proto_content_to_domain(Some(&proto_content));
        assert!(result.is_err());
    }

    #[test]
    fn test_proto_mixed_cdn_attachment_pointers_extracted() {
        use chat_v1::message::{Content, MixedContent, content::Type};
        use chatter_proto::content_v1::AttachmentPointer;

        let ptr = AttachmentPointer {
            cdn_key: "FtmBjqOpHgQ4UqISm6kh9w".to_string(),
            encryption_key: vec![0x11; 64],
            digest: vec![0x22; 32],
            plaintext_size: 1024,
            content_type: "image/png".to_string(),
            file_name: "photo.png".to_string(),
            ..Default::default()
        };
        let expected_id = AttachmentId::from_cdn_key(&ptr.cdn_key);

        let captionless = Content {
            r#type: Some(Type::Mixed(MixedContent {
                text: String::new(),
                files: Vec::new(),
                attachments: vec![ptr.clone()],
            })),
        };
        assert_eq!(
            extract_attachment_ids_from_content(Some(&captionless)),
            vec![expected_id]
        );
        match proto_content_to_domain(Some(&captionless)).unwrap() {
            MessageContent::Mixed(m) => {
                assert!(m.text.is_none());
                assert_eq!(m.attachment_ids, vec![expected_id]);
            }
            other => panic!("Expected Mixed, got {other:?}"),
        }

        let captioned = Content {
            r#type: Some(Type::Mixed(MixedContent {
                text: "look".to_string(),
                files: Vec::new(),
                attachments: vec![ptr],
            })),
        };
        match proto_content_to_domain(Some(&captioned)).unwrap() {
            MessageContent::Mixed(m) => {
                assert_eq!(m.text.as_deref(), Some("look"));
                assert_eq!(m.attachment_ids, vec![expected_id]);
            }
            other => panic!("Expected Mixed, got {other:?}"),
        }
    }
}
