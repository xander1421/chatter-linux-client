use super::*;

impl ChatterClient {
    pub async fn get_channel_members(
        &self,
        channel_id: &crate::domain::ids::ChannelId,
        limit: u32,
        offset: u32,
    ) -> Result<Vec<crate::domain::channel::Membership>, crate::services::channel::ChannelError>
    {
        self.channels()
            .get_channel_members(channel_id, limit, offset)
            .await
    }

    pub async fn update_channel_member_role(
        &self,
        channel_id: &crate::domain::ids::ChannelId,
        user_id: &crate::domain::ids::UserId,
        new_role: crate::domain::channel::MemberRole,
    ) -> Result<crate::domain::channel::Membership, crate::services::channel::ChannelError> {
        self.channels()
            .update_member_role(channel_id, user_id, new_role)
            .await
    }

    /// Clear a channel's local messages, unreferenced attachments, channel row,
    /// memberships, custom section membership, local pin/archive prefs, and
    /// composer state. Used for former channels and channels confirmed gone on
    /// the server.
    pub(crate) fn clear_channel_local(
        &self,
        channel_id: &crate::domain::ids::ChannelId,
    ) -> Result<(), crate::error::StorageError> {
        let messages = self.messages().message_repo.list_all_for_conversation(
            channel_id,
            &crate::domain::message::ConversationType::Channel,
        )?;
        let attachments: Vec<_> = messages
            .iter()
            .flat_map(|m| m.attachments.iter().copied())
            .collect::<std::collections::HashSet<_>>()
            .into_iter()
            .collect();
        let ids: Vec<_> = messages.into_iter().map(|m| m.id).collect();
        for batch in ids.chunks(500) {
            self.messages().message_repo.delete_batch(batch)?;
        }
        self.attachments()
            .attachment_repo()
            .delete_unreferenced(&attachments)?;
        self.channels()
            .channel_repo
            .delete_channel_cascade(channel_id)?;
        if let Err(error) = self.sections().cleanup_deleted_conversation(
            &channel_id.to_string(),
            &crate::domain::message::ConversationType::Channel,
        ) {
            tracing::warn!(
                %channel_id,
                %error,
                "Failed to clean up deleted channel sidebar state"
            );
        }
        self.clear_composer_conversation(crate::state::ActiveConversation::Channel(*channel_id));
        Ok(())
    }

    pub async fn delete_channel(
        &self,
        channel_id: &crate::domain::ids::ChannelId,
    ) -> Result<(), crate::services::channel::ChannelError> {
        use crate::error::NetworkError;
        use crate::services::channel::ChannelError;

        // A former/deleted channel (e.g., deleted on the owner's other device)
        // is already gone on the server; clear local state directly instead of
        // issuing a DeleteChannel RPC that fails with NotFound.
        if self.is_former_channel(channel_id) {
            self.clear_channel_local(channel_id)?;
            return Ok(());
        }

        match self.channels().delete_channel(channel_id).await {
            Ok(()) => {
                self.clear_composer_conversation(crate::state::ActiveConversation::Channel(
                    *channel_id,
                ));
                Ok(())
            }
            Err(
                ChannelError::ChannelNotFound(_) | ChannelError::Network(NetworkError::NotFound(_)),
            ) => {
                tracing::info!(
                    %channel_id,
                    "Channel already deleted on server; clearing local copy"
                );
                self.clear_channel_local(channel_id)?;
                Ok(())
            }
            Err(
                err @ (ChannelError::NotAuthorized
                | ChannelError::Network(NetworkError::PermissionDenied)),
            ) => {
                // If another device deleted the channel before this device
                // synced, authorization can refuse before existence is checked,
                // or the live delete event may have marked it former in flight.
                let already_gone = self.is_former_channel(channel_id)
                    || matches!(
                        self.channels().get_channel(channel_id).await,
                        Err(ChannelError::ChannelNotFound(_)
                            | ChannelError::Network(NetworkError::NotFound(_)))
                    );
                if already_gone {
                    tracing::info!(
                        %channel_id,
                        "Channel no longer exists on server after permission refusal; clearing local copy"
                    );
                    self.clear_channel_local(channel_id)?;
                    Ok(())
                } else {
                    Err(err)
                }
            }
            Err(err) => Err(err),
        }
    }

    /// Keep only invite choices that are selected and currently eligible.
    pub fn eligible_channel_invite_targets<I>(&self, rows: I) -> Vec<crate::domain::ids::UserId>
    where
        I: IntoIterator<Item = (String, bool, bool, bool)>,
    {
        rows.into_iter()
            .filter_map(|(id, selected, already_member, banned)| {
                if selected && !already_member && !banned {
                    id.parse().ok()
                } else {
                    None
                }
            })
            .collect()
    }

    pub async fn invite_user_to_channel(
        &self,
        channel_id: &crate::domain::ids::ChannelId,
        invitee_id: &crate::domain::ids::UserId,
        message: Option<&str>,
    ) -> Result<(), crate::services::channel::ChannelError> {
        self.channels()
            .invite_user(channel_id, invitee_id, message)
            .await
    }

    /// List the current user's pending channel invitations (server scopes to
    /// PENDING + unexpired). Best-effort — empty on failure.
    pub async fn list_pending_channel_invites(
        &self,
    ) -> Vec<chatter_proto::chat_v1::PendingChannelInvite> {
        let mut client = self.services.grpc_pool.channel_client();
        match client.list_pending_invites().await {
            Ok(mut resp) => {
                resp.invites.sort_by(|a, b| {
                    a.created_at
                        .cmp(&b.created_at)
                        .then_with(|| a.channel_id.cmp(&b.channel_id))
                });
                resp.invites
            }
            Err(e) => {
                tracing::debug!(error = %e, "list_pending_channel_invites failed");
                Vec::new()
            }
        }
    }

    /// Pending invitations with unknown inviter IDs hidden from the display.
    pub async fn channel_invite_rows(&self) -> Vec<ChannelInviteRow> {
        self.list_pending_channel_invites()
            .await
            .into_iter()
            .map(|invite| {
                let channel_name = if invite.channel_name.is_empty() {
                    "Channel invite".to_string()
                } else {
                    invite.channel_name
                };
                let invited_by = invite
                    .inviter_id
                    .parse::<crate::domain::ids::UserId>()
                    .ok()
                    .map(|user_id| self.display_name(&user_id))
                    .filter(|name| *name != invite.inviter_id)
                    .map(|name| format!("Invited by {name}"))
                    .unwrap_or_default();
                ChannelInviteRow {
                    channel_id: invite.channel_id,
                    channel_name,
                    private_channel: invite.channel_type
                        == chatter_proto::chat_v1::ChannelType::ChannelPrivate as i32,
                    invited_by,
                    created_at: invite.created_at,
                    note: invite.message,
                }
            })
            .collect()
    }

    /// Accept or decline a channel invitation. Selects and returns the channel on accept,
    /// `None` on decline.
    ///
    /// Accepting is a join, so this finishes the join the same way
    /// [`ChatterClient::join_channel`] — the other way into a channel — does.
    /// The service writes the channel and membership rows; on top of that this
    /// nudges the live message stream and pulls the existing members' sender
    /// keys. Without those three the user was a member on the server with
    /// nothing locally: no channel in the sidebar and no live message in it
    /// until the next sync (OPEN-ITEMS §69).
    pub async fn respond_to_channel_invite(
        self: &Arc<Self>,
        channel_id: &crate::domain::ids::ChannelId,
        accept: bool,
    ) -> Result<Option<Channel>, crate::services::channel::ChannelError> {
        let Some(channel) = self
            .channels()
            .respond_to_invite(channel_id, accept)
            .await?
        else {
            return Ok(None);
        };
        // Same own-join notice as `join_channel` and `join_channel_via_link`.
        self.services
            .channel_event_service
            .record_own_join(channel_id);

        // Nudge the stream FIRST, ahead of the slower calls below. A brand-new
        // invitee was in no channel when their client started, so the server
        // refused their global stream and the stream task is sitting in its
        // reconnect backoff with no subscription at all — the membership
        // change the server publishes on accept (§68) reaches nobody. Starting
        // the reconnect here lets its catch-up run while the sender-key work
        // below is still going, rather than inside the window the user is
        // waiting for their first message in.
        self.resubscribe_channel_messages();

        // The SKDM request below asks every member the LOCAL membership list
        // names, so the member list has to be local first.
        if let Err(e) = self.channels().sync_channel_members(channel_id).await {
            tracing::warn!(
                channel_id = %channel_id,
                error = %e,
                "Failed to sync channel members after accepting an invite"
            );
        }

        // Pull SKDMs from the existing members so their next message decrypts
        // without the no-sender-key defer/retry round-trip.
        if let Err(e) = self
            .messages()
            .request_skdms_from_channel_members(channel_id)
            .await
        {
            tracing::warn!(
                channel_id = %channel_id,
                error = %e,
                "Failed to request SKDMs after accepting an invite"
            );
        }

        self.select_channel(channel.id);
        Ok(Some(channel))
    }

    /// The invite picker's search: [`Self::list_channel_invite_candidates`]
    /// narrowed to `query` ([`InviteCandidate::matches`]), plus — when the
    /// query is a complete handle — the account that exact username resolves
    /// to (Signal-style: display names are profile-key-encrypted on the
    /// server, so only an exact username can reach a stranger).
    ///
    /// The lookup waits for typing to pause, so `alice.47` → `alice.471` →
    /// `alice.4711` does not probe every discriminator on the way: after the
    /// pause, `superseded()` is asked and a newer keystroke's search wins
    /// (`None`).
    pub async fn search_channel_invite_candidates(
        &self,
        channel_id: &crate::domain::ids::ChannelId,
        query: &str,
        superseded: impl Fn() -> bool,
    ) -> Option<Vec<InviteCandidate>> {
        let mut cands = self
            .list_channel_invite_candidates(channel_id)
            .await
            .unwrap_or_default();
        let trimmed = query.trim();
        cands.retain(|c| c.matches(trimmed));
        if !crate::services::user::is_lookup_handle(trimmed) {
            return Some(cands);
        }

        tokio::time::sleep(Self::INVITE_LOOKUP_PAUSE).await;
        if superseded() {
            return None;
        }
        match self.lookup_by_username(trimmed).await {
            Ok(Some(user_id)) if !cands.iter().any(|c| c.user_id == user_id) => {
                let username = self
                    .known_username(&user_id)
                    .unwrap_or_else(|| trimmed.to_string());
                cands.push(InviteCandidate::found_by_username(user_id, username));
            }
            Ok(_) => {}
            Err(e) => tracing::warn!(error = %e, query = %trimmed, "username lookup failed"),
        }
        Some(cands)
    }

    /// How long typing must pause on a complete handle before it is looked up.
    pub(super) const INVITE_LOOKUP_PAUSE: std::time::Duration =
        std::time::Duration::from_millis(500);

    /// Build the list of people the user can invite to `channel_id`: their DM
    /// contacts (regular server DMs + anon DMs — the same set shown in the
    /// sidebar), deduped, with `already_member` flagged for current members.
    pub async fn list_channel_invite_candidates(
        &self,
        channel_id: &crate::domain::ids::ChannelId,
    ) -> Result<Vec<InviteCandidate>, crate::services::channel::ChannelError> {
        use crate::domain::ids::UserId;
        use std::collections::HashSet;

        // Full membership, paginated — an already-joined member past the
        // server's page size would otherwise show up as invitable.
        let members: HashSet<UserId> = self
            .channels()
            .get_all_channel_members(channel_id)
            .await
            .unwrap_or_default()
            .into_iter()
            .map(|m| m.user_id)
            .collect();
        // Active bans, visible to owner/admin only (`None` otherwise; the
        // server then refuses a banned invitee with its own reason).
        let banned: HashSet<UserId> = self
            .channels()
            .list_banned_users(channel_id)
            .await
            .ok()
            .flatten()
            .unwrap_or_default()
            .into_iter()
            .map(|b| b.user_id)
            .collect();

        let mut seen: HashSet<UserId> = HashSet::new();
        let mut out: Vec<InviteCandidate> = Vec::new();

        let push = |out: &mut Vec<InviteCandidate>,
                    seen: &mut HashSet<UserId>,
                    user_id: UserId,
                    display_name: String| {
            if !seen.insert(user_id) {
                return;
            }
            let username = self.known_username(&user_id).unwrap_or_default();
            let avatar_bytes = self
                .get_profile_local(&user_id)
                .and_then(|p| p.avatar_bytes)
                .unwrap_or_default();
            out.push(InviteCandidate {
                already_member: members.contains(&user_id),
                banned: banned.contains(&user_id),
                user_id,
                display_name,
                username,
                avatar_bytes,
            });
        };

        // Regular DM peers = accepted friends (channel-free, keyed by
        // peer user_id). Skip in anon mode — they carry a server identity
        // link the sidebar also suppresses there.
        if !self.anon_mode_enabled() {
            for peer_id in self.listed_friends() {
                let display_name = self.display_name(&peer_id);
                push(&mut out, &mut seen, peer_id, display_name);
            }
        }

        // Anon DM peers.
        for dm in self.list_anon_dm_conversations() {
            let display = dm
                .peer_display_name
                .clone()
                .unwrap_or_else(|| dm.peer_id.to_string());
            push(&mut out, &mut seen, dm.peer_id, display);
        }

        Ok(out)
    }

    /// Server-side channel search. Finds nothing in Shield: the query would
    /// reach the server in the clear, tied to the account.
    pub async fn search_channels_filtered(
        &self,
        query: &str,
        limit: u32,
        offset: u32,
        type_filter: Vec<crate::domain::channel::ChannelType>,
    ) -> Result<Vec<crate::domain::channel::Channel>, crate::services::channel::ChannelError> {
        if self.anon_mode_enabled() {
            return Ok(Vec::new());
        }
        self.channels()
            .search_channels(query, limit, offset, type_filter)
            .await
    }
}

#[cfg(test)]
mod delete_channel_tests {
    use super::*;
    use crate::domain::channel::{Channel, ChannelType, MemberRole, Membership};
    use crate::domain::ids::{ChannelId, UserId};
    use crate::domain::message::{ConversationType, Message};
    use crate::error::NetworkError;
    use crate::services::channel::ChannelError;
    use crate::storage::repositories::{
        channel_repo::ChannelRepository,
        settings_repo::{SettingsRepository, keys},
    };
    use chatter_proto::chat_v1 as pb;
    use prost::Message as _;
    use std::collections::VecDeque;
    use std::convert::Infallible;
    use std::sync::{Arc, Mutex};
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

    fn setup_client(url: &str) -> (Arc<ChatterClient>, tempfile::TempDir, UserId) {
        let dir = tempfile::tempdir().unwrap();
        let client = ChatterClient::builder()
            .server_url(url)
            .data_dir(dir.path().to_str().unwrap())
            .build()
            .unwrap();
        let me = UserId::new();
        client.auth_state().set_logged_in(me, 1, "tok".into());
        SettingsRepository::new(client.services.database.clone())
            .set_string(keys::CURRENT_USER_ID, &me.to_string())
            .unwrap();
        client
            .messages()
            .grpc_pool
            .auth()
            .set_basic(format!("{me}.1"), "tok".into());
        (client, dir, me)
    }

    #[tokio::test]
    async fn delete_former_channel_clears_local_state_and_section_membership_without_rpc() {
        let (client, _dir, me) = setup_client("https://localhost:1");
        let repo = ChannelRepository::new(client.services.database.clone());
        let ch = ChannelId::new();
        repo.insert(&Channel::new(ch, "Deleted on Device 1".into(), ChannelType::Private, me))
            .unwrap();
        repo.mark_former(&ch, true).unwrap();
        let msg = Message::new_text(ch, ConversationType::Channel, Some(me), "hi".into(), 10);
        client.messages().store_message_local(&msg).unwrap();
        let section = client
            .create_section("Pinned", "📁", Some((&ch.to_string(), ConversationType::Channel)))
            .unwrap();
        assert!(client.set_conversation_pinned(&ch.to_string(), true));

        // Must clear locally with no server round-trip (localhost:1 is unreachable).
        client.delete_channel(&ch).await.unwrap();

        assert!(repo.get(&ch).unwrap().is_none());
        assert!(client.messages().message_repo.get(&msg.id).unwrap().is_none());
        assert!(!client.is_conversation_pinned(&ch.to_string()));
        assert!(
            client
                .sections()
                .all_sectioned_conversation_ids()
                .unwrap()
                .is_empty()
        );
        let cards = client.sidebar_cards();
        let card = cards.iter().find(|c| c.id == section.id.to_string()).unwrap();
        assert!(card.rows.is_empty() && card.pinned.is_empty());
    }

    #[tokio::test]
    async fn delete_channel_clears_local_state_when_server_returns_not_found() {
        let delete_calls = Arc::new(Mutex::new(Vec::<String>::new()));
        let delete_calls_srv = delete_calls.clone();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let incoming = futures::stream::unfold(listener, |listener| async {
            Some((listener.accept().await.map(|(s, _)| s), listener))
        });
        let service_fn = tower::service_fn(move |request: http::Request<Body>| {
            let calls = delete_calls_srv.clone();
            async move {
                let path = request.uri().path().to_owned();
                let payload = read_wire(request.into_body()).await;
                if path.ends_with("/DeleteChannel") {
                    let req = pb::DeleteChannelRequest::decode(payload.as_slice()).unwrap();
                    calls.lock().unwrap().push(req.channel_id);
                    return Ok::<_, Infallible>(
                        tonic::Status::not_found("channel not found").into_http::<Body>(),
                    );
                }
                Ok(tonic::Status::unimplemented("unexpected rpc").into_http::<Body>())
            }
        });
        let server = tokio::spawn(
            tonic::transport::Server::builder().serve_with_incoming(service_fn, incoming),
        );

        let (client, _dir, me) = setup_client(&url);
        let repo = ChannelRepository::new(client.services.database.clone());
        let ch = ChannelId::new();
        repo.insert(&Channel::new(ch, "Unsynced deleted".into(), ChannelType::Private, me))
            .unwrap();
        repo.insert_membership(&Membership {
            channel_id: ch,
            user_id: me,
            role: MemberRole::Owner,
            joined_at: chrono::Utc::now(),
            last_read_message_id: None,
            is_muted: false,
            muted_until: None,
            notification_preference: Default::default(),
        })
        .unwrap();
        let msg = Message::new_text(ch, ConversationType::Channel, Some(me), "hi".into(), 20);
        client.messages().store_message_local(&msg).unwrap();
        client
            .create_section("Work", "📁", Some((&ch.to_string(), ConversationType::Channel)))
            .unwrap();
        assert!(client.set_conversation_pinned(&ch.to_string(), true));

        client.delete_channel(&ch).await.unwrap();
        server.abort();

        assert_eq!(delete_calls.lock().unwrap().as_slice(), &[ch.to_string()]);
        assert!(repo.get(&ch).unwrap().is_none());
        assert!(repo.get_membership(&ch, &me).unwrap().is_none());
        assert!(client.messages().message_repo.get(&msg.id).unwrap().is_none());
        assert!(!client.is_conversation_pinned(&ch.to_string()));
        assert!(
            client
                .sections()
                .all_sectioned_conversation_ids()
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn delete_channel_clears_on_permission_denied_only_when_channel_is_gone() {
        let gone_ch = ChannelId::new();
        let live_ch = ChannelId::new();
        let live_id = live_ch.to_string();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let incoming = futures::stream::unfold(listener, |listener| async {
            Some((listener.accept().await.map(|(s, _)| s), listener))
        });
        let service_fn = tower::service_fn(move |request: http::Request<Body>| {
            let live_id = live_id.clone();
            async move {
                let path = request.uri().path().to_owned();
                let payload = read_wire(request.into_body()).await;
                if path.ends_with("/DeleteChannel") {
                    return Ok::<_, Infallible>(
                        tonic::Status::permission_denied("no permission").into_http(),
                    );
                }
                if path.ends_with("/GetChannel") {
                    let req = pb::GetChannelRequest::decode(payload.as_slice()).unwrap();
                    if req.channel_id == live_id {
                        return Ok(grpc_reply(pb::Channel {
                            id: live_id,
                            name: "Still live".into(),
                            r#type: pb::ChannelType::ChannelPrivate as i32,
                            owner_id: UserId::new().to_string(),
                            ..Default::default()
                        }));
                    }
                    return Ok(tonic::Status::not_found("gone").into_http());
                }
                Ok(tonic::Status::unimplemented("unexpected rpc").into_http())
            }
        });
        let server = tokio::spawn(
            tonic::transport::Server::builder().serve_with_incoming(service_fn, incoming),
        );

        let (client, _dir, me) = setup_client(&url);
        let repo = ChannelRepository::new(client.services.database.clone());
        for (id, name) in [(gone_ch, "Already gone"), (live_ch, "Still live")] {
            repo.insert(&Channel::new(id, name.into(), ChannelType::Private, me))
                .unwrap();
            repo.insert_membership(&Membership {
                channel_id: id,
                user_id: me,
                role: MemberRole::Owner,
                joined_at: chrono::Utc::now(),
                last_read_message_id: None,
                is_muted: false,
                muted_until: None,
                notification_preference: Default::default(),
            })
            .unwrap();
        }

        // Gone channel clears locally even when DeleteChannel returned PermissionDenied.
        client.delete_channel(&gone_ch).await.unwrap();
        assert!(repo.get(&gone_ch).unwrap().is_none());

        // Live channel preserves error and keeps local row intact.
        let err = client.delete_channel(&live_ch).await.unwrap_err();
        server.abort();
        assert!(matches!(
            err,
            ChannelError::Network(NetworkError::PermissionDenied)
        ));
        assert!(repo.get(&live_ch).unwrap().is_some());
    }
}
