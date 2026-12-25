use super::*;

/// An accepted incoming call, as the UI renders it — no orchestrator internals.
#[cfg(feature = "media")]
#[derive(Debug)]
pub enum AcceptedIncomingCall {
    /// Standard DM call (Signal-style ephemeral key exchange).
    Dm {
        setup: crate::domain::call::CallSetupResult,
        peer_id: crate::domain::ids::UserId,
        peer_name: String,
        is_video: bool,
    },
    /// Channel group call joined from its ring.
    Group {
        setup: crate::domain::call::CallSetupResult,
        /// The channel's name, for the call view and return-to-call bar.
        title: String,
    },
}

/// Presentation snapshot: membership comes from the live room, never Call::participants.

impl ChatterClient {
    /// Complete an outgoing DM call after receiving the peer's hybrid key answer.
    ///
    /// Returns verification data (emojis) for the UI.
    #[cfg(feature = "media")]
    pub async fn complete_dm_call(
        &self,
        peer_ephemeral_pk: [u8; 32],
        peer_pq_ciphertext: Vec<u8>,
        call_id: &str,
        peer_id: &crate::domain::ids::UserId,
    ) -> Result<crate::domain::call::CallSetupResult, ClientError> {
        let revision = self.auth_state().get().session_revision;
        self.complete_dm_call_for_session(
            peer_ephemeral_pk,
            peer_pq_ciphertext,
            call_id,
            peer_id,
            revision,
        )
        .await
    }

    /// Retain answer ownership before UI dispatch, even if logout clears its registry.
    #[cfg(feature = "media")]
    pub fn call_completion_attempt(&self, call_id: &str) -> Option<CallStartAttempt> {
        self.call_signaling().completion_attempt(call_id)
    }

    #[cfg(feature = "media")]
    pub async fn complete_dm_call_for_session(
        &self,
        peer_ephemeral_pk: [u8; 32],
        peer_pq_ciphertext: Vec<u8>,
        call_id: &str,
        peer_id: &crate::domain::ids::UserId,
        revision: u64,
    ) -> Result<crate::domain::call::CallSetupResult, ClientError> {
        if !self.call_session_is_current(revision) {
            return Err(ClientError::Validation("call session changed".into()));
        }
        self.require_shield_call_confirmation(
            self.call_signaling()
                .pending_dm_media_confirmed(call_id, peer_id),
        )?;
        let call_worker = self
            .call_service()
            .get()
            .ok_or_else(|| ClientError::Inbox("Call service not initialized".into()))?
            .for_presentation_session(revision);
        let result = self
            .call_signaling()
            .complete_dm_call(
                peer_ephemeral_pk,
                peer_pq_ciphertext,
                call_id,
                peer_id,
                self.signal(),
                &call_worker,
            )
            .await
            .map_err(|e| ClientError::Inbox(e.to_string()));
        if !self.call_session_is_current(revision) {
            return Err(ClientError::Validation("call session changed".into()));
        }
        result
    }

    /// Accept an incoming DM call: run hybrid X25519 + ML-KEM-768 encapsulation,
    /// derive call key, send answer, join call.
    ///
    /// Returns verification data (emojis) for the UI.
    #[cfg(feature = "media")]
    pub async fn accept_dm_call(
        &self,
        caller_ephemeral_pk: [u8; 32],
        caller_pq_ek: Vec<u8>,
        call_id: &str,
        caller_id: &crate::domain::ids::UserId,
        user_id: crate::domain::ids::UserId,
        shield_confirmed: bool,
    ) -> Result<crate::domain::call::CallSetupResult, ClientError> {
        self.require_shield_call_confirmation(shield_confirmed)?;
        let call_worker = self
            .call_service()
            .get()
            .ok_or_else(|| ClientError::Inbox("Call service not initialized".into()))?
            .with_media_confirmation(shield_confirmed);
        self.call_signaling()
            .accept_dm_call(
                caller_ephemeral_pk,
                caller_pq_ek,
                call_id,
                caller_id,
                self.signal(),
                &call_worker,
                user_id,
            )
            .await
            .map_err(|e| ClientError::Inbox(e.to_string()))
    }

    // ── High-level orchestrated accept / decline ─────────────────────────
    //
    // UI callbacks should call these instead of assembling the orchestrator
    // transitions + wire-level accept + mark-connected by hand. All call
    // state lives in the worker actor; the UI is a thin renderer.

    /// Accept a presented incoming call (the one the orchestrator fired
    /// `IncomingPresented` for). Routes the orchestrator transition, fires
    /// the wire-level hangup on the old active call when `replaces_active`,
    /// runs the appropriate accept flow (DM / group channel), and
    /// promotes the orchestrator's active slot on success.
    #[cfg(feature = "media")]
    pub async fn accept_presented_incoming_call(
        &self,
        call_id: &str,
        replaces_active: bool,
        shield_confirmed: bool,
    ) -> Result<AcceptedIncomingCall, ClientError> {
        self.accept_presented_incoming_call_in_session(
            call_id,
            replaces_active,
            self.auth_state().get().session_revision,
            shield_confirmed,
        )
        .await
    }

    #[cfg(feature = "media")]
    pub fn cancel_incoming_accept(&self, call_id: &str) -> bool {
        self.call_signaling().cancel_accept(call_id)
    }

    #[cfg(feature = "media")]
    pub fn incoming_accept_was_cancelled(&self, call_id: &str) -> bool {
        self.call_signaling().accept_was_cancelled(call_id)
    }

    /// Finish cleaning up an incoming accept cancelled during "Answering...":
    /// cancels the in-flight accept attempt immediately, then once the
    /// lifecycle lock is free, declines the ring if accept never consumed it
    /// (e.g. cancelled during a permission prompt) or tears down the active
    /// call if accept had just completed before the tap landed.
    #[cfg(feature = "media")]
    pub async fn finish_cancelled_accept(&self, call_id: &str, revision: u64) {
        self.call_signaling().cancel_accept(call_id);
        let _lifecycle = self.auth_lifecycle_lock.lock().await;
        if !self.call_session_is_current(revision) {
            return;
        }
        let Some(worker) = self.call_service().get() else {
            return;
        };
        // If accept never ran OrchAcceptPresented (e.g. cancelled while awaiting
        // permissions or auth_lifecycle_lock), withdraw + decline the ring.
        let _ = self
            .decline_presented_incoming_call_locked(worker, call_id)
            .await;
        // If accept completed right before cancellation landed, tear down that
        // exact call cleanly.
        if worker
            .active_call()
            .await
            .is_some_and(|c| c.id.to_string() == call_id)
        {
            if let Err(e) = self.end_active_call_inner(worker).await {
                tracing::error!(error = %e, call_id, "Failed to tear down cancelled accepted call");
            }
        }
    }

    #[cfg(feature = "media")]
    async fn leave_replaced_active_call(
        &self,
        worker: &CallWorkerHandle,
        replaced: &crate::services::call_worker::ReplacedActiveCall,
    ) {
        use crate::services::call_worker::OrchestratedCallKind;
        match replaced.kind {
            OrchestratedCallKind::DmStandard => {
                self.call_signaling()
                    .leave_replaced_dm_call(worker, &replaced.call, replaced.peer_id)
                    .await;
            }
            OrchestratedCallKind::GroupChannel => {
                self.call_signaling()
                    .leave_replaced_group_call(worker, &replaced.call)
                    .await;
            }
        }
    }

    #[cfg(feature = "media")]
    pub async fn accept_presented_incoming_call_in_session(
        &self,
        call_id: &str,
        replaces_active: bool,
        revision: u64,
        shield_confirmed: bool,
    ) -> Result<AcceptedIncomingCall, ClientError> {
        self.accept_presented_incoming_call_attempt(
            call_id,
            replaces_active,
            revision,
            CallStartAttempt::new(shield_confirmed),
        )
        .await
    }

    #[cfg(feature = "media")]
    pub async fn accept_presented_incoming_call_attempt(
        &self,
        call_id: &str,
        replaces_active: bool,
        revision: u64,
        attempt: CallStartAttempt,
    ) -> Result<AcceptedIncomingCall, ClientError> {
        tracing::info!(target: "call_setup::accept_core_begin", "Call setup diagnostic");
        let shield_confirmed = attempt.shield_confirmed;
        self.call_signaling()
            .register_accept_attempt(call_id, attempt.clone());
        if attempt.is_cancelled() {
            return Err(ClientError::CallEnded);
        }
        let _lifecycle = self.auth_lifecycle_lock.lock().await;
        tracing::info!(target: "call_setup::accept_lifecycle_acquired", "Call setup diagnostic");
        if !self.call_session_is_current(revision) {
            self.call_signaling()
                .remove_unfailed_accept_attempt(call_id, &attempt);
            return Err(ClientError::Inbox("Call session expired".into()));
        }
        if let Err(err) = self.require_shield_call_confirmation(shield_confirmed) {
            self.call_signaling()
                .remove_unfailed_accept_attempt(call_id, &attempt);
            return Err(err);
        }
        use crate::services::call_worker::{CallEndReason, CallHandle, OrchestratedCallKind};

        let worker = match self.call_service().get() {
            Some(worker) => worker
                .for_presentation_session(revision)
                .with_media_confirmation(shield_confirmed)
                .with_accept_attempt(attempt.clone()),
            None => {
                self.call_signaling()
                    .remove_unfailed_accept_attempt(call_id, &attempt);
                return Err(ClientError::Inbox("Call service not initialized".into()));
            }
        };

        if attempt.is_cancelled() {
            let _ = self
                .decline_presented_incoming_call_locked(&worker, call_id)
                .await;
            return Err(ClientError::CallEnded);
        }

        let handle = CallHandle::from(call_id);
        let snapshot = match crate::calls::setup_diagnostics::observe(
            crate::calls::setup_diagnostics::Phase::OrchestratorAccept,
            worker.orch_accept_presented(
                handle.clone(),
                replaces_active,
                self.call_signaling().group_call_invites.clone(),
            ),
        )
        .await
        {
            Ok(snapshot) => snapshot,
            Err(e) => {
                if attempt.is_cancelled() {
                    let _ = self
                        .decline_presented_incoming_call_locked(&worker, call_id)
                        .await;
                    return Err(ClientError::CallEnded);
                }
                self.call_signaling()
                    .remove_unfailed_accept_attempt(call_id, &attempt);
                return Err(match e {
                    crate::error::CallError::NotInCall | crate::error::CallError::CallEnded => {
                        ClientError::CallEnded
                    }
                    other => ClientError::Inbox(other.to_string()),
                });
            }
        };
        // The call has left the ringing set, so its ring notification goes —
        // whether the answer came from the in-app modal or the notification's
        // own Accept, and whether or not the connect below succeeds.
        let _ = self
            .services
            .notification_service
            .cancel_incoming_call(call_id);

        if let Some(replaced) = snapshot.replaced_active.as_ref() {
            // Route replaced-call teardown through LeaveCall (+ DM hangup for
            // 1:1 DM calls), never EndCall, and without emitting a duplicate
            // ActiveEnded event.
            self.leave_replaced_active_call(&worker, replaced).await;
        } else if replaces_active {
            if let Some(active) = worker.active_call().await {
                let active_handle = CallHandle::from(active.id.to_string());
                let _ = worker.leave_replaced_call(active_handle).await;
            }
        }

        let kind = snapshot.kind;
        let peer_id = snapshot.peer_id;
        let is_video = snapshot.is_video;
        let dm_answer_sent = std::sync::atomic::AtomicBool::new(false);

        let accepted = async {
            if attempt.is_cancelled() {
                return Err(ClientError::CallEnded);
            }
            Ok::<_, ClientError>(match kind {
                OrchestratedCallKind::DmStandard => {
                    let (ephemeral, pq_ek) = snapshot.ephemeral_public_key.ok_or_else(|| {
                        ClientError::Inbox(
                            "DM accept missing ephemeral hybrid key in orchestrator snapshot"
                                .into(),
                        )
                    })?;
                    let user_id = self
                        .session_current_user_id()
                        .ok_or_else(|| ClientError::Inbox("Not logged in".into()))?;
                    let setup = self
                        .call_signaling()
                        .accept_dm_call_tracking_answer(
                            ephemeral,
                            pq_ek,
                            call_id,
                            &peer_id,
                            self.signal(),
                            &worker,
                            user_id,
                            &dm_answer_sent,
                        )
                        .await
                        .map_err(|e| {
                            if attempt.is_cancelled() {
                                ClientError::CallEnded
                            } else {
                                ClientError::Inbox(e.to_string())
                            }
                        })?;
                    if attempt.is_cancelled() {
                        return Err(ClientError::CallEnded);
                    }
                    worker
                        .orch_mark_connected_reliably(
                            CallHandle::from(setup.call_id.to_string()),
                            kind,
                            peer_id,
                            is_video,
                        )
                        .await
                        .map_err(|e| match e {
                            crate::error::CallError::CallEnded => ClientError::CallEnded,
                            other => ClientError::Inbox(other.to_string()),
                        })?;
                    AcceptedIncomingCall::Dm {
                        setup,
                        peer_id,
                        peer_name: snapshot.peer_name,
                        is_video,
                    }
                }
                OrchestratedCallKind::GroupChannel => {
                    let setup = self.join_group_call(&worker, call_id).await?;
                    if attempt.is_cancelled() {
                        return Err(ClientError::CallEnded);
                    }
                    worker
                        .orch_mark_connected_reliably(
                            CallHandle::from(call_id),
                            kind,
                            peer_id,
                            setup.is_video,
                        )
                        .await
                        .map_err(|e| match e {
                            crate::error::CallError::CallEnded => ClientError::CallEnded,
                            other => ClientError::Inbox(other.to_string()),
                        })?;
                    AcceptedIncomingCall::Group {
                        setup,
                        title: snapshot.channel_context.unwrap_or_default(),
                    }
                }
            })
        }
        .await;

        // Linearization point: commit acceptance only if not cancelled under
        // accept_attempts lock; if cancelled right after mark-connected, roll back.
        let accepted = match accepted {
            Ok(accepted) => {
                if self.call_signaling().finish_accept_attempt(call_id, &attempt) {
                    Ok(accepted)
                } else {
                    Err(ClientError::CallEnded)
                }
            }
            Err(e) => {
                self.call_signaling()
                    .remove_unfailed_accept_attempt(call_id, &attempt);
                Err(e)
            }
        };

        // The call left the ringing set above, so nothing else will ever end
        // it: tear down any partial/completed room join, emit a single terminal
        // event, and notify the caller so they do not keep ringing or sit in an
        // empty room.
        if let Err(e) = &accepted {
            let cancelled = attempt.is_cancelled();
            let reason = if cancelled {
                CallEndReason::LocalHangup
            } else {
                CallEndReason::Error(e.to_string())
            };
            let ended_by_rollback = worker
                .rollback_setup_with_reason(handle.clone(), reason.clone())
                .await;
            if !ended_by_rollback {
                worker.orch_mark_ended(handle, reason);
            }
            if kind == OrchestratedCallKind::GroupChannel {
                self.call_signaling().take_group_call_invite(call_id);
            }
            if kind == OrchestratedCallKind::DmStandard {
                if cancelled && !dm_answer_sent.load(std::sync::atomic::Ordering::SeqCst) {
                    if let Err(e) = self
                        .call_signaling()
                        .send_call_decline(&peer_id, call_id)
                        .await
                    {
                        tracing::warn!(error = %e, call_id, "Cancelled-accept decline not delivered");
                    }
                    let _ = self.decline_call(call_id).await;
                } else {
                    let hangup_reason = if cancelled {
                        crate::services::gateway::CallHangupReason::Normal
                    } else {
                        crate::services::gateway::CallHangupReason::NetworkError
                    };
                    if let Err(e) = self
                        .call_signaling()
                        .send_call_hangup(
                            &crate::domain::ids::ChannelId::from(peer_id),
                            call_id,
                            hangup_reason,
                        )
                        .await
                    {
                        tracing::warn!(error = %e, call_id, "Failed-accept hangup not delivered");
                    }
                }
            }
        }
        accepted
    }

    /// Decline a presented incoming call. Runs the orchestrator transition
    /// (which emits `IncomingWithdrawn { Declined }`) and then fires the
    /// wire-level decline on the appropriate transport.
    #[cfg(feature = "media")]
    pub async fn decline_presented_incoming_call(&self, call_id: &str) -> Result<(), ClientError> {
        self.decline_presented_incoming_call_in_session(
            call_id,
            self.auth_state().get().session_revision,
        )
        .await
    }

    #[cfg(feature = "media")]
    pub async fn decline_presented_incoming_call_in_session(
        &self,
        call_id: &str,
        revision: u64,
    ) -> Result<(), ClientError> {
        let _lifecycle = self.auth_lifecycle_lock.lock().await;
        if !self.call_session_is_current(revision) {
            return Err(ClientError::Inbox("Call session expired".into()));
        }
        let worker = self
            .call_service()
            .get()
            .ok_or_else(|| ClientError::Inbox("Call service not initialized".into()))?
            .clone();
        self.decline_presented_incoming_call_locked(&worker, call_id)
            .await
    }

    #[cfg(feature = "media")]
    async fn decline_presented_incoming_call_locked(
        &self,
        worker: &CallWorkerHandle,
        call_id: &str,
    ) -> Result<(), ClientError> {
        use crate::services::call_worker::{CallHandle, OrchestratedCallKind};

        let snapshot = worker
            .orch_decline_incoming(CallHandle::from(call_id))
            .await
            .map_err(|e| ClientError::Inbox(e.to_string()))?;

        match snapshot.kind {
            OrchestratedCallKind::DmStandard => {
                // The caller hears the decline end-to-end; our other
                // devices get its DECLINED_ELSEWHERE copy and stop ringing.
                if let Err(e) = self
                    .call_signaling()
                    .send_call_decline(&snapshot.peer_id, call_id)
                    .await
                {
                    tracing::warn!(error = %e, call_id, "Call decline not delivered");
                }
                self.decline_call(call_id)
                    .await
                    .map_err(|e| ClientError::Inbox(format!("decline_call: {e}")))?;
            }
            // A group call goes on without us (Signal): declining only stops
            // our ringing. Nothing goes on the wire — we never joined the call
            // a server-side leave would take us out of.
            OrchestratedCallKind::GroupChannel => {
                self.call_signaling().take_group_call_invite(call_id);
            }
        }
        Ok(())
    }
}

#[cfg(all(test, feature = "media"))]
mod incoming_calls_regression_tests {
    use super::*;
    use crate::domain::call::{Call, CallType, PendingDmCall};
    use crate::domain::ids::{CallId, ChannelId, UserId};
    use crate::services::call_worker::{
        CallEndReason, CallHandle, CallOrchestratorEvent, CallWorkerHandle, OrchestratedCallKind,
    };
    use std::convert::Infallible;
    use std::sync::Arc;
    use std::time::Duration;
    use tonic::body::Body;

    struct GrpcFrames(std::collections::VecDeque<http_body::Frame<bytes::Bytes>>);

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

    fn grpc_ok_empty() -> http::Response<Body> {
        let mut trailers = http::HeaderMap::new();
        trailers.insert("grpc-status", "0".parse().unwrap());
        http::Response::builder()
            .header("content-type", "application/grpc")
            .body(Body::new(GrpcFrames(std::collections::VecDeque::from([
                http_body::Frame::data(bytes::Bytes::from_static(&[0, 0, 0, 0, 0])),
                http_body::Frame::trailers(trailers),
            ]))))
            .unwrap()
    }

    async fn spawn_test_server(
        hold_join: Option<(Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>)>,
    ) -> (
        String,
        Arc<parking_lot::Mutex<Vec<String>>>,
        tokio::task::JoinHandle<()>,
    ) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let incoming = futures::stream::unfold(listener, |listener| async {
            Some((listener.accept().await.map(|(socket, _)| socket), listener))
        });
        let paths = Arc::new(parking_lot::Mutex::new(Vec::<String>::new()));
        let recorded = paths.clone();
        let service = tower::service_fn(move |request: http::Request<Body>| {
            let recorded = recorded.clone();
            let hold_join = hold_join.clone();
            async move {
                let path = request.uri().path().to_string();
                recorded.lock().push(path.clone());
                if path.ends_with("/JoinCall") {
                    if let Some((entered, release)) = hold_join {
                        entered.notify_waiters();
                        release.notified().await;
                    }
                    return Ok::<_, Infallible>(
                        tonic::Status::unavailable("test join").into_http::<Body>(),
                    );
                }
                if path.ends_with("/LeaveCall")
                    || path.ends_with("/EndCall")
                    || path.ends_with("/DeclineCall")
                {
                    return Ok(grpc_ok_empty());
                }
                Ok(tonic::Status::unimplemented("fixture").into_http::<Body>())
            }
        });
        let server = tokio::spawn(async move {
            let _ = tonic::transport::Server::builder()
                .serve_with_incoming(service, incoming)
                .await;
        });
        (url, paths, server)
    }

    fn build_test_client(url: &str) -> (tempfile::TempDir, Arc<ChatterClient>, CallWorkerHandle, u64) {
        let dir = tempfile::tempdir().unwrap();
        let dirs = crate::system::Directories::with_base_dir(dir.path().to_owned()).unwrap();
        std::fs::write(
            dirs.database_path()
                .parent()
                .unwrap()
                .join(crate::system::keyring::NO_KEYRING_MARKER),
            b"",
        )
        .unwrap();
        let client = ChatterClient::builder()
            .server_url(url)
            .data_dir(dir.path().to_string_lossy())
            .build()
            .unwrap();
        let me = UserId::new();
        client.auth_state().set_logged_in(me, 1, "Me".into());
        let settings = crate::storage::repositories::SettingsRepository::new(
            client.services.database.clone(),
        );
        settings
            .set_string(
                crate::storage::repositories::settings_repo::keys::CURRENT_USER_ID,
                &me.to_string(),
            )
            .unwrap();
        settings
            .set(
                crate::storage::repositories::settings_repo::keys::CURRENT_DEVICE_ID,
                &1u32,
            )
            .unwrap();
        client
            .messages()
            .grpc_pool
            .auth()
            .set_basic(format!("{me}.1"), "tok".into());
        let revision = client.auth_state().get().session_revision;
        let channel = tonic::transport::Endpoint::from_shared(url.to_string())
            .unwrap()
            .connect_lazy();
        let worker = CallWorkerHandle::spawn(crate::network::grpc::CallClient::new(
            channel.into(),
            crate::network::grpc::interceptors::AuthInterceptor::new(),
        ));
        worker.incoming_presentation_state().begin_session(revision);
        let _ = client.call_service().set(worker.clone());
        (dir, client, worker, revision)
    }

    /// C-2 end-to-end: Calling `end_active_call()` while
    /// `accept_presented_incoming_call_attempt` is blocked mid-`JoinCall`
    /// cancels the join immediately, sends `LeaveCall` undo, prevents active
    /// call resurrection, and emits a single `ActiveEnded(LocalHangup)`.
    #[tokio::test]
    async fn end_active_call_during_inflight_accept_cancels_join_and_prevents_resurrection() {
        let join_entered = Arc::new(tokio::sync::Notify::new());
        let join_release = Arc::new(tokio::sync::Notify::new());
        let (url, paths, server) =
            spawn_test_server(Some((join_entered.clone(), join_release.clone()))).await;
        let (_dir, client, worker, revision) = build_test_client(&url);
        let mut events = worker.subscribe_call_events();

        let call_id = CallId::new();
        let call_id_str = call_id.to_string();
        let peer = UserId::new();
        client
            .call_signaling()
            .group_call_invites
            .store_group_call_invite(&call_id_str);
        worker
            .for_presentation_session(revision)
            .orch_present_incoming(
                CallHandle::from(call_id_str.as_str()),
                OrchestratedCallKind::GroupChannel,
                peer,
                "Caller".into(),
                true,
                true,
                String::new(),
                None,
                Some("Room".into()),
                ChannelId::new().to_string(),
            );
        worker.incoming_presentation_snapshot().await.unwrap();
        while events.try_recv().is_ok() {}

        let attempt = CallStartAttempt::new(true);
        let accept_task = tokio::spawn({
            let client = client.clone();
            let id = call_id_str.clone();
            let attempt = attempt.clone();
            async move {
                client
                    .accept_presented_incoming_call_attempt(&id, false, revision, attempt)
                    .await
            }
        });

        tokio::time::timeout(Duration::from_secs(5), join_entered.notified())
            .await
            .expect("JoinCall reached test server");

        // Hang up during "Answering..." via the exact production path.
        tokio::time::timeout(Duration::from_secs(5), client.end_active_call())
            .await
            .expect("end_active_call must not hang behind in-flight JoinCall")
            .unwrap();

        let accept_result = tokio::time::timeout(Duration::from_secs(5), accept_task)
            .await
            .expect("accept task must unwind promptly on hangup")
            .unwrap();
        assert!(
            matches!(accept_result, Err(ClientError::CallEnded)),
            "expected ClientError::CallEnded, got {accept_result:?}"
        );
        assert!(client.incoming_accept_was_cancelled(&call_id_str));
        assert!(worker.active_call().await.is_none());
        assert_eq!(worker.orch_active_kind().await, None);
        assert!(!worker.is_current_active_presentation(revision, &call_id_str));

        let observed_paths = paths.lock().clone();
        assert!(
            observed_paths.iter().any(|p| p.ends_with("/LeaveCall")),
            "cancelled accept must send LeaveCall undo, saw {observed_paths:?}"
        );
        assert!(
            !observed_paths.iter().any(|p| p.ends_with("/EndCall")),
            "cancelled accept must never call EndCall, saw {observed_paths:?}"
        );

        let observed_events: Vec<_> = std::iter::from_fn(|| events.try_recv().ok()).collect();
        assert!(
            !observed_events
                .iter()
                .any(|e| matches!(e, CallOrchestratorEvent::ActiveConnected { .. })),
            "must never emit ActiveConnected after cancel: {observed_events:?}"
        );
        let ended: Vec<_> = observed_events
            .iter()
            .filter(|e| matches!(e, CallOrchestratorEvent::ActiveEnded { .. }))
            .collect();
        assert_eq!(
            ended,
            vec![&CallOrchestratorEvent::ActiveEnded {
                call: CallHandle::from(call_id_str.as_str()),
                reason: CallEndReason::LocalHangup,
            }],
            "must emit exactly one ActiveEnded(LocalHangup): {observed_events:?}"
        );

        join_release.notify_waiters();
        worker.shutdown();
        server.abort();
    }

    /// C-2: Hanging up during the permission prompt (before core accept runs)
    /// declines the ringing call cleanly and leaves no active call.
    #[tokio::test]
    async fn finish_cancelled_accept_declines_ring_before_core_accept() {
        let (url, _paths, server) = spawn_test_server(None).await;
        let (_dir, client, worker, revision) = build_test_client(&url);
        let mut events = worker.subscribe_call_events();

        let call_id = CallId::new().to_string();
        client
            .call_signaling()
            .group_call_invites
            .store_group_call_invite(&call_id);
        worker
            .for_presentation_session(revision)
            .orch_present_incoming(
                CallHandle::from(call_id.as_str()),
                OrchestratedCallKind::GroupChannel,
                UserId::new(),
                "Caller".into(),
                false,
                true,
                String::new(),
                None,
                Some("Room".into()),
                ChannelId::new().to_string(),
            );
        worker.incoming_presentation_snapshot().await.unwrap();
        while events.try_recv().is_ok() {}

        client.finish_cancelled_accept(&call_id, revision).await;

        assert!(
            worker
                .incoming_presentation_snapshot()
                .await
                .unwrap()
                .presentations
                .is_empty()
        );
        assert!(worker.active_call().await.is_none());
        assert_eq!(worker.orch_active_kind().await, None);
        let observed: Vec<_> = std::iter::from_fn(|| events.try_recv().ok()).collect();
        assert!(observed.iter().any(|e| matches!(
            e,
            CallOrchestratorEvent::IncomingWithdrawn {
                call,
                reason: CallEndReason::Declined,
            } if call.as_str() == call_id
        )));

        worker.shutdown();
        server.abort();
    }

    /// C-10 end-to-end: Replacing an active group call sends `LeaveCall` (never
    /// `EndCall`), sends no DM hangup, emits a single `ActiveEnded(ReplacedByIncoming)`,
    /// and keeps the newly accepted call active.
    #[tokio::test]
    async fn replacing_active_group_call_via_client_sends_leave_call_not_end_call() {
        let (url, paths, server) = spawn_test_server(None).await;
        let (_dir, client, worker, revision) = build_test_client(&url);
        let mut events = worker.subscribe_call_events();

        let active_group = Call::new(ChannelId::new(), UserId::new(), CallType::Video);
        let active_group_handle = CallHandle::from(active_group.id.to_string());
        worker
            .test_prime_call_with_kind(active_group, OrchestratedCallKind::GroupChannel, None)
            .await;

        let incoming_call = Call::new(ChannelId::new(), UserId::new(), CallType::Voice);
        let incoming_handle = CallHandle::from(incoming_call.id.to_string());
        let incoming_peer = UserId::new();
        worker
            .for_presentation_session(revision)
            .orch_present_incoming(
                incoming_handle.clone(),
                OrchestratedCallKind::DmStandard,
                incoming_peer,
                "Second Caller".into(),
                false,
                true,
                String::new(),
                Some((
                    [7u8; 32],
                    vec![0u8; crate::crypto::call_key_provider::MLKEM768_EK_LEN],
                )),
                None,
                incoming_peer.to_string(),
            );
        worker.incoming_presentation_snapshot().await.unwrap();
        while events.try_recv().is_ok() {}

        let snapshot = worker
            .orch_accept_presented(
                incoming_handle.clone(),
                true,
                client.call_signaling().group_call_invites.clone(),
            )
            .await
            .unwrap();
        let replaced = snapshot.replaced_active.expect("displaced group call");
        assert_eq!(replaced.kind, OrchestratedCallKind::GroupChannel);

        client.leave_replaced_active_call(&worker, &replaced).await;

        // New call completes and stays active.
        worker
            .test_prime_call_with_kind(
                incoming_call,
                OrchestratedCallKind::DmStandard,
                Some(incoming_peer),
            )
            .await;
        worker
            .for_presentation_session(revision)
            .orch_mark_connected_reliably(
                incoming_handle.clone(),
                OrchestratedCallKind::DmStandard,
                incoming_peer,
                false,
            )
            .await
            .unwrap();

        let observed_paths = paths.lock().clone();
        assert_eq!(
            observed_paths
                .iter()
                .filter(|p| p.ends_with("/LeaveCall"))
                .count(),
            1,
            "replacing group call must use LeaveCall, saw {observed_paths:?}"
        );
        assert!(
            !observed_paths.iter().any(|p| p.ends_with("/EndCall")),
            "replacing group call must never use EndCall, saw {observed_paths:?}"
        );
        let ended: Vec<_> = std::iter::from_fn(|| events.try_recv().ok())
            .filter(|e| matches!(e, CallOrchestratorEvent::ActiveEnded { .. }))
            .collect();
        assert_eq!(
            ended,
            vec![CallOrchestratorEvent::ActiveEnded {
                call: active_group_handle,
                reason: CallEndReason::ReplacedByIncoming,
            }]
        );
        assert!(worker.is_current_active_presentation(revision, incoming_handle.as_str()));

        worker.shutdown();
        server.abort();
    }

    /// C-10 end-to-end: Replacing an active DM call clears pending DM state,
    /// invokes the DM hangup path, sends server `LeaveCall` (never `EndCall`),
    /// emits a single `ActiveEnded(ReplacedByIncoming)`, and keeps the new call active.
    #[tokio::test]
    async fn replacing_active_dm_call_via_client_sends_dm_hangup_and_leave_call_not_end_call() {
        let (url, paths, server) = spawn_test_server(None).await;
        let (_dir, client, worker, revision) = build_test_client(&url);
        let mut events = worker.subscribe_call_events();

        let dm_peer = UserId::new();
        let me = client.session_current_user_id().unwrap();
        client
            .messages()
            .user_repo
            .ensure_user_exists(&dm_peer)
            .unwrap();
        client
            .messages()
            .user_repo
            .set_friend_profile_key(&me, &dm_peer, &[0x42; 32])
            .unwrap();
        let active_dm = Call::new(ChannelId::from(dm_peer), dm_peer, CallType::Voice);
        let active_dm_id = active_dm.id;
        let active_dm_handle = CallHandle::from(active_dm_id.to_string());
        client.call_signaling().set_pending_dm_call(PendingDmCall {
            call_id: active_dm_id,
            channel_id: ChannelId::from(dm_peer),
            ephemeral_key: crate::crypto::call_key_provider::EphemeralCallKey::generate().unwrap(),
            peer_id: dm_peer,
            call_type: "Voice Call".into(),
            shield_confirmed: true,
            is_video: false,
        });
        worker
            .test_prime_call_with_kind(
                active_dm,
                OrchestratedCallKind::DmStandard,
                Some(dm_peer),
            )
            .await;

        let incoming_call = Call::new(ChannelId::new(), UserId::new(), CallType::Video);
        let incoming_handle = CallHandle::from(incoming_call.id.to_string());
        let incoming_peer = UserId::new();
        client
            .call_signaling()
            .group_call_invites
            .store_group_call_invite(incoming_handle.as_str());
        worker
            .for_presentation_session(revision)
            .orch_present_incoming(
                incoming_handle.clone(),
                OrchestratedCallKind::GroupChannel,
                incoming_peer,
                "Group Caller".into(),
                true,
                true,
                String::new(),
                None,
                Some("Team".into()),
                ChannelId::new().to_string(),
            );
        worker.incoming_presentation_snapshot().await.unwrap();
        while events.try_recv().is_ok() {}

        let snapshot = worker
            .orch_accept_presented(
                incoming_handle.clone(),
                true,
                client.call_signaling().group_call_invites.clone(),
            )
            .await
            .unwrap();
        let replaced = snapshot.replaced_active.expect("displaced DM call");
        assert_eq!(replaced.kind, OrchestratedCallKind::DmStandard);
        assert_eq!(replaced.peer_id, Some(dm_peer));

        client.leave_replaced_active_call(&worker, &replaced).await;

        // Pending DM state must be consumed so a late answer cannot complete it.
        assert!(client.call_signaling().take_pending_dm_call().is_none());

        // New group call completes and stays active.
        worker
            .test_prime_call_with_kind(incoming_call, OrchestratedCallKind::GroupChannel, None)
            .await;
        worker
            .for_presentation_session(revision)
            .orch_mark_connected_reliably(
                incoming_handle.clone(),
                OrchestratedCallKind::GroupChannel,
                incoming_peer,
                true,
            )
            .await
            .unwrap();

        let observed_paths = paths.lock().clone();
        assert_eq!(
            observed_paths
                .iter()
                .filter(|p| p.ends_with("/LeaveCall"))
                .count(),
            1,
            "replacing DM call must use LeaveCall, saw {observed_paths:?}"
        );
        assert!(
            !observed_paths.iter().any(|p| p.ends_with("/EndCall")),
            "replacing DM call must never use EndCall, saw {observed_paths:?}"
        );
        // DM hangup goes through sealed-sender delivery (fetches peer prekey/devices/delivery RPC).
        assert!(
            observed_paths
                .iter()
                .any(|p| !p.contains("/chat.v1.CallService/")),
            "replacing DM call must invoke DM hangup delivery signaling, saw {observed_paths:?}"
        );

        let ended: Vec<_> = std::iter::from_fn(|| events.try_recv().ok())
            .filter(|e| matches!(e, CallOrchestratorEvent::ActiveEnded { .. }))
            .collect();
        assert_eq!(
            ended,
            vec![CallOrchestratorEvent::ActiveEnded {
                call: active_dm_handle,
                reason: CallEndReason::ReplacedByIncoming,
            }]
        );
        assert!(worker.is_current_active_presentation(revision, incoming_handle.as_str()));

        worker.shutdown();
        server.abort();
    }
}
