//! anon_group façade — thin delegates to services.

use super::ChatterClient;

/// Core-owned settings state for a private group's roster.
pub struct PrivateGroupRoster {
    pub name: String,
    pub is_owner: bool,
    pub can_manage_members: bool,
    pub can_invite: bool,
    pub can_leave: bool,
    pub blocked: bool,
    pub member_count: i32,
    pub invited_count: i32,
    pub members: Vec<PrivateGroupMemberRow>,
}

pub struct PrivateGroupMemberRow {
    pub user_id: String,
    pub display_name: String,
    pub role: &'static str,
    pub avatar: Option<Vec<u8>>,
    pub can_make_owner: bool,
    pub invited: bool,
    pub can_block: bool,
    pub blocked: bool,
}

impl ChatterClient {
    pub fn private_group_settings_roster(
        &self,
        group_id: crate::domain::anon_group::AnonGroupId,
    ) -> Option<PrivateGroupRoster> {
        let group = self.get_anon_group(&group_id)?;
        let current_user_id = self.session_current_user_id()?;
        let channel_id: crate::domain::ids::ChannelId = group_id.into();
        let blocked_members = self.anon_group_blocked_members(&group_id);
        let is_owner = group.status.can_send() && group.is_current_user_owner(&current_user_id);
        let members: Vec<_> = self
            .get_anon_group_members(&group_id)
            .into_iter()
            .map(|member| {
                let is_me = member.user_id == current_user_id;
                let invited = member.mailbox_pk.is_none();
                PrivateGroupMemberRow {
                    display_name: self.display_name_in(
                        &crate::domain::message::ConversationType::AnonGroup,
                        &channel_id,
                        &member.user_id,
                    ),
                    user_id: member.user_id.to_string(),
                    role: member.role.as_str(),
                    avatar: member.avatar,
                    can_make_owner: is_owner && !is_me && !invited,
                    invited,
                    can_block: !is_me,
                    blocked: blocked_members.contains(&member.user_id),
                }
            })
            .collect();
        let invited_count = members.iter().filter(|member| member.invited).count() as i32;
        let member_count = members.len() as i32 - invited_count;
        Some(PrivateGroupRoster {
            is_owner,
            can_manage_members: group.status.can_send() && group.can_manage_members(),
            can_invite: self.can_invite_to_anon_group(&group_id),
            can_leave: self.can_leave_anon_group(&group_id),
            blocked: group.is_blocked(),
            name: group.name,
            member_count,
            invited_count,
            members,
        })
    }

    /// Whether this account may invite people into `group_id`: the same rule
    /// `AnonGroupService::require_invitation_owner` enforces when sending (V1
    /// invitations are owner-only, `AnonGroupRole::can_invite`), plus a group
    /// we can still send to. Unknown group or no session: no.
    pub fn can_invite_to_anon_group(
        &self,
        group_id: &crate::domain::anon_group::AnonGroupId,
    ) -> bool {
        let Some(me) = self.session_current_user_id() else {
            return false;
        };
        self.get_anon_group(group_id).is_some_and(|g| {
            g.status.can_send() && !g.is_blocked() && g.owner_id == me && g.my_role.can_invite()
        })
    }

    // ── Anon group façade ────────────────────────────────────────────────

    pub fn list_anon_groups(
        &self,
    ) -> Result<
        Vec<crate::domain::anon_group::AnonGroup>,
        crate::services::anon_group::AnonGroupError,
    > {
        self.anon_groups().list_groups()
    }

    /// Anon groups to list loose in the sidebar: anything filed into a custom
    /// section is excluded, because it renders inside that folder instead — it
    /// used to render in BOTH. Same rule `sidebar_channels` and the DM sidebar
    /// already apply; private groups were the one list that never got it, so a
    /// foldered group showed twice and stayed doubled across restarts.
    pub fn sidebar_private_groups(&self) -> Vec<crate::domain::anon_group::AnonGroup> {
        let sectioned = self
            .sections()
            .all_sectioned_conversation_ids()
            .unwrap_or_default();
        self.list_anon_groups()
            .unwrap_or_default()
            .into_iter()
            .filter(|g| !sectioned.contains(&g.id.to_string()))
            .collect()
    }

    pub fn get_anon_group(
        &self,
        group_id: &crate::domain::anon_group::AnonGroupId,
    ) -> Option<crate::domain::anon_group::AnonGroup> {
        self.anon_groups().get_group(group_id).ok().flatten()
    }

    pub fn get_anon_group_members(
        &self,
        group_id: &crate::domain::anon_group::AnonGroupId,
    ) -> Vec<crate::domain::anon_group::AnonGroupMember> {
        self.anon_groups().get_members(group_id).unwrap_or_default()
    }

    /// Joined members and pending invitees for the private-group header.
    pub fn anon_group_member_counts(
        &self,
        group_id: &crate::domain::anon_group::AnonGroupId,
    ) -> (i32, i32) {
        self.anon_groups()
            .member_counts(group_id)
            .map(|(joined, invited)| {
                (
                    i32::try_from(joined).unwrap_or(i32::MAX),
                    i32::try_from(invited).unwrap_or(i32::MAX),
                )
            })
            .unwrap_or_default()
    }

    /// Whether to offer Leave for a private group: not to its owner while
    /// others remain (they must make someone else owner first).
    pub fn can_leave_anon_group(&self, group_id: &crate::domain::anon_group::AnonGroupId) -> bool {
        self.anon_groups().can_leave(group_id)
    }

    /// Members blocked within `group_id` on this device.
    pub fn anon_group_blocked_members(
        &self,
        group_id: &crate::domain::anon_group::AnonGroupId,
    ) -> Vec<crate::domain::ids::UserId> {
        self.anon_groups()
            .get_blocked_users(group_id)
            .unwrap_or_default()
    }

    pub fn get_anon_group_member_display_name(
        &self,
        group_id: &crate::domain::anon_group::AnonGroupId,
        user_id: &crate::domain::ids::UserId,
    ) -> Option<String> {
        self.anon_groups()
            .get_member_display_name(group_id, user_id)
            .ok()
            .flatten()
    }

    pub fn get_anon_group_member_avatar(
        &self,
        group_id: &crate::domain::anon_group::AnonGroupId,
        user_id: &crate::domain::ids::UserId,
    ) -> Option<Vec<u8>> {
        self.anon_groups()
            .get_member_avatar(group_id, user_id)
            .ok()
            .flatten()
    }

    /// Build the synthetic system `Message` shown for an anon-group membership
    /// join. The membership event arrives as bare metadata; constructing the
    /// domain `Message` is core's job, not the UI's.
    pub fn anon_group_system_message(
        &self,
        group_id: crate::domain::anon_group::AnonGroupId,
        actor_id: crate::domain::ids::UserId,
        content: crate::domain::message::SystemMessage,
    ) -> crate::domain::message::Message {
        use crate::domain::ids::MessageId;
        use crate::domain::message::{ConversationType, Message, MessageContent};
        let now = chrono::Utc::now();
        Message {
            id: MessageId::new(),
            conversation_id: group_id.into(),
            conversation_type: ConversationType::AnonGroup,
            sender_id: Some(actor_id),
            device_id: None,
            content: MessageContent::System(content),
            encrypted_content: None,
            thread_id: None,
            reply_to: None,
            reply_to_author_id: None,
            reply_to_text: None,
            reply_to_thumbnail: None,
            reply_to_thumbnail_mime: None,
            attachments: Vec::new(),
            is_pinned: false,
            is_edited: false,
            is_deleted: false,
            is_read: true,
            sent_at: now.timestamp_nanos_opt().unwrap_or(0) as u64,
            created_at: now,
            updated_at: now,
            edited_at: None,
            reaction_counts: Vec::new(),
            current_user_reactions: Vec::new(),
            mentioned_integrations: Vec::new(),
            targets_ai_bot: false,
            delivery_status: String::new(),
            failure_reason: None,
        }
    }

    pub fn get_latest_anon_group_message(
        &self,
        group_id: &crate::domain::anon_group::AnonGroupId,
    ) -> Option<crate::domain::message::Message> {
        self.anon_groups()
            .get_latest_message(group_id)
            .ok()
            .flatten()
    }

    pub fn get_anon_group_messages_asc(
        &self,
        group_id: &crate::domain::anon_group::AnonGroupId,
        before: Option<&chrono::DateTime<chrono::Utc>>,
        limit: i32,
    ) -> Result<Vec<crate::domain::message::Message>, crate::services::anon_group::AnonGroupError>
    {
        let mut messages = self
            .anon_groups()
            .get_messages_asc(group_id, before, limit)?;
        // Join reaction counts here (keyed by sent_at) so callers render a
        // complete Message. Previously the UI issued a second call and merged —
        // duplicated across sidebar sites and a data-shaping leak into the view.
        let reactions = self
            .anon_groups()
            .get_all_reaction_counts(group_id)
            .unwrap_or_default();
        for msg in &mut messages {
            if let Some(counts) = reactions.get(&msg.sent_at) {
                msg.reaction_counts = counts
                    .iter()
                    .map(|(emoji, count)| crate::domain::message::ReactionCount {
                        emoji: emoji.clone(),
                        count: *count,
                    })
                    .collect();
            }
        }
        Ok(messages)
    }

    pub fn list_anon_group_pinned(
        &self,
        group_id: &crate::domain::anon_group::AnonGroupId,
    ) -> Vec<crate::domain::message::Message> {
        self.anon_groups().list_pinned(group_id).unwrap_or_default()
    }

    pub async fn refresh_expiring_group_mailboxes(
        &self,
    ) -> Result<
        Vec<crate::domain::anon_group::AnonGroupId>,
        crate::services::anon_group::AnonGroupError,
    > {
        self.anon_groups().refresh_expiring_group_mailboxes().await
    }

    /// Who can be invited to a private (anon) group: accepted friends and
    /// peers of ready anon DMs, de-duplicated, never this user, and — for an
    /// existing `group` — include live pending invitations as explicit retries.
    /// Confirmed members stay excluded. Read from local state,
    /// so there is no page cap on the friend list.
    ///
    /// In Shield mode friends are not offered — same rule as channel invites:
    /// only peers known anonymously (a friend who is also an anon-DM peer is
    /// still listed, as that anon peer).
    pub fn list_anon_group_invite_candidates(
        &self,
        group: Option<&crate::domain::anon_group::AnonGroupId>,
    ) -> Vec<AnonGroupInviteCandidate> {
        use crate::domain::ids::UserId;
        use std::collections::HashSet;

        let me = self.auth_state().get().current_user_id;
        let mut seen: HashSet<UserId> = me.into_iter().collect();
        let mut retries = HashSet::new();
        if let Some(group) = group {
            for member in self.get_anon_group_members(group) {
                if Some(member.user_id) != me
                    && self
                        .anon_groups()
                        .can_retry_pending_invitation(group, &member.user_id)
                        .unwrap_or(false)
                {
                    retries.insert(member.user_id);
                } else {
                    seen.insert(member.user_id);
                }
            }
        }

        let mut out = Vec::new();
        if !self.anon_mode_enabled() {
            for peer in self.listed_friends() {
                if seen.insert(peer) {
                    out.push(AnonGroupInviteCandidate {
                        user_id: peer,
                        display_name: self.display_name(&peer),
                        username: self.known_username(&peer).unwrap_or_default(),
                        is_anonymous: false,
                    });
                }
            }
        }
        for dm in self.list_anon_dm_ready_conversations() {
            if seen.insert(dm.peer_id) {
                out.push(AnonGroupInviteCandidate {
                    user_id: dm.peer_id,
                    display_name: dm
                        .peer_display_name
                        .unwrap_or_else(|| self.fallback_display_name(&dm.peer_id)),
                    username: String::new(),
                    is_anonymous: true,
                });
            }
        }
        for candidate in &mut out {
            if retries.contains(&candidate.user_id) {
                candidate.display_name = format!("{} — Retry invitation", candidate.display_name);
            }
        }
        out
    }

    pub async fn broadcast_profile_to_owned_groups(
        &self,
    ) -> Result<(), crate::services::anon_group::AnonGroupError> {
        self.anon_groups().broadcast_profile_to_owned_groups().await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn accept_anon_group_invite(
        &self,
        group_id: crate::domain::anon_group::AnonGroupId,
        group_name: String,
        owner_id: crate::domain::ids::UserId,
        inviter_id: crate::domain::ids::UserId,
        inviter_device_id: u32,
        inviter_mailbox_pk: [u8; 32],
        inviter_profile_key: Option<[u8; 32]>,
        inviter_display_name: Option<String>,
        inviter_avatar: Option<Vec<u8>>,
    ) -> Result<crate::domain::anon_group::AnonGroup, crate::services::anon_group::AnonGroupError>
    {
        let session = self.anon_group_invite_session()?;
        let send_session = crate::state::send_session::SendSession::capture(self.auth_state());
        crate::state::send_session::SEND_SESSION
            .scope(send_session, async {
                self.anon_groups()
                    .accept_invite_bound(
                        group_id,
                        group_name,
                        owner_id,
                        inviter_id,
                        inviter_device_id,
                        inviter_mailbox_pk,
                        inviter_profile_key,
                        inviter_display_name,
                        inviter_avatar,
                        None,
                        Some(&session),
                    )
                    .await
            })
            .await
    }

    pub fn list_pending_anon_group_invites(
        &self,
    ) -> Result<
        Vec<crate::storage::repositories::anon_group_repo::PendingAnonGroupInvite>,
        crate::services::anon_group::AnonGroupError,
    > {
        self.anon_groups().list_pending_invites()
    }

    pub(crate) fn anon_group_invite_session(
        &self,
    ) -> Result<
        crate::services::anon_group::InviteSession<'_>,
        crate::services::anon_group::AnonGroupError,
    > {
        let snapshot = self.auth_state().get();
        Ok(crate::services::anon_group::InviteSession {
            auth: self.auth_state(),
            lifecycle: &self.auth_lifecycle_lock,
            user: snapshot
                .current_user_id
                .ok_or(crate::services::anon_group::AnonGroupError::NotLoggedIn)?,
            revision: snapshot.session_revision,
        })
    }

    pub async fn accept_pending_anon_group_invite(
        &self,
        group_id: crate::domain::anon_group::AnonGroupId,
    ) -> Result<crate::domain::anon_group::AnonGroup, crate::services::anon_group::AnonGroupError>
    {
        let session = self.anon_group_invite_session()?;
        let send_session = crate::state::send_session::SendSession::capture(self.auth_state());
        let invite = {
            let _admission = session.admit().await?;
            self.anon_groups()
                .anon_group_repo
                .get_pending_invite(&group_id)?
                .ok_or_else(|| {
                    crate::services::anon_group::AnonGroupError::InvalidData(
                        "Invitation no longer pending".into(),
                    )
                })?
        };
        crate::state::send_session::SEND_SESSION
            .scope(
                send_session,
                self.anon_groups()
                    .accept_pending_invite_bound(invite, Some(&session)),
            )
            .await
    }

    pub async fn decline_pending_anon_group_invite(
        &self,
        group_id: &crate::domain::anon_group::AnonGroupId,
    ) -> Result<(), crate::services::anon_group::AnonGroupError> {
        let session = self.anon_group_invite_session()?;
        let send_session = crate::state::send_session::SendSession::capture(self.auth_state());
        crate::state::send_session::SEND_SESSION
            .scope(
                send_session,
                self.anon_groups()
                    .decline_pending_invite_bound(group_id, Some(&session)),
            )
            .await
    }
}

/// A row of the private-group invite picker; see
/// [`ChatterClient::list_anon_group_invite_candidates`].
#[derive(Debug, Clone)]
pub struct AnonGroupInviteCandidate {
    pub user_id: crate::domain::ids::UserId,
    pub display_name: String,
    /// Complete lookup handle for an identified friend, empty when unknown.
    pub username: String,
    /// Reached through an anon DM rather than a server friendship.
    pub is_anonymous: bool,
}
