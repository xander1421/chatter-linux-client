//! Durable automatic recovery for channel text that has not reached SendMessage.
//! Prepared requests retain their ciphertext and UUID across lost responses.
//! Replay requires the companion server transactionally deduplicating that UUID.
use super::{MessageError, MessageService};
use crate::domain::{
    ids::{ChannelId, IntegrationId, MessageId, UserId},
    message::{ConversationType, Message},
};
use crate::error::{NetworkError, StorageError};
use crate::services::gateway::QuoteIntent;
use crate::storage::database::Database;
use crate::storage::repositories::settings_repo::keys;
use chatter_proto::chat_v1::SendMessageRequest;
use prost::Message as _;
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use std::sync::Arc;

const PREFIX: &str = "send.channel.predeposit.v1:";
const UNRESOLVED_ADMISSION_PREFIX: &str = "send.unresolved.v1:";
const IDLE_POLL_SECS: u64 = 60;
const LEASE_SECONDS: i64 = 60;

/// Half-open `[start, end)` range matching every `settings.key` starting with
/// `prefix` (which must end in `':'`), so SQLite seeks the `settings` PRIMARY
/// KEY B-tree instead of full-scanning on `LIKE ?1`.
fn prefix_bounds(prefix: &str) -> (String, String) {
    debug_assert!(prefix.ends_with(':'));
    let mut end = prefix[..prefix.len() - 1].to_owned();
    end.push(';'); // ASCII ':' (0x3A) + 1 = ';' (0x3B)
    (prefix.to_owned(), end)
}

fn owner_prefix_bounds(owner: UserId) -> (String, String) {
    prefix_bounds(&format!("{PREFIX}{owner}:"))
}
const MAX_EPOCH_REPREPARATIONS: usize = 3;
/// Live journals per account (queued through deleting). A full queue refuses
/// a new compose before it is bound, so the composer keeps the draft.
const MAX_PENDING: i64 = 64;
/// Phases that still hold delivery or deletion work.
const LIVE: &str = "('queued','preparing','submitted','accepted','deleting')";
const RETRY_DEADLINES_MET: &str = "COALESCE(json_extract(value,'$.credential_retry_at'),0)<=?2
     AND COALESCE(json_extract(value,'$.private_key_retry_at'),0)<=?2
     AND (?3 OR json_extract(value,'$.private_key_retry_at') IS NULL)";
/// The retained (`unresolved`) shape of a journal whose bubble the user
/// deleted: the plaintext entry and lease fields go, while the exact request,
/// response, canonical id, intent and sending device stay (the device
/// is part of the request key, `settle_cancelled_deposit`). `?2` is now.
const RETAIN: &str = "json_set(json_remove(value,'$.entry','$.generation','$.attempts','$.next_at'),'$.phase','unresolved','$.row_id',COALESCE(json_extract(value,'$.row_id'),json_extract(value,'$.entry.row.id')),'$.channel_id',COALESCE(json_extract(value,'$.channel_id'),json_extract(value,'$.entry.row.conversation_id')),'$.device',COALESCE(json_extract(value,'$.device'),json_extract(value,'$.entry.device')),'$.retained_at',COALESCE(json_extract(value,'$.retained_at'),?2))";
/// After the server forgets a client_request_id (`SendRequestRetention`, 7d,
/// server `types.go:21`; one day of clock margin here) retained request bytes
/// can resolve nothing. Only they are dropped; identities stay.
const REQUEST_WINDOW: i64 = 8 * 24 * 60 * 60;
/// Longest replay of a prepared request after `prepared.at`.
const REPLAY_HORIZON: i64 = 23 * 60 * 60;
fn replayable(prepared: &Prepared) -> bool {
    // Tolerate a small backward clock step instead of expiring at once.
    (-300..REPLAY_HORIZON).contains(&(now() - prepared.at))
}

/// The server's SendMessage idempotency key for this account, device,
/// channel and client_request_id (server `send.go`
/// `setSendRequestIdempotency`), which it returns as
/// `Message.send_request_key`.
fn send_request_key(owner: UserId, device: u32, channel: ChannelId, request: &str) -> [u8; 32] {
    use sha2::{Digest, Sha256};
    let mut key = Sha256::new();
    key.update(b"chatter.send-message-request.v1\0");
    for part in [
        owner.to_string(),
        device.to_string(),
        channel.to_string(),
        request.to_lowercase(),
    ] {
        key.update((part.len() as u32).to_be_bytes());
        key.update(part.as_bytes());
    }
    key.finalize().into()
}

#[cfg(test)]
/// Whether `post` is the deposit of a send the user deleted before its
/// canonical id came back: its `send_request_key` is exactly the one a
/// retained (`unresolved`) journal of `owner` in `channel` sent under, the
/// journal UUID being the request's client_request_id. A match learns the
/// id: it is recorded on the journal and tombstoned, and any local copy is
/// removed, so every later fetch drops it as an ordinary tombstone. Nothing
/// else is held off. Delete-for-me stays local; only a journal carrying the
/// explicit delete-for-everyone intent (`remote_delete`) goes on to
/// `deleting`, where the recovery worker removes the server copy.
pub(crate) fn settle_cancelled_deposit(
    db: &Database,
    owner: UserId,
    channel: ChannelId,
    post: &chatter_proto::chat_v1::Message,
) -> Result<bool, StorageError> {
    settle_cancelled_deposit_admitted(db, owner, channel, post, None)
}

pub(crate) fn settle_cancelled_deposit_admitted(
    db: &Database,
    owner: UserId,
    channel: ChannelId,
    post: &chatter_proto::chat_v1::Message,
    session: Option<&crate::state::receive_session::ReceiveSession>,
) -> Result<bool, StorageError> {
    if let Some(session) = session {
        session.check()?;
    }
    if post.send_request_key.len() != 32 || post.author_id.parse::<UserId>().ok() != Some(owner) {
        return Ok(false);
    }
    let Ok(id) = post.id.parse::<MessageId>() else {
        return Ok(false);
    };
    let prefix = format!("{PREFIX}{owner}:");
    let (start, end) = prefix_bounds(&prefix);
    let journals: Vec<(String, u32)> = {
        let conn = db.read_connection()?;
        let mut stmt = conn.prepare("SELECT key,json_extract(value,'$.device') FROM settings WHERE key >= ?1 AND key < ?2 AND json_extract(value,'$.phase')='unresolved' AND json_extract(value,'$.server_id') IS NULL AND json_extract(value,'$.channel_id')=?3 AND json_extract(value,'$.device') IS NOT NULL")?;
        let rows = stmt.query_map(params![start, end, channel.to_string()], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })?;
        rows.collect::<Result<_, _>>()?
    };
    let Some((key, _)) = journals.into_iter().find(|(key, device)| {
        (post.author_device_id == 0 || post.author_device_id == *device)
            && key.strip_prefix(&prefix).is_some_and(|request| {
                send_request_key(owner, *device, channel, request)[..] == post.send_request_key[..]
            })
    }) else {
        return Ok(false);
    };
    let mut conn = db.connection()?;
    let tx = conn.transaction()?;
    if let Some(session) = session {
        session.check_owner(&tx)?;
    }
    let learned = tx.execute("UPDATE settings SET value=json_set(value,'$.server_id',?2) WHERE key=?1 AND json_extract(value,'$.phase')='unresolved' AND json_extract(value,'$.server_id') IS NULL",params![key,id.to_string()])? == 1;
    // An explicit delete-for-everyone was waiting for exactly this id.
    let remote = learned && tx.execute("UPDATE settings SET value=json_set(value,'$.phase','deleting','$.attempts',0,'$.next_at',0) WHERE key=?1 AND json_extract(value,'$.remote_delete')",params![key])? == 1;
    tx.execute(
        "INSERT OR IGNORE INTO deleted_messages(id) VALUES(?1)",
        params![id.to_string()],
    )?;
    tx.execute("DELETE FROM messages WHERE id=?1", params![id.to_string()])?;
    if let Some(session) = session {
        session.check()?;
    }
    tx.commit()?;
    tracing::info!(message_id = %id, remote, "Deleted send's deposit recognised by its request key; tombstoned");
    Ok(true)
}

/// What removing a send's server copy needs once its plaintext entry may be
/// gone (`RETAIN`): the channel and the sending device. The canonical id
/// stays on the journal itself.
struct Target {
    channel: ChannelId,
    device: u32,
}

enum Due {
    Send(Entry),
    Delete(Target),
}
#[derive(Serialize, Deserialize)]
struct Quote {
    author: UserId,
    timestamp: u64,
    preview: Option<String>,
}
#[derive(Serialize, Deserialize)]
struct Entry {
    device: u32,
    row: Message,
    quote: Option<Quote>,
}
#[derive(Serialize, Deserialize)]
struct Prepared {
    request: Vec<u8>,
    state_hash: Option<Vec<u8>>,
    #[serde(default)]
    distribution: Option<Vec<u8>>,
    at: i64,
}
struct Deposit {
    id: MessageId,
    db: Arc<Database>,
    key: String,
    generation: String,
}
tokio::task_local! { static CHANNEL_DEPOSIT: Deposit; }
fn key(owner: UserId, id: MessageId) -> String {
    format!("{PREFIX}{owner}:{id}")
}
fn now() -> i64 {
    chrono::Utc::now().timestamp()
}
fn invalid(text: &str) -> StorageError {
    StorageError::InvalidData(text.into())
}

/// Settle a journal whose bubble was deleted. Delete-for-me and expiry stay
/// local. Only an explicit delete-for-everyone (`remote_delete`) on a known
/// canonical id goes on to `deleting`. Nothing is replayed to learn an
/// unknown id: an uncertain deposit keeps its exact request and intent. A known canonical id is suppressed so catch-up cannot restore it.
/// Returns true when server deletion is due.
fn retire_deleted(conn: &rusqlite::Connection, key: &str) -> Result<bool, StorageError> {
    conn.execute("INSERT OR IGNORE INTO deleted_messages(id) SELECT json_extract(value,'$.server_id') FROM settings WHERE key=?1 AND json_extract(value,'$.server_id') IS NOT NULL",params![key])?;
    conn.execute("DELETE FROM messages WHERE id=(SELECT json_extract(value,'$.server_id') FROM settings WHERE key=?1)",params![key])?;
    // Never handed to the transport: nothing can exist on the server.
    if conn.execute("DELETE FROM settings WHERE key=?1 AND json_extract(value,'$.prepared') IS NULL AND json_extract(value,'$.response') IS NULL",params![key])? == 1 {
        return Ok(false);
    }
    if conn.execute("UPDATE settings SET value=json_set(value,'$.phase','deleting','$.next_at',0) WHERE key=?1 AND json_extract(value,'$.server_id') IS NOT NULL AND json_extract(value,'$.remote_delete')",params![key])? == 1 {
        return Ok(true);
    }
    conn.execute(
        &format!("UPDATE settings SET value={RETAIN} WHERE key=?1"),
        params![key, now()],
    )?;
    Ok(false)
}

pub(crate) fn owns(db: &Database, owner: &str, id: &str) -> Result<bool, StorageError> {
    db.read_connection()?.query_row("SELECT EXISTS(SELECT 1 FROM settings WHERE key=?1 AND json_extract(value,'$.phase') IN ('queued','preparing','submitted','accepted'))",params![format!("{PREFIX}{owner}:{id}")],|r|r.get(0)).map_err(Into::into)
}

/// Release only the claims bound to this send's own row identities: the
/// parked UUID (`bind_original_row`, a manual retry) or the server id the
/// deposit rebound it to. Both are unique to this message, so a claim for any
/// other compose in the conversation is neither released nor rewritten. Each
/// released attempt is remembered as confirmed, so it cannot be replayed.
fn settle_admission(
    conn: &rusqlite::Connection,
    owner: UserId,
    ids: &[MessageId],
) -> Result<(), StorageError> {
    let (start, end) = prefix_bounds(&format!("{UNRESOLVED_ADMISSION_PREFIX}{owner}:"));
    for id in ids {
        conn.execute("INSERT OR IGNORE INTO settings(key,value,updated_at) SELECT key || ':confirmed:' || json_extract(value,'$.attempt_id'),json_object('attempt_id',json_extract(value,'$.attempt_id'),'message_id',json_extract(value,'$.message_id')),updated_at FROM settings WHERE key >= ?1 AND key < ?2 AND key NOT LIKE '%:confirmed:%' AND json_extract(value,'$.message_id')=?3 AND json_extract(value,'$.attempt_id') IS NOT NULL",params![start,end,id.to_string()])?;
        conn.execute("DELETE FROM settings WHERE key >= ?1 AND key < ?2 AND key NOT LIKE '%:confirmed:%' AND json_extract(value,'$.message_id')=?3 AND json_extract(value,'$.attempt_id') IS NOT NULL",params![start,end,id.to_string()])?;
    }
    Ok(())
}

/// Atomically persist the exact request BEFORE entering the RPC future. A
/// suspended preparer cannot deposit after recovery claimed its generation.
pub(super) fn retain_channel_request(
    mut request: SendMessageRequest,
    state_hash: Option<Vec<u8>>,
    distribution: Option<&chatter_proto::content_v1::SenderKeyDistribution>,
) -> Result<SendMessageRequest, StorageError> {
    CHANNEL_DEPOSIT.try_with(|deposit| {
        request.client_request_id = deposit.id.to_string();
        let prepared = Prepared {
            request: request.encode_to_vec(), state_hash, at: now(),
            distribution: distribution.map(prost::Message::encode_to_vec),
        };
        let raw = serde_json::to_string(&prepared).map_err(|_|invalid("Cannot retain channel request"))?;
        let conn = deposit.db.connection()?;
        let changed = conn.execute("UPDATE settings SET value=json_set(value,'$.submitted_once',0,'$.prepared',json(?3)) WHERE key=?1 AND json_extract(value,'$.generation')=?2 AND json_extract(value,'$.phase')='preparing' AND json_extract(value,'$.prepared') IS NULL AND EXISTS(SELECT 1 FROM messages WHERE id=json_extract(settings.value,'$.entry.row.id') AND is_deleted=0) AND NOT EXISTS(SELECT 1 FROM deleted_messages WHERE id=json_extract(settings.value,'$.entry.row.id'))", params![deposit.key, deposit.generation,raw])?;
        if changed != 1 { return Err(invalid("Channel send lease expired or message deleted")); }
        Ok(request.clone())
    }).unwrap_or_else(|_|Ok(request))
}

/// Fence the exact durable request at the post RPC boundary. The flag stays
/// set even when recovery claims the row and changes its phase to preparing.
pub(super) fn mark_channel_deposit_started() -> Result<(), MessageError> {
    CHANNEL_DEPOSIT
        .try_with(|deposit| {
            let changed = deposit.db.connection()?.execute(
            "UPDATE settings SET value=json_set(value,'$.phase','submitted','$.submitted_once',1)
             WHERE key=?1 AND json_extract(value,'$.generation')=?2
               AND json_extract(value,'$.phase') IN ('preparing','submitted')
               AND json_extract(value,'$.prepared') IS NOT NULL
               AND EXISTS(SELECT 1 FROM messages WHERE id=?3 AND is_deleted=0)
               AND NOT EXISTS(SELECT 1 FROM deleted_messages WHERE id=?3)",
            params![deposit.key, deposit.generation, deposit.id.to_string()],
        )?;
            if changed != 1 {
                return Err(invalid("Channel send lease expired or message deleted").into());
            }
            Ok(())
        })
        .unwrap_or(Ok(()))
}

fn discard_unsubmitted_preparation(
    db: &Database,
    key: &str,
    generation: &str,
) -> Result<bool, StorageError> {
    // Legacy preparations have no flag: they may already have reached the server.
    Ok(db.connection()?.execute(
        "UPDATE settings SET value=json_remove(value,'$.prepared','$.submitted_once')
         WHERE key=?1 AND json_extract(value,'$.generation')=?2
           AND json_extract(value,'$.phase')='preparing'
           AND json_extract(value,'$.submitted_once')=0
           AND json_extract(value,'$.response') IS NULL",
        params![key, generation],
    )? == 1)
}

pub(super) fn check_prepared_channel_epoch(hash: &[u8]) -> Result<(), MessageError> {
    CHANNEL_DEPOSIT
        .try_with(|deposit| {
            let stored: String = deposit
                .db
                .read_connection()?
                .query_row(
                    "SELECT json_extract(value,'$.prepared.state_hash') FROM settings
             WHERE key=?1 AND json_extract(value,'$.generation')=?2",
                    params![deposit.key, deposit.generation],
                    |row| row.get(0),
                )
                .optional()?
                .ok_or_else(|| invalid("Channel send lease expired"))?;
            let prepared_hash: Vec<u8> = serde_json::from_str(&stored)
                .map_err(|_| invalid("Invalid prepared channel epoch"))?;
            if prepared_hash != hash {
                return Err(MessageError::ChannelSendEpochChanged);
            }
            Ok(())
        })
        .unwrap_or(Ok(()))
}

pub(super) fn has_channel_queue() -> bool {
    CHANNEL_DEPOSIT.try_with(|_| ()).is_ok()
}
/// Charge the current lease before processing server-provided device hints.
pub(super) fn debit_private_send(
    conn: Option<&rusqlite::Connection>,
    counter: &str,
    amount: usize,
    maximum: usize,
) -> Result<(), NetworkError> {
    CHANNEL_DEPOSIT
        .try_with(|deposit| {
            let execute = |conn: &rusqlite::Connection| {
                conn.execute(
                "UPDATE settings SET value=json_set(value,?3,COALESCE(json_extract(value,?3),0)+?4)
                 WHERE key=?1 AND json_extract(value,'$.generation')=?2
                 AND COALESCE(json_extract(value,?3),0)+?4<=?5",
                params![deposit.key, deposit.generation, counter, amount, maximum],
            ).map_err(|error| NetworkError::ServerError(error.to_string()))
            };
            let updated = match conn {
                Some(conn) => execute(conn)?,
                None => execute(
                    &*deposit
                        .db
                        .connection()
                        .map_err(|error| NetworkError::ServerError(error.to_string()))?,
                )?,
            };
            if updated == 0 {
                return Err(NetworkError::InvalidRequest(
                    "Private-channel send budget exhausted or lease expired".into(),
                ));
            }
            Ok(())
        })
        .unwrap_or(Ok(()))
}

pub(super) fn retain_channel_response(
    proto: &chatter_proto::chat_v1::Message,
) -> Result<(), StorageError> {
    CHANNEL_DEPOSIT.try_with(|deposit| {
        let raw = serde_json::to_string(&proto.encode_to_vec()).map_err(|_|invalid("Cannot retain channel response"))?;
        let changed = deposit.db.connection()?.execute("UPDATE settings SET value=json_set(value,'$.phase','accepted','$.response',json(?3),'$.server_id',?4,'$.next_at',0) WHERE key=?1 AND json_extract(value,'$.generation')=?2",params![deposit.key,deposit.generation,raw,proto.id])?;
        if changed != 1 { return Err(invalid("Channel response lease expired")); }
        Ok(())
    }).unwrap_or(Ok(()))
}

fn record_channel_attempt_failure(
    db: &Database,
    key: &str,
    generation: &str,
    retryable: bool,
    credential_retry_at: Option<i64>,
    private_key_retry_at: Option<i64>,
) -> Result<usize, StorageError> {
    let conn = db.connection()?;
    Ok(conn.execute(
        "UPDATE settings SET value=json_set(value,'$.phase',CASE WHEN ?3 THEN 'queued' ELSE 'terminal' END,
         '$.attempts',MIN(json_extract(value,'$.attempts')+1,6),
         '$.credential_retry_at',?5,
         '$.private_key_retry_at',?6,
         '$.next_at',COALESCE(?5,?6,?4+MIN(300,5*(1 << MIN(json_extract(value,'$.attempts'),6)))))
         WHERE key=?1 AND json_extract(value,'$.generation')=?2",
        params![key, generation, retryable, now(), credential_retry_at, private_key_retry_at],
    )?)
}

fn peer_identity_wait_reason(error: &MessageError) -> Option<&'static str> {
    match error {
        MessageError::RecipientKeyVerifying { .. } => Some(super::core::VERIFYING_KEY),
        MessageError::RecipientIdentityChanged { .. } => error.permanent_send_failure_reason(),
        _ => None,
    }
}

impl MessageService {
    pub(super) fn wake_private_channel_sends(
        &self,
        owner: UserId,
        channel: ChannelId,
    ) -> Result<(), StorageError> {
        let (start, end) = owner_prefix_bounds(owner);
        let changed = self.database.connection()?.execute(
            "UPDATE settings SET value=json_set(value,'$.next_at',0)
             WHERE key >= ?1 AND key < ?2 AND json_extract(value,'$.phase')='queued'
             AND json_extract(value,'$.entry.row.conversation_id')=?3
             AND json_extract(value,'$.credential_retry_at') IS NULL
             AND json_extract(value,'$.private_key_retry_at') IS NULL",
            params![start, end, channel.to_string()],
        )?;
        if changed != 0 {
            self.group_send_tokens.retry_ready.notify_one();
        }
        Ok(())
    }

    /// Explicit delete-for-everyone of a bubble: record the intent on a
    /// channel send the journal still owns, then delete the bubble locally.
    /// Without the intent a deleted bubble never touches the server copy; a
    /// no-op for any other message. If the bubble was not deleted the intent
    /// is withdrawn, so a later delete-for-me of it stays local. A bubble
    /// already gone (`NotFound`) keeps the intent: it was asked for.
    pub(crate) fn delete_channel_for_everyone_local(
        &self,
        id: &MessageId,
    ) -> Result<(), MessageError> {
        let owner = self.current_user_id()?;
        let journal = key(owner, *id);
        self.database.connection()?.execute(
            "UPDATE settings SET value=json_set(value,'$.remote_delete',json('true')) WHERE key=?1",
            params![journal],
        )?;
        let result = self.delete_message_local(id);
        if matches!(&result, Err(e) if !matches!(e, MessageError::Storage(StorageError::NotFound(_))))
        {
            self.database.connection()?.execute(
                "UPDATE settings SET value=json_remove(value,'$.remote_delete') WHERE key=?1",
                params![journal],
            )?;
        } else {
            self.group_send_tokens.retry_ready.notify_one();
        }
        result
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn send_durable_channel_text(
        &self,
        channel: &ChannelId,
        text: &str,
        thread: Option<&MessageId>,
        mentions: Vec<IntegrationId>,
        targets_ai_bot: bool,
        quote: Option<&QuoteIntent>,
    ) -> Result<Message, MessageError> {
        if text.trim().is_empty() {
            return Err(MessageError::InvalidContent(
                "message must have text".into(),
            ));
        }
        crate::state::send_session::check_send_session()?;
        let owner = self.current_user_id()?;
        let mut row = Message::new_text(
            *channel,
            ConversationType::Channel,
            Some(owner),
            text.trim().into(),
            crate::util::time::TimestampNanos::now().as_u64(),
        );
        row.thread_id = thread.copied();
        row.mentioned_integrations = mentions;
        row.targets_ai_bot = targets_ai_bot;
        row.delivery_status = "sending".into();
        row.is_read = true;
        let entry = Entry {
            device: self
                .settings_repo
                .get::<u32>(keys::CURRENT_DEVICE_ID)?
                .ok_or(MessageError::NotLoggedIn)?,
            row,
            quote: quote.map(|q| Quote {
                author: q.target_author_id,
                timestamp: q.target_timestamp,
                preview: q.target_preview.clone(),
            }),
        };
        let journal_key = key(owner, entry.row.id);
        let generation = uuid::Uuid::new_v4().to_string();
        let raw = serde_json::json!({"entry":entry,"phase":"preparing","generation":generation,"attempts":0,"next_at":now()+LEASE_SECONDS}).to_string();
        // The intent is durable before the first await, including before local
        // row creation. Recovery can materialize it via tombstone-aware insert.
        let (start, end) = owner_prefix_bounds(owner);
        let inserted = self.database.connection()?.execute(
            &format!("INSERT INTO settings(key,value,updated_at) SELECT ?1,?2,?3 WHERE (SELECT COUNT(*) FROM settings WHERE key >= ?4 AND key < ?5 AND json_extract(value,'$.phase') IN {LIVE})<?6"),
            params![journal_key, raw, chrono::Utc::now().to_rfc3339(), start, end, MAX_PENDING],
        )?;
        if inserted != 1 {
            return Err(MessageError::InvalidContent(
                "Too many channel messages are waiting to send".into(),
            ));
        }
        crate::services::gateway::submission::bind_original_row(entry.row.id.to_string())?;
        // A durable enqueue is itself a submission boundary: generic admission
        // must retain this composer attempt while the queue owns its delivery.
        crate::services::gateway::submission::mark_submission_started()?;
        self.message_repo.insert_outgoing(&entry.row)?;
        self.attempt_channel_entry(&journal_key, &generation, &entry, true)
            .await
    }

    pub(crate) fn terminal_channel_send(&self, row: &Message) -> Result<bool, StorageError> {
        if row.conversation_type != ConversationType::Channel || row.delivery_status != "failed" {
            return Ok(false);
        }
        let Some(owner) = row.sender_id else {
            return Ok(false);
        };
        self.database.read_connection()?.query_row("SELECT EXISTS(SELECT 1 FROM settings WHERE key=?1 AND json_extract(value,'$.phase')='terminal')",params![key(owner,row.id)],|r|r.get(0)).map_err(Into::into)
    }

    /// Only the explicit pre-submission marker (`Message not submitted`,
    /// written by `client/send_attempt.rs`) proves a failed row without a
    /// send journal was never deposited. NULL/generic failures must not be
    /// guessed safe.
    fn adopt_proven_unsent_channels(&self, owner: UserId) -> Result<(), MessageError> {
        let ids: Vec<String> = {
            let conn = self.database.read_connection()?;
            let mut stmt = conn.prepare("SELECT id FROM messages WHERE sender_id=?1 AND conversation_type='channel' AND delivery_status='failed' AND failure_reason='Message not submitted' AND is_deleted=0 AND NOT EXISTS(SELECT 1 FROM settings WHERE key=?2 || messages.id) ORDER BY sent_at LIMIT 4")?;
            let mapped = stmt.query_map(
                params![owner.to_string(), format!("{PREFIX}{owner}:")],
                |r| r.get(0),
            )?;
            mapped.collect::<Result<_, _>>()?
        };
        for id in ids {
            let id = id
                .parse()
                .map_err(|_| invalid("Invalid unsent channel row identity"))?;
            self.adopt_unsent_channel(owner, &id)?;
        }
        Ok(())
    }

    /// Queue one proven-unsent text row under its own UUID. The journal
    /// insert re-checks the marker in the same statement, and manual retry
    /// clears the marker only while no journal exists, so exactly one of the
    /// two owns the row: the queue (stable request id) or a manual send.
    fn adopt_unsent_channel(&self, owner: UserId, id: &MessageId) -> Result<bool, MessageError> {
        let Some(device) = self.settings_repo.get::<u32>(keys::CURRENT_DEVICE_ID)? else {
            return Ok(false);
        };
        let Some(mut row) = self.message_repo.get(id)? else {
            return Ok(false);
        };
        if row.sender_id != Some(owner)
            || row.conversation_type != ConversationType::Channel
            || !row.attachments.is_empty()
            || row.as_text().is_none()
        {
            return Ok(false);
        }
        if !self
            .channel_repo
            .get(&row.conversation_id)?
            .is_some_and(|channel| {
                matches!(
                    channel.channel_type,
                    crate::domain::channel::ChannelType::Public
                        | crate::domain::channel::ChannelType::Private
                )
            })
        {
            return Ok(false);
        }
        let quote = if let Some(author) = row.reply_to_author_id {
            let Some(parent) = row
                .reply_to
                .as_ref()
                .map(|id| self.message_repo.get(id))
                .transpose()?
                .flatten()
            else {
                return Ok(false);
            };
            Some(Quote {
                author,
                timestamp: parent.sent_at,
                preview: row.reply_to_text.clone(),
            })
        } else {
            None
        };
        row.delivery_status = "sending".into();
        row.failure_reason = Some("Waiting for connection".into());
        let entry = Entry { device, row, quote };
        let raw = serde_json::json!({"entry":entry,"phase":"queued","generation":uuid::Uuid::new_v4().to_string(),"attempts":0,"next_at":0}).to_string();
        let (start, end) = owner_prefix_bounds(owner);
        let adopted = self.database.connection()?.execute(
            &format!("INSERT OR IGNORE INTO settings(key,value,updated_at) SELECT ?1,?2,?3 WHERE EXISTS(SELECT 1 FROM messages WHERE id=?4 AND delivery_status='failed' AND failure_reason='Message not submitted' AND is_deleted=0) AND NOT EXISTS(SELECT 1 FROM deleted_messages WHERE id=?4) AND (SELECT COUNT(*) FROM settings WHERE key >= ?5 AND key < ?6 AND json_extract(value,'$.phase') IN {LIVE})<?7"),
            params![
                key(owner, entry.row.id),
                raw,
                chrono::Utc::now().to_rfc3339(),
                entry.row.id.to_string(),
                start,
                end,
                MAX_PENDING
            ],
        )? == 1;
        if adopted {
            self.finish_retry_row(&entry.row.id, "sending", Some("Waiting for connection"))?;
            self.group_send_tokens.retry_ready.notify_one();
        }
        Ok(adopted)
    }

    /// Manual retry of a queued/ambiguous identity never creates a fresh post.
    /// Terminal refusals cannot fall through to a fresh post or new ciphertext.
    pub(super) fn durable_channel_retry(
        &self,
        row: &Message,
    ) -> Result<Option<Message>, MessageError> {
        let owner = self.current_user_id()?;
        let journal_key = key(owner, row.id);
        let phase = |conn: &rusqlite::Connection| -> Result<Option<String>, StorageError> {
            conn.query_row(
                "SELECT json_extract(value,'$.phase') FROM settings WHERE key=?1",
                params![journal_key],
                |r| r.get(0),
            )
            .optional()
            .map_err(Into::into)
        };
        let mut current = phase(&*self.database.read_connection()?)?;
        if current.is_none() {
            // A proven-unsent legacy row is replayed by the queue under its own
            // UUID. Anything else falls through to the manual send, which
            // first fences adoption by dropping the marker while no journal
            // exists; a racing adoption that won is then read back here.
            if !self.adopt_unsent_channel(owner, &row.id)? {
                self.database.connection()?.execute("UPDATE messages SET failure_reason=NULL WHERE id=?1 AND failure_reason='Message not submitted' AND NOT EXISTS(SELECT 1 FROM settings WHERE key=?2)",params![row.id.to_string(),journal_key])?;
            }
            current = phase(&*self.database.read_connection()?)?;
        }
        match current.as_deref() {
            Some("queued" | "preparing") => {
                // The queue owns this row's exact request, so the manual
                // retry's own claim (bound to this row id) is settled here
                // rather than holding the conversation until delivery.
                let conn = self.database.connection()?;
                conn.execute("UPDATE settings SET value=json_set(value,'$.next_at',0) WHERE key=?1 AND json_extract(value,'$.phase')='queued'",params![journal_key])?;
                settle_admission(&conn, owner, &[row.id])?;
                drop(conn);
                self.group_send_tokens.retry_ready.notify_one();
                Ok(self
                    .message_repo
                    .get(&row.id)?
                    .or_else(|| Some(row.clone())))
            }
            Some("submitted" | "accepted") => Err(MessageError::InvalidContent(
                "Channel delivery remains unconfirmed; refusing a duplicate post".into(),
            )),
            Some("terminal") => Err(MessageError::InvalidContent(
                "Channel send was refused; automatic recovery stopped".into(),
            )),
            None => Ok(None),
            Some(_) => Err(MessageError::InvalidContent(
                "message cannot be retried".into(),
            )),
        }
    }

    async fn replay_channel_request(
        &self,
        entry: &Entry,
        prepared: &Prepared,
    ) -> Result<Message, MessageError> {
        // Stop comfortably before server dedupe retention (7d). Never manufacture a fresh request after expiry.
        if !replayable(prepared) {
            return Err(MessageError::InvalidContent(
                "Queued channel request expired".into(),
            ));
        }
        let owner = self.current_user_id()?;
        let row = &entry.row;
        if self.channel_send_requires_encryption(&row.conversation_id)?
            != prepared.distribution.is_some()
        {
            return Err(MessageError::InvalidContent(
                "prepared post contradicts the pinned channel type".into(),
            ));
        }
        let private = prepared.distribution.is_some();
        if !private {
            let members = tokio::time::timeout(
                std::time::Duration::from_secs(30),
                self.channel_client()
                    .get_all_channel_members(&row.conversation_id.to_string()),
            )
            .await
            .unwrap_or(Err(NetworkError::Timeout))?;
            if !members
                .iter()
                .any(|member| member.user_id == owner.to_string())
            {
                return Err(MessageError::NotAuthor);
            }
        }
        if let Some(hash) = prepared.state_hash.as_ref() {
            self.sync_channel_state_if_behind(&row.conversation_id);
            let verified = self.group_gate().for_distribution(&row.conversation_id)?;
            if !self.group_gate().admits(&row.conversation_id, &owner) {
                return Err(MessageError::NotAuthor);
            }
            if verified.state_hash.as_slice() != hash.as_slice() {
                return Err(MessageError::ChannelSendEpochChanged);
            }
        }
        let request = SendMessageRequest::decode(prepared.request.as_slice())
            .map_err(|_| invalid("Invalid retained channel request protobuf"))?;
        if request.client_request_id != row.id.to_string()
            || request.channel_id != row.conversation_id.to_string()
        {
            return Err(MessageError::InvalidContent(
                "Queued channel identity mismatch".into(),
            ));
        }
        crate::state::send_session::check_send_session()?;
        if row.sender_id != Some(self.current_user_id()?)
            || self.settings_repo.get::<u32>(keys::CURRENT_DEVICE_ID)? != Some(entry.device)
        {
            return Err(MessageError::NotLoggedIn);
        }
        let proto = tokio::time::timeout(std::time::Duration::from_secs(30), async {
            // Only a private channel goes out anonymously; an encrypted
            // public channel also carries a state hash but posts to the server.
            if private {
                let distribution = prepared.distribution.as_deref().ok_or_else(|| {
                    MessageError::InvalidContent(
                        "Private post is missing its original sender key".into(),
                    )
                })?;
                let distribution =
                    chatter_proto::content_v1::SenderKeyDistribution::decode(distribution)
                        .map_err(|_| invalid("Invalid retained sender key"))?;
                self.submit_group_request(&request, &distribution).await
            } else {
                crate::services::gateway::submission::mark_submission_started()?;
                mark_channel_deposit_started()?;
                Ok(self.message_client().send_prepared_message(request).await?)
            }
        })
        .await
        .unwrap_or(Err(MessageError::Network(NetworkError::Timeout)))?;
        retain_channel_response(&proto)?;
        self.materialize_channel_response(entry, prepared, &proto)
    }

    fn materialize_channel_response(
        &self,
        entry: &Entry,
        prepared: &Prepared,
        proto: &chatter_proto::chat_v1::Message,
    ) -> Result<Message, MessageError> {
        let row = &entry.row;
        let owner = row.sender_id.ok_or(MessageError::NotLoggedIn)?;
        let encrypted = prepared.state_hash.is_some();
        let mut sent = super::conversion::proto_to_outgoing_channel_message(
            proto,
            owner,
            ConversationType::Channel,
            row.sent_at,
            encrypted,
        )?;
        if sent.conversation_id != row.conversation_id {
            return Err(MessageError::InvalidContent(
                "Channel response identity mismatch".into(),
            ));
        }
        sent.content = row.content.clone();
        // Caller stores this only after removing the parked dedupe identity.

        Ok(sent)
    }

    async fn attempt_channel_entry(
        &self,
        journal_key: &str,
        generation: &str,
        entry: &Entry,
        first_attempt: bool,
    ) -> Result<Message, MessageError> {
        let row = &entry.row;
        let quote = entry.quote.as_ref().map(|q| QuoteIntent {
            target_author_id: q.author,
            target_timestamp: q.timestamp,
            target_preview: q.preview.clone(),
        });
        let deposit = Deposit {
            id: row.id,
            db: self.database.clone(),
            key: journal_key.into(),
            generation: generation.into(),
        };
        let result = CHANNEL_DEPOSIT
            .scope(deposit, async {
                crate::state::send_session::check_send_session()?;
                if row.sender_id != Some(self.current_user_id()?) {
                    return Err(MessageError::NotLoggedIn);
                }
                let accepted: Option<(String,String)> = self.database.read_connection()?.query_row(
                    "SELECT json_extract(value,'$.response'),json_extract(value,'$.prepared') FROM settings WHERE key=?1 AND json_extract(value,'$.response') IS NOT NULL",
                    params![journal_key],|r|Ok((r.get(0)?,r.get(1)?))).optional()?;
                if let Some((response,prepared)) = accepted {
                    let bytes: Vec<u8> = serde_json::from_str(&response).map_err(|_|invalid("Invalid accepted response"))?;
                    let proto = chatter_proto::chat_v1::Message::decode(bytes.as_slice()).map_err(|_|invalid("Invalid accepted response protobuf"))?;
                    let prepared: Prepared = serde_json::from_str(&prepared).map_err(|_|invalid("Invalid accepted request"))?;
                    return self.materialize_channel_response(entry,&prepared,&proto);
                }
                let stored = self
                    .message_repo
                    .get(&row.id)?
                    .ok_or(MessageError::MessageNotFound(row.id))?;
                if stored.is_deleted {
                    return Err(MessageError::MessageNotFound(row.id));
                }
                if self.settings_repo.get::<u32>(keys::CURRENT_DEVICE_ID)? != Some(entry.device) {
                    return Err(MessageError::InvalidContent("Sending device changed".into()));
                }
                tokio::time::timeout(std::time::Duration::from_secs(30), async {
                    for attempt in 0..=MAX_EPOCH_REPREPARATIONS {
                        let prepared: Option<String> = self.database.read_connection()?.query_row(
                            "SELECT json_extract(value,'$.prepared') FROM settings WHERE key=?1 AND json_extract(value,'$.generation')=?2",
                            params![journal_key,generation], |r|r.get(0),
                        ).optional()?.flatten();
                        let result = if let Some(raw) = prepared {
                            let prepared: Prepared = serde_json::from_str(&raw)
                                .map_err(|_| invalid("Invalid prepared channel request"))?;
                            self.replay_channel_request(entry, &prepared).await
                        } else {
                            self.send_message(
                                &mut self.message_client(),
                                &mut self.auth_client(),
                                &mut self.channel_client(),
                                None,
                                &row.conversation_id,
                                row.as_text().unwrap_or(""),
                                vec![],
                                vec![],
                                row.thread_id.as_ref(),
                                row.mentioned_integrations.clone(),
                                row.targets_ai_bot,
                                quote.as_ref(),
                                row.sent_at,
                            ).await
                        };
                        if !matches!(&result, Err(MessageError::ChannelSendEpochChanged)) {
                            return result;
                        }
                        if !discard_unsubmitted_preparation(&self.database, journal_key, generation)?
                            || attempt == MAX_EPOCH_REPREPARATIONS
                        {
                            return result;
                        }
                    }
                    unreachable!("bounded retries return on the last attempt")
                }).await.unwrap_or(Err(MessageError::Network(NetworkError::Timeout)))
            })
            .await;
        match result {
            Ok(mut sent) => {
                crate::state::send_session::check_send_session()?;
                {
                    let mut conn = self.database.connection()?;
                    let tx = conn.transaction()?;
                    let deleted: bool = tx.query_row("SELECT EXISTS(SELECT 1 FROM deleted_messages WHERE id IN (?1,?2)) OR EXISTS(SELECT 1 FROM messages WHERE id IN (?1,?2) AND is_deleted=1)",params![row.id.to_string(),sent.id.to_string()],|r|r.get(0))?;
                    if deleted {
                        // Deleted while the post was accepted: suppress both
                        // ids so catch-up cannot restore it and retire the
                        // journal (`retire_deleted`). Only this generation may
                        // do so: a stale future finishing after the confirm
                        // (journal gone, parked id tombstoned by it) must not
                        // touch the server copy.
                        let owned: bool = tx.query_row("SELECT EXISTS(SELECT 1 FROM settings WHERE key=?1 AND json_extract(value,'$.generation')=?2)",params![journal_key,generation],|r|r.get(0))?;
                        if owned {
                            settle_admission(
                                &tx,
                                row.sender_id.ok_or(MessageError::NotLoggedIn)?,
                                &[row.id, sent.id],
                            )?;
                            for id in [row.id, sent.id] {
                                tx.execute(
                                    "INSERT OR IGNORE INTO deleted_messages(id) VALUES (?1)",
                                    params![id.to_string()],
                                )?;
                                tx.execute(
                                    "DELETE FROM messages WHERE id=?1",
                                    params![id.to_string()],
                                )?;
                            }
                            retire_deleted(&tx, journal_key)?;
                        }
                        tx.commit()?;
                        return Err(MessageError::MessageNotFound(row.id));
                    }
                    if sent.id != row.id {
                        // Preserve receipt evidence across the placeholder swap;
                        // its FK otherwise cascades when the parked row is removed.
                        tx.execute("UPDATE message_receipt_targets SET message_id=NULL WHERE message_id=?1",params![row.id.to_string()])?;
                        tx.execute(
                            "DELETE FROM messages WHERE id=?1",
                            params![row.id.to_string()],
                        )?;
                    }
                    tx.commit()?;
                }
                crate::storage::repositories::message_receipt_repo::MessageReceiptRepository::new(
                    self.database.clone(),
                )
                .bind_send_timestamp(
                    row.conversation_id,
                    ConversationType::Channel,
                    row.sender_id.ok_or(MessageError::NotLoggedIn)?,
                    row.sent_at,
                    sent.sent_at,
                )?;
                self.message_repo.insert_or_ignore(&sent)?;
                let prepared: Option<String> = self
                    .database
                    .read_connection()?
                    .query_row(
                        "SELECT json_extract(value,'$.prepared') FROM settings WHERE key=?1",
                        params![journal_key],
                        |r| r.get(0),
                    )
                    .optional()?
                    .flatten();
                let mut private = self.is_private_channel(&row.conversation_id);
                if let Some(raw) = prepared {
                    let prepared: Prepared = serde_json::from_str(&raw)
                        .map_err(|_| invalid("Invalid accepted channel request"))?;
                    private |= prepared.distribution.is_some();
                    let request = SendMessageRequest::decode(prepared.request.as_slice())
                        .map_err(|_| invalid("Invalid accepted channel request protobuf"))?;
                    if let Some(ttl) = request
                        .ephemeral_ttl
                        .as_ref()
                        .and_then(|ttl| u32::try_from(ttl.seconds).ok())
                        .filter(|ttl| *ttl > 0)
                    {
                        let _ = self.ephemeral_service.track_armed(sent.id, ttl);
                    }
                }
                if let Some(quote) = quote.as_ref() {
                    sent = self
                        .persist_outgoing_reply_context(sent, quote)
                        .map_err(|(_, e)| e)?;
                }
                // Confirm the exact generation, settle this send's own admission
                // claims, mark the canonical row sent and remove the parked
                // bubble atomically. The journal (ciphertext, response) is
                // dropped. A
                // crash cannot strand admission after recovery succeeded, and
                // a lost generation leaves everything to its new owner.
                {
                    let mut conn = self.database.connection()?;
                    let tx = conn.transaction()?;
                    let changed = tx.execute("DELETE FROM settings WHERE key=?1 AND json_extract(value,'$.generation')=?2",params![journal_key,generation])?;
                    if changed != 0 {
                        settle_admission(
                            &tx,
                            row.sender_id.ok_or(MessageError::NotLoggedIn)?,
                            &[row.id, sent.id],
                        )?;
                        tx.execute("UPDATE messages SET delivery_status='sent',failure_reason=NULL WHERE id=?1 AND delivery_status NOT IN ('delivered','read')",params![sent.id.to_string()])?;
                        if sent.id != row.id {
                            tx.execute(
                                "INSERT OR IGNORE INTO deleted_messages(id) VALUES (?1)",
                                params![row.id.to_string()],
                            )?;
                            tx.execute(
                                "DELETE FROM messages WHERE id=?1",
                                params![row.id.to_string()],
                            )?;
                        }
                    }
                    tx.commit()?;
                }
                if let Some(stored) = self.message_repo.get(&sent.id)? {
                    sent.delivery_status = stored.delivery_status;
                }
                if !private {
                    let mut auth = self.auth_client();
                    self.sync_channel_receipt_targets(row.conversation_id, sent.sent_at, &mut auth)
                        .await;
                }
                Ok(sent)
            }
            Err(error) => {
                let request_not_sent = matches!(
                    &error,
                    MessageError::Network(crate::error::NetworkError::RequestNotSent(_))
                );
                // A later preconnect miss does not undo an earlier ambiguous
                // deposit. Keep replaying its exact request in that case.
                let identity_wait = peer_identity_wait_reason(&error);
                let endorsements_pending =
                    matches!(error, MessageError::PrivateChannelEndorsementsPending);
                let transient = identity_wait.is_some()
                    || endorsements_pending
                    || matches!(error, MessageError::ChannelSendEpochChanged)
                    || crate::state::send_session::check_send_session().is_err()
                    || if request_not_sent {
                        !first_attempt
                    } else {
                        matches!(&error, MessageError::Network(e) if e.is_retryable() || e.is_transport_error())
                    };
                let credential_wait = matches!(
                    error,
                    MessageError::Network(NetworkError::AnonymousCredentialsUnavailable)
                );
                let credential_retry_at = credential_wait
                    .then(|| now() + crate::app::core_services::jittered_delay().as_secs() as i64);
                // Retry Shield posts on a jittered schedule measured from
                // their failed attempt. Neither a KT verdict nor an unrelated
                // wake is allowed to pull this due time forward.
                let private_key_retry_at = (identity_wait.is_some()
                    && self.is_private_channel(&row.conversation_id)
                    && self.shield_mode.load(std::sync::atomic::Ordering::Acquire))
                .then(|| now() + crate::app::core_services::jittered_delay().as_secs() as i64);
                let changed = record_channel_attempt_failure(
                    &self.database,
                    journal_key,
                    generation,
                    transient,
                    credential_retry_at,
                    private_key_retry_at,
                )?;
                if changed == 0 {
                    return self
                        .message_repo
                        .get(&row.id)?
                        .ok_or(MessageError::MessageNotFound(row.id));
                }
                let phase: String = self.database.read_connection()?.query_row(
                    "SELECT json_extract(value,'$.phase') FROM settings WHERE key=?1",
                    params![journal_key],
                    |r| r.get(0),
                )?;
                let (status, reason) = match phase.as_str() {
                    "queued" if endorsements_pending => {
                        ("sending", Some(super::core::WAITING_FOR_ENDORSEMENTS))
                    }
                    "queued" if credential_wait => (
                        "sending",
                        Some(super::core::WAITING_FOR_ANONYMOUS_CREDENTIALS),
                    ),
                    "queued" => ("sending", identity_wait.or(Some("Waiting for connection"))),
                    "submitted" => ("sending", Some("Delivery unconfirmed")),
                    _ => ("failed", error.permanent_send_failure_reason()),
                };
                if phase == "terminal" {
                    let mut conn = self.database.connection()?;
                    let tx = conn.transaction()?;
                    settle_admission(
                        &tx,
                        row.sender_id.ok_or(MessageError::NotLoggedIn)?,
                        &[row.id],
                    )?;
                    // Nothing ever reached the server: keep only the marker
                    // that refuses a fresh post on manual retry. A terminal
                    // journal holding a request or response may have been
                    // deposited, so it stays for a later deletion.
                    tx.execute("UPDATE settings SET value=json_object('phase','terminal','row_id',json_extract(value,'$.entry.row.id')) WHERE key=?1 AND json_extract(value,'$.phase')='terminal' AND json_extract(value,'$.prepared') IS NULL AND json_extract(value,'$.response') IS NULL",params![journal_key])?;
                    tx.commit()?;
                }
                tracing::warn!(%error, message_id=%row.id, %phase, "Channel send retained");
                if phase == "queued" {
                    self.group_send_tokens.retry_ready.notify_one();
                }
                let result = self.finish_retry_row(&row.id, status, reason);
                // A refresh may have completed while this journal was leased.
                // Recheck after requeueing so either side can schedule its retry.
                if endorsements_pending
                    && let Some(owner) = row.sender_id
                    && self.has_private_channel_endorsements(&row.conversation_id)
                    && let Err(error) = self.wake_private_channel_sends(owner, row.conversation_id)
                {
                    tracing::warn!(channel = %row.conversation_id, %error, "Could not wake private-channel sends");
                }
                result
            }
        }
    }
}

impl MessageService {
    /// The user deleted this bubble for everyone and the canonical id is
    /// known, from the stored response (`retire_deleted`) or from the exact
    /// request key of the deposit (`settle_cancelled_deposit`). Remove the
    /// server copy as its authenticated author; no plaintext entry is needed.
    /// The journal is dropped only after the server confirms the copy is
    /// gone. Anything else keeps it retained.
    async fn finish_channel_deletion(
        &self,
        journal_key: &str,
        generation: &str,
        owner: UserId,
        target: &Target,
    ) -> Result<(), MessageError> {
        let held: Option<String> = self.database.read_connection()?.query_row(
            "SELECT json_extract(value,'$.server_id') FROM settings WHERE key=?1 AND json_extract(value,'$.generation')=?2 AND json_extract(value,'$.phase')='deleting' AND json_extract(value,'$.remote_delete') AND json_extract(value,'$.server_id') IS NOT NULL",
            params![journal_key, generation], |r| r.get(0)).optional()?;
        let retain = || -> Result<(), MessageError> {
            self.database.connection()?.execute(&format!("UPDATE settings SET value={RETAIN} WHERE key=?1 AND json_extract(value,'$.generation')=?3"),params![journal_key,now(),generation])?;
            Ok(())
        };
        let Some(server_id) = held else {
            // No explicit intent or no canonical id: never replay to learn one.
            return retain();
        };
        let server_id: MessageId = server_id
            .parse()
            .map_err(|_| invalid("Invalid accepted message id"))?;
        {
            let mut conn = self.database.connection()?;
            let tx = conn.transaction()?;
            tx.execute(
                "INSERT OR IGNORE INTO deleted_messages(id) VALUES (?1)",
                params![server_id.to_string()],
            )?;
            tx.execute(
                "DELETE FROM messages WHERE id=?1",
                params![server_id.to_string()],
            )?;
            tx.commit()?;
        }
        crate::state::send_session::check_send_session()?;
        if owner != self.current_user_id()?
            || self.settings_repo.get::<u32>(keys::CURRENT_DEVICE_ID)? != Some(target.device)
        {
            tracing::warn!(message_id=%server_id, "Channel delete-for-everyone sender changed; deletion retained");
            return retain();
        }
        use crate::domain::ChannelType;
        let remote = match self.channel_repo.routing_type(&target.channel)? {
            Some(ChannelType::Private) => Ok(()),
            Some(ChannelType::Public) => tokio::time::timeout(
                std::time::Duration::from_secs(30),
                self.message_client()
                    .delete_message(&server_id.to_string(), &target.channel.to_string()),
            )
            .await
            .unwrap_or(Err(NetworkError::Timeout)),
            // Leave the delete in the journal until routing is verified.
            _ => return Err(NetworkError::Unavailable.into()),
        };
        match remote {
            Ok(()) | Err(NetworkError::NotFound(_)) => {
                self.database.connection()?.execute(
                    "DELETE FROM settings WHERE key=?1 AND json_extract(value,'$.generation')=?2",
                    params![journal_key, generation],
                )?;
                Ok(())
            }
            // An expired session or a cancelled call is not a refusal.
            Err(e)
                if e.is_retryable()
                    || e.is_transport_error()
                    || matches!(e, NetworkError::Unauthenticated | NetworkError::Unknown(_)) =>
            {
                Err(e.into())
            }
            Err(e) => {
                tracing::warn!(error=%e, message_id=%server_id, "Server refused deleting a channel post; deletion retained");
                retain()
            }
        }
    }

    async fn delete_channel_entry(
        &self,
        journal_key: &str,
        generation: &str,
        owner: UserId,
        target: &Target,
    ) {
        if let Err(error) = self
            .finish_channel_deletion(journal_key, generation, owner, target)
            .await
        {
            tracing::warn!(%error, journal = journal_key, "Channel deletion retained");
            if let Ok(conn) = self.database.connection() {
                let _ = conn.execute("UPDATE settings SET value=json_set(value,'$.attempts',MIN(json_extract(value,'$.attempts')+1,6),'$.next_at',?3+MIN(300,5*(1 << MIN(json_extract(value,'$.attempts'),6)))) WHERE key=?1 AND json_extract(value,'$.generation')=?2",params![journal_key,generation,now()]);
            }
        }
    }
}

/// Read-only pre-check before taking the SQLCipher writer lock in
/// [`spawn_channel_send_recovery`]. Returns `(needs_writer, next_live_due_at)`
/// using the `settings` PRIMARY KEY range `[start, end)`.
fn read_channel_recovery_schedule(
    db: &Database,
    owner: UserId,
    reconnected: bool,
    key_updated: bool,
) -> Result<(bool, Option<i64>), StorageError> {
    let (start, end) = owner_prefix_bounds(owner);
    let conn = db.read_connection()?;
    let any: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM settings WHERE key >= ?1 AND key < ?2)",
        params![start, end],
        |r| r.get(0),
    )?;
    if !any {
        return Ok((false, None));
    }
    let current = now();
    let needs_writer: bool = conn.query_row(
        &format!(
            "SELECT
                EXISTS(SELECT 1 FROM settings WHERE key >= ?1 AND key < ?4 AND json_extract(value,'$.phase') IN {LIVE} AND json_extract(value,'$.next_at')<=?2 AND {RETRY_DEADLINES_MET})
                OR (?5 AND EXISTS(SELECT 1 FROM settings WHERE key >= ?1 AND key < ?4 AND json_extract(value,'$.phase')='queued'))
                OR EXISTS(SELECT 1 FROM settings WHERE key >= ?1 AND key < ?4 AND json_extract(value,'$.phase')='terminal' AND (EXISTS(SELECT 1 FROM deleted_messages WHERE id=COALESCE(json_extract(settings.value,'$.row_id'),json_extract(settings.value,'$.entry.row.id'))) OR EXISTS(SELECT 1 FROM messages WHERE id=COALESCE(json_extract(settings.value,'$.row_id'),json_extract(settings.value,'$.entry.row.id')) AND is_deleted=1)))
                OR EXISTS(SELECT 1 FROM settings WHERE key >= ?1 AND key < ?4 AND json_extract(value,'$.phase')='unresolved' AND json_extract(value,'$.prepared.request') IS NOT NULL AND (json_extract(value,'$.server_id') IS NOT NULL OR json_extract(value,'$.prepared.at')<?6))"
        ),
        params![
            start,
            current,
            !key_updated,
            end,
            reconnected || key_updated,
            current - REQUEST_WINDOW
        ],
        |r| r.get(0),
    )?;
    let next_due: Option<i64> = conn.query_row(
        &format!(
            "SELECT MIN(json_extract(value,'$.next_at')) FROM settings
             WHERE key >= ?1 AND key < ?2 AND json_extract(value,'$.phase') IN {LIVE}"
        ),
        params![start, end],
        |r| r.get(0),
    )?;
    Ok((needs_writer, next_due))
}

fn next_channel_recovery_wait(db: &Database, owner: UserId) -> std::time::Duration {
    let (start, end) = owner_prefix_bounds(owner);
    let next_due: Option<i64> = db
        .read_connection()
        .ok()
        .and_then(|conn| {
            conn.query_row(
                &format!(
                    "SELECT MIN(json_extract(value,'$.next_at')) FROM settings
                     WHERE key >= ?1 AND key < ?2 AND json_extract(value,'$.phase') IN {LIVE}"
                ),
                params![start, end],
                |r| r.get(0),
            )
            .ok()
        })
        .flatten();
    match next_due {
        Some(due_at) => {
            let secs = (due_at - now()).clamp(1, IDLE_POLL_SECS as i64) as u64;
            std::time::Duration::from_secs(secs)
        }
        None => std::time::Duration::from_secs(IDLE_POLL_SECS),
    }
}

/// One bounded, session-scoped worker. Leases survive restart; a new generation
/// fences a suspended old future at the actual deposit boundary.
pub(crate) fn spawn_channel_send_recovery<C: super::SendRecoveryClient>(
    client: &Arc<C>,
) -> tokio::task::JoinHandle<()> {
    let weak = Arc::downgrade(client);
    let mut connectivity = client.offline_state().subscribe();
    let mut keys = client.event_bus().subscribe_domain();
    let endorsements = client.messages().group_send_tokens.clone();
    tokio::spawn(async move {
        let mut streams = crate::network::connection::subscribe_streams_active();
        let mut previous_session = None;
        let mut next_wait = std::time::Duration::ZERO;
        loop {
            let (key_updated, connectivity_reconnected) = if next_wait.is_zero() {
                (false, false)
            } else {
                let active = *streams.borrow();
                tokio::select! {
                    _ = tokio::time::sleep(next_wait), if active => (false, false),
                    _ = endorsements.retry_ready.notified() => (false, false),
                    res = connectivity.recv() => (
                        false,
                        match res {
                            Ok(state) => state.is_online,
                            Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => true,
                            Err(_) => false,
                        },
                    ),
                    _ = super::core::wait_for_key_verification(&mut keys) => (true, false),
                    res = streams.changed() => {
                        if res.is_err() {
                            break;
                        }
                        (false, false)
                    }
                }
            };
            next_wait = std::time::Duration::from_secs(IDLE_POLL_SECS);
            let Some(client) = weak.upgrade() else {
                break;
            };
            let state = client.auth_state().get();
            let Some(owner) = state
                .current_user_id
                .filter(|_| client.offline_state().connection_state().is_connected())
            else {
                continue;
            };
            let mut reconnected = connectivity_reconnected;
            loop {
                match connectivity.try_recv() {
                    Ok(state) => reconnected |= state.is_online,
                    Err(tokio::sync::broadcast::error::TryRecvError::Lagged(_)) => {
                        reconnected = true
                    }
                    Err(_) => break,
                }
            }
            reconnected |= previous_session != Some((owner, state.session_revision));
            previous_session = Some((owner, state.session_revision));
            let messages = client.messages();
            let session = crate::state::send_session::SendSession::capture(client.auth_state());
            if let Err(error) = messages.adopt_proven_unsent_channels(owner) {
                tracing::warn!(%error,"Legacy predeposit channel recovery awaits storage");
            }
            let (needs_writer, scheduled_due) = match read_channel_recovery_schedule(
                &messages.database,
                owner,
                reconnected,
                key_updated,
            ) {
                Ok(schedule) => schedule,
                Err(error) => {
                    tracing::warn!(%error,"Channel recovery journal unavailable");
                    continue;
                }
            };
            if !needs_writer {
                if let Some(due_at) = scheduled_due {
                    next_wait = std::time::Duration::from_secs(
                        (due_at - now()).clamp(1, IDLE_POLL_SECS as i64) as u64,
                    );
                }
                continue;
            }
            let due = (|| -> Result<Vec<(String, String, Due)>, StorageError> {
                let mut conn = messages.database.connection()?;
                let tx = conn.transaction()?;
                let (start, end) = owner_prefix_bounds(owner);
                // A deleted refusal that never reached the server is forgotten;
                // one holding a request or response is retired.
                tx.execute("DELETE FROM settings WHERE key >= ?1 AND key < ?2 AND json_extract(value,'$.phase')='terminal' AND json_extract(value,'$.prepared') IS NULL AND json_extract(value,'$.response') IS NULL AND (EXISTS(SELECT 1 FROM deleted_messages WHERE id=COALESCE(json_extract(settings.value,'$.row_id'),json_extract(settings.value,'$.entry.row.id'))) OR EXISTS(SELECT 1 FROM messages WHERE id=COALESCE(json_extract(settings.value,'$.row_id'),json_extract(settings.value,'$.entry.row.id')) AND is_deleted=1))",params![start,end])?;
                let refused: Vec<String> = {
                    let mut stmt = tx.prepare("SELECT key FROM settings WHERE key >= ?1 AND key < ?2 AND json_extract(value,'$.phase')='terminal' AND (json_extract(value,'$.prepared') IS NOT NULL OR json_extract(value,'$.response') IS NOT NULL) AND (EXISTS(SELECT 1 FROM deleted_messages WHERE id=json_extract(settings.value,'$.entry.row.id')) OR EXISTS(SELECT 1 FROM messages WHERE id=json_extract(settings.value,'$.entry.row.id') AND is_deleted=1))")?;
                    let mapped = stmt.query_map(params![start, end], |r| r.get(0))?;
                    mapped.collect::<Result<_, _>>()?
                };
                for key in refused {
                    retire_deleted(&tx, &key)?;
                }
                // Bound retained metadata: request bytes are kept only while
                // they could still resolve an unknown canonical id.
                tx.execute("UPDATE settings SET value=json_remove(value,'$.prepared.request','$.prepared.state_hash','$.prepared.distribution','$.response') WHERE key >= ?1 AND key < ?2 AND json_extract(value,'$.phase')='unresolved' AND json_extract(value,'$.prepared.request') IS NOT NULL AND (json_extract(value,'$.server_id') IS NOT NULL OR json_extract(value,'$.prepared.at')<?3)",params![start,end,now()-REQUEST_WINDOW])?;
                if reconnected || key_updated {
                    if messages
                        .shield_mode
                        .load(std::sync::atomic::Ordering::Acquire)
                    {
                        // An already parked private post may predate the
                        // independent retry schedule. Give it a deadline once.
                        tx.execute("UPDATE settings SET value=json_set(value,'$.private_key_retry_at',?3+300+ABS(RANDOM()%601))
                            WHERE key >= ?1 AND key < ?2 AND json_extract(value,'$.phase')='queued'
                            AND json_extract(value,'$.private_key_retry_at') IS NULL
                            AND json_extract(value,'$.prepared.distribution') IS NOT NULL
                            AND EXISTS(SELECT 1 FROM messages m WHERE m.id=json_extract(settings.value,'$.entry.row.id')
                                       AND m.failure_reason IN (?4,?5))",
                            params![start, end, now(), super::core::VERIFYING_KEY, super::core::IDENTITY_CHANGED])?;
                    }
                    tx.execute("UPDATE settings SET value=json_set(value,'$.next_at',0)
                        WHERE key >= ?1 AND key < ?2 AND json_extract(value,'$.phase')='queued'
                        AND (?3 OR EXISTS(SELECT 1 FROM messages m WHERE m.id=json_extract(settings.value,'$.entry.row.id')
                        AND m.failure_reason IN (?4,?5)))",
                        params![start, end, reconnected, super::core::VERIFYING_KEY, super::core::IDENTITY_CHANGED])?;
                }
                let rows: Vec<(String, Option<String>, String, Option<String>, Option<u32>)> = {
                    let mut stmt = tx.prepare(&format!("SELECT key,json_extract(value,'$.entry'),json_extract(value,'$.phase'),COALESCE(json_extract(value,'$.channel_id'),json_extract(value,'$.entry.row.conversation_id')),COALESCE(json_extract(value,'$.device'),json_extract(value,'$.entry.device')) FROM settings WHERE key >= ?1 AND key < ?4 AND json_extract(value,'$.phase') IN {LIVE} AND json_extract(value,'$.next_at')<=?2 AND {RETRY_DEADLINES_MET} ORDER BY json_extract(value,'$.next_at'),key LIMIT 4"))?;
                    let mapped = stmt.query_map(params![start, now(), !key_updated, end], |r| {
                        Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
                    })?;
                    mapped.collect::<Result<_, _>>()?
                };
                let mut due = Vec::new();
                for (key, raw, phase, channel, device) in rows {
                    if phase == "deleting" {
                        // Needs no entry: a send whose id was learned only
                        // from its request key (`settle_cancelled_deposit`)
                        // was retained without one. The journal is this
                        // owner's by its key.
                        let Some((channel, device)) = channel
                            .and_then(|channel| channel.parse::<ChannelId>().ok())
                            .zip(device)
                        else {
                            tx.execute(
                                &format!("UPDATE settings SET value={RETAIN} WHERE key=?1"),
                                params![key, now()],
                            )?;
                            continue;
                        };
                        let generation = uuid::Uuid::new_v4().to_string();
                        tx.execute("UPDATE settings SET value=json_set(value,'$.generation',?2,'$.next_at',?3) WHERE key=?1",params![key,generation,now()+LEASE_SECONDS])?;
                        due.push((key, generation, Due::Delete(Target { channel, device })));
                        continue;
                    }
                    let entry: Entry = match serde_json::from_str(
                        raw.as_deref().unwrap_or_default(),
                    ) {
                        Ok(entry) => entry,
                        Err(_) => {
                            tx.execute("UPDATE settings SET value=json_set(value,'$.phase','terminal') WHERE key=?1",params![key])?;
                            tracing::warn!("Malformed channel intent retained without submission");
                            continue;
                        }
                    };
                    if entry.row.sender_id != Some(owner)
                        || entry.row.conversation_type != ConversationType::Channel
                    {
                        tx.execute("UPDATE settings SET value=json_set(value,'$.phase','terminal') WHERE key=?1",params![key])?;
                        continue;
                    }
                    let mut deleting = false;
                    let deleted: bool = tx.query_row("SELECT EXISTS(SELECT 1 FROM deleted_messages WHERE id=?1) OR EXISTS(SELECT 1 FROM messages WHERE id=?1 AND is_deleted=1)",params![entry.row.id.to_string()],|r|r.get(0))?;
                    if deleted {
                        settle_admission(&tx, owner, &[entry.row.id])?;
                        deleting = retire_deleted(&tx, &key)?;
                        if !deleting {
                            continue;
                        }
                    }
                    let generation = uuid::Uuid::new_v4().to_string();
                    tx.execute("UPDATE settings SET value=json_set(value,'$.phase',?4,'$.generation',?2,'$.next_at',?3) WHERE key=?1",params![key,generation,now()+LEASE_SECONDS,if deleting {"deleting"} else {"preparing"}])?;
                    let job = if deleting {
                        Due::Delete(Target {
                            channel: entry.row.conversation_id,
                            device: entry.device,
                        })
                    } else {
                        Due::Send(entry)
                    };
                    due.push((key, generation, job));
                }
                tx.commit()?;
                Ok(due)
            })();
            let due = match due {
                Ok(due) => due,
                Err(error) => {
                    tracing::warn!(%error,"Channel recovery journal unavailable");
                    continue;
                }
            };
            for (key, generation, job) in due {
                let current = client.auth_state().get();
                if current.current_user_id != Some(owner)
                    || current.session_revision != state.session_revision
                    || !client.offline_state().connection_state().is_connected()
                {
                    break;
                }
                let entry = match job {
                    Due::Send(entry) => entry,
                    Due::Delete(target) => {
                        crate::state::send_session::SEND_SESSION
                            .scope(
                                session.clone(),
                                messages.delete_channel_entry(&key, &generation, owner, &target),
                            )
                            .await;
                        continue;
                    }
                };
                let result = crate::state::send_session::SEND_SESSION
                    .scope(session.clone(), async {
                        messages.message_repo.insert_or_ignore(&entry.row)?;
                        messages
                            .attempt_channel_entry(&key, &generation, &entry, false)
                            .await
                    })
                    .await;
                let current = client.auth_state().get();
                if current.current_user_id != Some(owner)
                    || current.session_revision != state.session_revision
                {
                    break;
                }
                match result {
                    Ok(sent) => {
                        if sent.id != entry.row.id {
                            client.event_bus().emit_domain(
                                crate::events::DomainEvent::MessageDeleted {
                                    message_id: entry.row.id,
                                    author_id: owner,
                                    channel_id: Some(entry.row.conversation_id),
                                    target_sent_timestamp: entry.row.sent_at,
                                },
                            );
                        }
                        client.event_bus().emit_domain(
                            crate::events::DomainEvent::MessageReceived { message: sent },
                        );
                    }
                    Err(error) => tracing::warn!(%error,"Channel recovery remains retained"),
                }
            }
            next_wait = next_channel_recovery_wait(&messages.database, owner);
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stale_preparation_is_discarded_only_before_first_deposit() {
        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(Database::open(&dir.path().join("epoch-channel.db"), "fixture").unwrap());
        db.run_migrations().unwrap();
        let settings = crate::storage::SettingsRepository::new(db.clone());
        let key = key(UserId::new(), MessageId::new());
        let mut journal = serde_json::json!({
            "phase":"preparing", "generation":"lease", "entry":{"body":"original"},
            "prepared":{"request":[1,2,3]}, "submitted_once":0
        });
        settings.set(&key, &journal).unwrap();
        assert!(!discard_unsubmitted_preparation(&db, &key, "retired").unwrap());
        assert!(discard_unsubmitted_preparation(&db, &key, "lease").unwrap());
        let retained: serde_json::Value = settings.get(&key).unwrap().unwrap();
        assert_eq!(retained["entry"], journal["entry"]);
        assert!(retained.get("prepared").is_none());

        for started in [serde_json::json!(1), serde_json::Value::Null] {
            journal["submitted_once"] = started;
            settings.set(&key, &journal).unwrap();
            assert!(!discard_unsubmitted_preparation(&db, &key, "lease").unwrap());
            let retained: serde_json::Value = settings.get(&key).unwrap().unwrap();
            assert_eq!(retained["prepared"], journal["prepared"]);
        }
    }

    #[test]
    fn a_private_post_waiting_on_a_member_keeps_its_prepared_post_for_replay() {
        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(Database::open(&dir.path().join("kt-channel.db"), "fixture").unwrap());
        db.run_migrations().unwrap();
        let settings = crate::storage::SettingsRepository::new(db.clone());
        let key = key(UserId::new(), MessageId::new());
        let prepared = serde_json::json!({"request":[1,2,3],"distribution":[4,5],"at":now()});
        settings
            .set(
                &key,
                &serde_json::json!({
                    "phase":"submitted", "generation":"lease", "prepared":prepared, "attempts":0,
                }),
            )
            .unwrap();
        let peer_id = UserId::new().to_string();
        for (error, reason) in [
            (
                MessageError::RecipientKeyVerifying {
                    peer_id: peer_id.clone(),
                },
                "Verifying key",
            ),
            (
                MessageError::RecipientIdentityChanged {
                    peer_id: peer_id.clone(),
                },
                "Identity changed",
            ),
        ] {
            let wait = peer_identity_wait_reason(&error);
            assert_eq!(wait, Some(reason));
            let due_at = now() + 300;
            assert_eq!(
                record_channel_attempt_failure(
                    &db,
                    &key,
                    "lease",
                    wait.is_some(),
                    None,
                    Some(due_at)
                )
                .unwrap(),
                1
            );
            let retained: serde_json::Value = settings.get(&key).unwrap().unwrap();
            assert_eq!(retained["phase"], "queued");
            assert_eq!(retained["prepared"], prepared);
            assert_eq!(retained["private_key_retry_at"], retained["next_at"]);
            let conn = db.connection().unwrap();
            conn.execute(
                "UPDATE settings SET value=json_set(value,'$.next_at',0) WHERE key=?1",
                [&key],
            )
            .unwrap();
            let due = |at: i64, scheduled_tick: bool| {
                conn.query_row(
                &format!("SELECT EXISTS(SELECT 1 FROM settings WHERE key=?1 AND json_extract(value,'$.next_at')<=?2 AND {RETRY_DEADLINES_MET})"),
                params![key, at, scheduled_tick], |row| row.get::<_, bool>(0),
            ).unwrap()
            };
            assert!(!due(due_at - 1, true));
            assert!(
                !due(due_at, false),
                "a key verdict must not release the private post"
            );
            assert!(due(due_at, true));
        }
        assert_eq!(
            peer_identity_wait_reason(&MessageError::RecipientKeyUnverified { peer_id }),
            None
        );
    }

    #[test]
    fn cancelled_deposit_queued_under_old_receive_session_cannot_mutate_journal() {
        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(
            Database::open(&dir.path().join("fenced-journal.db"), "fixture-only").unwrap(),
        );
        db.run_migrations().unwrap();
        let owner = UserId::new();
        let channel = ChannelId::new();
        let request = MessageId::new();
        let settings =
            crate::storage::repositories::settings_repo::SettingsRepository::new(db.clone());
        settings
            .set_string(
                crate::storage::repositories::settings_repo::keys::CURRENT_USER_ID,
                &owner.to_string(),
            )
            .unwrap();
        settings
            .set(
                &key(owner, request),
                &serde_json::json!({"phase":"unresolved","channel_id":channel,"device":3}),
            )
            .unwrap();
        let state = crate::state::AuthState::new();
        state.set_logged_in(owner, 3, "fixture".into());
        let session = crate::state::receive_session::ReceiveSession::capture(&state).unwrap();
        let post = chatter_proto::chat_v1::Message {
            id: MessageId::new().to_string(),
            channel_id: channel.to_string(),
            author_id: owner.to_string(),
            author_device_id: 3,
            send_request_key: send_request_key(owner, 3, channel, &request.to_string()).to_vec(),
            ..Default::default()
        };
        let id = post.id.clone();
        let writer = db.connection().unwrap();
        let work_db = db.clone();
        let (started, waiting) = std::sync::mpsc::channel();
        let job = std::thread::spawn(move || {
            started.send(()).unwrap();
            settle_cancelled_deposit_admitted(&work_db, owner, channel, &post, Some(&session))
        });
        waiting.recv().unwrap();
        state.set_logged_in(owner, 3, "new revision".into());
        drop(writer);
        assert!(job.join().unwrap().is_err());
        let journal: serde_json::Value = settings.get(&key(owner, request)).unwrap().unwrap();
        assert!(journal.get("server_id").is_none());
        assert_eq!(journal["phase"], "unresolved");
        let tombstoned: bool = db
            .read_connection()
            .unwrap()
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM deleted_messages WHERE id=?1)",
                [id],
                |row| row.get(0),
            )
            .unwrap();
        assert!(!tombstoned);
    }

    /// Same key as the server's (`send_idempotency_test.go` known answer);
    /// the request id's case does not matter.
    #[test]
    fn send_request_key_matches_server() {
        let owner: UserId = "33333333-3333-4333-8333-333333333333".parse().unwrap();
        let channel: ChannelId = "11111111-1111-4111-8111-111111111111".parse().unwrap();
        let rid = "0b6c1a52-8d0e-4f43-9a51-2f6f2f0e9a10";
        let key = send_request_key(owner, 2, channel, rid);
        assert_eq!(
            hex::encode(key),
            "6f6e867173e113e37dd0dad9ad82717d0c3ec2dc0310893ed30d4aec8ed03da8"
        );
        assert_eq!(
            key,
            send_request_key(owner, 2, channel, &rid.to_uppercase())
        );
    }

    /// Only a post carrying exactly the request key of this account's
    /// retained, deleted send is recognised (and then tombstoned); its
    /// other posts in the channel, whatever their time, are untouched.
    #[test]
    fn deleted_uncertain_send_settles_only_its_exact_post() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(&dir.path().join("journal.db"), "test-only").unwrap();
        db.run_migrations().unwrap();
        let (me, other, channel) = (UserId::new(), UserId::new(), ChannelId::new());
        let request = MessageId::new();
        db.connection()
            .unwrap()
            .execute(
                "INSERT INTO settings(key,value,updated_at) VALUES(?1,?2,'now')",
                params![
                    key(me, request),
                    serde_json::json!({"phase":"unresolved","channel_id":channel,"device":3,"prepared":{"at":now()}}).to_string()
                ],
            )
            .unwrap();
        let post = |author: &str, device: u32, key: [u8; 32]| chatter_proto::chat_v1::Message {
            id: MessageId::new().to_string(),
            channel_id: channel.to_string(),
            author_id: author.into(),
            author_device_id: device,
            send_request_key: key.to_vec(),
            ..Default::default()
        };
        let settles = |p: &chatter_proto::chat_v1::Message| {
            settle_cancelled_deposit(&db, me, channel, p).unwrap()
        };
        let exact = send_request_key(me, 3, channel, &request.to_string());
        // Another send of ours in the same channel, at the same moment.
        assert!(!settles(&post(
            &me.to_string(),
            3,
            send_request_key(me, 3, channel, &MessageId::new().to_string())
        )));
        // The same request id under another device, account or channel.
        assert!(!settles(&post(
            &me.to_string(),
            3,
            send_request_key(me, 4, channel, &request.to_string())
        )));
        assert!(!settles(&post(
            &me.to_string(),
            3,
            send_request_key(other, 3, channel, &request.to_string())
        )));
        assert!(!settles(&post(
            &me.to_string(),
            3,
            send_request_key(me, 3, ChannelId::new(), &request.to_string())
        )));
        assert!(
            !settle_cancelled_deposit(&db, other, channel, &post(&other.to_string(), 3, exact))
                .unwrap()
        );
        // Every post is authored: one without an author is not ours.
        assert!(!settles(&post("", 3, exact)));
        // The exact key, but claimed by someone else's post.
        assert!(!settles(&post(&other.to_string(), 3, exact)));
        assert!(!settles(&post(&me.to_string(), 4, exact)));
        // The deposit itself: learned and tombstoned.
        let deposit = post(&me.to_string(), 3, exact);
        assert!(settles(&deposit));
        let tombstoned: bool = db
            .read_connection()
            .unwrap()
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM deleted_messages WHERE id=?1)",
                params![deposit.id],
                |r| r.get(0),
            )
            .unwrap();
        assert!(tombstoned);
        // Settled once: the journal now knows its id and matches nothing more.
        assert!(!settles(&post(&me.to_string(), 3, exact)));
    }

    /// A learned id leads to remote deletion only for a journal carrying the
    /// explicit delete-for-everyone intent; a delete-for-me stays local.
    #[test]
    fn only_explicit_intent_deletes_remotely_once_id_is_learned() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(&dir.path().join("journal.db"), "test-only").unwrap();
        db.run_migrations().unwrap();
        let (me, channel) = (UserId::new(), ChannelId::new());
        let (local, remote) = (MessageId::new(), MessageId::new());
        for (request, intent) in [(local, false), (remote, true)] {
            let mut value = serde_json::json!({"phase":"unresolved","channel_id":channel,"device":5,"prepared":{"at":now()}});
            if intent {
                value["remote_delete"] = serde_json::json!(true);
            }
            db.connection()
                .unwrap()
                .execute(
                    "INSERT INTO settings(key,value,updated_at) VALUES(?1,?2,'now')",
                    params![key(me, request), value.to_string()],
                )
                .unwrap();
        }
        let post = |request: MessageId| chatter_proto::chat_v1::Message {
            id: MessageId::new().to_string(),
            channel_id: channel.to_string(),
            author_id: me.to_string(),
            send_request_key: send_request_key(me, 5, channel, &request.to_string()).to_vec(),
            ..Default::default()
        };
        assert!(settle_cancelled_deposit(&db, me, channel, &post(local)).unwrap());
        assert!(settle_cancelled_deposit(&db, me, channel, &post(remote)).unwrap());
        let phase = |request: MessageId| -> String {
            db.read_connection()
                .unwrap()
                .query_row(
                    "SELECT json_extract(value,'$.phase') FROM settings WHERE key=?1",
                    params![key(me, request)],
                    |r| r.get(0),
                )
                .unwrap()
        };
        assert_eq!(phase(local), "unresolved");
        assert_eq!(phase(remote), "deleting");
    }

    #[test]
    fn settings_prefix_bounds_use_primary_key_and_idle_schedule_skips_writer() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(&dir.path().join("channel-idle.db"), "fixture").unwrap();
        db.run_migrations().unwrap();
        let owner = UserId::new();
        let (start, end) = owner_prefix_bounds(owner);

        // Verify range query seeks the `settings` PRIMARY KEY rather than full-scanning.
        let plan: String = db
            .read_connection()
            .unwrap()
            .query_row(
                "EXPLAIN QUERY PLAN SELECT key FROM settings WHERE key >= ?1 AND key < ?2",
                params![start, end],
                |r| r.get(3),
            )
            .unwrap();
        assert!(
            plan.contains("SEARCH settings USING"),
            "expected PRIMARY KEY range seek on settings, got: {plan}"
        );

        // Empty queue: read-only schedule reports no writer work and full 60s idle wait.
        let (needs_writer, next_due) =
            read_channel_recovery_schedule(&db, owner, false, false).unwrap();
        assert!(!needs_writer);
        assert_eq!(next_due, None);
        assert_eq!(
            next_channel_recovery_wait(&db, owner),
            std::time::Duration::from_secs(IDLE_POLL_SECS)
        );

        // Future queued entry: no writer needed yet, next_due is reported, wait is bounded.
        let future_due = now() + 10;
        let msg_id = MessageId::new();
        db.connection()
            .unwrap()
            .execute(
                "INSERT INTO settings(key,value,updated_at) VALUES(?1,?2,'now')",
                params![
                    key(owner, msg_id),
                    serde_json::json!({"phase":"queued","next_at":future_due}).to_string()
                ],
            )
            .unwrap();
        let (needs_writer, next_due) =
            read_channel_recovery_schedule(&db, owner, false, false).unwrap();
        assert!(!needs_writer);
        assert_eq!(next_due, Some(future_due));
        let wait = next_channel_recovery_wait(&db, owner);
        assert!(wait.as_secs() <= 10 && wait.as_secs() >= 1);

        // Reconnect wakes queued rows into writer work immediately.
        let (needs_writer, _) = read_channel_recovery_schedule(&db, owner, true, false).unwrap();
        assert!(needs_writer);
    }
}
