use super::*;

impl ChatterClient {
    // ── Events ──────────────────────────────────────────────────────────

    pub fn event_bus(&self) -> &EventBus {
        &self.services.event_bus
    }

    pub fn subscribe_events(&self) -> tokio::sync::broadcast::Receiver<DomainEvent> {
        self.services.event_bus.subscribe_domain()
    }

    /// Coalesced hints from the existing user-event connection. The receiver
    /// owns the fan-out task; no new server subscription is opened.
    pub fn subscribe_update_checks(&self) -> tokio::sync::watch::Receiver<u64> {
        update_check_stream(self.services.event_bus.subscribe_domain())
    }

    // ── Typed event streams (UI-facing, narrow) ─────────────────────────
    //
    // UI crates must not call `subscribe_domain()` directly. These helpers
    // filter the raw DomainEvent bus into focused payload types from
    // [`crate::client::events`] so each UI site only sees the variants it
    // cares about. Each call spawns a dedicated fan-out task tied to the
    // subscription's lifetime (tasks exit when the receiver is dropped and
    // the next filter attempt fails to publish).

    /// Subscribe to anonymous DM request / acceptance / init events.
    ///
    /// Filters `DomainEvent::AnonDmRequestReceived`, `AnonDmRequestAccepted`,
    /// and `AnonDmInitReceived` into the typed [`events::AnonDmRequestEvent`].
    pub fn subscribe_anon_dm_requests(
        &self,
    ) -> tokio::sync::broadcast::Receiver<events::AnonDmRequestEvent> {
        let (tx, rx) = tokio::sync::broadcast::channel::<events::AnonDmRequestEvent>(32);
        let mut src = self.services.event_bus.subscribe_domain();
        tokio::spawn(async move {
            loop {
                match src.recv().await {
                    Ok(DomainEvent::AnonDmRequestReceived {
                        conversation_id,
                        sender_id,
                        sender_mailbox_pk,
                        intro_message,
                        profile_key,
                        sender_display_name,
                        sender_avatar,
                    }) => {
                        if tx
                            .send(events::AnonDmRequestEvent::Received {
                                conversation_id,
                                sender_id,
                                sender_mailbox_pk,
                                intro_message,
                                profile_key,
                                sender_display_name,
                                sender_avatar,
                            })
                            .is_err()
                        {
                            break;
                        }
                    }
                    Ok(DomainEvent::AnonDmRequestAccepted {
                        conversation_id,
                        peer_id,
                        peer_mailbox_pk,
                        profile_key,
                        peer_display_name,
                        peer_avatar,
                    }) => {
                        if tx
                            .send(events::AnonDmRequestEvent::Accepted {
                                conversation_id,
                                peer_id,
                                peer_mailbox_pk,
                                profile_key,
                                peer_display_name,
                                peer_avatar,
                            })
                            .is_err()
                        {
                            break;
                        }
                    }
                    Ok(DomainEvent::AnonDmInitReceived {
                        conversation_id,
                        sender_id,
                        sender_device_id: _,
                        sender_display_name,
                        sender_avatar,
                        peer_mailbox_pk,
                        peer_identity_key,
                        peer_delivery_token,
                        intro_message,
                        server_timestamp,
                    }) => {
                        if tx
                            .send(events::AnonDmRequestEvent::Init {
                                conversation_id,
                                sender_id,
                                sender_display_name,
                                sender_avatar,
                                peer_mailbox_pk,
                                peer_identity_key,
                                peer_delivery_token,
                                intro_message,
                                server_timestamp,
                            })
                            .is_err()
                        {
                            break;
                        }
                    }
                    Ok(_) => {}
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                        tracing::warn!(skipped = n, "subscribe_anon_dm_requests lagged");
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
        });
        rx
    }

    /// Subscribe to anonymous group invite events.
    pub fn subscribe_anon_group_invites(
        &self,
    ) -> tokio::sync::broadcast::Receiver<events::AnonGroupInviteEvent> {
        let (tx, rx) = tokio::sync::broadcast::channel::<events::AnonGroupInviteEvent>(16);
        let mut src = self.services.event_bus.subscribe_domain();
        tokio::spawn(async move {
            loop {
                match src.recv().await {
                    Ok(DomainEvent::AnonGroupInviteReceived {
                        group_id,
                        group_name,
                        inviter_id,
                        inviter_device_id,
                        inviter_mailbox_pk,
                        profile_key,
                        inviter_display_name,
                        inviter_avatar,
                    }) => {
                        if tx
                            .send(events::AnonGroupInviteEvent {
                                group_id,
                                group_name,
                                inviter_id,
                                inviter_device_id,
                                inviter_mailbox_pk,
                                profile_key,
                                inviter_display_name,
                                inviter_avatar,
                            })
                            .is_err()
                        {
                            break;
                        }
                    }
                    Ok(_) => {}
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                        tracing::warn!(skipped = n, "subscribe_anon_group_invites lagged");
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
        });
        rx
    }

    /// Subscribe to call key exchange events (PFS answer + group key distribution).
    pub fn subscribe_call_key_events(
        &self,
    ) -> tokio::sync::broadcast::Receiver<events::CallKeyEvent> {
        let (tx, rx) = tokio::sync::broadcast::channel::<events::CallKeyEvent>(16);
        let mut src = self.services.event_bus.subscribe_domain();
        tokio::spawn(async move {
            loop {
                match src.recv().await {
                    Ok(DomainEvent::CallKeyAnswerReceived {
                        call_id,
                        peer_id,
                        ephemeral_public_key,
                        pq_ciphertext,
                    }) => {
                        if tx
                            .send(events::CallKeyEvent::AnswerReceived {
                                call_id,
                                peer_id,
                                ephemeral_public_key,
                                pq_ciphertext,
                            })
                            .is_err()
                        {
                            break;
                        }
                    }
                    Ok(_) => {}
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                        tracing::warn!(skipped = n, "subscribe_call_key_events lagged");
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
        });
        rx
    }

    /// Subscribe to remote call hangup events (peer ended the call).
    pub fn subscribe_remote_call_hangups(
        &self,
    ) -> tokio::sync::broadcast::Receiver<events::RemoteCallHangup> {
        let (tx, rx) = tokio::sync::broadcast::channel::<events::RemoteCallHangup>(16);
        let mut src = self.services.event_bus.subscribe_domain();
        tokio::spawn(async move {
            loop {
                match src.recv().await {
                    Ok(DomainEvent::CallHangupReceived {
                        call_id,
                        peer_id,
                        reason,
                    }) => {
                        if tx
                            .send(events::RemoteCallHangup {
                                call_id,
                                peer_id,
                                reason,
                            })
                            .is_err()
                        {
                            break;
                        }
                    }
                    Ok(_) => {}
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                        tracing::warn!(skipped = n, "subscribe_remote_call_hangups lagged");
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
        });
        rx
    }

    /// Record a keystroke in `conversation`. The core state machine decides
    /// whether this fires a new STARTED, resets the pause timer, or is
    /// throttled. UI callers must NOT manage typing timers themselves.
    pub fn typing_bump(self: &Arc<Self>, conversation: crate::state::ActiveConversation) {
        // Skip typing-to-self (DM mirrors are irrelevant signal noise).
        if let crate::state::ActiveConversation::ServerDm { peer_id } = &conversation {
            if let Some(user_id) = self.services.auth_state.get().current_user_id {
                if peer_id == &user_id {
                    return;
                }
            }
        }
        if matches!(conversation, crate::state::ActiveConversation::None) {
            return;
        }
        let handle = self.conversation(conversation);
        self.outgoing_typing.bump(handle);
    }

    /// User stopped typing explicitly (compose cleared, message sent, ESC).
    /// Sends STOPPED and cancels timers if typing was active.
    pub fn typing_clear(self: &Arc<Self>) {
        let client = Arc::clone(self);
        self.outgoing_typing
            .clear(move |conversation| Some(client.conversation(conversation.clone())));
    }
}

fn update_check_stream(
    mut events: tokio::sync::broadcast::Receiver<DomainEvent>,
) -> tokio::sync::watch::Receiver<u64> {
    let (tx, rx) = tokio::sync::watch::channel(0u64);
    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = tx.closed() => break,
                event = events.recv() => match event {
                    Ok(DomainEvent::UpdateCheckRequested) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                        tx.send_modify(|revision| *revision = revision.wrapping_add(1));
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    _ => {}
                }
            }
        }
    });
    rx
}

#[cfg(test)]
mod update_check_tests {
    use super::*;
    use std::time::Duration;

    #[tokio::test(start_paused = true)]
    async fn hints_and_lag_request_checks_and_drop_stops_fanout() {
        let (bus, events) = tokio::sync::broadcast::channel(1);
        // Overflow before the task starts: lag itself must request a check.
        bus.send(DomainEvent::UpdateCheckRequested).unwrap();
        bus.send(DomainEvent::UpdateCheckRequested).unwrap();
        let mut checks = update_check_stream(events);
        tokio::task::yield_now().await;
        assert_eq!(*checks.borrow_and_update(), 2);
        bus.send(DomainEvent::UpdateCheckRequested).unwrap();
        checks.changed().await.unwrap();
        assert_eq!(*checks.borrow_and_update(), 3);
        bus.send(DomainEvent::AttachmentUploadProgress {
            attachment_id: crate::domain::AttachmentId::new(),
            state: crate::inbox::handlers::AttachmentUploadState::Queued,
        })
        .unwrap();
        assert!(
            tokio::time::timeout(Duration::from_secs(1), checks.changed())
                .await
                .is_err()
        );
        assert_eq!(*checks.borrow(), 3);
        drop(checks);
        tokio::time::timeout(Duration::from_secs(1), async {
            while bus.receiver_count() != 0 {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .expect("fanout retained its source after receiver dropped");
    }
}
