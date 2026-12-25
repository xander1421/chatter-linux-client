use super::*;

/// The owner drains dispatched setup and rolls it back before releasing its gate.
#[cfg(feature = "media")]
#[derive(Clone, Default)]
pub struct CallStartAttempt {
    pub(crate) shield_confirmed: bool,
    cancelled: std::sync::Arc<std::sync::atomic::AtomicBool>,
    notify: std::sync::Arc<tokio::sync::Notify>,
}
#[cfg(feature = "media")]
impl CallStartAttempt {
    pub fn new(shield_confirmed: bool) -> Self {
        Self {
            shield_confirmed,
            ..Self::default()
        }
    }

    pub fn cancel(&self) {
        self.cancelled
            .store(true, std::sync::atomic::Ordering::SeqCst);
        self.notify.notify_one();
    }
    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(std::sync::atomic::Ordering::SeqCst)
    }
    pub(crate) fn same_owner(&self, other: &Self) -> bool {
        std::sync::Arc::ptr_eq(&self.cancelled, &other.cancelled)
    }
    pub async fn cancelled(&self) {
        loop {
            let notified = self.notify.notified();
            if self.is_cancelled() {
                return;
            }
            notified.await;
        }
    }
}
#[cfg(feature = "media")]
tokio::task_local! { pub(crate) static START_ATTEMPT: CallStartAttempt; }
pub(crate) fn start_cancelled() -> bool {
    #[cfg(feature = "media")]
    {
        START_ATTEMPT
            .try_with(CallStartAttempt::is_cancelled)
            .unwrap_or(false)
    }
    #[cfg(not(feature = "media"))]
    {
        false
    }
}

impl CallSignalingService {
    #[cfg(feature = "media")]
    pub(crate) fn own_start(
        &self,
        attempt: crate::services::call_signaling::CallStartAttempt,
    ) -> StartAttemptOwner {
        *self.inflight_start.lock() = Some(attempt);
        StartAttemptOwner(self.inflight_start.clone())
    }
    #[cfg(feature = "media")]
    pub(crate) async fn rollback_registered_attempt(
        &self,
        attempt: &crate::services::call_signaling::CallStartAttempt,
        worker: &CallWorkerHandle,
    ) {
        let ids: Vec<String> = self
            .start_attempts
            .lock()
            .iter()
            .filter(|(_, token)| token.same_owner(attempt))
            .map(|(id, _)| id.clone())
            .collect();
        for id in ids {
            self.rollback_start(&id, false, worker).await;
        }
    }

    #[cfg(feature = "media")]
    pub(crate) fn register_start_attempt(&self, id: &str) {
        if let Ok(attempt) = crate::services::call_signaling::START_ATTEMPT.try_with(Clone::clone) {
            let mut attempts = self.start_attempts.lock();
            attempts.retain(|_, a| a.is_cancelled());
            self.start_groups
                .lock()
                .retain(|id| attempts.contains_key(id));
            attempts.insert(id.to_string(), attempt);
        }
    }
    #[cfg(feature = "media")]
    pub(crate) fn register_group_start_attempt(&self, id: &str) {
        self.register_start_attempt(id);
        self.start_groups.lock().insert(id.to_string());
    }
    #[cfg(feature = "media")]
    pub(crate) fn start_was_cancelled(&self, id: &str) -> bool {
        self.start_attempts
            .lock()
            .get(id)
            .is_some_and(|a| a.is_cancelled())
    }

    #[cfg(feature = "media")]
    pub(crate) fn completion_attempt(
        &self,
        id: &str,
    ) -> Option<crate::services::call_signaling::CallStartAttempt> {
        self.start_attempts.lock().get(id).cloned()
    }

    #[cfg(feature = "media")]
    pub(crate) fn cancel_start(&self, id: &str) -> bool {
        if let Some(attempt) = self.start_attempts.lock().get(id) {
            attempt.cancel();
            true
        } else {
            false
        }
    }

    /// Register an incoming-call accept attempt so hangup during "Answering..."
    /// cancels it synchronously. A fresh attempt replaces any prior cancelled
    /// entry for the same `id` (e.g. rejoining a group call later).
    #[cfg(feature = "media")]
    pub(crate) fn register_accept_attempt(
        &self,
        id: &str,
        attempt: crate::services::call_signaling::CallStartAttempt,
    ) {
        let mut attempts = self.accept_attempts.lock();
        // Keep active in-flight attempts and prune stale cancelled markers for
        // other calls once a fresh accept begins.
        attempts.retain(|k, a| k == id || !a.is_cancelled());
        attempts.insert(id.to_string(), attempt);
    }

    /// Synchronously cancel an in-flight accept for `id`.
    #[cfg(feature = "media")]
    pub(crate) fn cancel_accept(&self, id: &str) -> bool {
        let attempts = self.accept_attempts.lock();
        if let Some(attempt) = attempts.get(id) {
            let was_active = !attempt.is_cancelled();
            attempt.cancel();
            was_active
        } else {
            false
        }
    }

    /// Synchronously cancel every active in-flight incoming accept.
    /// Returns `true` if at least one non-cancelled in-flight accept was cancelled.
    #[cfg(feature = "media")]
    pub(crate) fn cancel_all_pending_accepts(&self) -> bool {
        let attempts = self.accept_attempts.lock();
        let mut cancelled_any = false;
        for attempt in attempts.values() {
            if !attempt.is_cancelled() {
                attempt.cancel();
                cancelled_any = true;
            }
        }
        cancelled_any
    }

    #[cfg(feature = "media")]
    pub(crate) fn accept_was_cancelled(&self, id: &str) -> bool {
        self.accept_attempts
            .lock()
            .get(id)
            .is_some_and(|a| a.is_cancelled())
    }

    /// Linearization point for completing an incoming accept.
    ///
    /// Atomically checks cancellation under `accept_attempts`:
    /// - returns `true` and removes `id` iff `attempt` was not cancelled
    ///   (any later `end_active_call` will see `orchestrator.active` and tear down normally);
    /// - returns `false` if `attempt` was cancelled (caller MUST roll back).
    #[cfg(feature = "media")]
    pub(crate) fn finish_accept_attempt(
        &self,
        id: &str,
        attempt: &crate::services::call_signaling::CallStartAttempt,
    ) -> bool {
        let mut attempts = self.accept_attempts.lock();
        if attempt.is_cancelled() || attempts.get(id).is_some_and(|a| a.is_cancelled()) {
            attempt.cancel();
            return false;
        }
        if attempts.get(id).is_some_and(|a| a.same_owner(attempt)) {
            attempts.remove(id);
        }
        true
    }

    #[cfg(feature = "media")]
    pub(crate) fn remove_unfailed_accept_attempt(
        &self,
        id: &str,
        attempt: &crate::services::call_signaling::CallStartAttempt,
    ) {
        let mut attempts = self.accept_attempts.lock();
        if attempts
            .get(id)
            .is_some_and(|a| a.same_owner(attempt) && !a.is_cancelled())
        {
            attempts.remove(id);
        }
    }

    /// Roll back only the named setup; delayed cleanup cannot disconnect a
    /// replacement room. Signaling and server notification are best effort.
    #[cfg(feature = "media")]
    pub(crate) async fn rollback_start(
        &self,
        call_id: &str,
        is_video: bool,
        worker: &CallWorkerHandle,
    ) {
        let id = &call_id.to_string();
        let pending = {
            let mut slot = self.pending_dm_call.lock();
            if slot.as_ref().is_some_and(|p| p.call_id.to_string() == *id) {
                slot.take()
            } else {
                None
            }
        };
        if let Some(pending) = pending {
            let _ = tokio::time::timeout(
                std::time::Duration::from_secs(3),
                self.send_call_hangup_to(&pending.peer_id, id, CallHangupReason::Normal),
            )
            .await;
        } else if !self.start_groups.lock().contains(id) {
            if let Some(call) = worker
                .active_call()
                .await
                .filter(|c| c.id.to_string() == *id)
            {
                let _ = tokio::time::timeout(
                    std::time::Duration::from_secs(3),
                    self.send_call_hangup(&call.channel_id, id, CallHangupReason::Normal),
                )
                .await;
            }
        }
        // A channel host may already have sent some rings before cancellation.
        // Cancel those named rings without advertising any later STARTED event.
        if self.start_groups.lock().contains(id) {
            if let Some(call) = worker
                .active_call()
                .await
                .filter(|c| c.id.to_string() == *id)
            {
                if self.is_current_user(&call.initiator_id) {
                    let notify = async {
                        self.cancel_channel_start_rings(&call.channel_id, &call.initiator_id, id)
                            .await;
                        let _ = self
                            .message_service
                            .post_channel_call_event(
                                &call.channel_id,
                                id,
                                crate::services::message::ChannelCallPhase::Ended,
                                0,
                                is_video,
                            )
                            .await;
                    };
                    let _ = tokio::time::timeout(std::time::Duration::from_secs(3), notify).await;
                }
            }
        }
        worker.rollback_setup(CallHandle::from(id.as_str())).await;
        self.start_attempts.lock().remove(id);
        self.start_groups.lock().remove(id);
        worker.orch_mark_ended(CallHandle::from(id.as_str()), CallEndReason::LocalHangup);
    }

    #[cfg(feature = "media")]
    pub(crate) async fn cancel_channel_start_rings(
        &self,
        channel: &ChannelId,
        initiator: &UserId,
        call_id: &str,
    ) {
        match self
            .message_service
            .channel_send_requires_encryption(channel)
        {
            Ok(true) => {
                let content =
                    crate::services::gateway::builders::build_channel_call_cancel(call_id, channel);
                if let Err(error) = self
                    .message_service
                    .send_control(channel, content, None)
                    .await
                {
                    tracing::debug!(%error, "Private channel call ring cancellation failed");
                }
            }
            Ok(false) => {
                if let Ok(members) = self.channel_service.get_all_channel_members(channel).await {
                    for member in members {
                        if member.user_id != *initiator {
                            let _ = self
                                .send_call_hangup_to(
                                    &member.user_id,
                                    call_id,
                                    CallHangupReason::Normal,
                                )
                                .await;
                        }
                    }
                }
            }
            Err(error) => tracing::debug!(%error, "Channel call cancellation has no trusted route"),
        }
    }

    /// Store a pending outgoing DM call.
    /// Called only after the client has serialized credential teardown and
    /// stopped old producers. Dropping invite buffers zeroizes retained keys.
    pub(crate) fn clear_call_session(&self) {
        self.pending_dm_call.lock().take();
        #[cfg(feature = "media")]
        {
            if let Some(attempt) = self.inflight_start.lock().take() {
                attempt.cancel();
            }
            let mut attempts = self.start_attempts.lock();
            for attempt in attempts.values() {
                attempt.cancel();
            }
            attempts.clear();
            let mut accepts = self.accept_attempts.lock();
            for attempt in accepts.values() {
                attempt.cancel();
            }
            accepts.clear();
        }
        #[cfg(feature = "media")]
        self.start_groups.lock().clear();
        self.group_call_invites.lock().clear();
        self.group_key_wait.lock().take();
        self.last_key_sent.lock().take();
    }
}
