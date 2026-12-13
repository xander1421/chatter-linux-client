//! Account notifications and channel-owned server records. Never changes local
//! encrypted call history or treats server call events as signaling authority.
use crate::error::NetworkError;
use crate::network::grpc::GrpcClientPool;
use chrono::{DateTime, Datelike, Local, Utc};
use std::collections::HashSet;

#[derive(Clone, Debug, Default)]
pub struct RecordRow {
    pub id: String,
    pub title: String,
    pub body: String,
    pub primary: String,
    pub secondary: String,
    pub created_at_ns: u64,
}

#[derive(Clone, Debug, Default)]
pub struct RecordDetail {
    pub title: String,
    pub body: String,
    pub created_at_ns: u64,
    /// Device a device-linked notification names; 0 for every other record.
    pub device_id: u32,
}

#[derive(Clone, Default)]
pub struct RecordPage {
    pub rows: Vec<RecordRow>,
    pub notifications: Vec<NotificationRow>,
    pub next: String,
}

#[derive(Clone, Debug, Default)]
pub struct NotificationRow {
    pub id: String,
    pub title: String,
    pub body: String,
    pub actor_id: String,
    pub avatar: Option<Vec<u8>>,
    pub device_id: u32,
    pub channel_id: String,
    pub kind: String,
    pub when: String,
    pub read: bool,
    /// Old acceptance events stay actionable as unread but lose the new-event emphasis.
    pub quiet: bool,
    pub status: String,
}

fn relative_time(timestamp: u64) -> String {
    let Some(at) = DateTime::from_timestamp((timestamp / 1_000_000_000) as i64, 0) else {
        return String::new();
    };
    let now = Local::now();
    let seconds = now.timestamp().max(0).saturating_sub(at.timestamp()) as u64;
    match seconds {
        0..=59 => chatter_i18n::tr("Now"),
        60..=3599 => chatter_i18n::trf("{}m", &[&(seconds / 60)]),
        3600..=14399 => chatter_i18n::trf("{}h", &[&(seconds / 3600)]),
        _ => sidebar_time_at(at, now),
    }
}

/// Short local dates used by the chat list and notification inbox.
pub fn sidebar_time_at(at: DateTime<Utc>, now: DateTime<Local>) -> String {
    let local = at.with_timezone(&Local);
    let days = (now.date_naive() - local.date_naive()).num_days();
    match days {
        ..=0 => local.format("%H:%M").to_string(),
        1 => chatter_i18n::tr("Yesterday"),
        2..=6 => crate::util::time::weekday_abbrev(local.weekday()),
        _ if local.year() == now.year() => {
            crate::util::time::format_month_day(local.month(), local.day())
        }
        _ => crate::util::time::format_month_day_year(local.month(), local.day(), local.year()),
    }
}

fn offset(cursor: &str) -> Result<i32, NetworkError> {
    if cursor.is_empty() {
        return Ok(0);
    }
    cursor
        .parse::<i32>()
        .ok()
        .filter(|n| *n >= 0)
        .ok_or_else(|| NetworkError::InvalidRequest("Invalid page cursor".into()))
}

/// The notification has no friend-request ID, so its current relationship
/// cannot establish the outcome of an older request from the same person.
pub fn collapse_friend_requests(rows: &mut Vec<NotificationRow>) {
    let mut seen = HashSet::new();
    rows.retain(|row| {
        row.kind != "friend-request" || row.actor_id.is_empty() || seen.insert(row.actor_id.clone())
    });
}

/// Append a fetched page before rendering, preserving the first visible request
/// for each actor even when request history crosses a page boundary.
pub fn merge_pages(mut previous: RecordPage, mut next: RecordPage) -> RecordPage {
    previous.rows.append(&mut next.rows);
    previous.notifications.append(&mut next.notifications);
    collapse_friend_requests(&mut previous.notifications);
    previous.next = next.next;
    previous
}

fn device_linked_details(body: &str, metadata: &str) -> (String, u32) {
    let meta = serde_json::from_str::<serde_json::Value>(metadata).ok();
    let device_id = meta
        .as_ref()
        .and_then(|m| m.get("linked_device_id").or_else(|| m.get("device_id")))
        .and_then(|v| v.as_u64())
        .and_then(|id| u32::try_from(id).ok())
        .unwrap_or_default();
    let label = meta.as_ref().and_then(|m| {
        m.get("device_name")
            .or_else(|| m.get("device_info"))
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
    });
    let body = match label {
        Some(label) => chatter_i18n::trf("{} was linked to your account.", &[&label]),
        None => body.to_owned(),
    };
    (body, device_id)
}

fn notification_actor(actor_id: String, metadata: &str) -> String {
    if !actor_id.is_empty() {
        return actor_id;
    }
    serde_json::from_str::<serde_json::Value>(metadata)
        .ok()
        .and_then(|meta| {
            ["actor_id", "friend_id", "sender_id", "requester_id"]
                .iter()
                .find_map(|key| meta.get(key).and_then(|v| v.as_str()).map(str::to_owned))
        })
        .unwrap_or_default()
}

pub async fn page(
    pool: &GrpcClientPool,
    kind: &str,
    channel: &str,
    cursor: &str,
    user: &str,
) -> Result<RecordPage, NetworkError> {
    match kind {
        "notifications" => {
            let start = offset(cursor)?;
            let response = pool
                .notification_client()
                .list_notifications(false, vec![], 50, start)
                .await?;
            let end = start.saturating_add(response.notifications.len() as i32);
            let mut items = response.notifications;
            items.sort_by_key(|n| std::cmp::Reverse(n.created_at));
            let notifications = items
                .into_iter()
                .map(|n| {
                    let kind = match chatter_proto::chat_v1::NotificationType::try_from(n.r#type) {
                        Ok(chatter_proto::chat_v1::NotificationType::FriendRequest) => {
                            "friend-request"
                        }
                        Ok(chatter_proto::chat_v1::NotificationType::FriendAccepted) => {
                            "friend-accepted"
                        }
                        Ok(chatter_proto::chat_v1::NotificationType::ChannelInvite) => {
                            "channel-invite"
                        }
                        Ok(chatter_proto::chat_v1::NotificationType::Message) => "message",
                        Ok(chatter_proto::chat_v1::NotificationType::Mention) => "mention",
                        Ok(chatter_proto::chat_v1::NotificationType::Reply) => "reply",
                        Ok(chatter_proto::chat_v1::NotificationType::Reaction) => "reaction",
                        Ok(chatter_proto::chat_v1::NotificationType::DeviceLinked) => {
                            "device-linked"
                        }
                        _ => "other",
                    };
                    let (body, device_id) = if kind == "device-linked" {
                        device_linked_details(&n.body, &n.metadata)
                    } else {
                        (n.body, 0)
                    };
                    let (title, body) =
                        if kind == "friend-accepted" && n.title == "Friend request accepted" {
                            (body, chatter_i18n::tr("Your friend request was accepted"))
                        } else if kind == "friend-accepted" && n.actor_id.is_empty() {
                            if let Some((name, message)) = body.split_once(" · ") {
                                if message == "Your friend request was accepted" {
                                    (
                                        name.to_owned(),
                                        chatter_i18n::tr("Your friend request was accepted"),
                                    )
                                } else {
                                    (n.title, body)
                                }
                            } else {
                                (n.title, body)
                            }
                        } else {
                            (n.title, body)
                        };
                    let actor_id = if kind == "friend-request" || kind == "friend-accepted" {
                        notification_actor(n.actor_id, &n.metadata)
                    } else {
                        n.actor_id
                    };
                    let quiet = kind == "friend-accepted"
                        && Utc::now().timestamp().max(0) as u64
                            >= (n.created_at / 1_000_000_000).saturating_add(7 * 24 * 60 * 60);
                    NotificationRow {
                        id: n.id,
                        title,
                        body,
                        actor_id,
                        avatar: None,
                        device_id,
                        channel_id: n.channel_id,
                        kind: kind.into(),
                        when: relative_time(n.created_at),
                        read: n.read,
                        quiet,
                        status: String::new(),
                    }
                })
                .collect();
            Ok(RecordPage {
                next: if end < response.total_count && end > start {
                    end.to_string()
                } else {
                    String::new()
                },
                rows: Vec::new(),
                notifications,
            })
        }
        "integrations" => {
            let mut client = pool.integration_client();
            let installed = client.get_channel_integrations(channel).await?.integrations;
            let response = client
                .list_integrations(None, Some(cursor), Some(50))
                .await?;
            let installed_ids: std::collections::HashSet<_> =
                installed.iter().map(|i| i.id.clone()).collect();
            let mut rows = Vec::new();
            if cursor.is_empty() {
                rows.extend(installed.into_iter().map(|i| RecordRow {
                    secondary: if i.installed_by == user {
                        "Remove".into()
                    } else {
                        String::new()
                    },
                    id: i.id,
                    title: i.name,
                    body: if i.installed_by == user {
                        chatter_i18n::tr("Installed in this channel")
                    } else {
                        chatter_i18n::tr("Installed · managed by another owner")
                    },
                    primary: String::new(),
                    created_at_ns: 0,
                }));
            }
            rows.extend(
                response
                    .integrations
                    .into_iter()
                    .filter(|i| !installed_ids.contains(&i.id))
                    .map(|i| RecordRow {
                        id: i.id,
                        title: i.name,
                        body: chatter_i18n::tr("Available from your integrations"),
                        primary: "Install".into(),
                        secondary: String::new(),
                        created_at_ns: 0,
                    }),
            );
            Ok(RecordPage {
                rows,
                next: response.next_page_token,
                ..Default::default()
            })
        }
        "calls" => {
            let start = offset(cursor)?;
            let (calls, _, more) = pool
                .call_client()
                .list_channel_calls(channel, None, 50, start)
                .await?;
            let next = start.saturating_add(calls.len() as i32);
            Ok(RecordPage {
                next: if more && next > start {
                    next.to_string()
                } else {
                    String::new()
                },
                rows: calls
                    .into_iter()
                    .map(|c| {
                        let status = match chatter_proto::chat_v1::CallStatus::try_from(c.status) {
                            Ok(chatter_proto::chat_v1::CallStatus::Active) => {
                                chatter_i18n::tr("Active")
                            }
                            Ok(chatter_proto::chat_v1::CallStatus::Ended) => {
                                chatter_i18n::tr("Ended")
                            }
                            _ => chatter_i18n::tr("Unknown status"),
                        };
                        RecordRow {
                            id: c.id,
                            title: c.title,
                            body: status,
                            created_at_ns: c.created_at,
                            primary: "Details".into(),
                            ..Default::default()
                        }
                    })
                    .collect(),
                ..Default::default()
            })
        }
        _ => Err(NetworkError::InvalidRequest(
            "Unknown server record screen".into(),
        )),
    }
}

/// Fetch the current server record before showing its details. The list may
/// have changed since the user opened it.
pub async fn detail(
    pool: &GrpcClientPool,
    kind: &str,
    id: &str,
) -> Result<RecordDetail, NetworkError> {
    if id.is_empty() {
        return Err(NetworkError::InvalidRequest("Missing record ID".into()));
    }
    match kind {
        "notifications" => {
            let notification = pool
                .notification_client()
                .get_notification(id)
                .await?
                .notification
                .ok_or_else(|| {
                    NetworkError::InvalidRequest("Notification is unavailable".into())
                })?;
            let (body, device_id) = if notification.r#type
                == chatter_proto::chat_v1::NotificationType::DeviceLinked as i32
            {
                device_linked_details(&notification.body, &notification.metadata)
            } else {
                (notification.body, 0)
            };
            Ok(RecordDetail {
                title: if notification.title.is_empty() {
                    chatter_i18n::tr("Notification")
                } else {
                    notification.title
                },
                body,
                created_at_ns: notification.created_at,
                device_id,
            })
        }
        "calls" => {
            let call = pool.call_client().get_call_info(id).await?;
            let status = match chatter_proto::chat_v1::CallStatus::try_from(call.status) {
                Ok(chatter_proto::chat_v1::CallStatus::Active) => chatter_i18n::tr("In progress"),
                Ok(chatter_proto::chat_v1::CallStatus::Ended) => chatter_i18n::tr("Ended"),
                _ => chatter_i18n::tr("Unknown status"),
            };
            let participants = call
                .participants
                .iter()
                .map(|p| {
                    if p.display_name.is_empty() {
                        p.user_id.as_str()
                    } else {
                        p.display_name.as_str()
                    }
                })
                .collect::<Vec<_>>()
                .join(", ");
            let count = call.current_participant_count;
            let body = if participants.is_empty() {
                chatter_i18n::trf("{} · {} participants", &[&status, &count])
            } else {
                chatter_i18n::trf(
                    "{} · {} participants\n{}",
                    &[&status, &count, &participants],
                )
            };
            Ok(RecordDetail {
                title: if call.title.is_empty() {
                    chatter_i18n::tr("Call")
                } else {
                    call.title
                },
                body,
                created_at_ns: call.created_at,
                device_id: 0,
            })
        }
        _ => Err(NetworkError::InvalidRequest("Unknown record detail".into())),
    }
}

pub async fn action(
    pool: &GrpcClientPool,
    kind: &str,
    channel: &str,
    id: &str,
    action: &str,
) -> Result<(), NetworkError> {
    match (kind, action) {
        ("notifications", "Mark read") => {
            pool.notification_client()
                .mark_as_read(vec![id.into()])
                .await?;
        }
        ("notifications", "Delete") => {
            pool.notification_client().delete_notification(id).await?;
        }
        ("notifications", "Mark all read") => {
            pool.notification_client().mark_all_as_read(vec![]).await?;
        }
        ("integrations", "Install") => {
            pool.integration_client()
                .add_integration_to_channel(id, channel)
                .await?;
        }
        ("integrations", "Remove") => {
            pool.integration_client()
                .remove_integration_from_channel(id, channel)
                .await?;
        }
        _ => return Err(NetworkError::InvalidRequest("Unknown record action".into())),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn cursors_reject_negative_and_overflowing_offsets() {
        assert_eq!(offset("").unwrap(), 0);
        assert_eq!(offset("50").unwrap(), 50);
        for invalid in ["-1", "2147483648", "garbage"] {
            assert!(offset(invalid).is_err());
        }
    }
}
