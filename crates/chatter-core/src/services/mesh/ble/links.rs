use super::*;

impl BleRuntime {
    pub(super) fn install_inbound_admission(&self) {
        let config = Arc::clone(&self.config);
        let state = Arc::clone(&self.state);
        let scans = Arc::clone(&self.matched_scans);
        let previews = Arc::clone(&self.pairing_previews);
        self.radio.set_inbound_admission(Arc::new(move |inbound| {
            let now = Instant::now();
            match admission::inbound_admission(&config, &state, &scans, inbound, now) {
                Some(ConnectionAdmission::Pairing) => {
                    let already_outbound = state.with(|inner| {
                        inner.connecting.contains(&inbound.address)
                            || inner
                                .address_of
                                .values()
                                .any(|address| *address == inbound.address)
                    });
                    !already_outbound && previews.lock().reserve_inbound(&inbound.address, now)
                }
                Some(_) => true,
                None => false,
            }
        }));
    }

    // ------------------------------------------------------------- link events

    pub(super) async fn on_link_event(&mut self, event: LinkEvent) {
        match event {
            LinkEvent::Discovered {
                address,
                rssi,
                beacon,
            } => self.on_discovered(&address, rssi, beacon).await,
            LinkEvent::Connected {
                link,
                role,
                max_write,
                inbound,
            } => {
                self.on_connected(link, role, max_write, inbound.as_ref())
                    .await
            }
            LinkEvent::Disconnected { link } => self.on_disconnected(&link, Instant::now()).await,
            LinkEvent::Data { link, bytes } => self.on_data(&link, bytes).await,
            LinkEvent::PeripheralRoleEnded => {
                // Not fatal and not recoverable from here: outbound links still
                // work, so the mesh is half alive, and that is precisely the state
                // worth saying out loud. A peer that dials us now gets nowhere and
                // has no way to know why.
                tracing::warn!(
                    target: "mesh::ble",
                    "this device can no longer be connected to; inbound links have \
                     stopped being served, and only outbound ones will form now"
                );
                self.degraded(
                    "Other devices can no longer connect to this one over Bluetooth. \
                     Turn Mesh off and back on to restore it."
                        .to_string(),
                );
            }
            LinkEvent::AdapterPowerChanged { powered } => {
                if !powered {
                    self.matched_scans.lock().clear();
                    *self.pairing_previews.lock() = Default::default();
                    self.link_admission.clear();
                    self.pairing_exchanges.clear();
                    self.pending_central = None;
                    self.central_admissions.clear();
                }
                self.state.with(|state| {
                    state.adapter_powered = powered;
                    if !powered {
                        // Every link dies with the adapter. Keeping the bindings
                        // would make the router believe it can still write.
                        state.links.clear();
                        state.awaiting_pairing_proof.clear();
                        state.max_write.clear();
                        state.address_of.clear();
                        state.connecting.clear();
                        state.scheduler.reset();
                    }
                });
                self.emit_status();
                self.emit_peers();
            }
        }
    }

    /// Queue only recognized contacts or addresses permitted by an active opt-in.
    pub(super) async fn on_discovered(&mut self, address: &str, rssi: i16, beacon: PairingBeacon) {
        let instant = Instant::now();
        if self.state.paired_contact_for_beacon(&beacon).is_some() {
            self.matched_scans.lock().remember(address, beacon, instant);
        }
        if self.outbound_admission(address, instant).is_none() {
            return;
        }

        let now = now_millis();
        let decision = self.state.with(|state| {
            let candidate =
                chatter_mesh_link::scheduler::ConnectionCandidate::new(address, rssi, now);
            let connected_or_connecting =
                state.links.count_role(LinkRole::Central) + state.connecting.len();
            let existing = ExistingConnectionState {
                is_connecting: state.connecting.contains(address),
                is_connected: state
                    .address_of
                    .values()
                    .any(|known| known.as_str() == address),
                last_connect_attempt_ms: None,
            };
            // `peripheral_state` is the radio's per-address stale handle state
            // (CoreBluetooth); never pass global inbound Peripheral link count,
            // or every new peer is cancelled as stale whenever >=1 inbound link
            // is up. Per-address link state is already conveyed via `existing`.
            state.scheduler.handle_discovery(
                &candidate,
                connected_or_connecting,
                Some(existing),
                PeripheralConnectionState::Disconnected,
                now,
            )
        });

        match decision {
            DiscoveryDecision::ConnectNow => self.dial(address).await,
            DiscoveryDecision::CancelStaleConnection => {
                self.state.with(|state| {
                    state.connecting.remove(address);
                });
            }
            // Queued and retry are both "drain later", which the tick does.
            DiscoveryDecision::Queued
            | DiscoveryDecision::ScheduleRetry { .. }
            | DiscoveryDecision::Ignore => {}
        }
    }

    pub(super) fn outbound_admission(
        &self,
        address: &str,
        now: Instant,
    ) -> Option<ConnectionAdmission> {
        let matched = admission::recent_contact(&self.state, &self.matched_scans, address, now);
        let permission = self.config.connection_admission(matched, now)?;
        match &permission {
            ConnectionAdmission::Paired(contact)
                if self.failed_pairing_proofs.blocks(contact, now)
                    || self.state.paired_session(contact)
                    || self.link_admission.values().any(|record| {
                        record.expected_contact.as_ref() == Some(contact)
                            && record.permits_proof(&self.config, now)
                    }) =>
            {
                None
            }
            ConnectionAdmission::Pairing
                if self.has_pairing_preview(LinkRole::Central)
                    || !self.pairing_previews.lock().allows_central(address, now) =>
            {
                None
            }
            _ => Some(permission),
        }
    }

    fn has_pairing_preview(&self, role: LinkRole) -> bool {
        self.link_admission.iter().any(|(link, record)| {
            record
                .preview
                .as_ref()
                .is_some_and(|(held_role, _)| *held_role == role)
                && !self.state.is_paired_link(link)
        })
    }

    pub(super) async fn close_lapsed_admissions(&mut self, now: Instant) {
        for (link, record) in &mut self.link_admission {
            if self.state.is_paired_link(link)
                && let Some((role, address)) = record.preview.take()
            {
                self.pairing_previews
                    .lock()
                    .release(role, address, now, false);
            }
        }
        let public_chat = self.config.public_chat_enabled();
        let expired: Vec<_> = self
            .link_admission
            .iter()
            .filter(|(link, record)| {
                (!public_chat || record.expected_contact.is_some())
                    && !record.permits_proof(&self.config, now)
                    && !self.state.is_paired_link(link)
            })
            .map(|(link, _)| link.clone())
            .collect();
        for link in expired {
            self.state
                .with(|state| state.links.set_writable(&link, false));
            let _ = self.radio.disconnect(&link).await;
            self.on_disconnected(&link, now).await;
        }
    }

    /// Start a connect without blocking the loop; [`finish_dial`] applies it.
    pub(super) async fn dial(&mut self, address: &str) {
        // Adverts repeat every few hundred ms, so a skipped dial is retried by
        // the next discovery or queue drain rather than lost.
        if self.dial_in_flight {
            return;
        }
        let Some(permission) = self.outbound_admission(address, Instant::now()) else {
            return;
        };
        let beacon = match &permission {
            ConnectionAdmission::Paired(contact) => {
                let Some(beacon) = self
                    .state
                    .pairing_beacon_for_contact(&self.broadcast_peer_id(), contact)
                else {
                    return;
                };
                Some(beacon)
            }
            _ => None,
        };
        self.pending_central = Some((address.to_owned(), permission));
        self.dial_in_flight = true;
        let now = now_millis();
        self.state.with(|state| {
            state.connecting.insert(address.to_string());
            state.scheduler.note_connect_attempt(now);
        });
        let radio = Arc::clone(&self.radio);
        let tx = self.dial_tx.clone();
        let address = address.to_string();
        tokio::spawn(async move {
            let result = radio.connect_with_beacon(&address, beacon).await;
            // A closed receiver means the runtime has stopped; nothing to apply.
            let _ = tx.send(DialOutcome { address, result });
        });
    }

    pub(super) fn finish_dial(&mut self, outcome: DialOutcome) {
        self.dial_in_flight = false;
        let permission = self.pending_central.take();
        // BlueZ pauses its own discovery session for a dial. Its scan duty
        // state must issue a fresh StartScanning on the next tick.
        #[cfg(target_os = "linux")]
        self.state.with(|state| state.duty.reset());
        let DialOutcome { address, result } = outcome;
        let address = address.as_str();
        match result {
            Ok(link) => {
                if let Some(permission) = permission {
                    self.central_admissions.insert(link.clone(), permission);
                }
                self.state.with(|state| {
                    // `Connected` can now be handled before this result: the
                    // link layer emits it from the connect itself.
                    if state.links.is_writable(&link) {
                        state.connecting.remove(address);
                    }
                    state.address_of.insert(link, address.to_string());
                    state.scheduler.note_connected(address);
                });
            }
            Err(error) => {
                if matches!(permission, Some((_, ConnectionAdmission::Pairing))) {
                    self.pairing_previews.lock().release(
                        LinkRole::Central,
                        address.to_owned(),
                        Instant::now(),
                        true,
                    );
                }
                let timed_out =
                    matches!(error, chatter_mesh_link::LinkError::ConnectTimedOut { .. });
                self.state.with(|state| {
                    state.connecting.remove(address);
                    // A timeout earns the long ignore window; an outright failure
                    // earns only the short one. `note_connect_timeout` existed and
                    // was never reachable from here, because the radio layer
                    // reported a timeout as an ordinary failure — so the window it
                    // documents had never once applied.
                    let finished_ms = now_millis();
                    if timed_out {
                        state.scheduler.note_connect_timeout(address, finished_ms);
                    } else {
                        state.scheduler.note_connect_failed(address, finished_ms);
                    }
                    // A queued advert predating this failure may name a rotated
                    // private address that no longer exists. Only a fresh scan
                    // result may put it back in the queue for another dial.
                    state.scheduler.remove_candidate(address);
                });
                // A timeout is worth saying out loud; an outright failure is not.
                // A peer that walked out of range is ordinary churn and would
                // drown the log, but twenty seconds spent half-connected is the
                // symptom of the unexplained link death, and the error now names
                // the stage that hung. Debug is invisible on Android, which is
                // where the question gets asked.
                if timed_out {
                    tracing::warn!(target: "mesh::ble", %address, %error, "connect timed out");
                } else {
                    tracing::debug!(target: "mesh::ble", %address, %error, "connect failed");
                }
            }
        }
    }

    /// Tests drive the loop by hand: wait for the one dial in flight and apply it.
    #[cfg(test)]
    pub(super) async fn settle_dial(&mut self) {
        let outcome = self
            .dial_rx
            .as_mut()
            .expect("runtime not running")
            .recv()
            .await
            .expect("a dial was started");
        self.finish_dial(outcome);
    }

    async fn on_connected(
        &mut self,
        link: LinkId,
        role: LinkRole,
        max_write: usize,
        inbound: Option<&InboundLink>,
    ) {
        let now = Instant::now();
        let (permission, address) = match role {
            LinkRole::Central => {
                let previous = self
                    .central_admissions
                    .remove(&link)
                    .or_else(|| self.pending_central.take());
                let (contact, address) = match previous {
                    Some((address, ConnectionAdmission::Paired(contact))) => {
                        (Some(contact), Some(address))
                    }
                    Some((address, _)) => (None, Some(address)),
                    None => (None, None),
                };
                (self.config.connection_admission(contact, now), address)
            }
            LinkRole::Peripheral => (
                inbound.and_then(|inbound| {
                    admission::inbound_admission(
                        &self.config,
                        &self.state,
                        &self.matched_scans,
                        inbound,
                        now,
                    )
                }),
                inbound.map(|incoming| incoming.address.clone()),
            ),
        };
        let (expected_contact, preview) = match (permission, address) {
            (Some(ConnectionAdmission::Paired(contact)), _) => (Some(contact), None),
            (Some(ConnectionAdmission::PublicChat), _) => (None, None),
            (Some(ConnectionAdmission::Pairing), Some(address))
                if !self.has_pairing_preview(role) =>
            {
                let Some(deadline) = self.config.pairing_deadline(now) else {
                    let _ = self.radio.disconnect(&link).await;
                    return;
                };
                if role == LinkRole::Peripheral {
                    let reserved = {
                        let mut previews = self.pairing_previews.lock();
                        let reserved = previews.reserve_inbound(&address, now);
                        if reserved {
                            previews.hold_inbound(&address, deadline);
                        }
                        reserved
                    };
                    if !reserved {
                        let _ = self.radio.disconnect(&link).await;
                        return;
                    }
                }
                (None, Some((role, address)))
            }
            _ => {
                let _ = self.radio.disconnect(&link).await;
                return;
            }
        };
        let needs_proof = expected_contact.is_some();
        let mut record = admission::LinkAdmission::new(expected_contact, now);
        record.role = Some(role);
        record.preview = preview;
        self.link_admission.insert(link.clone(), record);
        self.link_last_inbound_ms.insert(link.clone(), now_millis());
        self.state.with(|state| {
            state.links.link_up(link.clone(), role);
            if needs_proof {
                state.awaiting_pairing_proof.insert(link.clone());
            }
            // `Connected` means writable: the trait's contract is that an
            // implementation withholds this event until the link can carry a
            // write, so the flag is set here rather than waited for.
            state.links.set_writable(&link, true);
            state.max_write.insert(link.clone(), max_write);
            if let Some(address) = state.address_of.get(&link).cloned() {
                state.connecting.remove(&address);
            }
        });
        self.emit_status();
        // Announce straight away: a peer that has just connected knows nothing
        // about us until one arrives, and the cadence timer may be seconds out.
        self.announce().await;
        self.flush_buffered_writes().await;
    }

    async fn on_disconnected(&mut self, link: &LinkId, instant: Instant) {
        let now = now_millis();
        self.link_last_inbound_ms.remove(link);
        if let Some(record) = self.link_admission.remove(link) {
            if record.role == Some(LinkRole::Central)
                && let Some(contact) = record.expected_contact
                && self
                    .state
                    .with(|state| state.awaiting_pairing_proof.contains(link))
            {
                self.failed_pairing_proofs.record(contact, instant);
            }
            if let Some((role, address)) = record.preview {
                let cool = !self.state.is_paired_link(link);
                self.pairing_previews
                    .lock()
                    .release(role, address, instant, cool);
            }
        }
        self.central_admissions.remove(link);
        self.pairing_exchanges.remove(link);
        let peer = self.state.with(|state| {
            let (moved, discarded) = rescue_link_writes(state, link, None);
            let peer = state.links.link_down(link);
            state.awaiting_pairing_proof.remove(link);
            state.max_write.remove(link);
            state.assembler.discard(link);
            if moved > 0 || !discarded.is_empty() {
                tracing::info!(target: "mesh::ble", %link, moved, discarded = discarded.len(),
                    "link closed with queued frames");
            }
            if let Some(peer) = &peer {
                state.dm_handshake_at_ms.remove(peer);
                state.known_peer_reopen_attempts.remove(peer);
            }
            if let Some(address) = state.address_of.remove(link) {
                state.connecting.remove(&address);
                state.scheduler.note_disconnected(&address, now);
            }
            // A session outlives its link on purpose — the peer may come back on
            // another one — but the link's Noise authentication does not.
            state.links.clear_noise_authentication(link);
            peer
        });
        self.reconcile_peers();
        self.emit_status();
        if let Some(peer) = peer {
            tracing::debug!(target: "mesh::ble", peer = %peer, "link down");
            self.retry_pending_dm_handshake(&peer).await;
        }
    }

    pub(super) async fn on_data(&mut self, link: &LinkId, bytes: Vec<u8>) {
        if !self.state.with(|state| state.links.is_writable(link)) {
            return;
        }
        let now = now_millis();
        self.link_last_inbound_ms.insert(link.clone(), now);
        let appended = self.state.with(|state| {
            let offset = state.assembler.buffered_bytes(link);
            state.last_traffic_ms = now;
            state.assembler.append(
                link,
                &[InboundChunk { offset, bytes }],
                InboundLimits::default(),
                now,
            )
        });

        // Both discard paths report the numbers that tell them apart, and both at
        // warn. The metadata was already being assembled and then thrown away with
        // `..`, which is how a peer whose frames never land looks identical to a
        // peer that never sent any. `received=56 expected=70` is what made the
        // fragment-expiry bug findable; the same applies here.
        match appended {
            InboundAppend::Decoded { packet, metadata } => {
                report_stall_discard(link, &metadata);
                self.on_packet(link, *packet).await
            }
            InboundAppend::Waiting { metadata } => report_stall_discard(link, &metadata),
            InboundAppend::Oversized { metadata } => {
                tracing::warn!(
                    target: "mesh::ble",
                    link = %link,
                    needed_bytes = metadata.accumulated_bytes,
                    cap_bytes = InboundLimits::default().cap_bytes,
                    appended_bytes = metadata.appended_bytes,
                    packet_type = ?metadata.packet_type,
                    "inbound frame over the cap; the link's buffer was dropped"
                );
            }
        }
    }

    // ----------------------------------------------------------------- inbound

    pub(super) async fn on_packet(&mut self, link: &LinkId, packet: BitchatPacket) {
        let pairing_only = !self.config.public_chat_enabled() && !self.state.is_paired_link(link);
        if !self.allows_public_packet(&packet)
            || !self.allows_link_frame(link, broadcasts::packet_kind(&packet))
        {
            return;
        }
        let now_ms = now_millis();
        let channel_fragment = if packet.message_type() == Some(MessageType::Fragment) {
            chatter_mesh::fragment::FragmentHeader::parse(&packet)
                .ok()
                .filter(|(header, _)| header.original_type == MessageType::ChannelMessage.as_u8())
        } else {
            None
        };
        if packet.message_type() == Some(MessageType::ChannelMessage) || channel_fragment.is_some()
        {
            if packet.message_type() == Some(MessageType::ChannelMessage)
                && packet.payload.len() > 290
            {
                return;
            }
            if channel_fragment
                .as_ref()
                .is_some_and(|(header, _)| header.total > 8)
            {
                return;
            }
            if channel_fragment
                .as_ref()
                .is_some_and(|(_, chunk)| chunk.len() > 512)
            {
                return;
            }
            let key = link.to_string();
            self.channel_ingress
                .retain(|_, (start, _)| now_ms.saturating_sub(*start) < 60_000);
            if self.channel_ingress.len() >= 128 && !self.channel_ingress.contains_key(&key) {
                return;
            }
            let budget = self.channel_ingress.entry(key).or_insert((now_ms, 0));
            if budget.1 >= CHANNEL_INGRESS_PER_MINUTE {
                return;
            }
            budget.1 += 1;
        }
        let private_fragment = if packet.message_type() == Some(MessageType::Fragment) {
            chatter_mesh::fragment::FragmentHeader::parse(&packet)
                .ok()
                .filter(|(header, _)| header.original_type == MessageType::GroupMessage.as_u8())
        } else {
            None
        };
        if packet.message_type() == Some(MessageType::GroupMessage) || private_fragment.is_some() {
            if !self.group_traffic_allowed(link)
                || (packet.message_type() == Some(MessageType::GroupMessage)
                    && packet.payload.len() > 4096)
            {
                return;
            }
            if private_fragment
                .as_ref()
                .is_some_and(|(header, chunk)| header.total > 8 || chunk.len() > 512)
            {
                return;
            }
            let key = link.to_string();
            self.private_ingress
                .retain(|_, (start, _)| now_ms.saturating_sub(*start) < 60_000);
            if self.private_ingress.len() >= 128 && !self.private_ingress.contains_key(&key) {
                return;
            }
            let budget = self.private_ingress.entry(key).or_insert((now_ms, 0));
            if budget.1 >= CHANNEL_INGRESS_PER_MINUTE {
                return;
            }
            budget.1 += 1;
        }
        let now_s = now_secs();
        let local = self.identity.peer_id();
        let claimed = PeerId::from_bytes(&packet.sender_id);
        let bound = self.state.with(|state| {
            state
                .links
                .peer_for(link)
                .or_else(|| state.links.discovery_peer_for(link))
                .cloned()
        });
        if pairing_only {
            if packet.is_rsr || bound.as_ref().is_some_and(|peer| *peer != claimed) {
                return;
            }
            let kind = broadcasts::packet_kind(&packet);
            if kind == Some(MessageType::Announce) && packet.ttl != DIRECT_ANNOUNCE_TTL {
                return;
            }
            if kind != Some(MessageType::Announce) && !self.addressed_to_us(&packet) {
                return;
            }
        }

        // Which peer's outstanding request this could be answering.
        //
        // For a sync response that is the peer on the *link* — the one that
        // forwarded it — not the ID stamped on the packet. A gossip response
        // carries another peer's packet verbatim, so its sender is the original
        // author and can be anybody, including us. Asking "do we have a request
        // out to the author" therefore answered a question nobody had, and every
        // response was rejected as unsolicited: the guard names the link peer in
        // its rejection while this had computed the answer for the author.
        //
        // `IngressGuard::evaluate` picks the same peer for the same reason and
        // passes it to the closure below; the closure cannot use it directly only
        // because `self.gossip` may not be borrowed inside `self.state.with`.
        let validation_peer = if packet.is_rsr {
            bound.clone().unwrap_or_else(|| claimed.clone())
        } else {
            claimed.clone()
        };
        let solicited = self
            .gossip
            .is_valid_response(&validation_peer, packet.is_rsr, now_s);

        // Copied out so the closure below borrows only the state, not the whole
        // runtime.
        let guard = self.guard;
        let accepted = self.state.with(|state| {
            guard.evaluate(
                IngressInput {
                    packet: &packet,
                    claimed_sender: &claimed,
                    bound_peer: bound.as_ref(),
                    local_peer: &local,
                    now_unix_millis: now_ms,
                },
                &state.self_broadcasts,
                |_| solicited,
            )
        });

        let (received_from, verified_stale_key) = match accepted {
            Ok(accepted) => (accepted.received_from, None),
            Err(rejection) => {
                // Every check before the timestamp passed: the guard decides
                // freshness last. See `stale_sync_answer_from` for the one case
                // let through.
                let admitted = match &rejection {
                    IngressRejection::TimestampSkew { .. } => self.stale_sync_answer_from(
                        bound.as_ref(),
                        &packet,
                        &claimed,
                        now_ms,
                        now_s,
                    ),
                    _ => None,
                };
                let Some((peer, author_key)) = admitted else {
                    // A packet addressed to us that we refuse is a conversation
                    // that silently stops (a Noise opening from a restarted peer
                    // never answered); debug is invisible on Android.
                    let addressed_here = packet
                        .recipient_id
                        .is_some_and(|id| PeerId::from_bytes(&id) == local);
                    if addressed_here {
                        tracing::info!(
                            target: "mesh::ble",
                            %rejection,
                            msg_type = packet.msg_type,
                            claimed_sender = %claimed,
                            bound_peer = ?bound,
                            "directed packet rejected at ingress"
                        );
                    }
                    // `pending` is the whole of the RSR decision: a response is
                    // exempt from the freshness check only while we have an
                    // outstanding request to that peer. Printing the count next to
                    // the rejection is what distinguishes "we never asked" from
                    // "we asked and the bookkeeping lost it".
                    tracing::debug!(
                        target: "mesh::ble",
                        %rejection,
                        is_rsr = packet.is_rsr,
                        claimed_sender = %claimed,
                        pending_sync_peers = ?self.gossip.pending_request_peers(),
                        "packet rejected at ingress"
                    );
                    return;
                };
                tracing::debug!(
                    target: "mesh::ble",
                    from = %peer,
                    author = %claimed,
                    age_ms = now_ms.saturating_sub(packet.timestamp),
                    "stale sync answer admitted"
                );
                (peer, Some(author_key))
            }
        };

        // Dedup before anything with a side effect. A flooded mesh delivers the
        // same packet on several links, and processing each one duplicates the
        // message and re-relays it.
        let duplicate = self.state.with(|state| {
            let key = MessageDeduplicator::dedup_key(&packet);
            if !MessageDeduplicator::should_deduplicate(&packet, &local) {
                return false;
            }
            if state.dedup.is_duplicate(&key, now_s) {
                return true;
            }
            state.dedup.mark_processed(&key, now_s);
            false
        });
        if duplicate {
            return;
        }

        self.state.with(|state| {
            state.ingress.record_if_new(
                &packet,
                link.clone(),
                received_from.clone(),
                now_ms,
                chatter_mesh_link::registry::INGRESS_RECORD_LIFETIME_MS,
            );
            if state.links.peer_for(link) == Some(&received_from) {
                state.peers.update_last_seen(&received_from, now_ms);
            }
        });

        if packet.message_type() == Some(MessageType::Fragment) {
            self.on_fragment(
                link,
                &packet,
                &claimed,
                &local,
                bound.as_ref(),
                pairing_only,
                now_ms,
                now_s,
            )
            .await;
            return;
        }
        let retainable = self
            .handle_typed_with_verdict(link, &packet, &claimed, verified_stale_key)
            .await;

        // Refused identity-control packets must not be propagated to peers.
        if !retainable || pairing_only {
            return;
        }
        if packet.is_broadcast() && broadcasts::allows_forwarding(&self.config, &packet) {
            self.gossip.on_public_packet_seen(&packet, now_s);
        }
        // TTL 0 already stops the relay; this does not depend on that.
        if verified_stale_key.is_some() {
            return;
        }
        self.relay(link, &packet, &local).await;
    }

    /// The link peer, when a packet the guard refused only as too old is an
    /// answer to our sync request from a bitchat-android peer.
    ///
    /// bitchat-android answers with TTL 0 and no RSR flag
    /// (`GossipSyncManager.kt`, `pkt.copy(ttl = SYNC_TTL_HOPS)`), so any public
    /// message more than two minutes old that we lack failed the skew check,
    /// was never filed, and came back every round. Admitted only when all hold,
    /// and refused otherwise:
    ///
    /// - TTL 0 and no RSR flag: the shape of that answer. RSR keeps its own path.
    /// - A broadcast `Message`, the only type bitchat-android serves that we
    ///   would display. Announces have their own age policy; fragments skip the
    ///   dedup cache, so a replay of one could not be recognised.
    /// - In the past. A future timestamp past the skew stays refused.
    /// - Not our own: the guard has already refused that, checked again here.
    /// - On a link bound to a peer that has announced, and we have
    ///   a sync request outstanding to that peer.
    /// - Inside the retention window our own store keeps for the type.
    /// - Not already held by the store. With the dedup cache in `on_packet`, a
    ///   replay is dropped.
    /// - Signed by its author's announced key, so a forgery is not filed and
    ///   served onward.
    ///
    /// The caller never relays it.
    fn stale_sync_answer_from(
        &self,
        bound: Option<&PeerId>,
        packet: &BitchatPacket,
        claimed: &PeerId,
        now_ms: u64,
        now_s: u64,
    ) -> Option<(PeerId, [u8; 32])> {
        if packet.ttl != 0 || packet.is_rsr {
            return None;
        }
        if packet.message_type() != Some(MessageType::Message) || !packet.is_broadcast() {
            return None;
        }
        if packet.timestamp >= now_ms || *claimed == self.identity.peer_id() {
            return None;
        }
        let peer = bound?;
        if !self.state.with(|state| state.peers.info(peer).is_some()) {
            return None;
        }
        if !self.gossip.awaits_answer_from(peer, now_s)
            || !self.gossip.within_retention(packet, now_s)
            || self.gossip.holds(packet)
        {
            return None;
        }
        let key = self.matching_signing_key(claimed, packet, None)?;
        Some((peer.clone(), key))
    }

    /// The assembler releases fragments for relay and gossip after index zero
    /// establishes their encoded type. Local dispatch also checks the full frame.
    #[allow(clippy::too_many_arguments)]
    async fn on_fragment(
        &mut self,
        link: &LinkId,
        packet: &BitchatPacket,
        claimed: &PeerId,
        local: &PeerId,
        bound: Option<&PeerId>,
        pairing_only: bool,
        now_ms: u64,
        now_s: u64,
    ) {
        let Ok((header, chunk)) = chatter_mesh::fragment::FragmentHeader::parse(packet) else {
            return;
        };
        let private_group = header.original_type == MessageType::GroupMessage.as_u8();
        if header.index == 0 && chunk.get(1) != Some(&header.original_type) {
            return;
        }
        let received = self.state.with(|state| {
            if header.original_type == MessageType::RequestSync.as_u8()
                && state
                    .links
                    .peer_for(link)
                    .or_else(|| state.links.discovery_peer_for(link))
                    != Some(claimed)
            {
                return None;
            }
            let authenticated_sender = state.links.is_noise_authenticated(link, claimed);
            state
                .fragments
                .receive(
                    packet,
                    link.clone(),
                    link.as_str().len(),
                    authenticated_sender,
                    now_s,
                )
                .ok()
        });
        let Some(received) = received else { return };
        let mut suppress_forwards = false;
        if let Some(bytes) = received.reassembled {
            let Ok(mut inner) = codec::decode(&bytes) else {
                self.state
                    .with(|state| state.fragments.reject_completion(packet, header));
                return;
            };
            if inner.msg_type != header.original_type
                || inner.sender_id != packet.sender_id
                || inner.message_type() == Some(MessageType::Fragment)
            {
                self.state
                    .with(|state| state.fragments.reject_completion(packet, header));
                return;
            }
            inner.ttl = inner.ttl.min(received.ttl);

            if pairing_only {
                let kind = broadcasts::packet_kind(&inner);
                let disallowed = inner.is_rsr
                    || bound.is_some_and(|peer| peer != claimed)
                    || (kind == Some(MessageType::Announce) && inner.ttl != DIRECT_ANNOUNCE_TTL)
                    || (kind != Some(MessageType::Announce) && !self.addressed_to_us(&inner));
                if disallowed {
                    self.state
                        .with(|state| state.fragments.reject_completion(packet, header));
                    return;
                }
            }

            // Reassembled inner packets carry their own timestamp, RSR flag,
            // and message type, so a fresh outer fragment wrapper must never
            // bypass IngressGuard freshness/RSR/self-broadcast checks.
            let validation_peer = if inner.is_rsr {
                bound.cloned().unwrap_or_else(|| claimed.clone())
            } else {
                claimed.clone()
            };
            let solicited = self
                .gossip
                .is_valid_response(&validation_peer, inner.is_rsr, now_s);
            let guard = self.guard;
            let inner_accepted = self.state.with(|state| {
                guard.evaluate(
                    IngressInput {
                        packet: &inner,
                        claimed_sender: claimed,
                        bound_peer: bound,
                        local_peer: local,
                        now_unix_millis: now_ms,
                    },
                    &state.self_broadcasts,
                    |_| solicited,
                )
            });
            let verified_stale_key = match inner_accepted {
                Ok(_) => None,
                Err(rejection) => {
                    let admitted = match &rejection {
                        IngressRejection::TimestampSkew { .. } => {
                            self.stale_sync_answer_from(bound, &inner, claimed, now_ms, now_s)
                        }
                        _ => None,
                    };
                    let Some((_, author_key)) = admitted else {
                        tracing::debug!(
                            target: "mesh::ble",
                            %rejection,
                            msg_type = inner.msg_type,
                            claimed_sender = %claimed,
                            "reassembled packet rejected at ingress"
                        );
                        self.state
                            .with(|state| state.fragments.reject_completion(packet, header));
                        return;
                    };
                    Some(author_key)
                }
            };

            // Deduplicate every reassembled packet across fragment IDs and
            // unfragmented arrivals so 1-fragment wrapping cannot replay Leave
            // or FileChunkRequest frames.
            let dedup_key = MessageDeduplicator::should_deduplicate(&inner, local)
                .then(|| MessageDeduplicator::dedup_key(&inner));
            if let Some(key) = &dedup_key
                && self.state.with(|state| {
                    state.dedup.cleanup(now_s);
                    state.dedup.contains(key)
                })
            {
                return;
            }

            let accepted = self
                .handle_typed_with_verdict(link, &inner, claimed, verified_stale_key)
                .await;
            if !accepted {
                self.state
                    .with(|state| state.fragments.reject_completion(packet, header));
                return;
            }
            if let Some(key) = dedup_key {
                self.state
                    .with(|state| state.dedup.mark_processed(&key, now_s));
            }
            if private_group {
                if !pairing_only && verified_stale_key.is_none() {
                    self.relay(link, &inner, local).await;
                }
                return;
            }
            suppress_forwards = pairing_only || verified_stale_key.is_some();
        }
        if private_group || suppress_forwards {
            return;
        }
        for (ingress, fragment) in received.forwards {
            if !self.config.public_chat_enabled() && !self.state.is_paired_link(&ingress) {
                continue;
            }
            if fragment.is_broadcast() && broadcasts::allows_forwarding(&self.config, &fragment) {
                self.gossip.on_public_packet_seen(&fragment, now_s);
            }
            self.relay(&ingress, &fragment, local).await;
        }
    }

    /// Handle one decoded packet, and say whether the gossip store may keep it.
    ///
    /// A refused identity or public message must not be retained or re-gossiped.
    #[cfg(test)]
    pub(super) async fn handle_typed(
        &mut self,
        link: &LinkId,
        packet: &BitchatPacket,
        claimed: &PeerId,
    ) -> bool {
        self.handle_typed_with_verdict(link, packet, claimed, None)
            .await
    }

    async fn handle_typed_with_verdict(
        &mut self,
        link: &LinkId,
        packet: &BitchatPacket,
        claimed: &PeerId,
        verified_key: Option<[u8; 32]>,
    ) -> bool {
        if !self.allows_public_packet(packet) {
            return false;
        }
        match packet.message_type() {
            Some(MessageType::Announce) => return self.on_announce(link, packet, claimed).await,
            Some(MessageType::Message) => {
                return self.on_public_message_with_verdict(packet, claimed, verified_key);
            }
            Some(MessageType::ChannelMessage) => return self.on_channel_message(packet, claimed),
            Some(MessageType::GroupMessage) => {
                return self.on_private_channel_message(packet, claimed);
            }
            Some(MessageType::Leave) => {
                let verified = self.state.with(|state| {
                    state
                        .peers
                        .pinned(claimed)
                        .and_then(|pin| {
                            <[u8; 32]>::try_from(pin.signing_public_key.as_slice()).ok()
                        })
                        .is_some_and(|key| verify_packet(packet, &key))
                });
                if !verified {
                    return false;
                }
                self.state.with(|state| {
                    state.peers.remove(claimed);
                    state.sessions.forget(claimed);
                });
                self.gossip.remove_announcement_for_peer(claimed);
                self.emit_peers();
            }
            Some(MessageType::NoiseHandshake) => self.on_handshake(link, packet, claimed).await,
            Some(MessageType::NoiseEncrypted) => self.on_encrypted(link, packet, claimed).await,
            Some(MessageType::ChatterCarrier) => {
                return self.on_signal_carrier(packet, claimed).await;
            }
            Some(MessageType::CourierEnvelope) => self.on_courier_envelope(packet, claimed).await,
            Some(MessageType::RequestSync) => self.on_request_sync(link, packet, claimed).await,
            Some(MessageType::FileTransfer) => self.on_file_transfer(packet, claimed),
            Some(MessageType::FileManifest) => self.on_file_manifest(packet, claimed),
            Some(MessageType::FileChunk) => self.on_file_chunk(packet, claimed),
            Some(MessageType::FileChunkRequest) => self.on_file_chunk_request(packet, claimed),
            Some(MessageType::PrekeyBundle) => {
                let now = now_millis();
                self.prekey_ingress
                    .retain(|_, (start, _)| now.saturating_sub(*start) < 60_000);
                if self.prekey_ingress.len() >= 128 && !self.prekey_ingress.contains_key(link) {
                    return false;
                }
                let budget = self.prekey_ingress.entry(link.clone()).or_insert((now, 0));
                if budget.1 >= 60 {
                    return false;
                }
                budget.1 += 1;
                return self.on_prekey_bundle(packet);
            }
            // Boards, groups, voice and prekey bundles were deferred from P0.
            // Not handling them is right; not *relaying* them would partition
            // every peer that does implement them, so the relay decision in
            // `on_packet` still runs.
            _ => {}
        }
        true
    }
}
