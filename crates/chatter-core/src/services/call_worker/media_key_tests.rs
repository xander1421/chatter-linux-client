use super::*;

#[cfg(test)]
mod ring_timeout_tests {
    use super::{RING_TIMEOUT, offer_is_stale};

    #[test]
    fn only_offers_past_the_ring_timeout_are_stale() {
        let now = 1_800_000_000_000_000_000u64;
        let timeout = RING_TIMEOUT.as_nanos() as u64;
        assert!(!offer_is_stale(now - 5_000_000_000, now));
        assert!(offer_is_stale(now - timeout, now));
        assert!(offer_is_stale(now - timeout - 1, now));
        // The F56 case: an offer from 40 minutes ago, drained on app start.
        assert!(offer_is_stale(now - 40 * 60 * 1_000_000_000, now));
        // Sender clock ahead of ours, or no timestamp at all: ring.
        assert!(!offer_is_stale(now + 10_000_000_000, now));
        assert!(!offer_is_stale(0, now));
    }
}

#[cfg(test)]
mod call_events_tx_tests {
    use super::{CallEndReason, CallEventsTx, CallHandle, CallOrchestratorEvent};

    fn ended(i: usize) -> CallOrchestratorEvent {
        CallOrchestratorEvent::ActiveEnded {
            call: CallHandle::from(format!("call-{i}").as_str()),
            reason: CallEndReason::RemoteHangup,
        }
    }

    #[test]
    fn a_lossless_tap_gets_every_event_the_broadcast_drops() {
        let events = CallEventsTx::new(4);
        let mut lagging = events.subscribe();
        let mut lossless = events.subscribe_lossless();
        for i in 0..20 {
            let _ = events.send(ended(i));
        }
        assert!(matches!(
            lagging.try_recv(),
            Err(tokio::sync::broadcast::error::TryRecvError::Lagged(_))
        ));
        for i in 0..20 {
            assert_eq!(lossless.try_recv().unwrap(), ended(i));
        }
        assert!(lossless.try_recv().is_err());
    }

    #[test]
    fn a_dropped_tap_is_pruned_and_the_channel_closes_with_its_senders() {
        let events = CallEventsTx::new(4);
        drop(events.subscribe_lossless());
        let mut live = events.subscribe_lossless();
        let _ = events.send(ended(0));
        assert_eq!(events.lossless.lock().len(), 1);
        drop(events);
        assert_eq!(live.try_recv().unwrap(), ended(0));
        assert!(matches!(
            live.try_recv(),
            Err(tokio::sync::mpsc::error::TryRecvError::Disconnected)
        ));
    }
}

#[cfg(test)]
mod joined_channel_tests {
    use super::{ChannelId, UserId, joined_channel_id};

    #[test]
    fn callee_files_a_channel_free_dm_call_under_the_caller() {
        let (caller, callee) = (UserId::new(), UserId::new());
        // The caller scoped it to us: file under our DM with the caller, not Saved Messages.
        assert_eq!(
            joined_channel_id(callee.into(), &caller, &callee),
            ChannelId::from(caller)
        );
        // A real channel id (group, or channel-backed DM) is kept.
        let channel = ChannelId::new();
        assert_eq!(joined_channel_id(channel, &caller, &callee), channel);
    }
}

#[cfg(test)]
mod orchestrator_kind_tests {
    use super::{
        CallHandle, OrchestratedActive, OrchestratedCallKind as K, OrchestratorState,
        PendingOutgoing, UserId,
    };

    /// `end_active_call` dispatches on this kind; `None` returns early with no
    /// hangup sent. A DM call cancelled while it rings must resolve to
    /// `DmStandard`, whose end path sends `CallHangup` and leaves.
    #[test]
    fn a_ringing_outgoing_call_resolves_to_its_kind() {
        let mut orch = OrchestratorState::default();
        assert_eq!(orch.call_kind(), None);

        let call = CallHandle::from("ringing");
        orch.outgoing.insert(
            call.clone(),
            PendingOutgoing {
                session_revision: None,
                call: call.clone(),
                kind: K::DmStandard,
                peer_id: UserId::new(),
                peer_name: String::new(),
                is_video: false,
            },
        );
        assert_eq!(orch.call_kind(), Some(K::DmStandard));

        // Connected: the active slot is what counts.
        orch.outgoing.remove(&call);
        orch.active = Some(OrchestratedActive {
            peer_id: None,
            session_revision: None,
            call,
            kind: K::DmStandard,
        });
        assert_eq!(orch.call_kind(), Some(K::DmStandard));
    }
}

#[cfg(test)]
mod peer_left_tests {
    use super::{OrchestratedCallKind as K, peer_left_ends_call};

    #[test]
    fn one_to_one_ends_only_when_the_room_is_empty() {
        let gone = vec!["peer".to_string()];
        assert!(peer_left_ends_call(Some(K::DmStandard), &[], "peer"));
        assert!(peer_left_ends_call(Some(K::DmStandard), &gone, "peer"));
        assert!(!peer_left_ends_call(
            Some(K::DmStandard),
            &["other".into()],
            "peer"
        ));
        // Channel calls and no-call are never ended by a departure.
        assert!(!peer_left_ends_call(Some(K::GroupChannel), &[], "peer"));
        assert!(!peer_left_ends_call(None, &[], "peer"));
    }
}

#[cfg(test)]
mod ratchet_align_tests {
    use super::{KEY_RATCHET_INTERVAL_SECS, aligned_ratchet_schedule};

    #[test]
    fn two_peers_align_to_same_boundaries() {
        let iv = KEY_RATCHET_INTERVAL_SECS; // 30
        // Peer A connects ~at call start, peer B 4s later. Both still target
        // epoch 0 now and the SAME absolute first boundary (call_start + 30).
        let (ea, da) = aligned_ratchet_schedule(0.2, iv);
        let (eb, db) = aligned_ratchet_schedule(4.2, iv);
        assert_eq!(ea, 0);
        assert_eq!(eb, 0);
        // call_start + da (from A) == call_start + 4.0 + db (from B) == boundary 30.
        assert!((da - 29.8).abs() < 1e-6, "A delay {}", da);
        assert!((db - 25.8).abs() < 1e-6, "B delay {}", db);
        assert!(
            ((0.2 + da) - (4.2 + db)).abs() < 1e-6,
            "boundaries must match"
        );
    }

    #[test]
    fn late_joiner_fast_forwards_to_current_epoch() {
        let iv = KEY_RATCHET_INTERVAL_SECS;
        // Joined 95s in: epochs 0,1,2 already passed -> current epoch 3,
        // next boundary at 120s -> 25s away.
        let (epoch, delay) = aligned_ratchet_schedule(95.0, iv);
        assert_eq!(epoch, 3);
        assert!((delay - 25.0).abs() < 1e-6, "delay {}", delay);
    }

    #[test]
    fn negative_elapsed_clamps_to_zero() {
        // Clock skew: local clock behind server anchor.
        let (epoch, delay) = aligned_ratchet_schedule(-3.0, KEY_RATCHET_INTERVAL_SECS);
        assert_eq!(epoch, 0);
        assert!((delay - 30.0).abs() < 1e-6);
    }
}

#[cfg(test)]
mod failed_accept_tests {
    use super::{
        CallEndReason, CallHandle, CallOrchestratorEvent, CallWorkerHandle, OrchestratedCallKind,
        UserId,
    };

    /// An accept takes the call out of the ringing set before it connects, so
    /// a failed connect leaves it in no slot. `accept_presented_incoming_call`
    /// ends it with `orch_mark_ended(Error)`, which must still reach the
    /// history recorder (else the answered call stays "missed") and the UI
    /// (else the answering view never comes down).
    #[tokio::test]
    async fn ending_an_accepted_call_that_never_connected_emits_active_ended() {
        let channel = tonic::transport::Endpoint::from_static("http://127.0.0.1:9").connect_lazy();
        let worker = CallWorkerHandle::spawn(crate::network::grpc::CallClient::new(
            channel.into(),
            crate::network::grpc::interceptors::AuthInterceptor::new(),
        ));
        let mut events = worker.subscribe_call_events();
        let call = CallHandle::from("accepted-then-failed");

        worker.orch_present_incoming(
            call.clone(),
            OrchestratedCallKind::DmStandard,
            UserId::new(),
            "Peer".into(),
            false,
            true,
            String::new(),
            Some((
                [0; 32],
                vec![0u8; crate::crypto::call_key_provider::MLKEM768_EK_LEN],
            )),
            None,
            String::new(),
        );
        worker
            .orch_accept_incoming(call.clone())
            .await
            .expect("presented call accepts");
        worker.orch_mark_ended(
            call.clone(),
            CallEndReason::Error("connect timed out".into()),
        );

        loop {
            match tokio::time::timeout(std::time::Duration::from_secs(5), events.recv()).await {
                Ok(Ok(CallOrchestratorEvent::ActiveEnded {
                    call: ended,
                    reason,
                })) => {
                    assert_eq!(ended, call);
                    assert!(matches!(reason, CallEndReason::Error(_)));
                    break;
                }
                Ok(Ok(CallOrchestratorEvent::IncomingPresented { .. })) => continue,
                other => panic!("expected ActiveEnded, got {other:?}"),
            }
        }
    }
}

#[cfg(test)]
mod publish_gate_tests {
    use super::{DeferredMedia, PublishGate};

    /// §124 1k item 2: a group joiner publishes nothing until it holds the
    /// call's key; what it asked for meanwhile is published then, once.
    #[test]
    fn a_joiner_publishes_only_once_keyed() {
        let mut gate = PublishGate::awaiting_key(false);
        assert!(gate.is_closed());
        assert!(
            gate.defer_mic(Some("usb".into())),
            "mic held back while keyless"
        );
        assert!(gate.defer_camera(), "camera held back while keyless");
        assert_eq!(
            gate.open(),
            Some(DeferredMedia {
                mic: Some(Some("usb".into())),
                camera: true
            })
        );
        assert!(!gate.is_closed());
        assert_eq!(gate.open(), None, "published once");
        assert!(!gate.defer_mic(None), "open: publishes go straight out");
        assert!(!gate.defer_camera());
    }

    #[test]
    fn a_video_joiner_holds_its_camera_and_stopping_drops_it() {
        let mut gate = PublishGate::awaiting_key(true);
        gate.drop_camera();
        gate.drop_mic();
        assert_eq!(
            gate.open(),
            Some(DeferredMedia {
                mic: None,
                camera: false
            })
        );
    }

    #[test]
    fn a_keyed_participant_is_never_held() {
        let mut gate = PublishGate::default();
        assert!(!gate.is_closed());
        assert!(!gate.defer_mic(None));
        assert_eq!(gate.open(), None);
    }
}

#[cfg(test)]
mod group_key_install_tests {
    use super::{
        ActiveCallState, Call, CallError, CallId, CallKeyState, CallType, ChannelId,
        MAX_RATCHET_CATCH_UP, PublishGate, UserId, adopt_group_key, adopt_into_call, chain_install,
        ratchet_to,
    };

    const CALL: &str = "11111111-2222-4333-8444-555555555555";

    fn active(root: [u8; 32]) -> ActiveCallState {
        let mut call = Call::new(ChannelId::new(), UserId::new(), CallType::Voice);
        call.id = CALL.parse().unwrap();
        ActiveCallState {
            shield_confirmed: false,
            _unconsented_media: None,
            reconnect_media: None,
            fresh_rejoin_used: false,
            call,
            key_state: CallKeyState::new(&root, CALL).unwrap(),
            livekit_url: String::new(),
            publish_gate: PublishGate::default(),
        }
    }

    /// The rotator rotates (to its epoch + 1) and sends that `(key, epoch)`;
    /// a receiver whose chain has ratcheted differently
    /// installs it. Both must hand LiveKit the same index and bytes, and keep
    /// agreeing on the next 30 s ratchet.
    #[test]
    fn received_key_installs_the_rotators_bytes() {
        let root = [7u8; 32];
        let new_key = [9u8; 32];
        let mut rotator = CallKeyState::new(&root, CALL).unwrap();
        rotator.ratchet().unwrap();
        rotator.ratchet().unwrap();
        let epoch = rotator.rotate(new_key).unwrap();
        let sent = chain_install(&rotator);

        let mut receiver = CallKeyState::new(&root, CALL).unwrap();
        let installed = adopt_group_key(&mut receiver, new_key, epoch).unwrap();
        assert_eq!(sent, installed);
        assert_eq!(sent.0, 3);
        assert_eq!(rotator.current_key(), receiver.current_key());

        rotator.ratchet().unwrap();
        receiver.ratchet().unwrap();
        assert_eq!(rotator.current_key(), receiver.current_key());
        assert_eq!(rotator.epoch(), receiver.epoch());
    }

    /// Rotations put the chain ahead of the clock only until the clock
    /// catches up, so however many a call has had, a joiner (on the
    /// wall-clock epoch) can adopt the join rotation's key and then ratchets
    /// in step.
    #[test]
    fn rotations_do_not_drift_the_chain_from_the_clock() {
        let root = [7u8; 32];
        let mut rotator = CallKeyState::new(&root, CALL).unwrap();
        ratchet_to(&mut rotator, 10).unwrap();
        for _ in 0..3 {
            rotator
                .rotate(crate::crypto::generate_group_call_key())
                .unwrap();
        }
        assert_eq!(rotator.epoch(), 13);
        assert!(
            ratchet_to(&mut rotator, 11).is_none(),
            "ahead of the clock: wait for it"
        );
        assert!(ratchet_to(&mut rotator, 12).is_none());

        let mut joiner = CallKeyState::new(&root, CALL).unwrap();
        ratchet_to(&mut joiner, 12).unwrap();
        let join_key = crate::crypto::generate_group_call_key();
        let issued = rotator.rotate(join_key).unwrap();
        assert!(adopt_group_key(&mut joiner, join_key, issued).is_some());

        for wall in 13..20 {
            ratchet_to(&mut rotator, wall);
            ratchet_to(&mut joiner, wall);
            assert_eq!(rotator.epoch(), wall.max(14));
            assert_eq!(
                joiner.current_key(),
                rotator.current_key(),
                "wall epoch {wall}"
            );
        }
    }

    /// Security review F1: a member who left and rejoins is sent only the
    /// join rotation's fresh key, from which no key used while they were away
    /// follows — nor does one from the chain they kept.
    #[test]
    fn rejoiner_cannot_derive_the_key_used_while_away() {
        use crate::crypto::generate_group_call_key as fresh;
        let root = [7u8; 32];
        let mut rotator = CallKeyState::new(&root, CALL).unwrap();
        let mut member = CallKeyState::new(&root, CALL).unwrap();
        ratchet_to(&mut rotator, 4).unwrap();
        ratchet_to(&mut member, 4).unwrap();
        let key = fresh();
        let at = rotator.rotate(key).unwrap();
        assert!(
            adopt_group_key(&mut member, key, at).is_some(),
            "the member's own join rotation"
        );

        // They leave: the leave rotation keys the call while they are away.
        rotator.rotate(fresh()).unwrap();
        let mut while_away = Vec::new();
        for wall in 6..12 {
            ratchet_to(&mut rotator, wall);
            while_away.push(*rotator.current_key());
            ratchet_to(&mut member, wall);
            assert!(
                !while_away.contains(member.current_key()),
                "their old chain, wall epoch {wall}"
            );
        }

        // They rejoin: the join rotation's key is all they are sent.
        let rejoin_key = fresh();
        let at = rotator.rotate(rejoin_key).unwrap();
        assert!(adopt_group_key(&mut member, rejoin_key, at).is_some());
        assert_eq!(member.current_key(), rotator.current_key());
        for wall in 12..40 {
            ratchet_to(&mut rotator, wall);
            ratchet_to(&mut member, wall);
            assert_eq!(member.current_key(), rotator.current_key());
            assert!(
                !while_away.contains(member.current_key()),
                "after rejoining, wall epoch {wall}"
            );
        }
    }

    /// A joiner is sent the join rotation's key — fresh, so nothing the call
    /// was keyed with before the join follows from it.
    #[test]
    fn joiner_is_sent_no_key_from_before_its_join() {
        use crate::crypto::generate_group_call_key as fresh;
        let mut rotator = CallKeyState::new(&[7u8; 32], CALL).unwrap();
        rotator.rotate(fresh()).unwrap();
        let mut before_join = Vec::new();
        for wall in 2..10 {
            ratchet_to(&mut rotator, wall);
            before_join.push(*rotator.current_key());
        }
        before_join.push(rotator.peek_next_key().unwrap());

        let join_key = fresh();
        let at = rotator.rotate(join_key).unwrap();
        let (_, sent, _) = chain_install(&rotator);
        assert_eq!(
            sent,
            join_key.to_vec(),
            "what goes to the joiner is the rotation's key"
        );
        assert!(!before_join.contains(&join_key));

        let mut joiner = CallKeyState::new(&[7u8; 32], CALL).unwrap();
        ratchet_to(&mut joiner, 9).unwrap();
        assert!(adopt_group_key(&mut joiner, join_key, at).is_some());
        for wall in 10..40 {
            ratchet_to(&mut joiner, wall);
            assert!(
                !before_join.contains(joiner.current_key()),
                "wall epoch {wall}"
            );
        }
    }

    #[test]
    fn ratchet_catch_up_is_bounded() {
        let mut state = CallKeyState::new(&[7u8; 32], CALL).unwrap();
        assert!(ratchet_to(&mut state, MAX_RATCHET_CATCH_UP + 1).is_none());
        assert!(ratchet_to(&mut state, u32::MAX).is_none());
        assert_eq!(state.epoch(), 0);
    }

    #[test]
    fn stale_epoch_changes_nothing() {
        let mut state = active([7u8; 32]);
        let call: CallId = CALL.parse().unwrap();
        assert!(
            adopt_into_call(Some(&mut state), call, [9u8; 32], 2)
                .unwrap()
                .is_some()
        );
        let held = *state.key_state.current_key();
        for stale in [0, 1, 2] {
            assert_eq!(
                adopt_into_call(Some(&mut state), call, [5u8; 32], stale).unwrap(),
                None
            );
        }
        assert_eq!(*state.key_state.current_key(), held);
        assert_eq!(state.key_state.epoch(), 2);
    }

    #[test]
    fn key_for_another_call_is_refused() {
        let mut state = active([7u8; 32]);
        let other = CallId(uuid::Uuid::new_v4());
        let before = *state.key_state.current_key();
        assert!(matches!(
            adopt_into_call(Some(&mut state), other, [9u8; 32], 5),
            Err(CallError::NotInCall)
        ));
        assert!(matches!(
            adopt_into_call(None, other, [9u8; 32], 5),
            Err(CallError::NotInCall)
        ));
        assert_eq!(*state.key_state.current_key(), before);
        assert_eq!(state.key_state.epoch(), 0);
    }
}

#[cfg(test)]
mod media_key_install_failure_tests {
    use super::*;

    fn awaiting_call() -> Rc<RefCell<Option<ActiveCallState>>> {
        let mut call = Call::new(ChannelId::new(), UserId::new(), CallType::Voice);
        call.id = "11111111-2222-4333-8444-555555555555".parse().unwrap();
        let key_state = CallKeyState::new(&[1; 32], &call.id.to_string()).unwrap();
        Rc::new(RefCell::new(Some(ActiveCallState {
            shield_confirmed: false,
            _unconsented_media: None,
            reconnect_media: None,
            fresh_rejoin_used: false,
            call,
            key_state,
            livekit_url: String::new(),
            publish_gate: PublishGate::awaiting_key(false),
        })))
    }

    #[test]
    fn failed_native_install_does_not_open_gate_or_consume_authority_epoch() {
        let active = awaiting_call();
        // Actual RoomManager rejects installation without an active room/provider.
        // No fabricated setter result or duplicated installation algorithm.
        let (room, _events) = RoomManager::new();
        let room = Arc::new(room);
        let call_id = active.borrow().as_ref().unwrap().call.id;
        let original = zeroize::Zeroizing::new(
            active
                .borrow()
                .as_ref()
                .unwrap()
                .key_state
                .current_key_vec(),
        );
        for _ in 0..2 {
            // Both attempts must return the real installation error. If the
            // first consumed epoch 2, the retry would incorrectly be Ok(false).
            assert!(matches!(
                install_group_media_key(&active, &room, None, call_id, [9; 32], 2),
                Err(CallError::CryptoError(_))
            ));
            let guard = active.borrow();
            let state = guard.as_ref().unwrap();
            assert_eq!(state.key_state.epoch(), 0);
            assert_eq!(state.key_state.anchor(), 0);
            assert!(state.key_state.current_key_vec() == *original);
            assert!(state.publish_gate.is_closed());
            assert!(state.publish_gate.mic.is_some());
        }
        assert!(matches!(
            install_group_media_key(&active, &room, None, CallId::new(), [9; 32], 2),
            Err(CallError::NotInCall)
        ));
        assert!(!room.is_connected());
        assert_eq!(room.key_epoch(), 0);
    }

    #[test]
    fn failed_dm_reroot_preserves_chain_and_same_root_retry() {
        let active = awaiting_call();
        let (room, _events) = RoomManager::new();
        let room = Arc::new(room);
        {
            let mut guard = active.borrow_mut();
            guard.as_mut().unwrap().key_state.ratchet().unwrap();
        }
        let original = active.borrow().as_ref().unwrap().key_state.clone();
        for _ in 0..2 {
            // Invoke the same production helper as SetEncryptionKey, including
            // the real disconnected RoomManager reset failure.
            assert!(!reset_dm_media_key(&active, &room, vec![9; 32]));
            let guard = active.borrow();
            let state = guard.as_ref().unwrap();
            assert!(state.key_state.current_key() == original.current_key());
            assert_eq!(state.key_state.epoch(), original.epoch());
            assert_eq!(state.key_state.anchor(), original.anchor());
            assert!(state.publish_gate.is_closed());
            assert!(state.publish_gate.mic.is_some());
        }
    }

    #[test]
    fn failed_rotation_keeps_the_current_chain_and_deferred_media() {
        let active = awaiting_call();
        let (room, _events) = RoomManager::new();
        let room = Arc::new(room);
        for _ in 0..2 {
            assert!(matches!(
                rotate_group_media_key(&active, &room, None, [7; 32]),
                Err(CallError::CryptoError(_))
            ));
            let guard = active.borrow();
            let state = guard.as_ref().unwrap();
            assert_eq!(state.key_state.epoch(), 0);
            assert_eq!(state.key_state.anchor(), 0);
            assert!(state.publish_gate.is_closed());
            assert!(state.publish_gate.mic.is_some());
        }
        assert!(!room.is_connected());
    }
}

#[cfg(test)]
mod dm_ringing_and_skew_e2ee_tests {
    use super::*;
    use livekit::e2ee::key_provider::{KeyProvider, KeyProviderOptions};

    const CALL_ID: &str = "11111111-2222-4333-8444-555555555555";

    fn make_provider(initial_key: Vec<u8>) -> KeyProvider {
        KeyProvider::with_shared_key(
            KeyProviderOptions {
                ratchet_window_size: 0,
                key_ring_size: 16,
                ..Default::default()
            },
            initial_key,
        )
    }

    fn install_into_provider(provider: &KeyProvider, epoch: u32, current: Vec<u8>, next: Vec<u8>) -> bool {
        // Mirror LiveKit E2eeManager::install_shared_media_key: install next
        // receive key without disturbing sender selection, then select current.
        provider.set_shared_key(next, ((epoch.wrapping_add(1)) % 16) as i32);
        provider.set_shared_key(current, (epoch % 16) as i32);
        true
    }

    fn make_active(root: [u8; 32], started_at: chrono::DateTime<chrono::Utc>) -> Rc<RefCell<Option<ActiveCallState>>> {
        let mut call = Call::new(ChannelId::new(), UserId::new(), CallType::Video);
        call.id = CALL_ID.parse().unwrap();
        call.started_at = Some(started_at);
        let key_state = CallKeyState::new(&root, CALL_ID).unwrap();
        Rc::new(RefCell::new(Some(ActiveCallState {
            shield_confirmed: false,
            _unconsented_media: None,
            reconnect_media: None,
            fresh_rejoin_used: false,
            call,
            key_state,
            livekit_url: String::new(),
            publish_gate: PublishGate::default(),
        })))
    }

    /// Simulates a DM call ringing past one or more 30 s ratchet boundaries
    /// (35 s -> epoch 1, 65 s -> epoch 2) before the callee answers. Both
    /// caller (`reset_dm_media_key_with` + restarted ratchet scheduler) and
    /// callee (`start_key_ratchet_scheduler`) must immediately decrypt each
    /// other's very first frame (0 dropped frames), wipe placeholder slots,
    /// and advance in lockstep on the next 30 s boundary.
    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn dm_caller_answer_after_30s_ringing_syncs_epoch_and_decrypts_first_frame() {
        for (ring_secs, expected_epoch) in [(35i64, 1u32), (65i64, 2u32)] {
            tokio::task::LocalSet::new()
                .run_until(async move {
                    let shared_root = [0x42u8; 32];
                    let placeholder_root = [0u8; 32];
                    let call_start = chrono::Utc::now();
                    let answer_base = tokio::time::Instant::now();
                    let answer_offset = chrono::Duration::seconds(ring_secs);
                    let clock: Rc<dyn Fn() -> chrono::DateTime<chrono::Utc>> = Rc::new(move || {
                        call_start + answer_offset + chrono::Duration::from_std(answer_base.elapsed()).unwrap()
                    });

                    // Caller connected at T0 with placeholder key; simulate
                    // placeholder keys sitting in slots 0..=expected_epoch+1.
                    let caller_active = make_active(placeholder_root, call_start);
                    let placeholder_chain = CallKeyState::new(&placeholder_root, CALL_ID).unwrap();
                    let caller_provider = make_provider(placeholder_chain.current_key_vec());
                    {
                        let mut ph = placeholder_chain.clone();
                        for e in 0..=expected_epoch {
                            let next = ph.peek_next_key().unwrap().to_vec();
                            install_into_provider(&caller_provider, e, ph.current_key_vec(), next);
                            ph.ratchet().unwrap();
                        }
                    }

                    // Callee answers at T0 + ring_secs with real shared root key.
                    let callee_active = make_active(shared_root, call_start);
                    let callee_initial = callee_active.borrow().as_ref().unwrap().key_state.current_key_vec();
                    let callee_provider = make_provider(callee_initial);
                    let callee_cancel = Rc::new(RefCell::new(None));
                    let cp_for_sched = callee_provider.clone();
                    start_key_ratchet_scheduler(
                        &callee_cancel,
                        &callee_active,
                        Rc::new(move |e, c, n| install_into_provider(&cp_for_sched, e, c, n)),
                        clock.clone(),
                    );
                    tokio::task::yield_now().await;

                    // Caller receives answer at T0 + ring_secs and runs DM key reset + timer restart.
                    let caller_p_reset = caller_provider.clone();
                    assert!(reset_dm_media_key_with(
                        &caller_active,
                        shared_root.to_vec(),
                        clock(),
                        move |e, c, n| install_into_provider(&caller_p_reset, e, c, n),
                    ));
                    let caller_cancel = Rc::new(RefCell::new(None));
                    let caller_p_sched = caller_provider.clone();
                    start_key_ratchet_scheduler(
                        &caller_cancel,
                        &caller_active,
                        Rc::new(move |e, c, n| install_into_provider(&caller_p_sched, e, c, n)),
                        clock.clone(),
                    );
                    tokio::task::yield_now().await;

                    // Both peers must be on the exact same epoch and decrypt first frame immediately.
                    assert_eq!(caller_active.borrow().as_ref().unwrap().key_state.epoch(), expected_epoch);
                    assert_eq!(callee_active.borrow().as_ref().unwrap().key_state.epoch(), expected_epoch);
                    let caller_idx = caller_provider.get_latest_key_index();
                    let callee_idx = callee_provider.get_latest_key_index();
                    assert_eq!(caller_idx, (expected_epoch % 16) as i32);
                    assert_eq!(callee_idx, (expected_epoch % 16) as i32);

                    // First frame from callee -> caller (0 dropped frames).
                    assert_eq!(
                        caller_provider.get_shared_key(callee_idx),
                        callee_provider.get_shared_key(callee_idx),
                        "ring_secs={ring_secs}: caller must decrypt callee's first frame immediately"
                    );
                    // First frame from caller -> callee (0 dropped frames).
                    assert_eq!(
                        callee_provider.get_shared_key(caller_idx),
                        caller_provider.get_shared_key(caller_idx),
                        "ring_secs={ring_secs}: callee must decrypt caller's first frame immediately"
                    );
                    // Adjacent slots (previous + next) must also match with zero placeholder leftovers.
                    let prev_slot = ((expected_epoch - 1) % 16) as i32;
                    let next_slot = ((expected_epoch + 1) % 16) as i32;
                    assert_eq!(caller_provider.get_shared_key(prev_slot), callee_provider.get_shared_key(prev_slot));
                    assert_eq!(caller_provider.get_shared_key(next_slot), callee_provider.get_shared_key(next_slot));

                    // Advance past the next 30 s boundary: both timers ratchet in lockstep.
                    let next_boundary_wait = ((expected_epoch + 1) as i64 * 30 - ring_secs) as u64 + 1;
                    tokio::time::advance(std::time::Duration::from_secs(next_boundary_wait)).await;
                    tokio::task::yield_now().await;

                    let next_epoch = expected_epoch + 1;
                    assert_eq!(caller_active.borrow().as_ref().unwrap().key_state.epoch(), next_epoch);
                    assert_eq!(callee_active.borrow().as_ref().unwrap().key_state.epoch(), next_epoch);
                    let idx2 = (next_epoch % 16) as i32;
                    assert_eq!(caller_provider.get_latest_key_index(), idx2);
                    assert_eq!(callee_provider.get_latest_key_index(), idx2);
                    assert_eq!(caller_provider.get_shared_key(idx2), callee_provider.get_shared_key(idx2));

                    stop_key_ratchet_timer(&caller_cancel);
                    stop_key_ratchet_timer(&callee_cancel);
                })
                .await;
        }
    }

    /// Forward and backward clock skew across the 30 s ratchet boundary must
    /// decrypt the first frame in both directions with 0 dropped frames because
    /// both `reset_dm_media_key_with` and `start_key_ratchet_scheduler` pre-install
    /// the adjacent next slot (even at epoch 0) and retain the previous slot.
    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn dm_forward_and_backward_clock_skew_decrypts_first_frame_with_zero_drops() {
        for (caller_secs, callee_secs) in [(29i64, 31i64), (31i64, 29i64), (59i64, 61i64)] {
            tokio::task::LocalSet::new()
                .run_until(async move {
                    let shared_root = [0x77u8; 32];
                    let call_start = chrono::Utc::now();

                    // Caller executes reset_dm_media_key_with at caller_secs.
                    let caller_active = make_active([0u8; 32], call_start);
                    let caller_provider = make_provider(vec![0u8; 32]);
                    let caller_p = caller_provider.clone();
                    assert!(reset_dm_media_key_with(
                        &caller_active,
                        shared_root.to_vec(),
                        call_start + chrono::Duration::seconds(caller_secs),
                        move |e, c, n| install_into_provider(&caller_p, e, c, n),
                    ));

                    // Callee joins at callee_secs and runs start_key_ratchet_scheduler.
                    let callee_active = make_active(shared_root, call_start);
                    let callee_init = callee_active.borrow().as_ref().unwrap().key_state.current_key_vec();
                    let callee_provider = make_provider(callee_init);
                    let callee_cancel = Rc::new(RefCell::new(None));
                    let callee_p = callee_provider.clone();
                    let callee_now = call_start + chrono::Duration::seconds(callee_secs);
                    start_key_ratchet_scheduler(
                        &callee_cancel,
                        &callee_active,
                        Rc::new(move |e, c, n| install_into_provider(&callee_p, e, c, n)),
                        Rc::new(move || callee_now),
                    );
                    tokio::task::yield_now().await;

                    let caller_idx = caller_provider.get_latest_key_index();
                    let callee_idx = callee_provider.get_latest_key_index();
                    assert_ne!(caller_idx, callee_idx, "skew must place peers on adjacent epochs");

                    // Callee's first frame decrypts immediately on caller.
                    assert_eq!(
                        caller_provider.get_shared_key(callee_idx),
                        callee_provider.get_shared_key(callee_idx),
                        "skew ({caller_secs}s vs {callee_secs}s): caller must decrypt callee's first frame"
                    );
                    // Caller's first frame decrypts immediately on callee.
                    assert_eq!(
                        callee_provider.get_shared_key(caller_idx),
                        caller_provider.get_shared_key(caller_idx),
                        "skew ({caller_secs}s vs {callee_secs}s): callee must decrypt caller's first frame"
                    );

                    stop_key_ratchet_timer(&callee_cancel);
                })
                .await;
        }
    }

    #[test]
    fn dm_key_reset_bounds_excessive_wall_clock_catch_up() {
        let shared_root = [0x55u8; 32];
        // Server timestamp 48 hours in the past exceeds MAX_RATCHET_CATCH_UP (24 h).
        let ancient_start = chrono::Utc::now() - chrono::Duration::hours(48);
        let active = make_active([0u8; 32], ancient_start);
        let provider = make_provider(vec![0u8; 32]);
        let p = provider.clone();
        let mut installed_epochs = Vec::new();
        assert!(reset_dm_media_key_with(
            &active,
            shared_root.to_vec(),
            chrono::Utc::now(),
            |e, c, n| {
                installed_epochs.push(e);
                install_into_provider(&p, e, c, n)
            },
        ));
        assert_eq!(installed_epochs, vec![0]);
        assert_eq!(active.borrow().as_ref().unwrap().key_state.epoch(), 0);
        assert_eq!(provider.get_latest_key_index(), 0);
        assert!(provider.get_shared_key(1).is_some(), "next slot pre-installed");
    }
}
