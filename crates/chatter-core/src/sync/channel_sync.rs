//! Channel synchronization.
//!
//! Syncs the channel list and membership from the server to local storage.

use std::collections::HashSet;
use std::sync::Arc;

use chrono::{DateTime, Utc};

use crate::domain::channel::Channel;
use crate::domain::ids::ChannelId;
use crate::network::grpc::client_pool::GrpcClientPool;
use crate::services::channel::converters::{proto_to_domain_channel, proto_to_domain_membership};
use crate::services::channel_event_service::ChannelEventService;
use crate::storage::repositories::channel_repo::ChannelRepository;
use crate::storage::repositories::settings_repo::SettingsRepository;

const SYNC_KEY: &str = "sync:channels:last_at";
const PAGE_SIZE: i32 = 100;

/// Channel sync handler.
pub struct ChannelSync {
    grpc_pool: Arc<GrpcClientPool>,
    channel_repo: Arc<ChannelRepository>,
    settings_repo: Arc<SettingsRepository>,
    /// Files the member notices for roster changes whose live event was missed.
    channel_events: Arc<ChannelEventService>,
}

/// Result of a channel sync operation.
#[derive(Debug, Default)]
pub struct ChannelSyncResult {
    pub synced: usize,
    pub new_channels: usize,
    pub updated_channels: usize,
    pub members_synced: usize,
    pub members_removed: usize,
    /// Per-channel proto→domain conversion failures.
    pub channel_parse_errors: usize,
    /// Per-channel member reconcile failures.
    pub member_sync_errors: usize,
    /// A step failed and `last_synced_at` was not advanced. The engine retries.
    pub incomplete: bool,
}

impl ChannelSync {
    /// Local memberships define the channels covered by a successful global
    /// subscription until the next periodic channel-list reconciliation.
    /// Private channels are left out: their messages have no server copy
    /// (they arrive anonymously in the device inbox, and a joiner gets no
    /// history, as in Signal), so there is no timeline to catch up on.
    pub(crate) fn local_timeline_channel_ids(&self) -> Result<Vec<ChannelId>, SyncError> {
        let me = self
            .settings_repo
            .current_user_id()
            .map_err(|e| SyncError::Storage(e.to_string()))?;
        Ok(self
            .channel_repo
            .list_channels_for_user(&me)
            .map_err(|e| SyncError::Storage(e.to_string()))?
            .into_iter()
            .filter(|id| {
                !self
                    .channel_repo
                    .get(id)
                    .ok()
                    .flatten()
                    .is_some_and(|c| c.channel_type == crate::domain::channel::ChannelType::Private)
            })
            .collect())
    }

    pub fn new(
        grpc_pool: Arc<GrpcClientPool>,
        channel_repo: Arc<ChannelRepository>,
        settings_repo: Arc<SettingsRepository>,
        channel_events: Arc<ChannelEventService>,
    ) -> Self {
        Self {
            grpc_pool,
            channel_repo,
            settings_repo,
            channel_events,
        }
    }

    /// Sync all channels from the server.
    ///
    /// Fetches the full channel list with pagination and upserts into local DB.
    /// Returns the list of synced channels and stats.
    pub async fn sync(&self) -> Result<(Vec<Channel>, ChannelSyncResult), SyncError> {
        let mut result = ChannelSyncResult::default();
        let mut all_channels = Vec::new();
        let mut offset: i32 = 0;

        // Track whether any non-fatal step failed (per-channel proto parse,
        // per-channel member reconcile). If so we intentionally do NOT
        // advance `last_synced_at` — otherwise the next sync would skip the
        // work that failed here and local state would stay drifted.
        let mut had_failure = false;
        // Joins after this happened while we weren't looking.
        let last_sync = self
            .last_synced_at()
            .and_then(DateTime::from_timestamp_millis);

        loop {
            let mut client = self.grpc_pool.channel_client();
            let response = client
                .list_channels(PAGE_SIZE, offset, None)
                .await
                .map_err(|e| SyncError::Network(e.to_string()))?;

            let page_len = response.channels.len();

            for proto in &response.channels {
                match proto_to_domain_channel(proto) {
                    Ok(channel) => {
                        let is_new = self.channel_repo.get(&channel.id).ok().flatten().is_none();

                        let channel = self
                            .channel_repo
                            .save_remote(channel)
                            .map_err(|e| SyncError::Storage(e.to_string()))?;

                        if is_new {
                            result.new_channels += 1;
                        } else {
                            result.updated_channels += 1;
                        }

                        all_channels.push(channel);
                        result.synced += 1;
                    }
                    Err(e) => {
                        had_failure = true;
                        result.channel_parse_errors += 1;
                        tracing::warn!(error = %e, "Failed to convert proto channel during sync");
                    }
                }
            }

            if (page_len as i32) < PAGE_SIZE {
                break;
            }
            offset += PAGE_SIZE;
        }

        // A channel we are in locally that the server stopped listing is one
        // we lost while not looking. Only on a clean listing: a channel that
        // failed to parse would look lost too.
        if !had_failure {
            let listed: HashSet<ChannelId> = all_channels.iter().map(|c| c.id).collect();
            if let Err(e) = self.reconcile_lost_channels(&listed).await {
                had_failure = true;
                tracing::warn!(error = %e, "Failed to reconcile channels we are no longer in");
            }
        }

        // Sync memberships for each channel so local member queries reflect
        // server state (join/leave/role changes that happened while offline).
        for channel in &mut all_channels {
            match self.sync_channel_members(channel, last_sync).await {
                Ok((added, removed)) => {
                    result.members_synced += added;
                    result.members_removed += removed;
                }
                Err(e) => {
                    had_failure = true;
                    result.member_sync_errors += 1;
                    tracing::warn!(
                        channel_id = %channel.id,
                        error = %e,
                        "Failed to sync members for channel"
                    );
                }
            }
            // Membership catch-up may have pinned the type during this cycle.
            self.channel_repo
                .apply_stored_type(channel)
                .map_err(|e| SyncError::Storage(e.to_string()))?;
        }

        // Only advance the sync timestamp when every per-channel step
        // succeeded. Partial failure must cause the next cycle to re-try
        // the channels we skipped here.
        result.incomplete = had_failure;
        if !had_failure {
            let now = chrono::Utc::now().timestamp_millis();
            let _ = self.settings_repo.set(SYNC_KEY, &now);
        }

        tracing::info!(
            synced = result.synced,
            new = result.new_channels,
            updated = result.updated_channels,
            members_synced = result.members_synced,
            members_removed = result.members_removed,
            channel_parse_errors = result.channel_parse_errors,
            member_sync_errors = result.member_sync_errors,
            advanced_timestamp = !had_failure,
            "Channel sync complete"
        );

        Ok((all_channels, result))
    }

    /// Channels we still hold our membership in but the server no longer
    /// lists for us: we were removed or banned, left on another device, or
    /// the channel was deleted while the live event could not reach us. Ask
    /// the server (`GetDeparture`: the signed change that removed us) and let
    /// the event service file the notice that event would have (F79).
    async fn reconcile_lost_channels(&self, listed: &HashSet<ChannelId>) -> Result<(), SyncError> {
        use crate::domain::channel::ChannelType;

        let Ok(me) = self.settings_repo.current_user_id() else {
            return Ok(());
        };
        let local = self
            .channel_repo
            .list_for_user(&me)
            .map_err(|e| SyncError::Storage(e.to_string()))?;
        let lost = local.into_iter().filter(|c| {
            // DMs and Saved Messages have no removal.
            matches!(c.channel_type, ChannelType::Public | ChannelType::Private)
                && !listed.contains(&c.id)
        });
        let mut last_error: Option<SyncError> = None;
        for channel in lost {
            let own = match self.channel_repo.get_membership(&channel.id, &me) {
                Ok(Some(own)) => own,
                Ok(None) => continue,
                Err(e) => {
                    tracing::warn!(
                        channel_id = %channel.id,
                        error = %e,
                        "Failed to read local membership while reconciling lost channel"
                    );
                    last_error = Some(SyncError::Storage(e.to_string()));
                    continue;
                }
            };
            let departure = match self
                .grpc_pool
                .channel_client()
                .get_departure(&channel.id.to_string())
                .await
            {
                Ok(departure) => departure,
                Err(e) => {
                    tracing::warn!(
                        channel_id = %channel.id,
                        error = %e,
                        "Failed to fetch departure while reconciling lost channel"
                    );
                    last_error = Some(SyncError::Network(e.to_string()));
                    continue;
                }
            };
            if let Err(e) = self.channel_events.record_departure(&own, &departure).await {
                tracing::warn!(
                    channel_id = %channel.id,
                    error = %e,
                    "Failed to record departure while reconciling lost channel"
                );
                last_error = Some(SyncError::Network(e.to_string()));
            }
        }
        if let Some(error) = last_error {
            return Err(error);
        }
        Ok(())
    }

    /// Fetch the server-side member list for a channel and reconcile it with
    /// the local memberships table (`ChannelEventService::reconcile_roster`:
    /// signed log first, then the roster diff). Returns (added_or_updated, removed).
    async fn sync_channel_members(
        &self,
        channel: &Channel,
        last_sync: Option<DateTime<Utc>>,
    ) -> Result<(usize, usize), SyncError> {
        let channel_id = &channel.id;
        let mut client = self.grpc_pool.channel_client();
        let revision = self
            .channel_events
            .begin_roster_refresh(channel_id, channel.channel_type)
            .await
            .map_err(|e| SyncError::Storage(e.to_string()))?;
        // The one paginated fetch, shared with every other "everyone" caller.
        // This function used to carry its own page loop — correct, but a local
        // exception that let the truncating single-page pattern survive
        // everywhere else (OPEN-ITEMS §16).
        let all_members = match client
            .get_all_channel_members(&channel_id.to_string())
            .await
        {
            Ok(members) => members,
            // Refused, not failed (see `MessageSync::sync_channel_into`): it
            // must not hold the sync timestamp back and refetch every cycle.
            Err(e) if e.is_access_refused() => {
                tracing::info!(%channel_id, error = %e, "Channel members refused; skipping");
                return Ok((0, 0));
            }
            Err(e) => return Err(SyncError::Network(e.to_string())),
        };

        // Convert the whole page set before replacing. One bad proto must not
        // delete the member it failed to name.
        let mut memberships = Vec::with_capacity(all_members.len());
        for proto in &all_members {
            match proto_to_domain_membership(channel_id, proto) {
                Ok(membership) => memberships.push(membership),
                Err(e) => {
                    tracing::warn!(
                        channel_id = %channel_id,
                        error = %e,
                        "Failed to convert proto member during sync; roster not replaced"
                    );
                    return Err(SyncError::Storage(e.to_string()));
                }
            }
        }
        self.channel_events
            .reconcile_roster(channel_id, revision, &memberships, last_sync)
            .map_err(|e| SyncError::Storage(e.to_string()))
    }

    /// Get the last sync timestamp.
    pub fn last_synced_at(&self) -> Option<i64> {
        self.settings_repo.get::<i64>(SYNC_KEY).ok().flatten()
    }
}

#[derive(Debug, thiserror::Error)]
pub enum SyncError {
    #[error("network error: {0}")]
    Network(String),
    #[error("storage error: {0}")]
    Storage(String),
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::ChatterClient;
    use crate::domain::channel::{Channel, ChannelType, MemberRole, Membership};
    use crate::domain::ids::{ChannelId, UserId};
    use crate::storage::repositories::settings_repo::keys;
    use chatter_proto::chat_v1 as pb;
    use prost::Message as _;
    use std::collections::VecDeque;
    use std::convert::Infallible;
    use std::sync::Mutex;
    use tonic::body::Body;

    struct GrpcFrames(VecDeque<http_body::Frame<bytes::Bytes>>);
    impl http_body::Body for GrpcFrames {
        type Data = bytes::Bytes;
        type Error = Infallible;
        fn poll_frame(
            mut self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Option<Result<http_body::Frame<Self::Data>, Self::Error>>> {
            std::task::Poll::Ready(self.0.pop_front().map(Ok))
        }
    }

    fn grpc_reply(response: impl prost::Message) -> http::Response<Body> {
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

    async fn read_wire(mut body: Body) -> Vec<u8> {
        use http_body::Body as _;
        let mut bytes = Vec::new();
        while let Some(frame) =
            futures::future::poll_fn(|cx| std::pin::Pin::new(&mut body).poll_frame(cx)).await
        {
            if let Ok(data) = frame.unwrap().into_data() {
                bytes.extend_from_slice(&data);
            }
        }
        if bytes.len() >= 5 {
            bytes.split_off(5)
        } else {
            Vec::new()
        }
    }

    #[tokio::test]
    async fn reconcile_lost_channels_continues_after_error_and_reconciles_remaining_channels() {
        let ch1 = ChannelId::new();
        let ch2 = ChannelId::new();
        let ch3 = ChannelId::new();
        let ch1_id = ch1.to_string();
        let queried = Arc::new(Mutex::new(Vec::<String>::new()));
        let queried_srv = queried.clone();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let incoming = futures::stream::unfold(listener, |listener| async {
            Some((listener.accept().await.map(|(s, _)| s), listener))
        });
        let service_fn = tower::service_fn(move |request: http::Request<Body>| {
            let queried = queried_srv.clone();
            let ch1_id = ch1_id.clone();
            async move {
                let path = request.uri().path().to_owned();
                let payload = read_wire(request.into_body()).await;
                if path.ends_with("/ListChannels") {
                    return Ok::<_, Infallible>(grpc_reply(pb::ListChannelsResponse::default()));
                }
                if path.ends_with("/GetDeparture") {
                    let req = pb::GetDepartureRequest::decode(payload.as_slice()).unwrap();
                    queried.lock().unwrap().push(req.channel_id.clone());
                    if req.channel_id == ch1_id {
                        return Ok(tonic::Status::internal("transient departure failure").into_http());
                    }
                    return Ok(grpc_reply(pb::Departure {
                        reason: pb::departure::Reason::ChannelDeleted as i32,
                        ..Default::default()
                    }));
                }
                Ok(tonic::Status::unimplemented("unexpected rpc").into_http())
            }
        });
        let server = tokio::spawn(
            tonic::transport::Server::builder().serve_with_incoming(service_fn, incoming),
        );

        let dir = tempfile::tempdir().unwrap();
        let client = ChatterClient::builder()
            .server_url(&url)
            .data_dir(dir.path().to_str().unwrap())
            .build()
            .unwrap();
        let me = UserId::new();
        client.auth_state().set_logged_in(me, 1, "tok".into());
        let messages = client.messages();
        messages
            .settings_repo
            .set(keys::CURRENT_USER_ID, &me.to_string())
            .unwrap();
        messages
            .grpc_pool
            .auth()
            .set_basic(format!("{me}.1"), "tok".into());

        // Give ch1 the newest activity so `list_for_user` orders it FIRST,
        // proving ch2 and ch3 are reconciled AFTER ch1 fails.
        for (id, name, ts) in [
            (ch1, "Failing channel", 300u64),
            (ch2, "Second deleted", 200u64),
            (ch3, "Third deleted", 100u64),
        ] {
            messages
                .channel_repo
                .insert(&Channel::new(id, name.into(), ChannelType::Private, me))
                .unwrap();
            messages
                .channel_repo
                .insert_membership(&Membership {
                    channel_id: id,
                    user_id: me,
                    role: MemberRole::Owner,
                    joined_at: Utc::now(),
                    last_read_message_id: None,
                    is_muted: false,
                    muted_until: None,
                    notification_preference: Default::default(),
                })
                .unwrap();
            let mut msg = crate::domain::message::Message::new_text(
                id,
                crate::domain::message::ConversationType::Channel,
                Some(me),
                "msg".into(),
                ts,
            );
            msg.created_at = DateTime::from_timestamp(ts as i64, 0).unwrap();
            messages.message_repo.insert(&msg).unwrap();
        }

        let events = Arc::new(ChannelEventService::new(
            messages.message_repo.clone(),
            messages.channel_repo.clone(),
            messages.user_repo.clone(),
            messages.grpc_pool.clone(),
            client.event_bus().clone(),
            messages.settings_repo.clone(),
            client.channels().membership_log().clone(),
        ));
        let sync = ChannelSync::new(
            messages.grpc_pool.clone(),
            messages.channel_repo.clone(),
            messages.settings_repo.clone(),
            events,
        );

        let (_listed, stats) = sync.sync().await.unwrap();
        server.abort();

        let calls = queried.lock().unwrap().clone();
        assert_eq!(calls, vec![ch1.to_string(), ch2.to_string(), ch3.to_string()]);
        assert!(
            stats.incomplete,
            "sync must remain incomplete so ch1 is retried on the next cycle"
        );
        // ch1 failed, so its local membership stays intact for retry.
        assert!(messages.channel_repo.get_membership(&ch1, &me).unwrap().is_some());
        assert_eq!(messages.channel_repo.former_state(&ch1).unwrap(), None);
        // ch2 and ch3 MUST still be reconciled despite ch1's failure.
        for reconciled in [ch2, ch3] {
            assert!(
                messages
                    .channel_repo
                    .get_membership(&reconciled, &me)
                    .unwrap()
                    .is_none(),
                "reconciled channel {reconciled} must lose local membership"
            );
            assert_eq!(
                messages.channel_repo.former_state(&reconciled).unwrap(),
                Some(true),
                "reconciled channel {reconciled} must be marked former/deleted"
            );
        }
    }
}
